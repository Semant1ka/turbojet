//! Acceptor and Initiator over TLS, with certificates generated per test run.
#![cfg(feature = "tls")]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyIdMethod, KeyPair, RevokedCertParams, SerialNumber,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use turbojet::fixp::{
    ClientConfig, ClientLogin, FixpAcceptor, FixpAcceptorConfig, FixpApplication, FixpContext, FixpHandle,
    FixpInitiator, FixpInitiatorConfig, Received, ServerConfig,
};
use turbojet::message::tags;
use turbojet::tls;
use turbojet::{
    Acceptor, AcceptorConfig, Application, ConnectionInfo, Context, Endpoint, Initiator, InitiatorConfig, InitiatorTls,
    MemoryStorage, Message, MessageReject, MsgType, SessionConfig, SessionHandle,
};

/// A CA plus a server certificate for `localhost` and a client certificate, as PEM files.
struct Pki {
    dir: tempfile::TempDir,
}

impl Pki {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pki = Self { dir };
        let ca = pki.ca("ca");
        pki.issue("server", &ca, vec!["localhost".into()], ExtendedKeyUsagePurpose::ServerAuth);
        pki.issue("client", &ca, vec!["client.example".into()], ExtendedKeyUsagePurpose::ClientAuth);
        // Trusted by TLS, but not the identity the application expects.
        pki.issue("mallory", &ca, vec!["mallory.example".into()], ExtendedKeyUsagePurpose::ClientAuth);
        // An unrelated CA and a client certificate it issued, for trust failures.
        let other = pki.ca("other-ca");
        pki.issue("stranger", &other, vec!["stranger.example".into()], ExtendedKeyUsagePurpose::ClientAuth);
        // A renewal of the server's certificate, and one from the other CA.
        pki.issue("server-renewed", &ca, vec!["localhost".into()], ExtendedKeyUsagePurpose::ServerAuth);
        pki.issue("server-other", &other, vec!["localhost".into()], ExtendedKeyUsagePurpose::ServerAuth);
        // Revocation lists: the CA's revoking the client, revoking the server, revoking nothing,
        // and the other CA's, which says nothing about certificates the CA issued.
        pki.crl("ca-revokes-client", &ca, &["client"]);
        pki.crl("ca-revokes-server", &ca, &["server"]);
        pki.crl("ca-revokes-none", &ca, &[]);
        pki.crl("other-ca", &other, &[]);
        // One whose next update has passed: the CA has said nothing about revocations since.
        pki.crl_until("ca-expired", &ca, &[], rcgen::date_time_ymd(2026, 2, 1).into());
        pki
    }

    /// A trust in `ca` that checks certificates against the CRL `crl`.
    fn trust_with_crl(&self, ca: &str, crl: &str) -> tls::Trust {
        self.trust(ca).with_crls_pem_files(&self.path(&format!("{crl}.crl.pem"))).unwrap()
    }

    /// Writes `issuer`'s CRL revoking the certificates named in `revoked`, current until 2099.
    fn crl(&self, name: &str, issuer: &Issuer<'_, KeyPair>, revoked: &[&str]) {
        self.crl_until(name, issuer, revoked, rcgen::date_time_ymd(2099, 1, 1).into());
    }

    /// As [`crl`](Self::crl), with its next update at `next_update`.
    fn crl_until(&self, name: &str, issuer: &Issuer<'_, KeyPair>, revoked: &[&str], next_update: SystemTime) {
        let revoked_certs = revoked
            .iter()
            .map(|cert| RevokedCertParams {
                serial_number: serial(cert),
                revocation_time: rcgen::date_time_ymd(2026, 1, 1),
                reason_code: None,
                invalidity_date: None,
            })
            .collect();
        let params = CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2026, 1, 1),
            next_update: next_update.into(),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs,
            key_identifier_method: KeyIdMethod::Sha256,
        };
        let crl = params.signed_by(issuer).unwrap();
        std::fs::write(self.path(&format!("{name}.crl.pem")), crl.pem().unwrap()).unwrap();
    }

    /// A file's contents, as certificates arrive from a secrets store rather than a file.
    fn pem(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.path(name)).unwrap()
    }

    /// The named certificate and key, from memory.
    fn identity(&self, name: &str) -> tls::Identity {
        tls::Identity::from_pem(&self.pem(&format!("{name}.pem")), &self.pem(&format!("{name}.key"))).unwrap()
    }

    fn trust(&self, ca: &str) -> tls::Trust {
        tls::Trust::from_pem(&self.pem(&format!("{ca}.pem"))).unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes a self-signed CA certificate and returns it as an issuer for signing others.
    fn ca(&self, name: &str) -> Issuer<'static, KeyPair> {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(self.path(&format!("{name}.pem")), cert.pem()).unwrap();
        Issuer::new(params, key)
    }

    fn issue(&self, name: &str, issuer: &Issuer<'_, KeyPair>, names: Vec<String>, usage: ExtendedKeyUsagePurpose) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(names).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        params.extended_key_usages = vec![usage];
        params.serial_number = Some(serial(name));
        let cert = params.signed_by(&key, issuer).unwrap();
        std::fs::write(self.path(&format!("{name}.pem")), cert.pem()).unwrap();
        std::fs::write(self.path(&format!("{name}.key")), key.serialize_pem()).unwrap();
    }

    fn acceptor(&self, client_auth: Auth) -> tls::TlsAcceptor {
        let ca = || tls::Trust::from_pem_files(&self.path("ca.pem")).unwrap();
        let client_trust = match client_auth {
            Auth::None => tls::ClientTrust::None,
            Auth::Optional => tls::ClientTrust::Optional(ca()),
            Auth::Required => tls::ClientTrust::Required(ca()),
        };
        let identity = tls::Identity::from_pem_files(&self.path("server.pem"), &self.path("server.key")).unwrap();
        tls::ServerTls::new(identity, client_trust).unwrap().acceptor()
    }

    /// A connector trusting the CA in `trust`, presenting the named client certificate if any.
    fn connector(&self, trust: &str, client_cert: Option<&str>) -> tls::TlsConnector {
        let identity = client_cert.map(|name| {
            tls::Identity::from_pem_files(&self.path(&format!("{name}.pem")), &self.path(&format!("{name}.key")))
                .unwrap()
        });
        tls::ClientTls::new(tls::Trust::from_pem_files(&self.path(trust)).unwrap(), identity).unwrap().connector()
    }
}

