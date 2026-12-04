//! Core value types shared by the order book, the benchmarks and the Python bindings.

/// Client-assigned order identifier. Must be unique among *live* orders in a book.
pub type OrderId = u64;

/// Price in integer ticks (e.g. 1 tick = 0.01). Integers avoid floating-point
/// rounding errors, which is how real exchanges represent prices.
pub type Price = i64;

/// Quantity in integer lots.
pub type Qty = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    #[inline]
    pub fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

/// How long an order may live.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimeInForce {
    /// Good-till-cancel: any unfilled remainder rests on the book.
    Gtc,
    /// Immediate-or-cancel: fill what you can now, cancel the rest.
    Ioc,
    /// Fill-or-kill: fill the whole quantity immediately or do nothing at all.
    Fok,
}

/// An order arriving at the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewOrder {
    pub id: OrderId,
    pub side: Side,
    /// `None` = market order (no price limit; never rests, behaves as IOC).
    pub price: Option<Price>,
    pub qty: Qty,
    pub tif: TimeInForce,
}

impl NewOrder {
    pub fn limit(id: OrderId, side: Side, price: Price, qty: Qty) -> Self {
        Self { id, side, price: Some(price), qty, tif: TimeInForce::Gtc }
    }

    pub fn market(id: OrderId, side: Side, qty: Qty) -> Self {
        Self { id, side, price: None, qty, tif: TimeInForce::Ioc }
    }

    pub fn with_tif(mut self, tif: TimeInForce) -> Self {
        self.tif = tif;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    ZeroQuantity,
    InvalidPrice,
    DuplicateOrderId,
    UnknownOrder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// The client asked for it.
    UserRequested,
    /// IOC or market order: the unfilled remainder is cancelled.
    Unfilled,
    /// FOK order: not enough liquidity to fill it completely.
    FillOrKill,
}

/// Everything the engine reports back. Each call appends events in the order
/// they happened, so the stream can be replayed to rebuild state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Accepted {
        id: OrderId,
    },
    Rejected {
        id: OrderId,
        reason: RejectReason,
    },
    /// `maker` was resting on the book; `taker` is the incoming order.
    /// Trades always happen at the maker's price.
    Trade {
        taker: OrderId,
        maker: OrderId,
        taker_side: Side,
        price: Price,
        qty: Qty,
    },
    /// The remainder of the order is now resting on the book.
    Rested {
        id: OrderId,
        price: Price,
        qty: Qty,
    },
    Cancelled {
        id: OrderId,
        remaining: Qty,
        reason: CancelReason,
    },
    Amended {
        id: OrderId,
        price: Price,
        qty: Qty,
    },
}
