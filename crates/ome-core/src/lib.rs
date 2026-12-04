//! # ome-core
//!
//! A price-time priority limit order book and matching engine.
//!
//! ```
//! use ome_core::{Event, NewOrder, OrderBook, Side};
//!
//! let mut book = OrderBook::new();
//! let mut events = Vec::new();
//!
//! book.submit(NewOrder::limit(1, Side::Sell, 101, 10), &mut events);
//! book.submit(NewOrder::limit(2, Side::Buy, 101, 4), &mut events);
//!
//! assert!(events.contains(&Event::Trade {
//!     taker: 2, maker: 1, taker_side: Side::Buy, price: 101, qty: 4,
//! }));
//! assert_eq!(book.best_ask(), Some((101, 6)));
//! ```
//!
//! The book is single-threaded by design: one instrument's order flow must be
//! processed in strict sequence. Throughput scales by running independent
//! books (one per instrument) on separate cores. See [`ShardedEngine`].

mod book;
mod sharded;
mod types;

pub use book::{OrderBook, RestingOrder};
pub use sharded::{Command, ShardedEngine, SymbolId};
pub use types::*;