/// A certificate's serial number, from its name, so a CRL can revoke it by name.
fn serial(name: &str) -> SerialNumber {
    SerialNumber::from_slice(name.as_bytes())
}

#[derive(Clone, Copy)]
enum Auth {
    None,
    Optional,
    Required,
}

#[derive(Debug)]
enum Event {
    LoggedOn,
    Message(Message),
}

/// Forwards logons and messages to a channel; acknowledges NewOrderSingle. Records the
/// ConnectionInfo seen at logon and, with `required_cn`, refuses peers whose certificate CN
/// differs.
struct Recorder {
    events: mpsc::UnboundedSender<Event>,
    verified: Mutex<Vec<ConnectionInfo>>,
    required_cn: Option<&'static str>,
}

impl Recorder {
    fn verified(&self) -> Vec<ConnectionInfo> {
        self.verified.lock().unwrap().clone()
    }
}

impl Application for Recorder {
    fn verify_logon(
        &self,
        _session: &SessionHandle,
        _logon: &Message,
        connection: &ConnectionInfo,
    ) -> Result<(), String> {
        self.verified.lock().unwrap().push(connection.clone());
        let Some(required) = self.required_cn else { return Ok(()) };
        let cn = connection.peer_certificate().and_then(|cert| cert.subject_common_name());
        if cn.as_deref() == Some(required) { Ok(()) } else { Err(format!("certificate CN {cn:?} is not {required}")) }
    }

    fn on_logon(&self, _session: &SessionHandle) {
        let _ = self.events.send(Event::LoggedOn);
    }

    fn on_message(&self, ctx: &mut Context<'_>, msg: &Message) -> Result<(), MessageReject> {
        if msg.msg_type() == MsgType::NewOrderSingle {
            ctx.send(
                Message::new(MsgType::ExecutionReport)
                    .with_opt(tags::CL_ORD_ID, msg.get(tags::CL_ORD_ID))
                    .with_opt(tags::TEXT, msg.get(tags::TEXT)),
            )?;
        }
        let _ = self.events.send(Event::Message(msg.clone()));
        Ok(())
    }
}

fn recorder() -> (Arc<Recorder>, mpsc::UnboundedReceiver<Event>) {
    recorder_requiring(None)
}

fn recorder_requiring(required_cn: Option<&'static str>) -> (Arc<Recorder>, mpsc::UnboundedReceiver<Event>) {
    let (events, rx) = mpsc::unbounded_channel();
    (Arc::new(Recorder { events, verified: Mutex::default(), required_cn }), rx)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out waiting for event").expect("channel closed")
}

async fn start_acceptor(tls: tls::TlsAcceptor) -> (String, mpsc::UnboundedReceiver<Event>) {
    let (addr, events, _) = start_acceptor_with(tls, recorder()).await;
    (addr, events)
}

async fn start_acceptor_with(
    tls: tls::TlsAcceptor,
    (app, events): (Arc<Recorder>, mpsc::UnboundedReceiver<Event>),
) -> (String, mpsc::UnboundedReceiver<Event>, Arc<Recorder>) {
    let acceptor =
        Acceptor::new(SessionConfig::new("FIX.4.2", "SERVER"), Arc::new(MemoryStorage::new()), app.clone()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(acceptor.serve_tls(listener, tls));
    (addr, events, app)
}

fn config(addr: impl Into<Endpoint>) -> InitiatorConfig {
    let mut config = InitiatorConfig::new(SessionConfig::new("FIX.4.2", "CLIENT"), "SERVER").with_endpoint(addr);
    config.session.logon_timeout = Duration::from_secs(2);
    // Each test initiator starts with fresh storage, so reset rather than resume sequence numbers.
    config.reset_on_logon = true;
    config
}

fn initiator(addr: impl Into<Endpoint>) -> (Initiator, mpsc::UnboundedReceiver<Event>) {
    let (initiator, events, _) = initiator_from(config(addr));
    (initiator, events)
}

/// An initiator connecting to `addr` over TLS through `connector`, verifying `server_name`.
fn tls_initiator(
    addr: impl Into<Endpoint>,
    connector: tls::TlsConnector,
    server_name: &str,
) -> (Initiator, mpsc::UnboundedReceiver<Event>) {
    let (initiator, events, _) = initiator_from(tls_config(addr, connector, server_name));
    (initiator, events)
}

fn tls_config(addr: impl Into<Endpoint>, connector: tls::TlsConnector, server_name: &str) -> InitiatorConfig {
    let mut config = config(addr);
    config.tls = Some(InitiatorTls::new(connector, server_name));
    config
}

fn initiator_from(config: InitiatorConfig) -> (Initiator, mpsc::UnboundedReceiver<Event>, Arc<Recorder>) {
    let (app, events) = recorder();
    (Initiator::new(config, Arc::new(MemoryStorage::new()), app.clone()).unwrap(), events, app)
}

/// Runs one connection attempt to completion and returns its result.
async fn attempt(initiator: &Initiator) -> io::Result<()> {
    timeout(Duration::from_secs(5), initiator.connect_once()).await.expect("connection attempt hung")
}

#[tokio::test]
async fn session_runs_over_tls() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::None)).await;
    let (initiator, mut client) = tls_initiator(&addr, pki.connector("ca.pem", None), "localhost");
    tokio::spawn(initiator.clone().run());

    assert!(matches!(next(&mut client).await, Event::LoggedOn));
    assert!(matches!(next(&mut server).await, Event::LoggedOn));
    initiator.handle().send(Message::new(MsgType::NewOrderSingle).with(tags::CL_ORD_ID, "A")).unwrap();
    assert!(matches!(next(&mut server).await, Event::Message(_)));
    match next(&mut client).await {
        Event::Message(ack) => assert_eq!(ack.get(tags::CL_ORD_ID), Some("A")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn mutual_tls_admits_clients_with_a_certificate() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::Required)).await;
    let (initiator, mut client) = tls_initiator(&addr, pki.connector("ca.pem", Some("client")), "localhost");
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut client).await, Event::LoggedOn));
    assert!(matches!(next(&mut server).await, Event::LoggedOn));
}

