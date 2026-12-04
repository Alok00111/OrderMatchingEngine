//! Synthetic order-flow generator used by the benchmarks.
//!
//! The flow imitates a liquid instrument: most messages are passive limit
//! orders placed a few ticks from a drifting mid price, a large share are
//! cancels (on real exchanges cancels usually outnumber trades many times over),
//! and a minority are aggressive orders that cross the spread and trade.
//!
//! Generation is deterministic for a given seed, so benchmark runs are
//! reproducible, and it is done *before* timing starts so the numbers measure
//! the engine, not the random-number generator.

use ome_core::{Command, Event, NewOrder, OrderBook, OrderId, Price, Side, TimeInForce};

/// Small, fast, deterministic PRNG (SplitMix64). Good enough for test data;
/// not for anything security-related.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (n < 2^32).
    #[inline]
    pub fn below(&mut self, n: u64) -> u64 {
        ((self.next_u64() >> 32) * n) >> 32
    }

    /// True with probability `pct`/100.
    #[inline]
    pub fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

/// Mix of message types, in percent. Must add up to 100.
#[derive(Clone, Copy, Debug)]
pub struct FlowMix {
    pub passive_limit: u64,
    pub aggressive_limit: u64,
    pub market: u64,
    pub cancel: u64,
    pub amend: u64,
}

impl Default for FlowMix {
    fn default() -> Self {
        Self { passive_limit: 50, aggressive_limit: 8, market: 2, cancel: 35, amend: 5 }
    }
}

pub struct FlowGenerator {
    rng: Rng,
    mix: FlowMix,
    mid: Price,
    next_id: OrderId,
    /// Ids we have submitted and not yet cancelled. Some will already have
    /// been filled; cancelling those produces an "unknown order" reject,
    /// which is a realistic race on a real exchange too.
    open: Vec<OrderId>,
}

impl FlowGenerator {
    pub fn new(seed: u64, mix: FlowMix) -> Self {
        let total = mix.passive_limit + mix.aggressive_limit + mix.market + mix.cancel + mix.amend;
        assert_eq!(total, 100, "flow mix must add up to 100%");
        Self { rng: Rng::new(seed), mix, mid: 10_000, next_id: 1, open: Vec::with_capacity(1 << 16) }
    }

    fn new_id(&mut self) -> OrderId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn next_command(&mut self) -> Command {
        // Random-walk the mid price occasionally so levels come and go.
        if self.rng.chance(2) {
            self.mid += if self.rng.chance(50) { 1 } else { -1 };
            self.mid = self.mid.max(1_000);
        }
        let side = if self.rng.chance(50) { Side::Buy } else { Side::Sell };
        let mut roll = self.rng.below(100);

        if roll < self.mix.passive_limit {
            // 1..=20 ticks from mid on the passive side; closer is likelier.
            let offset = 1 + self.rng.below(5) as i64 + (self.rng.below(16) * self.rng.below(2)) as i64;
            let price = match side {
                Side::Buy => self.mid - offset,
                Side::Sell => self.mid + offset,
            };
            let id = self.new_id();
            self.open.push(id);
            return Command::Submit(NewOrder::limit(id, side, price, 1 + self.rng.below(100)));
        }
        roll -= self.mix.passive_limit;

        if roll < self.mix.aggressive_limit {
            // Crosses the spread by a few ticks; IOC a third of the time.
            let offset = self.rng.below(4) as i64;
            let price = match side {
                Side::Buy => self.mid + offset,
                Side::Sell => self.mid - offset,
            };
            let id = self.new_id();
            let tif = if self.rng.chance(33) { TimeInForce::Ioc } else { TimeInForce::Gtc };
            if tif == TimeInForce::Gtc {
                self.open.push(id);
            }
            return Command::Submit(NewOrder::limit(id, side, price, 1 + self.rng.below(200)).with_tif(tif));
        }
        roll -= self.mix.aggressive_limit;

        if roll < self.mix.market {
            let id = self.new_id();
            return Command::Submit(NewOrder::market(id, side, 1 + self.rng.below(300)));
        }
        roll -= self.mix.market;

        if self.open.is_empty() {
            let id = self.new_id();
            self.open.push(id);
            return Command::Submit(NewOrder::limit(id, side, self.mid - 5, 10));
        }
        let pick = self.rng.below(self.open.len() as u64) as usize;
        if roll < self.mix.cancel {
            Command::Cancel(self.open.swap_remove(pick))
        } else {
            // Amend: usually a size reduction (keeps priority), sometimes a re-price.
            let id = self.open[pick];
            if self.rng.chance(70) {
                Command::Amend { id, price: self.mid - 3, qty: 1 + self.rng.below(50) }
            } else {
                let price = self.mid + self.rng.below(11) as i64 - 5;
                Command::Amend { id, price, qty: 1 + self.rng.below(100) }
            }
        }
    }

    pub fn take(&mut self, n: usize) -> Vec<Command> {
        (0..n).map(|_| self.next_command()).collect()
    }
}

/// Apply one command to a book.
#[inline]
pub fn apply(book: &mut OrderBook, cmd: Command, out: &mut Vec<Event>) {
    match cmd {
        Command::Submit(o) => book.submit(o, out),
        Command::Cancel(id) => book.cancel(id, out),
        Command::Amend { id, price, qty } => book.amend(id, price, qty, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_is_deterministic() {
        let a = FlowGenerator::new(7, FlowMix::default()).take(1000);
        let b = FlowGenerator::new(7, FlowMix::default()).take(1000);
        assert_eq!(a, b);
    }

    #[test]
    fn generated_flow_trades_and_keeps_book_valid() {
        let mut book = OrderBook::new();
        let mut events = Vec::new();
        let mut trades = 0;
        for cmd in FlowGenerator::new(42, FlowMix::default()).take(50_000) {
            apply(&mut book, cmd, &mut events);
            trades += events.iter().filter(|e| matches!(e, Event::Trade { .. })).count();
            events.clear();
        }
        book.check_invariants();
        assert!(trades > 1_000, "flow should produce plenty of trades, got {trades}");
        assert!(!book.is_empty(), "book should hold resting liquidity");
    }
}
