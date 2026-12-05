//! A pretend FIX 4.2 venue, for trying a client against (the fix-tester example, say): it
//! acknowledges each NewOrderSingle, then fills it in full after `--fill-after` seconds at its
//! limit price, or at 100 for a market order. A cancel before then cancels the order; after, it's
//! rejected as too late. An OrderStatusRequest gets the order's state. Any CompID may log on.
//!
//! Two quantities do something else, to try what a client does then: an order for `--rest-qty`
//! (default 7) is acknowledged but never fills, so it stays open until it's cancelled, and one for
//! `--reject-qty` (default 13) is rejected.
//!
//! ```sh
//! cargo run --example venue
//! cargo run --example fix-tester -- --orders orders.json
//! ```
//!
//! Orders live in memory, up to `MAX_ORDERS`, rejected past that until it restarts. Nothing is
//! matched: every order fills, whatever its price or time in force.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use turbojet::fields::{CompactString, Decimal, UtcTimestamp, format_compact};
use turbojet::{
    Acceptor, AcceptorConfig, Application, Context, Disconnect, MemoryStorage, Message, MessageReject, MsgType,
    SessionConfig, SessionHandle,
};
use turbojet_fix::fix42::{
    CxlRejResponseTo, ExecTransType, ExecType, ExecutionReport, ExecutionReportRequired, NewOrderSingle, OrdStatus,
    OrderCancelReject, OrderCancelRejectRequired, OrderCancelRequest, OrderStatusRequest,
};

const USAGE: &str = "\
usage: venue [OPTIONS]

A pretend FIX 4.2 venue: acknowledges each order, then fills it in full.

  --listen ADDR       where to listen (default 127.0.0.1:9876)
  --comp-id ID        our CompID (default GATEWAY)
  --fill-after SECS   how long an order stays open before it fills (default 3), the time there is
                      to cancel it
  --rest-qty QTY      orders for this quantity never fill (default 7)
  --reject-qty QTY    orders for this quantity are rejected (default 13)";

/// The most orders kept: far more than anyone enters by hand, and a bound on memory.
const MAX_ORDERS: usize = 100_000;
/// The price a market order fills at.
const MARKET_PRICE: u32 = 100;

/// An order and what has happened to it.
struct Order {
    new: NewOrderSingle,
    order_id: CompactString,
    /// The ClOrdID it was last given: the order's own, or its cancel's.
    cl_ord_id: CompactString,
    status: OrdStatus,
}

impl Order {
    fn qty(&self) -> Decimal {
        self.new.order_qty.unwrap_or_default()
    }

    fn fill_price(&self) -> Decimal {
        self.new.price.unwrap_or(Decimal::from(MARKET_PRICE))
    }
}

/// The orders, found by any ClOrdID they have had. Each method returns the reply to send.
#[derive(Default)]
struct Book {
    /// Orders for this quantity are booked but never filled.
    rest_qty: Option<Decimal>,
    /// Orders for this quantity are rejected.
    reject_qty: Option<Decimal>,
    orders: Vec<Order>,
    by_cl_ord_id: HashMap<CompactString, usize>,
    next_exec_id: u64,
}

impl Book {
    /// Books the order and acknowledges it, with the index to fill it by unless it's to rest; or
    /// rejects it.
    fn enter(&mut self, new: NewOrderSingle) -> (ExecutionReport, Option<usize>) {
        let index = self.orders.len();
        let rejection = if self.by_cl_ord_id.contains_key(&new.cl_ord_id) {
            Some("Duplicate ClOrdID")
        } else if index == MAX_ORDERS {
            Some("Too many orders")
        } else if new.order_qty.is_some() && new.order_qty == self.reject_qty {
            Some("Rejected for its quantity")
        } else {
            None
        };
        let mut order = Order {
            order_id: format_compact!("O{}", index + 1),
            cl_ord_id: new.cl_ord_id.clone(),
            new,
            status: OrdStatus::New,
        };
        if let Some(text) = rejection {
            order.order_id = "NONE".into();
            order.status = OrdStatus::Rejected;
            let mut report = report(&order, self.exec_id(), ExecType::Rejected);
            report.text = Some(text.into());
            return (report, None);
        }
        let report = report(&order, self.exec_id(), ExecType::New);
        self.by_cl_ord_id.insert(order.cl_ord_id.clone(), index);
        let rests = order.new.order_qty.is_some() && order.new.order_qty == self.rest_qty;
        self.orders.push(order);
        (report, (!rests).then_some(index))
    }