#[tokio::test]
async fn mutual_tls_refuses_clients_without_a_certificate() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::Required)).await;
    let (initiator, _client) = tls_initiator(&addr, pki.connector("ca.pem", None), "localhost");
    // TLS 1.3 completes the client side of the handshake first; the server's refusal arrives
    // as an alert on the first read.
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("CertificateRequired"), "{err}");
    assert!(server.try_recv().is_err(), "server must not see a logon");
}

#[tokio::test]
async fn mutual_tls_refuses_certificates_from_an_untrusted_ca() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::Required)).await;
    let (initiator, _client) = tls_initiator(&addr, pki.connector("ca.pem", Some("stranger")), "localhost");
    assert!(attempt(&initiator).await.is_err());
    assert!(server.try_recv().is_err());
}

#[tokio::test]
async fn optional_client_auth_admits_clients_with_or_without_a_certificate() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::Optional)).await;
    for client_cert in [None, Some("client")] {
        let (initiator, mut client) = tls_initiator(&addr, pki.connector("ca.pem", client_cert), "localhost");
        let handle = initiator.handle();
        let connection = tokio::spawn(async move { initiator.connect_once().await });
        assert!(matches!(next(&mut client).await, Event::LoggedOn), "{client_cert:?}");
        assert!(matches!(next(&mut server).await, Event::LoggedOn), "{client_cert:?}");
        handle.logout(None).unwrap();
        connection.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn optional_client_auth_still_refuses_an_invalid_certificate() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::Optional)).await;
    let (initiator, _client) = tls_initiator(&addr, pki.connector("ca.pem", Some("stranger")), "localhost");
    assert!(attempt(&initiator).await.is_err());
    assert!(server.try_recv().is_err());
}

#[tokio::test]
async fn client_refuses_untrusted_server_certificate() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::None)).await;
    let (initiator, _client) = tls_initiator(&addr, pki.connector("other-ca.pem", None), "localhost");
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("TLS handshake failed"), "{err}");
    assert!(server.try_recv().is_err());
}

#[tokio::test]
async fn client_refuses_wrong_server_name() {
    let pki = Pki::new();
    let (addr, _server) = start_acceptor(pki.acceptor(Auth::None)).await;
    let (initiator, _client) = tls_initiator(&addr, pki.connector("ca.pem", None), "gateway.example");
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("TLS handshake failed"), "{err}");
}

#[tokio::test]
async fn plain_client_cannot_log_on_to_tls_acceptor() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::None)).await;
    let (initiator, _client) = initiator(&addr);
    let _ = attempt(&initiator).await;
    assert!(server.try_recv().is_err());
}

#[test]
fn loading_reports_the_offending_file() {
    let pki = Pki::new();
    let missing = pki.path("missing.pem");
    let err = tls::Trust::from_pem_files(&missing).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(err.to_string().contains("missing.pem"), "{err}");

    // A key file holds no certificates.
    let err = tls::Trust::from_pem_files(&pki.path("client.key")).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // A certificate is not a private key.
    let err = tls::Identity::from_pem_files(&pki.path("server.pem"), &pki.path("server.pem")).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let no_key = Path::new("/nonexistent/key.pem");
    assert!(tls::Identity::from_pem_files(&pki.path("server.pem"), no_key).is_err());
    assert!(tls::Trust::from_pem_files(Path::new("/nonexistent/ca.pem")).is_err());
}

#[tokio::test]
async fn failover_endpoints_verify_their_own_server_names() {
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::None)).await;
    // The primary is verified against a name its certificate doesn't carry, so its handshake
    // fails; the backup (the same server here) uses the default name and succeeds.
    let primary = Endpoint::new(addr.clone()).with_tls_server_name("primary.example");
    let config = tls_config(primary, pki.connector("ca.pem", None), "localhost").with_endpoint(addr.as_str());
    let (initiator, mut client, _) = initiator_from(config);
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut client).await, Event::LoggedOn));
    assert!(matches!(next(&mut server).await, Event::LoggedOn));
}

#[test]
fn invalid_server_names_are_rejected_up_front() {
    let pki = Pki::new();
    let default_name = tls_config("127.0.0.1:1", pki.connector("ca.pem", None), "not a hostname!");
    assert!(default_name.check().is_err());

    let endpoint = Endpoint::new("127.0.0.1:1").with_tls_server_name("bad name");
    let endpoint_name = tls_config(endpoint, pki.connector("ca.pem", None), "localhost");
    assert!(endpoint_name.check().is_err());

    // A backup added after TLS is set is checked too.
    let backup = Endpoint::new("127.0.0.1:2").with_tls_server_name("bad name");
    let backup_name = tls_config("127.0.0.1:1", pki.connector("ca.pem", None), "localhost").with_endpoint(backup);
    assert!(backup_name.check().is_err());
    let (app, _) = recorder();
    assert!(Initiator::new(backup_name, Arc::new(MemoryStorage::new()), app).is_err());
}

// ---- Peer certificates in verify_logon ----

