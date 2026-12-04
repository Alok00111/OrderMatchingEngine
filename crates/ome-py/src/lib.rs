//! Python bindings: `import ome`.
//!
//! ```python
//! import ome
//! book = ome.OrderBook()
//! book.limit(1, "sell", 101, 10)
//! for event in book.limit(2, "buy", 101, 4):
//!     print(event)   # {'type': 'trade', 'taker': 2, 'maker': 1, ...}
//! ```

use ome_core::{CancelReason, Event, NewOrder, OrderBook as CoreBook, RejectReason, Side, TimeInForce};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;

fn parse_side(side: &str) -> PyResult<Side> {
    match side.to_ascii_lowercase().as_str() {
        "buy" | "b" | "bid" => Ok(Side::Buy),
        "sell" | "s" | "ask" => Ok(Side::Sell),
        _ => Err(PyValueError::new_err(format!("side must be 'buy' or 'sell', got {side:?}"))),
    }
}

fn parse_tif(tif: &str) -> PyResult<TimeInForce> {
    match tif.to_ascii_uppercase().as_str() {
        "GTC" => Ok(TimeInForce::Gtc),
        "IOC" => Ok(TimeInForce::Ioc),
        "FOK" => Ok(TimeInForce::Fok),
        _ => Err(PyValueError::new_err(format!("tif must be GTC, IOC or FOK, got {tif:?}"))),
    }
}

fn side_str(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn reject_str(r: RejectReason) -> &'static str {
    match r {
        RejectReason::ZeroQuantity => "zero_quantity",
        RejectReason::InvalidPrice => "invalid_price",
        RejectReason::DuplicateOrderId => "duplicate_order_id",
        RejectReason::UnknownOrder => "unknown_order",
    }
}

fn cancel_str(r: CancelReason) -> &'static str {
    match r {
        CancelReason::UserRequested => "user_requested",
        CancelReason::Unfilled => "unfilled",
        CancelReason::FillOrKill => "fill_or_kill",
    }
}

fn event_to_dict<'py>(py: Python<'py>, e: &Event) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    match *e {
        Event::Accepted { id } => {
            d.set_item("type", "accepted")?;
            d.set_item("id", id)?;
        }
        Event::Rejected { id, reason } => {
            d.set_item("type", "rejected")?;
            d.set_item("id", id)?;
            d.set_item("reason", reject_str(reason))?;
        }
        Event::Trade { taker, maker, taker_side, price, qty } => {
            d.set_item("type", "trade")?;
            d.set_item("taker", taker)?;
            d.set_item("maker", maker)?;
            d.set_item("taker_side", side_str(taker_side))?;
            d.set_item("price", price)?;
            d.set_item("qty", qty)?;
        }
        Event::Rested { id, price, qty } => {
            d.set_item("type", "rested")?;
            d.set_item("id", id)?;
            d.set_item("price", price)?;
            d.set_item("qty", qty)?;
        }
        Event::Cancelled { id, remaining, reason } => {
            d.set_item("type", "cancelled")?;
            d.set_item("id", id)?;
            d.set_item("remaining", remaining)?;
            d.set_item("reason", cancel_str(reason))?;
        }
        Event::Amended { id, price, qty } => {
            d.set_item("type", "amended")?;
            d.set_item("id", id)?;
            d.set_item("price", price)?;
            d.set_item("qty", qty)?;
        }
    }
    Ok(d)
}

/// A single-instrument limit order book. Prices are integer ticks, quantities
/// integer lots. Every method returns the list of events it produced.
#[pyclass(name = "OrderBook", module = "ome")]
struct OrderBook {
    inner: CoreBook,
    events: Vec<Event>,
}

impl OrderBook {
    fn drain<'py>(&mut self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let out = self.events.iter().map(|e| event_to_dict(py, e)).collect();
        self.events.clear();
        out
    }
}

#[pymethods]
impl OrderBook {
    #[new]
    fn new() -> Self {
        Self { inner: CoreBook::new(), events: Vec::with_capacity(16) }
    }

    /// Submit a limit order. `tif` is "GTC" (default), "IOC" or "FOK".
    #[pyo3(signature = (id, side, price, qty, tif = "GTC"))]
    fn limit<'py>(
        &mut self,
        py: Python<'py>,
        id: u64,
        side: &str,
        price: i64,
        qty: u64,
        tif: &str,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let order = NewOrder::limit(id, parse_side(side)?, price, qty).with_tif(parse_tif(tif)?);
        self.inner.submit(order, &mut self.events);
        self.drain(py)
    }

    /// Submit a market order: trades against the best prices available, and
    /// any unfilled remainder is cancelled.
    fn market<'py>(
        &mut self,
        py: Python<'py>,
        id: u64,
        side: &str,
        qty: u64,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        self.inner.submit(NewOrder::market(id, parse_side(side)?, qty), &mut self.events);
        self.drain(py)
    }

    /// Cancel a resting order.
    fn cancel<'py>(&mut self, py: Python<'py>, id: u64) -> PyResult<Vec<Bound<'py, PyDict>>> {
        self.inner.cancel(id, &mut self.events);
        self.drain(py)
    }

    /// Change a resting order's price and/or remaining quantity. Reducing
    /// quantity at the same price keeps time priority; anything else re-queues.
    fn amend<'py>(
        &mut self,
        py: Python<'py>,
        id: u64,
        price: i64,
        qty: u64,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        self.inner.amend(id, price, qty, &mut self.events);
        self.drain(py)
    }

    /// `(price, qty)` of the best bid, or None.
    fn best_bid(&self) -> Option<(i64, u64)> {
        self.inner.best_bid()
    }

    /// `(price, qty)` of the best ask, or None.
    fn best_ask(&self) -> Option<(i64, u64)> {
        self.inner.best_ask()
    }

    /// Best ask minus best bid, or None if either side is empty.
    fn spread(&self) -> Option<i64> {
        Some(self.inner.best_ask()?.0 - self.inner.best_bid()?.0)
    }

    /// Top price levels on one side as a list of `(price, total_qty)`, best first.
    #[pyo3(signature = (side, levels = 10))]
    fn depth(&self, side: &str, levels: usize) -> PyResult<Vec<(i64, u64)>> {
        Ok(self.inner.depth(parse_side(side)?, levels))
    }

    /// A resting order as `{'id', 'side', 'price', 'qty'}`, or None.
    fn order<'py>(&self, py: Python<'py>, id: u64) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(o) = self.inner.order(id) else {
            return Ok(None);
        };
        let d = PyDict::new(py);
        d.set_item("id", o.id)?;
        d.set_item("side", side_str(o.side))?;
        d.set_item("price", o.price)?;
        d.set_item("qty", o.qty)?;
        Ok(Some(d))
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }

    fn __repr__(&self) -> String {
        let fmt = |x: Option<(i64, u64)>| x.map_or("-".to_string(), |(p, q)| format!("{q}@{p}"));
        format!(
            "OrderBook(orders={}, best_bid={}, best_ask={})",
            self.inner.len(),
            fmt(self.inner.best_bid()),
            fmt(self.inner.best_ask())
        )
    }
}

#[pymodule]
fn ome(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<OrderBook>()?;
    Ok(())
}
