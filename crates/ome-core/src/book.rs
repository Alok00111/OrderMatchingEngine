//! Single-instrument limit order book with price-time priority matching.
//!
//! # Data layout
//!
//! * **Price levels:** one `BTreeMap<Price, Level>` per side. Finding the best
//!   level is `O(log L)` in the number of *price levels* (not orders), and levels
//!   stay sorted, so depth snapshots are cheap.
//! * **Time priority:** each level is a FIFO `VecDeque` of slot indices.
//! * **Order storage:** orders live in a slab (`Vec<Slot>` plus a free list), so
//!   adding and removing orders does not allocate once the book is warm.
//! * **O(1) cancel:** an `FxHashMap<OrderId, slot>` finds the order; cancelling
//!   marks the slot dead (a *tombstone*) instead of searching the queue. Matching
//!   skips and frees tombstones as it reaches them, and a level compacts itself
//!   when tombstones outnumber live orders.
//!
//! A slot is only returned to the free list once its index has left the level
//! queue, so a recycled slot can never be confused with a stale queue entry.

use std::collections::{BTreeMap, VecDeque};

use rustc_hash::FxHashMap;

use crate::types::*;

/// Compact a level once it holds at least this many entries and more of them
/// are tombstones than live orders.
const COMPACT_MIN_LEN: usize = 32;

#[derive(Clone, Copy, Debug)]
struct Slot {
    id: OrderId,
    side: Side,
    price: Price,
    qty: Qty,
    live: bool,
}

#[derive(Debug, Default)]
struct Level {
    queue: VecDeque<u32>,
    /// Sum of the remaining quantity of live orders at this price.
    total: Qty,
    /// Number of live orders in `queue` (the rest are tombstones).
    live: u32,
}

/// A resting order as seen from outside the book.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestingOrder {
    pub id: OrderId,
    pub side: Side,
    pub price: Price,
    pub qty: Qty,
}

#[derive(Debug, Default)]
pub struct OrderBook {
    bids: BTreeMap<Price, Level>,
    asks: BTreeMap<Price, Level>,
    slots: Vec<Slot>,
    free: Vec<u32>,
    index: FxHashMap<OrderId, u32>,
}