#[tokio::test]
async fn verify_logon_sees_each_sides_peer_certificate() {
    let pki = Pki::new();
    let (addr, mut server_events, server) = start_acceptor_with(pki.acceptor(Auth::Required), recorder()).await;
    let config = tls_config(addr.as_str(), pki.connector("ca.pem", Some("client")), "localhost");
    let (initiator, mut client_events, client) = initiator_from(config);
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut server_events).await, Event::LoggedOn));
    assert!(matches!(next(&mut client_events).await, Event::LoggedOn));

    // The acceptor sees the client's certificate chain, leaf first, and its address.
    let seen = &server.verified()[0];
    assert_eq!(seen.addr.map(|a| a.ip().to_string()).as_deref(), Some("127.0.0.1"));
    let leaf = seen.peer_certificate().expect("client certificate");
    assert_eq!(leaf.subject_common_name().as_deref(), Some("client"));
    assert_eq!(leaf.dns_names(), ["client.example"]);
    assert!(!leaf.der().is_empty());

    // The initiator sees the server's certificate when verifying the Logon reply.
    let seen = &client.verified()[0];
    assert_eq!(seen.addr.map(|a| a.to_string()), Some(addr));
    let leaf = seen.peer_certificate().expect("server certificate");
    assert_eq!(leaf.subject_common_name().as_deref(), Some("server"));
    assert_eq!(leaf.dns_names(), ["localhost"]);
}

#[tokio::test]
async fn verify_logon_sees_no_certificate_when_none_was_presented() {
    let pki = Pki::new();
    let (addr, mut events, server) = start_acceptor_with(pki.acceptor(Auth::Optional), recorder()).await;
    let (initiator, _client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", None), "localhost");
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut events).await, Event::LoggedOn));
    let seen = &server.verified()[0];
    assert!(seen.peer_certificates.is_empty());
    assert!(seen.addr.is_some());
}

#[tokio::test]
async fn application_can_refuse_a_trusted_certificate_for_the_wrong_identity() {
    let pki = Pki::new();
    let (addr, mut events, server) =
        start_acceptor_with(pki.acceptor(Auth::Required), recorder_requiring(Some("client"))).await;

    // Mallory's certificate passes TLS verification, but the application rejects the logon.
    let (mallory, _client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", Some("mallory")), "localhost");
    let _ = attempt(&mallory).await;
    assert!(events.try_recv().is_err(), "mallory must not log on");
    let cn = server.verified()[0].peer_certificate().and_then(|c| c.subject_common_name());
    assert_eq!(cn.as_deref(), Some("mallory"));

    // The expected identity logs on.
    let (initiator, _client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", Some("client")), "localhost");
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut events).await, Event::LoggedOn));
}

#[tokio::test]
async fn plain_tcp_connections_report_address_without_certificates() {
    let (app, mut events) = recorder();
    let acceptor =
        Acceptor::new(SessionConfig::new("FIX.4.2", "SERVER"), Arc::new(MemoryStorage::new()), app.clone()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(acceptor.serve(listener));
    let (initiator, _client) = initiator(addr.as_str());
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut events).await, Event::LoggedOn));
    let seen = &app.verified()[0];
    assert!(seen.addr.is_some());
    assert!(seen.peer_certificates.is_empty());
}

/// Regression: bursts of messages over TLS must not stall. The connection driver has to flush
/// the TLS writer after each batch, or encrypted data can sit in rustls' buffer indefinitely.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipelined_bursts_over_tls_do_not_stall() {
    const BURSTS: usize = 20;
    const BURST: usize = 1_000;
    let pki = Pki::new();
    let (addr, mut server) = start_acceptor(pki.acceptor(Auth::None)).await;
    let (initiator, mut client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", None), "localhost");
    let handle = initiator.handle();
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut client).await, Event::LoggedOn));
    assert!(matches!(next(&mut server).await, Event::LoggedOn));

    // Realistically sized orders (~170 bytes on the wire, like a full NewOrderSingle).
    let padding = "x".repeat(100);
    for burst in 0..BURSTS {
        for i in 0..BURST {
            let order = Message::new(MsgType::NewOrderSingle)
                .with(tags::CL_ORD_ID, format!("B{burst}-{i}"))
                .with(tags::TEXT, padding.as_str());
            handle.send(order).unwrap();
        }
        let acked = async {
            let mut acks = 0;
            while acks < BURST {
                if let Event::Message(_) = client.recv().await.expect("channel closed") {
                    acks += 1;
                }
            }
        };
        timeout(Duration::from_secs(3), acked).await.unwrap_or_else(|_| panic!("burst {burst} stalled"));
    }
}

// ---- Shutdown ----
//
// A TLS handshake in progress is abandoned as soon as shutdown starts, rather than holding it up
// until the handshake times out (the 10 s logon timeout) or shutdown gives up waiting (the 5 s
// logout timeout, plus a second).

