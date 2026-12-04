//! Multi-instrument engine that scales across CPU cores.
//!
//! Order flow for a single instrument must be processed strictly in sequence,
//! but different instruments are independent. So the engine assigns each
//! symbol to one *shard*: a worker thread that owns the order books for its
//! symbols outright. No locks are taken on the hot path; the only cross-thread
//! traffic is moving batches of commands through a bounded channel, which also
//! gives natural back-pressure when a shard falls behind.

use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread::JoinHandle;

use rustc_hash::FxHashMap;

use crate::{Event, NewOrder, OrderBook, OrderId, Price, Qty};

pub type SymbolId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Submit(NewOrder),
    Cancel(OrderId),
    Amend { id: OrderId, price: Price, qty: Qty },
}

/// Counters a shard reports when the engine shuts down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShardStats {
    pub commands: u64,
    pub events: u64,
    pub trades: u64,
    pub resting_orders: u64,
}

pub struct ShardedEngine {
    senders: Vec<SyncSender<Vec<(SymbolId, Command)>>>,
    workers: Vec<JoinHandle<ShardStats>>,
}

impl ShardedEngine {
    /// Start `shards` worker threads. `queue_depth` is how many batches may be
    /// waiting per shard before `send` blocks.
    pub fn new(shards: usize, queue_depth: usize) -> Self {
        assert!(shards > 0, "need at least one shard");
        let mut senders = Vec::with_capacity(shards);
        let mut workers = Vec::with_capacity(shards);
        for shard in 0..shards {
            let (tx, rx) = sync_channel::<Vec<(SymbolId, Command)>>(queue_depth);
            senders.push(tx);
            let handle = std::thread::Builder::new()
                .name(format!("ome-shard-{shard}"))
                .spawn(move || {
                    let mut books: FxHashMap<SymbolId, OrderBook> = FxHashMap::default();
                    let mut stats = ShardStats::default();
                    let mut events: Vec<Event> = Vec::with_capacity(64);
                    for batch in rx {
                        for (symbol, cmd) in batch {
                            let book = books.entry(symbol).or_insert_with(|| OrderBook::with_capacity(4096));
                            match cmd {
                                Command::Submit(o) => book.submit(o, &mut events),
                                Command::Cancel(id) => book.cancel(id, &mut events),
                                Command::Amend { id, price, qty } => book.amend(id, price, qty, &mut events),
                            }
                            stats.commands += 1;
                            stats.events += events.len() as u64;
                            stats.trades +=
                                events.iter().filter(|e| matches!(e, Event::Trade { .. })).count() as u64;
                            // A real deployment would publish `events` to a market-data
                            // feed / journal here; the engine itself stays I/O free.
                            events.clear();
                        }
                    }
                    stats.resting_orders = books.values().map(|b| b.len() as u64).sum();
                    stats
                })
                .expect("spawn shard thread");
            workers.push(handle);
        }
        Self { senders, workers }
    }

    pub fn shards(&self) -> usize {
        self.senders.len()
    }

    /// Which shard owns `symbol`.
    #[inline]
    pub fn shard_of(&self, symbol: SymbolId) -> usize {
        symbol as usize % self.senders.len()
    }

    /// Send a batch of commands to one shard. Every symbol in the batch must
    /// belong to that shard (checked in debug builds).
    pub fn send(&self, shard: usize, batch: Vec<(SymbolId, Command)>) {
        debug_assert!(batch.iter().all(|(s, _)| self.shard_of(*s) == shard));
        self.senders[shard].send(batch).expect("shard thread stopped");
    }

    /// Close the input queues, wait for every shard to drain, and return their stats.
    pub fn finish(self) -> Vec<ShardStats> {
        drop(self.senders);
        self.workers.into_iter().map(|w| w.join().expect("shard panicked")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Side;

    #[test]
    fn routes_symbols_and_matches_independently() {
        let engine = ShardedEngine::new(2, 4);
        for symbol in 0..4u32 {
            let shard = engine.shard_of(symbol);
            engine.send(
                shard,
                vec![
                    (symbol, Command::Submit(NewOrder::limit(1, Side::Sell, 100, 5))),
                    (symbol, Command::Submit(NewOrder::limit(2, Side::Buy, 100, 3))),
                ],
            );
        }
        let stats = engine.finish();
        let trades: u64 = stats.iter().map(|s| s.trades).sum();
        let resting: u64 = stats.iter().map(|s| s.resting_orders).sum();
        assert_eq!(trades, 4); // one trade per symbol
        assert_eq!(resting, 4); // the partially filled sell per symbol
    }
}