impl OrderBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-allocate room for `orders` resting orders to avoid growth during a run.
    pub fn with_capacity(orders: usize) -> Self {
        Self {
            slots: Vec::with_capacity(orders),
            free: Vec::with_capacity(orders),
            index: FxHashMap::with_capacity_and_hasher(orders, Default::default()),
            ..Self::default()
        }
    }

    // ------------------------------------------------------------------ commands

    /// Submit a new order. Events are appended to `out`.
    pub fn submit(&mut self, order: NewOrder, out: &mut Vec<Event>) {
        if order.qty == 0 {
            out.push(Event::Rejected { id: order.id, reason: RejectReason::ZeroQuantity });
            return;
        }
        if matches!(order.price, Some(p) if p <= 0) {
            out.push(Event::Rejected { id: order.id, reason: RejectReason::InvalidPrice });
            return;
        }
        if self.index.contains_key(&order.id) {
            out.push(Event::Rejected { id: order.id, reason: RejectReason::DuplicateOrderId });
            return;
        }
        out.push(Event::Accepted { id: order.id });

        if order.tif == TimeInForce::Fok && !self.can_fill(order.side, order.price, order.qty) {
            out.push(Event::Cancelled {
                id: order.id,
                remaining: order.qty,
                reason: CancelReason::FillOrKill,
            });
            return;
        }

        let remaining = self.match_incoming(order.id, order.side, order.price, order.qty, out);
        if remaining == 0 {
            return;
        }
        match (order.price, order.tif) {
            (Some(price), TimeInForce::Gtc) => self.rest(order.id, order.side, price, remaining, out),
            // Market orders and IOC never rest. (FOK cannot get here: it was
            // pre-checked, so it either filled completely or never traded.)
            _ => out.push(Event::Cancelled { id: order.id, remaining, reason: CancelReason::Unfilled }),
        }
    }

    /// Cancel a resting order.
    pub fn cancel(&mut self, id: OrderId, out: &mut Vec<Event>) {
        match self.remove(id) {
            Some(slot) => {
                out.push(Event::Cancelled { id, remaining: slot.qty, reason: CancelReason::UserRequested })
            }
            None => out.push(Event::Rejected { id, reason: RejectReason::UnknownOrder }),
        }
    }

    /// Change the price and/or remaining quantity of a resting order.
    ///
    /// Exchange convention: *reducing* quantity at the same price keeps time
    /// priority. Any other change (new price, or more quantity) is treated as a
    /// cancel + new order, so the order goes to the back of the queue and may
    /// trade immediately if the new price crosses the spread.
    pub fn amend(&mut self, id: OrderId, price: Price, qty: Qty, out: &mut Vec<Event>) {
        let Some(&idx) = self.index.get(&id) else {
            out.push(Event::Rejected { id, reason: RejectReason::UnknownOrder });
            return;
        };
        if qty == 0 {
            out.push(Event::Rejected { id, reason: RejectReason::ZeroQuantity });
            return;
        }
        if price <= 0 {
            out.push(Event::Rejected { id, reason: RejectReason::InvalidPrice });
            return;
        }

        let slot = self.slots[idx as usize];
        if price == slot.price && qty <= slot.qty {
            let reduce_by = slot.qty - qty;
            self.slots[idx as usize].qty = qty;
            self.side_mut(slot.side).get_mut(&price).expect("level exists").total -= reduce_by;
            out.push(Event::Amended { id, price, qty });
            return;
        }

        let side = slot.side;
        self.remove(id);
        out.push(Event::Amended { id, price, qty });
        let remaining = self.match_incoming(id, side, Some(price), qty, out);
        if remaining > 0 {
            self.rest(id, side, price, remaining, out);
        }
    }

    // ------------------------------------------------------------------- queries

    /// Best bid as `(price, total quantity at that price)`.
    pub fn best_bid(&self) -> Option<(Price, Qty)> {
        self.bids.iter().next_back().map(|(p, l)| (*p, l.total))
    }

    /// Best ask as `(price, total quantity at that price)`.
    pub fn best_ask(&self) -> Option<(Price, Qty)> {
        self.asks.iter().next().map(|(p, l)| (*p, l.total))
    }

    /// Top `levels` price levels on one side, best first.
    pub fn depth(&self, side: Side, levels: usize) -> Vec<(Price, Qty)> {
        match side {
            Side::Buy => self.bids.iter().rev().take(levels).map(|(p, l)| (*p, l.total)).collect(),
            Side::Sell => self.asks.iter().take(levels).map(|(p, l)| (*p, l.total)).collect(),
        }
    }

    /// Look up a resting order.
    pub fn order(&self, id: OrderId) -> Option<RestingOrder> {
        self.index.get(&id).map(|&idx| {
            let s = self.slots[idx as usize];
            RestingOrder { id: s.id, side: s.side, price: s.price, qty: s.qty }
        })
    }

    /// All resting orders on one side in matching priority order
    /// (best price first, then oldest first). Intended for tests and snapshots.
    pub fn resting_orders(&self, side: Side) -> Vec<RestingOrder> {
        let levels: Box<dyn Iterator<Item = &Level>> = match side {
            Side::Buy => Box::new(self.bids.values().rev()),
            Side::Sell => Box::new(self.asks.values()),
        };
        levels
            .flat_map(|l| l.queue.iter())
            .map(|&idx| self.slots[idx as usize])
            .filter(|s| s.live)
            .map(|s| RestingOrder { id: s.id, side: s.side, price: s.price, qty: s.qty })
            .collect()
    }

    /// Number of live resting orders.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Number of distinct price levels per side: `(bids, asks)`.
    pub fn level_count(&self) -> (usize, usize) {
        (self.bids.len(), self.asks.len())
    }

    /// Checks every internal invariant. Panics with a description on failure.
    /// Used by the property tests; cheap enough to call in debug runs.
    pub fn check_invariants(&self) {
        if let (Some((b, _)), Some((a, _))) = (self.best_bid(), self.best_ask()) {
            assert!(b < a, "book is crossed: best bid {b} >= best ask {a}");
        }
        let mut live_seen = 0usize;
        for (side, levels) in [(Side::Buy, &self.bids), (Side::Sell, &self.asks)] {
            for (&price, level) in levels {
                let mut total = 0;
                let mut live = 0;
                for &idx in &level.queue {
                    let s = &self.slots[idx as usize];
                    if s.live {
                        assert_eq!(s.price, price, "order {} queued at wrong price", s.id);
                        assert_eq!(s.side, side, "order {} queued on wrong side", s.id);
                        assert!(s.qty > 0, "live order {} has zero qty", s.id);
                        assert_eq!(self.index.get(&s.id), Some(&idx), "index out of sync for {}", s.id);
                        total += s.qty;
                        live += 1;
                    }
                }
                assert!(live > 0, "empty level {price} left on the book");
                assert_eq!(level.total, total, "level {price} total out of sync");
                assert_eq!(level.live as usize, live, "level {price} live count out of sync");
                live_seen += live;
            }
        }
        assert_eq!(live_seen, self.index.len(), "index holds orders that are not on the book");
    }

    // ----------------------------------------------------------------- internals

    fn side_mut(&mut self, side: Side) -> &mut BTreeMap<Price, Level> {
        match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        }
    }

    fn alloc(&mut self, slot: Slot) -> u32 {
        if let Some(idx) = self.free.pop() {
            self.slots[idx as usize] = slot;
            idx
        } else {
            let idx = u32::try_from(self.slots.len()).expect("more than u32::MAX resting orders");
            self.slots.push(slot);
            idx
        }
    }

    fn rest(&mut self, id: OrderId, side: Side, price: Price, qty: Qty, out: &mut Vec<Event>) {
        let idx = self.alloc(Slot { id, side, price, qty, live: true });
        let level = self.side_mut(side).entry(price).or_default();
        level.queue.push_back(idx);
        level.total += qty;
        level.live += 1;
        self.index.insert(id, idx);
        out.push(Event::Rested { id, price, qty });
    }

    /// Take a live order off the book. Returns its last state.
    fn remove(&mut self, id: OrderId) -> Option<Slot> {
        let idx = self.index.remove(&id)?;
        let slot = self.slots[idx as usize];
        self.slots[idx as usize].live = false;

        let Self { bids, asks, slots, free, .. } = self;
        let levels = match slot.side {
            Side::Buy => bids,
            Side::Sell => asks,
        };
        let level = levels.get_mut(&slot.price).expect("live order has a level");
        level.total -= slot.qty;
        level.live -= 1;

        if level.live == 0 {
            // Every entry left is a tombstone: free them all with the level.
            free.extend(level.queue.drain(..));
            levels.remove(&slot.price);
        } else if level.queue.len() >= COMPACT_MIN_LEN && level.queue.len() > 2 * level.live as usize {
            level.queue.retain(|&i| {
                let keep = slots[i as usize].live;
                if !keep {
                    free.push(i);
                }
                keep
            });
        }
        Some(slot)
    }

    /// Would an order of `qty` on `side` with this limit fill completely right now?
    fn can_fill(&self, side: Side, limit: Option<Price>, qty: Qty) -> bool {
        let mut available: Qty = 0;
        let mut add = |(&price, level): (&Price, &Level)| -> Option<bool> {
            let crosses = match (side, limit) {
                (_, None) => true,
                (Side::Buy, Some(l)) => price <= l,
                (Side::Sell, Some(l)) => price >= l,
            };
            if !crosses {
                return Some(false);
            }
            available += level.total;
            (available >= qty).then_some(true)
        };
        let result = match side {
            Side::Buy => self.asks.iter().find_map(&mut add),
            Side::Sell => self.bids.iter().rev().find_map(&mut add),
        };
        result.unwrap_or(false)
    }

    /// Match an incoming order against the opposite side.
    /// Returns the quantity left unfilled.
    fn match_incoming(
        &mut self,
        taker: OrderId,
        side: Side,
        limit: Option<Price>,
        mut remaining: Qty,
        out: &mut Vec<Event>,
    ) -> Qty {
        let Self { bids, asks, slots, free, index } = self;
        let book = match side {
            Side::Buy => asks,
            Side::Sell => bids,
        };

        while remaining > 0 {
            let best = match side {
                Side::Buy => book.first_entry(),
                Side::Sell => book.last_entry(),
            };
            let Some(mut entry) = best else { break };
            let price = *entry.key();
            let crosses = match (side, limit) {
                (_, None) => true,
                (Side::Buy, Some(l)) => price <= l,
                (Side::Sell, Some(l)) => price >= l,
            };
            if !crosses {
                break;
            }

            let level = entry.get_mut();
            while remaining > 0 {
                let Some(&idx) = level.queue.front() else {
                    break;
                };
                let maker = &mut slots[idx as usize];
                if !maker.live {
                    level.queue.pop_front();
                    free.push(idx);
                    continue;
                }
                let qty = remaining.min(maker.qty);
                maker.qty -= qty;
                remaining -= qty;
                level.total -= qty;
                out.push(Event::Trade { taker, maker: maker.id, taker_side: side, price, qty });
                if maker.qty == 0 {
                    maker.live = false;
                    index.remove(&maker.id);
                    level.queue.pop_front();
                    free.push(idx);
                    level.live -= 1;
                }
            }

            if level.live == 0 {
                free.extend(level.queue.drain(..));
                entry.remove();
            }
        }
        remaining
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Side::*;

    fn run(book: &mut OrderBook, o: NewOrder) -> Vec<Event> {
        let mut out = Vec::new();
        book.submit(o, &mut out);
        book.check_invariants();
        out
    }

    fn trades(events: &[Event]) -> Vec<(OrderId, Price, Qty)> {
        events
            .iter()
            .filter_map(|e| match *e {
                Event::Trade { maker, price, qty, .. } => Some((maker, price, qty)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn limit_order_rests_when_nothing_crosses() {
        let mut b = OrderBook::new();
        let ev = run(&mut b, NewOrder::limit(1, Buy, 100, 10));
        assert_eq!(ev, vec![Event::Accepted { id: 1 }, Event::Rested { id: 1, price: 100, qty: 10 }]);
        assert_eq!(b.best_bid(), Some((100, 10)));
        assert_eq!(b.best_ask(), None);
    }

    #[test]
    fn crossing_order_trades_at_maker_price() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 101, 5));
        let ev = run(&mut b, NewOrder::limit(2, Buy, 105, 5));
        assert_eq!(trades(&ev), vec![(1, 101, 5)]);
        assert!(b.is_empty());
    }

    #[test]
    fn price_priority_then_time_priority() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 102, 5));
        run(&mut b, NewOrder::limit(2, Sell, 101, 5)); // better price
        run(&mut b, NewOrder::limit(3, Sell, 101, 5)); // same price, later
        let ev = run(&mut b, NewOrder::limit(4, Buy, 102, 12));
        assert_eq!(trades(&ev), vec![(2, 101, 5), (3, 101, 5), (1, 102, 2)]);
        assert_eq!(b.order(1).unwrap().qty, 3);
    }

    #[test]
    fn partial_fill_rests_the_remainder() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 4));
        let ev = run(&mut b, NewOrder::limit(2, Buy, 100, 10));
        assert_eq!(trades(&ev), vec![(1, 100, 4)]);
        assert_eq!(*ev.last().unwrap(), Event::Rested { id: 2, price: 100, qty: 6 });
        assert_eq!(b.best_bid(), Some((100, 6)));
    }

    #[test]
    fn market_order_sweeps_and_cancels_rest() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Buy, 99, 3));
        run(&mut b, NewOrder::limit(2, Buy, 98, 3));
        let ev = run(&mut b, NewOrder::market(3, Sell, 10));
        assert_eq!(trades(&ev), vec![(1, 99, 3), (2, 98, 3)]);
        assert_eq!(
            *ev.last().unwrap(),
            Event::Cancelled { id: 3, remaining: 4, reason: CancelReason::Unfilled }
        );
        assert!(b.is_empty());
    }

    #[test]
    fn ioc_never_rests() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 2));
        let ev = run(&mut b, NewOrder::limit(2, Buy, 100, 5).with_tif(TimeInForce::Ioc));
        assert_eq!(trades(&ev), vec![(1, 100, 2)]);
        assert!(matches!(ev.last(), Some(Event::Cancelled { remaining: 3, .. })));
        assert!(b.is_empty());
    }

    #[test]
    fn fok_is_all_or_nothing() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 3));
        run(&mut b, NewOrder::limit(2, Sell, 101, 3));

        // Needs 7, only 6 available within the limit: nothing trades.
        let ev = run(&mut b, NewOrder::limit(3, Buy, 101, 7).with_tif(TimeInForce::Fok));
        assert!(trades(&ev).is_empty());
        assert_eq!(b.len(), 2);

        // Price limit excludes the 101 level: nothing trades.
        let ev = run(&mut b, NewOrder::limit(4, Buy, 100, 4).with_tif(TimeInForce::Fok));
        assert!(trades(&ev).is_empty());

        // Exactly enough: fills completely.
        let ev = run(&mut b, NewOrder::limit(5, Buy, 101, 6).with_tif(TimeInForce::Fok));
        assert_eq!(trades(&ev), vec![(1, 100, 3), (2, 101, 3)]);
        assert!(b.is_empty());
    }

    #[test]
    fn cancel_removes_order_and_level() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Buy, 100, 5));
        let mut out = vec![];
        b.cancel(1, &mut out);
        assert_eq!(out, vec![Event::Cancelled { id: 1, remaining: 5, reason: CancelReason::UserRequested }]);
        assert!(b.is_empty());
        assert_eq!(b.level_count(), (0, 0));

        out.clear();
        b.cancel(1, &mut out);
        assert_eq!(out, vec![Event::Rejected { id: 1, reason: RejectReason::UnknownOrder }]);
    }

    #[test]
    fn cancelled_order_is_skipped_by_matching() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 5));
        run(&mut b, NewOrder::limit(2, Sell, 100, 5));
        b.cancel(1, &mut vec![]);
        b.check_invariants();
        let ev = run(&mut b, NewOrder::limit(3, Buy, 100, 5));
        assert_eq!(trades(&ev), vec![(2, 100, 5)]);
    }

    #[test]
    fn rejects_invalid_orders() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Buy, 100, 5));
        let dup = run(&mut b, NewOrder::limit(1, Buy, 100, 5));
        assert_eq!(dup, vec![Event::Rejected { id: 1, reason: RejectReason::DuplicateOrderId }]);
        let zero = run(&mut b, NewOrder::limit(2, Buy, 100, 0));
        assert_eq!(zero, vec![Event::Rejected { id: 2, reason: RejectReason::ZeroQuantity }]);
        let bad = run(&mut b, NewOrder::limit(3, Buy, 0, 5));
        assert_eq!(bad, vec![Event::Rejected { id: 3, reason: RejectReason::InvalidPrice }]);
    }

    #[test]
    fn filled_order_id_can_be_reused() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 5));
        run(&mut b, NewOrder::limit(2, Buy, 100, 5));
        let ev = run(&mut b, NewOrder::limit(1, Buy, 90, 1));
        assert_eq!(ev[0], Event::Accepted { id: 1 });
    }

    #[test]
    fn amend_down_keeps_priority() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 10));
        run(&mut b, NewOrder::limit(2, Sell, 100, 10));
        b.amend(1, 100, 4, &mut vec![]);
        b.check_invariants();
        let ev = run(&mut b, NewOrder::limit(3, Buy, 100, 4));
        assert_eq!(trades(&ev), vec![(1, 100, 4)]);
    }

    #[test]
    fn amend_up_loses_priority() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Sell, 100, 5));
        run(&mut b, NewOrder::limit(2, Sell, 100, 5));
        b.amend(1, 100, 6, &mut vec![]);
        b.check_invariants();
        let ev = run(&mut b, NewOrder::limit(3, Buy, 100, 5));
        assert_eq!(trades(&ev), vec![(2, 100, 5)]);
    }

    #[test]
    fn amend_to_crossing_price_trades() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(1, Buy, 99, 5));
        run(&mut b, NewOrder::limit(2, Sell, 101, 3));
        let mut out = vec![];
        b.amend(1, 101, 5, &mut out);
        b.check_invariants();
        assert_eq!(trades(&out), vec![(2, 101, 3)]);
        assert_eq!(b.order(1), Some(RestingOrder { id: 1, side: Buy, price: 101, qty: 2 }));
    }

    #[test]
    fn many_cancels_compact_the_level() {
        let mut b = OrderBook::new();
        run(&mut b, NewOrder::limit(0, Sell, 100, 1)); // keeps the level alive
        for id in 1..=1000 {
            run(&mut b, NewOrder::limit(id, Sell, 100, 1));
            b.cancel(id, &mut vec![]);
        }
        b.check_invariants();
        // Without compaction the queue would hold ~1000 tombstones.
        assert!(b.asks[&100].queue.len() < COMPACT_MIN_LEN * 2);
        // Slots are recycled rather than growing without bound.
        assert!(b.slots.len() < COMPACT_MIN_LEN * 2);
    }
}