#[tokio::test]
async fn acceptor_shutdown_abandons_a_tls_handshake() {
    let pki = Pki::new();
    let (app, _events) = recorder();
    let acceptor = Acceptor::new(SessionConfig::new("FIX.4.2", "SERVER"), Arc::new(MemoryStorage::new()), app).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(acceptor.clone().serve_tls(listener, pki.acceptor(Auth::None)));
    // Connects, but never sends a ClientHello.
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Well short of the timeouts it would otherwise wait for, however busy the machine.
    timeout(Duration::from_secs(3), acceptor.shutdown(None)).await.expect("waited for the handshake");
    let read = timeout(Duration::from_secs(1), tokio::io::AsyncReadExt::read(&mut client, &mut [0; 16])).await;
    assert_eq!(read.expect("connection still open").unwrap_or(0), 0);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn initiator_shutdown_abandons_a_tls_handshake() {
    let pki = Pki::new();
    // Accepts the connection, but never answers the ClientHello.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let silent = tokio::spawn(async move { listener.accept().await.unwrap() });
    let (initiator, _client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", None), "localhost");
    let connecting = tokio::spawn({
        let initiator = initiator.clone();
        async move { initiator.connect_once().await }
    });
    let _server_side = silent.await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Well short of the timeouts it would otherwise wait for, however busy the machine.
    timeout(Duration::from_secs(3), initiator.shutdown(None)).await.expect("waited for the handshake");
    let result = timeout(Duration::from_secs(1), connecting).await.expect("still connecting").unwrap();
    assert!(result.is_err(), "connected after shutdown");
}

/// A connection past the acceptor's limit is closed before any TLS handshake: the initiator's
/// fails at once rather than waiting out the handshake timeout.
#[tokio::test]
async fn a_connection_past_the_limit_gets_no_handshake() {
    let pki = Pki::new();
    let (app, _events) = recorder();
    let mut config = AcceptorConfig::new(SessionConfig::new("FIX.4.2", "SERVER"));
    config.max_connections = 1;
    let acceptor = Acceptor::new(config, Arc::new(MemoryStorage::new()), app).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(acceptor.serve_tls(listener, pki.acceptor(Auth::None)));
    // Holds the only place, waiting silently in its handshake.
    let _held = tokio::net::TcpStream::connect(&addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (initiator, _client) = tls_initiator(addr.as_str(), pki.connector("ca.pem", None), "localhost");
    let started = std::time::Instant::now();
    let err = attempt(&initiator).await.expect_err("refused");
    assert!(started.elapsed() < Duration::from_secs(5), "refused at once, not after {:?}: {err}", started.elapsed());
}

// ---- Certificates replaced while running ----

/// Serves `server` on a free port with an acceptor that records events, returning the address.
async fn serve(server: &tls::ServerTls) -> (String, mpsc::UnboundedReceiver<Event>) {
    let (app, events) = recorder();
    let acceptor = Acceptor::new(SessionConfig::new("FIX.4.2", "SERVER"), Arc::new(MemoryStorage::new()), app).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(acceptor.serve_tls(listener, server.acceptor()));
    (addr, events)
}

/// The leaf certificate a server at `addr` presents now, by a handshake trusting `connector`.
async fn presented(addr: &str, connector: &tls::TlsConnector) -> Vec<u8> {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let name = tls::ServerName::try_from("localhost").unwrap();
    let stream = timeout(Duration::from_secs(5), connector.connect(name, tcp)).await.unwrap().unwrap();
    stream.get_ref().1.peer_certificates().unwrap()[0].to_vec()
}

fn der(pem: &[u8]) -> Vec<u8> {
    use rustls::pki_types::pem::PemObject;
    rustls::pki_types::CertificateDer::from_pem_slice(pem).unwrap().to_vec()
}

use tls::rustls;

#[tokio::test]
async fn a_new_server_certificate_is_presented_from_the_next_handshake() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::None).unwrap();
    let (addr, mut events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust("ca"), None).unwrap();
    let (initiator, mut client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    let handle = initiator.handle();
    tokio::spawn(initiator.run());
    assert!(matches!(next(&mut client).await, Event::LoggedOn));
    assert!(matches!(next(&mut events).await, Event::LoggedOn));
    assert_eq!(presented(&addr, &client_tls.connector()).await, der(&pki.pem("server.pem")));

    server.set_identity(pki.identity("server-renewed"));
    assert_eq!(presented(&addr, &client_tls.connector()).await, der(&pki.pem("server-renewed.pem")));
    // The session connected before carries on.
    handle.send(Message::new(MsgType::NewOrderSingle).with(tags::CL_ORD_ID, "after")).unwrap();
    loop {
        if let Event::Message(msg) = next(&mut client).await
            && msg.get(tags::CL_ORD_ID) == Some("after")
        {
            break;
        }
    }
}

/// Both sides agree on a post-quantum key exchange, the hybrid X25519MLKEM768: traffic recorded now
/// can't be read later by a quantum computer.
#[tokio::test]
async fn the_key_exchange_is_post_quantum() {
    let pki = Pki::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = pki.acceptor(Auth::None);
    let accepted = tokio::spawn(async move { acceptor.accept(listener.accept().await.unwrap().0).await.unwrap() });
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let name = tls::ServerName::try_from("localhost").unwrap();
    let dialled =
        timeout(Duration::from_secs(5), pki.connector("ca.pem", None).connect(name, tcp)).await.unwrap().unwrap();
    let accepted = timeout(Duration::from_secs(5), accepted).await.unwrap().unwrap();
    for group in
        [accepted.get_ref().1.negotiated_key_exchange_group(), dialled.get_ref().1.negotiated_key_exchange_group()]
    {
        assert_eq!(group.map(|g| g.name()), Some(rustls::NamedGroup::X25519MLKEM768));
    }
}

#[test]
fn a_key_that_isnt_the_certificates_is_refused() {
    let pki = Pki::new();
    let mismatched = tls::Identity::from_pem(&pki.pem("server-renewed.pem"), &pki.pem("server.key"));
    assert_eq!(mismatched.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(tls::Trust::from_pem(b"").is_err(), "no CAs");
}

#[tokio::test]
async fn an_initiator_trusts_a_new_ca_once_given_it() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server-other"), tls::ClientTrust::None).unwrap();
    let (addr, _events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust("ca"), None).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    assert!(attempt(&initiator).await.is_err(), "the server's CA isn't trusted");

    client_tls.set_trust(pki.trust("other-ca")).unwrap();
    let mut client = tokio::spawn(async move { initiator.connect_once().await });
    // Logged on: the session runs until the test ends.
    assert!(timeout(Duration::from_millis(500), &mut client).await.is_err(), "connected and running");
}

#[tokio::test]
async fn an_acceptor_trusts_new_client_cas_once_given_them() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::Required(pki.trust("ca"))).unwrap();
    let (addr, _events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust("ca"), Some(pki.identity("stranger"))).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    assert!(attempt(&initiator).await.is_err(), "the client's CA isn't trusted");

    server.set_client_trust(tls::ClientTrust::Required(pki.trust("other-ca"))).unwrap();
    let mut client = tokio::spawn(async move { initiator.connect_once().await });
    assert!(timeout(Duration::from_millis(500), &mut client).await.is_err(), "connected and running");
}

// ---- FIXP over TLS ----

/// A FIXP application recording what `verify` saw and telling the test of each establishment;
/// with `required_cn`, refusing clients whose certificate CN differs.
struct FixpRecorder {
    established: mpsc::UnboundedSender<()>,
    verified: Mutex<Vec<ConnectionInfo>>,
    required_cn: Option<&'static str>,
}