    /// Fills the order if it's still open.
    fn fill(&mut self, index: usize) -> Option<ExecutionReport> {
        let order = &mut self.orders[index];
        if order.status != OrdStatus::New {
            return None;
        }
        order.status = OrdStatus::Filled;
        let exec_id = self.exec_id();
        let order = &self.orders[index];
        let mut report = report(order, exec_id, ExecType::Fill);
        report.last_shares = Some(order.qty());
        report.last_px = Some(order.fill_price());
        Some(report)
    }

    fn cancel(&mut self, request: &OrderCancelRequest) -> Message {
        let found = self.by_cl_ord_id.get(&request.orig_cl_ord_id).copied();
        let Some(index) = found.filter(|&index| self.orders[index].status == OrdStatus::New) else {
            let order = found.map(|index| &self.orders[index]);
            let mut reject = OrderCancelReject::new(OrderCancelRejectRequired {
                order_id: order.map_or("NONE".into(), |order| order.order_id.clone()),
                cl_ord_id: request.cl_ord_id.clone(),
                orig_cl_ord_id: request.orig_cl_ord_id.clone(),
                ord_status: order.map_or(OrdStatus::Rejected, |order| order.status).into(),
                cxl_rej_response_to: CxlRejResponseTo::OrderCancelRequest.into(),
            });
            reject.text = Some(if order.is_some() { "Too late to cancel" } else { "Unknown order" }.into());
            return reject.into();
        };
        let order = &mut self.orders[index];
        order.status = OrdStatus::Canceled;
        order.cl_ord_id = request.cl_ord_id.clone();
        self.by_cl_ord_id.insert(request.cl_ord_id.clone(), index);
        let exec_id = self.exec_id();
        let mut report = report(&self.orders[index], exec_id, ExecType::Canceled);
        report.orig_cl_ord_id = Some(request.orig_cl_ord_id.clone());
        report.into()
    }

    fn status(&mut self, request: &OrderStatusRequest) -> ExecutionReport {
        let mut report = match self.by_cl_ord_id.get(&request.cl_ord_id) {
            Some(&index) => {
                let exec_id = self.exec_id();
                let order = &self.orders[index];
                let exec_type = match order.status {
                    OrdStatus::Filled => ExecType::Fill,
                    OrdStatus::Canceled => ExecType::Canceled,
                    _ => ExecType::New,
                };
                report(order, exec_id, exec_type)
            }
            None => {
                let mut report = ExecutionReport::new(ExecutionReportRequired {
                    order_id: "NONE".into(),
                    exec_id: self.exec_id(),
                    exec_trans_type: ExecTransType::Status.into(),
                    exec_type: ExecType::Rejected.into(),
                    ord_status: OrdStatus::Rejected.into(),
                    symbol: request.symbol.clone(),
                    side: request.side.clone(),
                    leaves_qty: Decimal::ZERO,
                    cum_qty: Decimal::ZERO,
                    avg_px: Decimal::ZERO,
                });
                report.cl_ord_id = Some(request.cl_ord_id.clone());
                report.text = Some("Unknown order".into());
                report
            }
        };
        report.exec_trans_type = ExecTransType::Status.into();
        report
    }

    fn exec_id(&mut self) -> CompactString {
        self.next_exec_id += 1;
        format_compact!("E{}", self.next_exec_id)
    }
}

/// The order's state as an ExecutionReport.
fn report(order: &Order, exec_id: CompactString, exec_type: ExecType) -> ExecutionReport {
    let filled = order.status == OrdStatus::Filled;
    let mut report = ExecutionReport::new(ExecutionReportRequired {
        order_id: order.order_id.clone(),
        exec_id,
        exec_trans_type: ExecTransType::New.into(),
        exec_type: exec_type.into(),
        ord_status: order.status.into(),
        symbol: order.new.symbol.clone(),
        side: order.new.side.clone(),
        leaves_qty: if order.status == OrdStatus::New { order.qty() } else { Decimal::ZERO },
        cum_qty: if filled { order.qty() } else { Decimal::ZERO },
        avg_px: if filled { order.fill_price() } else { Decimal::ZERO },
    });
    report.cl_ord_id = Some(order.cl_ord_id.clone());
    report.account = order.new.account.clone();
    report.order_qty = order.new.order_qty;
    report.ord_type = Some(order.new.ord_type.clone());
    report.price = order.new.price;
    report.transact_time = Some(UtcTimestamp::now());
    report
}