impl FixpApplication for FixpRecorder {
    fn verify(&self, client: &ClientLogin<'_>) -> Result<(), String> {
        self.verified.lock().unwrap().push(client.connection.clone());
        let cn = client.connection.peer_certificate().and_then(|cert| cert.subject_common_name());
        match self.required_cn.is_none_or(|required| cn.as_deref() == Some(required)) {
            true => Ok(()),
            false => Err(format!("certificate CN {cn:?} isn't the one required")),
        }
    }

    fn on_established(&self, _session: &FixpHandle) {
        let _ = self.established.send(());
    }

    fn on_message(&self, _ctx: &mut FixpContext<'_>, _msg: Received<'_>) {}
}

fn fixp_recorder(required_cn: Option<&'static str>) -> (Arc<FixpRecorder>, mpsc::UnboundedReceiver<()>) {
    let (established, rx) = mpsc::unbounded_channel();
    (Arc::new(FixpRecorder { established, verified: Mutex::default(), required_cn }), rx)
}

/// A FIXP server over TLS (or plain TCP, without `tls`): its address, application and
/// establishments.
async fn start_fixp_server(
    tls: Option<tls::TlsAcceptor>,
    required_cn: Option<&'static str>,
) -> (String, Arc<FixpRecorder>, mpsc::UnboundedReceiver<()>) {
    let (app, established) = fixp_recorder(required_cn);
    let config = FixpAcceptorConfig::new(ServerConfig::new("SERVER"));
    let server = FixpAcceptor::new(config, Arc::new(MemoryStorage::new()), app.clone()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    match tls {
        Some(tls) => tokio::spawn(server.serve_tls(listener, tls)),
        None => tokio::spawn(server.serve(listener)),
    };
    (addr, app, established)
}

/// A FIXP client of `addr` over TLS with `connector` (or plain TCP, without it), and its
/// establishments.
fn fixp_client(addr: &str, connector: Option<tls::TlsConnector>) -> (FixpInitiator, mpsc::UnboundedReceiver<()>) {
    let (app, established) = fixp_recorder(None);
    let mut config = FixpInitiatorConfig::new(ClientConfig::new("CLIENT", "SERVER")).with_endpoint(addr);
    config.tls = connector.map(|connector| InitiatorTls::new(connector, "localhost"));
    let client = FixpInitiator::new(config, Arc::new(MemoryStorage::new()), app).unwrap();
    (client, established)
}

/// Whether an establishment arrives within a second.
async fn established(rx: &mut mpsc::UnboundedReceiver<()>) -> bool {
    timeout(Duration::from_secs(1), rx.recv()).await.is_ok_and(|e| e.is_some())
}

#[tokio::test]
async fn fixp_session_runs_over_mutual_tls_and_verify_sees_the_client_certificate() {
    let pki = Pki::new();
    let (addr, app, mut server) = start_fixp_server(Some(pki.acceptor(Auth::Required)), None).await;
    let (client, mut client_established) = fixp_client(&addr, Some(pki.connector("ca.pem", Some("client"))));
    tokio::spawn(client.run());
    assert!(established(&mut client_established).await);
    assert!(established(&mut server).await);
    let verified = app.verified.lock().unwrap().clone();
    let cn = verified[0].peer_certificate().and_then(|cert| cert.subject_common_name());
    assert_eq!(cn.as_deref(), Some("client"));
}

#[tokio::test]
async fn fixp_application_can_refuse_a_trusted_certificate_for_the_wrong_identity() {
    let pki = Pki::new();
    let (addr, app, mut server) = start_fixp_server(Some(pki.acceptor(Auth::Required)), Some("client")).await;
    let (client, _) = fixp_client(&addr, Some(pki.connector("ca.pem", Some("mallory"))));
    let _ = timeout(Duration::from_secs(5), client.connect_once()).await.expect("attempt hung");
    assert!(!established(&mut server).await);
    let verified = app.verified.lock().unwrap().clone();
    let cn = verified[0].peer_certificate().and_then(|cert| cert.subject_common_name());
    assert_eq!(cn.as_deref(), Some("mallory"));
}

#[tokio::test]
async fn fixp_server_refuses_a_client_without_a_certificate() {
    let pki = Pki::new();
    let (addr, app, mut server) = start_fixp_server(Some(pki.acceptor(Auth::Required)), None).await;
    let (client, _) = fixp_client(&addr, Some(pki.connector("ca.pem", None)));
    let _ = timeout(Duration::from_secs(5), client.connect_once()).await.expect("attempt hung");
    assert!(!established(&mut server).await);
    assert!(app.verified.lock().unwrap().is_empty(), "never got as far as verify");
}

#[tokio::test]
async fn fixp_client_refuses_an_untrusted_server_certificate() {
    let pki = Pki::new();
    let (addr, _, mut server) = start_fixp_server(Some(pki.acceptor(Auth::None)), None).await;
    let (client, _) = fixp_client(&addr, Some(pki.connector("other-ca.pem", None)));
    let result = timeout(Duration::from_secs(5), client.connect_once()).await.expect("attempt hung");
    let error = result.expect_err("an untrusted server");
    assert!(error.to_string().contains("TLS handshake failed"), "{error}");
    assert!(!established(&mut server).await);
}

#[tokio::test]
async fn fixp_plain_tcp_reports_the_address_without_certificates() {
    let (addr, app, mut server) = start_fixp_server(None, None).await;
    let (client, _) = fixp_client(&addr, None);
    tokio::spawn(client.run());
    assert!(established(&mut server).await);
    let verified = app.verified.lock().unwrap().clone();
    assert!(verified[0].addr.is_some());
    assert!(verified[0].peer_certificates.is_empty());
}

#[tokio::test]
async fn fixp_failover_endpoints_verify_their_own_server_names() {
    let pki = Pki::new();
    let (addr, _, mut server) = start_fixp_server(Some(pki.acceptor(Auth::None)), None).await;
    let (app, mut client_established) = fixp_recorder(None);
    // The same server twice: verified as a name its certificate lacks, then as the default.
    let primary = Endpoint::new(&addr).with_tls_server_name("wrong.example");
    let mut config = FixpInitiatorConfig::new(ClientConfig::new("CLIENT", "SERVER"))
        .with_endpoint(primary)
        .with_endpoint(addr.as_str());
    config.tls = Some(InitiatorTls::new(pki.connector("ca.pem", None), "localhost"));
    let client = FixpInitiator::new(config, Arc::new(MemoryStorage::new()), app).unwrap();
    tokio::spawn(async move { client.connect_once().await });
    assert!(established(&mut client_established).await);
    assert!(established(&mut server).await);
}

#[tokio::test]
async fn an_acceptor_refuses_a_revoked_client_certificate() {
    let pki = Pki::new();
    let trust = tls::ClientTrust::Required(pki.trust_with_crl("ca", "ca-revokes-client"));
    let server = tls::ServerTls::new(pki.identity("server"), trust).unwrap();
    let (addr, mut events) = serve(&server).await;
    let revoked = tls::ClientTls::new(pki.trust("ca"), Some(pki.identity("client"))).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), revoked.connector(), "localhost");
    assert!(attempt(&initiator).await.is_err(), "the client's certificate is revoked");
    assert!(events.try_recv().is_err());

    // Another certificate from the same CA, which the CRL doesn't revoke, gets in.
    revoked.set_identity(Some(pki.identity("mallory")));
    let mut client = tokio::spawn(async move { initiator.connect_once().await });
    assert!(timeout(Duration::from_millis(500), &mut client).await.is_err(), "connected and running");
}

#[tokio::test]
async fn an_initiator_refuses_a_revoked_server_certificate() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::None).unwrap();
    let (addr, mut events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust_with_crl("ca", "ca-revokes-server"), None).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("Revoked"), "{err}");
    assert!(events.try_recv().is_err());
}

/// With CRLs given, a certificate none of them covers has an unknown status, and is refused.
#[tokio::test]
async fn a_certificate_no_crl_covers_is_refused() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::None).unwrap();
    let (addr, _events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust_with_crl("ca", "other-ca"), None).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("UnknownRevocationStatus"), "{err}");
}

/// A CRL that revokes nothing lets the server in; a newer one given while running, revoking it,
/// keeps it out from the next handshake.
#[tokio::test]
async fn a_new_crl_applies_from_the_next_handshake() {
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::None).unwrap();
    let (addr, _events) = serve(&server).await;
    let client_tls = tls::ClientTls::new(pki.trust_with_crl("ca", "ca-revokes-none"), None).unwrap();
    assert_eq!(presented(&addr, &client_tls.connector()).await, der(&pki.pem("server.pem")));

    client_tls.set_trust(pki.trust_with_crl("ca", "ca-revokes-server")).unwrap();
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    assert!(attempt(&initiator).await.unwrap_err().to_string().contains("Revoked"));
}

/// A log sink shared between a subscriber and the test.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// How many lines say a stale CRL is in use.
    fn stale_crl_warnings(&self) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap()).matches("a CRL past its next update is in use").count()
    }
}

/// An expired CRL is still used, but logged when the trust is put in use and at each handshake
/// that relies on it.
#[tokio::test]
async fn an_expired_crl_is_used_and_logged() {
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).with_ansi(false).finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let pki = Pki::new();
    let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::None).unwrap();
    let (addr, _events) = serve(&server).await;

    let current = tls::ClientTls::new(pki.trust_with_crl("ca", "ca-revokes-none"), None).unwrap();
    assert_eq!(presented(&addr, &current.connector()).await, der(&pki.pem("server.pem")));
    assert_eq!(logs.stale_crl_warnings(), 0, "a current CRL isn't logged");

    let expired = tls::ClientTls::new(pki.trust_with_crl("ca", "ca-expired"), None).unwrap();
    assert_eq!(logs.stale_crl_warnings(), 1, "logged as it's put in use");
    assert_eq!(presented(&addr, &expired.connector()).await, der(&pki.pem("server.pem")));
    assert_eq!(logs.stale_crl_warnings(), 2, "and at the handshake");
}

/// Refusing expired CRLs makes a trust holding one an error to put in use.
#[tokio::test]
async fn an_expired_crl_is_refused_if_asked() {
    let pki = Pki::new();
    let expired = || pki.trust_with_crl("ca", "ca-expired").refuse_expired_crls();
    let err = tls::ClientTls::new(expired(), None).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("expired at"), "{err}");
    let err = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::Required(expired())).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let current = tls::ClientTls::new(pki.trust_with_crl("ca", "ca-revokes-none"), None).unwrap();
    assert_eq!(current.set_trust(expired()).unwrap_err().kind(), io::ErrorKind::InvalidData);
}