/// Answers orders, cancels and status requests from the book, and fills each order later.
struct Venue {
    book: Arc<Mutex<Book>>,
    fill_after: Duration,
}

impl Application for Venue {
    fn on_logon(&self, session: &SessionHandle) {
        eprintln!("{session} logged on");
    }

    fn on_logout(&self, session: &SessionHandle, ended: Disconnect) {
        eprintln!("{session} ended: {ended:?}");
    }

    fn on_message(&self, ctx: &mut Context<'_>, msg: &Message) -> Result<(), MessageReject> {
        match msg.msg_type() {
            MsgType::NewOrderSingle => {
                let new: NewOrderSingle = msg.parse()?;
                eprintln!("order {} {} {}", new.cl_ord_id, new.symbol, new.order_qty.unwrap_or_default());
                let (report, booked) = self.book.lock().unwrap().enter(new);
                ctx.send(report)?;
                if let Some(index) = booked {
                    self.fill_later(ctx.session().clone(), index);
                }
            }
            MsgType::OrderCancelRequest => {
                let request: OrderCancelRequest = msg.parse()?;
                eprintln!("cancel {}", request.orig_cl_ord_id);
                ctx.send(self.book.lock().unwrap().cancel(&request))?;
            }
            MsgType::OrderStatusRequest => {
                let request: OrderStatusRequest = msg.parse()?;
                eprintln!("status {}", request.cl_ord_id);
                ctx.send(self.book.lock().unwrap().status(&request))?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Venue {
    /// Fills the order after `fill_after`, unless it's been cancelled by then. One task per open
    /// order, so as many as `MAX_ORDERS`.
    fn fill_later(&self, session: SessionHandle, index: usize) {
        let (book, fill_after) = (self.book.clone(), self.fill_after);
        tokio::spawn(async move {
            tokio::time::sleep(fill_after).await;
            let report = book.lock().unwrap().fill(index);
            if let Some(report) = report {
                eprintln!("filled {:?}", report.cl_ord_id);
                // A session that has gone misses the fill; an OrderStatusRequest reports it.
                if let Err(e) = session.send(report) {
                    eprintln!("fill not sent: {e}");
                }
            }
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let (mut listen, mut comp_id, mut fill_after) = ("127.0.0.1:9876".to_owned(), "GATEWAY".to_owned(), 3);
    let mut book = Book { rest_qty: Some(Decimal::from(7)), reject_qty: Some(Decimal::from(13)), ..Book::default() };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} requires a value"));
        match arg.as_str() {
            "--listen" => listen = value()?,
            "--comp-id" => comp_id = value()?,
            "--fill-after" => fill_after = value()?.parse()?,
            "--rest-qty" => book.rest_qty = Some(value()?.parse()?),
            "--reject-qty" => book.reject_qty = Some(value()?.parse()?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument '{other}'\n\n{USAGE}").into()),
        }
    }
    let fill_after = Duration::from_secs(fill_after);
    let config = AcceptorConfig::new(SessionConfig::new("FIX.4.2", comp_id.as_str()));
    let show = |qty: Option<Decimal>| qty.map_or_else(|| "none".to_owned(), |qty| qty.to_string());
    let special = format!("orders for {} rest, for {} are rejected", show(book.rest_qty), show(book.reject_qty));
    let app = Venue { book: Arc::new(Mutex::new(book)), fill_after };
    let acceptor = Acceptor::new(config, Arc::new(MemoryStorage::new()), Arc::new(app))?;
    let listener = TcpListener::bind(&listen).await?;
    eprintln!("{comp_id} listening on {}, filling orders after {fill_after:?}; {special}", listener.local_addr()?);

    tokio::select! {
        result = acceptor.serve(listener) => result?,
        result = tokio::signal::ctrl_c() => result?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use turbojet_fix::fix42::{
        HandlInst, NewOrderSingleRequired, OrdType, OrderCancelRequestRequired, OrderStatusRequestRequired, Side,
    };

    use super::*;

    fn order(cl_ord_id: &str, price: Option<u32>) -> NewOrderSingle {
        order_for(cl_ord_id, price, 100)
    }

    fn order_for(cl_ord_id: &str, price: Option<u32>, qty: u32) -> NewOrderSingle {
        let mut new = NewOrderSingle::new(NewOrderSingleRequired {
            cl_ord_id: cl_ord_id.into(),
            handl_inst: HandlInst::AutomatedExecutionNoIntervention.into(),
            symbol: "ACME".into(),
            side: Side::Buy.into(),
            transact_time: UtcTimestamp::now(),
            ord_type: if price.is_some() { OrdType::Limit } else { OrdType::Market }.into(),
        });
        new.order_qty = Some(Decimal::from(qty));
        new.price = price.map(Decimal::from);
        new
    }

    fn cancel(orig: &str, cl_ord_id: &str) -> OrderCancelRequest {
        OrderCancelRequest::new(OrderCancelRequestRequired {
            orig_cl_ord_id: orig.into(),
            cl_ord_id: cl_ord_id.into(),
            symbol: "ACME".into(),
            side: Side::Buy.into(),
            transact_time: UtcTimestamp::now(),
        })
    }

    fn status(cl_ord_id: &str) -> OrderStatusRequest {
        OrderStatusRequest::new(OrderStatusRequestRequired {
            cl_ord_id: cl_ord_id.into(),
            symbol: "ACME".into(),
            side: Side::Buy.into(),
        })
    }

    #[test]
    fn an_order_is_acknowledged_then_filled_at_its_price() {
        let mut book = Book::default();
        let (ack, index) = book.enter(order("1", Some(85)));
        assert_eq!(ack.ord_status.known(), Some(OrdStatus::New));
        assert_eq!(ack.leaves_qty, Decimal::from(100));
        let fill = book.fill(index.unwrap()).unwrap();
        assert_eq!(fill.ord_status.known(), Some(OrdStatus::Filled));
        assert_eq!(fill.cum_qty, Decimal::from(100));
        assert_eq!(fill.avg_px, Decimal::from(85));
        assert_eq!(fill.last_px, Some(Decimal::from(85)));
        assert!(book.fill(index.unwrap()).is_none(), "filled once");
    }

    #[test]
    fn a_market_order_fills_at_the_market_price() {
        let mut book = Book::default();
        let (_, index) = book.enter(order("1", None));
        assert_eq!(book.fill(index.unwrap()).unwrap().avg_px, Decimal::from(MARKET_PRICE));
    }

    #[test]
    fn a_cancelled_order_isnt_filled_and_a_filled_one_isnt_cancelled() {
        let mut book = Book::default();
        let (_, first) = book.enter(order("1", Some(85)));
        assert_eq!(book.cancel(&cancel("1", "1-C")).msg_type(), MsgType::ExecutionReport);
        assert!(book.fill(first.unwrap()).is_none());
        let report = book.status(&status("1-C"));
        assert_eq!(report.ord_status.known(), Some(OrdStatus::Canceled));
        assert_eq!(report.exec_trans_type.known(), Some(ExecTransType::Status));

        let (_, second) = book.enter(order("2", Some(85)));
        book.fill(second.unwrap()).unwrap();
        let reject: OrderCancelReject = book.cancel(&cancel("2", "2-C")).parse().unwrap();
        assert_eq!(reject.ord_status.known(), Some(OrdStatus::Filled));
    }

    #[test]
    fn unknown_and_repeated_orders_are_rejected() {
        let mut book = Book::default();
        book.enter(order("1", Some(85)));
        let (report, index) = book.enter(order("1", Some(85)));
        assert_eq!(report.ord_status.known(), Some(OrdStatus::Rejected));
        assert!(index.is_none());
        assert_eq!(book.status(&status("nope")).ord_status.known(), Some(OrdStatus::Rejected));
        let reject: OrderCancelReject = book.cancel(&cancel("nope", "x")).parse().unwrap();
        assert_eq!(reject.ord_status.known(), Some(OrdStatus::Rejected));
    }

    #[test]
    fn the_rest_quantity_stays_open_and_the_reject_quantity_is_rejected() {
        let mut book =
            Book { rest_qty: Some(Decimal::from(7)), reject_qty: Some(Decimal::from(13)), ..Book::default() };
        let (ack, index) = book.enter(order_for("1", Some(85), 7));
        assert_eq!(ack.ord_status.known(), Some(OrdStatus::New));
        assert!(index.is_none(), "nothing to fill");
        let (report, index) = book.enter(order_for("2", Some(85), 13));
        assert_eq!(report.ord_status.known(), Some(OrdStatus::Rejected));
        assert!(index.is_none());
    }
}