/// Refusing expired CRLs, one that expires while in use fails each handshake from then on.
#[tokio::test]
async fn a_refused_crl_that_expires_in_use_fails_the_next_handshake() {
    let pki = Pki::new();
    let soon = SystemTime::now() + Duration::from_secs(2);
    let ca = pki.ca("short-ca");
    pki.issue("short-server", &ca, vec!["localhost".into()], ExtendedKeyUsagePurpose::ServerAuth);
    pki.crl_until("short-ca", &ca, &[], soon);
    let server = tls::ServerTls::new(pki.identity("short-server"), tls::ClientTrust::None).unwrap();
    let (addr, _events) = serve(&server).await;
    let trust = pki.trust_with_crl("short-ca", "short-ca").refuse_expired_crls();
    let client_tls = tls::ClientTls::new(trust, None).unwrap();
    assert_eq!(presented(&addr, &client_tls.connector()).await, der(&pki.pem("short-server.pem")));

    tokio::time::sleep(soon.duration_since(SystemTime::now()).unwrap_or_default()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (initiator, _client) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
    let err = attempt(&initiator).await.unwrap_err();
    assert!(err.to_string().contains("certificate revocation list expired"), "{err}");
}

#[test]
fn crls_that_dont_parse_are_refused() {
    let pki = Pki::new();
    let none = pki.trust("ca").with_crls_pem(b"");
    assert_eq!(none.unwrap_err().kind(), io::ErrorKind::InvalidData);
    let garbled = pki.trust("ca").with_crls_pem(b"-----BEGIN X509 CRL-----\nAAAA\n-----END X509 CRL-----\n");
    assert_eq!(garbled.unwrap_err().kind(), io::ErrorKind::InvalidData);
    let err = pki.trust("ca").with_crls_pem_files(&pki.path("missing.crl.pem")).unwrap_err();
    assert!(err.to_string().contains("missing.crl.pem"), "{err}");
}

/// PKCS#12 bundles (feature `pkcs12`), made from the test PKI's certificates.
#[cfg(feature = "pkcs12")]
mod pkcs12 {
    use super::*;
    use p12_keystore::{Certificate, KeyStore, KeyStoreEntry, PrivateKey, PrivateKeyChain};
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use rustls::pki_types::pem::PemObject;

    fn certificate(pki: &Pki, name: &str) -> Certificate {
        Certificate::from_der(&der(&pki.pem(&format!("{name}.pem")))).unwrap()
    }

    fn key(pki: &Pki, name: &str) -> PrivateKey {
        let pem = pki.pem(&format!("{name}.key"));
        PrivateKey::from_der(PrivatePkcs8KeyDer::from_pem_slice(&pem).unwrap().secret_pkcs8_der()).unwrap()
    }

    /// A bundle under `password` holding `entries`.
    fn write(entries: Vec<(&str, KeyStoreEntry)>, password: &str) -> Vec<u8> {
        let mut store = KeyStore::new();
        for (alias, entry) in entries {
            store.add_entry(alias, entry);
        }
        store.writer(password).write().unwrap()
    }

    /// A bundle of each named certificate's key and chain (the certificate, then the CA's).
    fn bundle(pki: &Pki, names: &[&str], password: &str) -> Vec<u8> {
        let chain =
            |name: &str| PrivateKeyChain::new(name, key(pki, name), [certificate(pki, name), certificate(pki, "ca")]);
        write(names.iter().map(|&name| (name, KeyStoreEntry::PrivateKeyChain(chain(name)))).collect(), password)
    }

    fn identity(bundle: &[u8], password: &str) -> io::Result<tls::Identity> {
        tls::Identity::from_pkcs12(bundle, password)
    }

    #[tokio::test]
    async fn an_acceptor_presents_the_certificate_in_a_bundle() {
        let pki = Pki::new();
        let server = identity(&bundle(&pki, &["server"], "secret"), "secret").unwrap();
        let server = tls::ServerTls::new(server, tls::ClientTrust::None).unwrap();
        let (addr, _events) = serve(&server).await;
        let connector = tls::ClientTls::new(pki.trust("ca"), None).unwrap().connector();
        assert_eq!(presented(&addr, &connector).await, der(&pki.pem("server.pem")));

        // A renewal from a bundle, with no password, is presented from the next handshake.
        server.set_identity(identity(&bundle(&pki, &["server-renewed"], ""), "").unwrap());
        assert_eq!(presented(&addr, &connector).await, der(&pki.pem("server-renewed.pem")));
    }

    #[tokio::test]
    async fn a_client_presents_the_certificate_in_a_bundle_for_mutual_tls() {
        let pki = Pki::new();
        let server = tls::ServerTls::new(pki.identity("server"), tls::ClientTrust::Required(pki.trust("ca"))).unwrap();
        let (addr, mut events) = serve(&server).await;
        let client = identity(&bundle(&pki, &["client"], "secret"), "secret").unwrap();
        let client_tls = tls::ClientTls::new(pki.trust("ca"), Some(client)).unwrap();
        let (initiator, mut client_events) = tls_initiator(addr.as_str(), client_tls.connector(), "localhost");
        tokio::spawn(initiator.run());
        assert!(matches!(next(&mut client_events).await, Event::LoggedOn));
        assert!(matches!(next(&mut events).await, Event::LoggedOn));
    }

    /// Bundles the OpenSSL CLI wrote (tests/fixtures/pkcs12/README.md): its legacy form (RC2 and
    /// 3DES, a SHA-1 MAC) and its default (AES-256, a SHA-256 MAC).
    #[test]
    fn bundles_written_by_openssl_are_read() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pkcs12");
        for name in ["legacy.p12", "aes.p12"] {
            let identity = tls::Identity::from_pkcs12_file(&dir.join(name), "turbojet").unwrap();
            assert!(format!("{identity:?}").contains("certificates: 1"), "{name}: {identity:?}");
            let e = tls::Identity::from_pkcs12_file(&dir.join(name), "guess").unwrap_err();
            assert!(e.to_string().contains("wrong password"), "{name}: {e}");
        }
    }

    #[test]
    fn unreadable_bundles_are_refused_saying_why() {
        let pki = Pki::new();
        let refused = |bundle: &[u8], password: &str, why: &str| {
            let e = identity(bundle, password).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{why}: {e}");
            assert!(e.to_string().contains(why), "{why}: {e}");
        };
        refused(&bundle(&pki, &["server"], "secret"), "guess", "wrong password");
        refused(&bundle(&pki, &["server", "client"], "secret"), "secret", "more than one private key");
        let ca_only = write(vec![("ca", KeyStoreEntry::Certificate(certificate(&pki, "ca")))], "secret");
        refused(&ca_only, "secret", "no private key");
        let bare_key = PrivateKeyChain::new("server", key(&pki, "server"), []);
        refused(
            &write(vec![("server", KeyStoreEntry::PrivateKeyChain(bare_key))], "secret"),
            "secret",
            "no certificate",
        );
        refused(b"not a bundle", "secret", "PKCS#12");
        // A key that isn't its certificate's, as from_der refuses it.
        let mismatched = PrivateKeyChain::new("server", key(&pki, "client"), [certificate(&pki, "server")]);
        let mismatched = write(vec![("server", KeyStoreEntry::PrivateKeyChain(mismatched))], "secret");
        assert_eq!(identity(&mismatched, "secret").unwrap_err().kind(), io::ErrorKind::InvalidData);

        let missing = pki.path("missing.p12");
        let e = tls::Identity::from_pkcs12_file(&missing, "secret").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("missing.p12"), "{e}");
    }
}
