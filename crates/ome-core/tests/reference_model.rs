//! Property-based test: the optimised `OrderBook` must produce *exactly* the
//! same event stream as a deliberately naive reference implementation, for
//! thousands of random sequences of orders, cancels and amends.
//!
//! The reference model keeps every resting order in a flat `Vec` and finds the
//! best maker with a linear scan. It is far too slow for production but simple
//! enough to check by eye, so any disagreement points at a bug in the fast book.

use ome_core::*;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
struct RefOrder {
    seq: u64,
    id: OrderId,
    side: Side,
    price: Price,
    qty: Qty,
}

#[derive(Default)]
struct ReferenceBook {
    orders: Vec<RefOrder>,
    seq: u64,
}

impl ReferenceBook {
    fn crosses(side: Side, limit: Option<Price>, maker_price: Price) -> bool {
        match (side, limit) {
            (_, None) => true,
            (Side::Buy, Some(l)) => maker_price <= l,
            (Side::Sell, Some(l)) => maker_price >= l,
        }
    }

    /// Index of the highest-priority maker for an incoming order on `side`.
    fn best_maker(&self, side: Side, limit: Option<Price>) -> Option<usize> {
        self.orders
            .iter()
            .enumerate()
            .filter(|(_, o)| o.side == side.opposite() && Self::crosses(side, limit, o.price))
            .min_by_key(|(_, o)| {
                let price_rank = match side {
                    Side::Buy => o.price,   // buyer wants the lowest ask
                    Side::Sell => -o.price, // seller wants the highest bid
                };
                (price_rank, o.seq)
            })
            .map(|(i, _)| i)
    }

    fn match_incoming(
        &mut self,
        taker: OrderId,
        side: Side,
        limit: Option<Price>,
        mut qty: Qty,
        out: &mut Vec<Event>,
    ) -> Qty {
        while qty > 0 {
            let Some(i) = self.best_maker(side, limit) else {
                break;
            };
            let m = &mut self.orders[i];
            let q = qty.min(m.qty);
            m.qty -= q;
            qty -= q;
            out.push(Event::Trade { taker, maker: m.id, taker_side: side, price: m.price, qty: q });
            if m.qty == 0 {
                self.orders.remove(i);
            }
        }
        qty
    }

    fn rest(&mut self, id: OrderId, side: Side, price: Price, qty: Qty, out: &mut Vec<Event>) {
        self.seq += 1;
        self.orders.push(RefOrder { seq: self.seq, id, side, price, qty });
        out.push(Event::Rested { id, price, qty });
    }

    fn submit(&mut self, o: NewOrder, out: &mut Vec<Event>) {
        if o.qty == 0 {
            return out.push(Event::Rejected { id: o.id, reason: RejectReason::ZeroQuantity });
        }
        if matches!(o.price, Some(p) if p <= 0) {
            return out.push(Event::Rejected { id: o.id, reason: RejectReason::InvalidPrice });
        }
        if self.orders.iter().any(|r| r.id == o.id) {
            return out.push(Event::Rejected { id: o.id, reason: RejectReason::DuplicateOrderId });
        }
        out.push(Event::Accepted { id: o.id });
        if o.tif == TimeInForce::Fok {
            let available: Qty = self
                .orders
                .iter()
                .filter(|r| r.side == o.side.opposite() && Self::crosses(o.side, o.price, r.price))
                .map(|r| r.qty)
                .sum();
            if available < o.qty {
                return out.push(Event::Cancelled {
                    id: o.id,
                    remaining: o.qty,
                    reason: CancelReason::FillOrKill,
                });
            }
        }
        let rem = self.match_incoming(o.id, o.side, o.price, o.qty, out);
        if rem == 0 {
            return;
        }
        match (o.price, o.tif) {
            (Some(p), TimeInForce::Gtc) => self.rest(o.id, o.side, p, rem, out),
            _ => out.push(Event::Cancelled { id: o.id, remaining: rem, reason: CancelReason::Unfilled }),
        }
    }

    fn cancel(&mut self, id: OrderId, out: &mut Vec<Event>) {
        match self.orders.iter().position(|r| r.id == id) {
            Some(i) => {
                let r = self.orders.remove(i);
                out.push(Event::Cancelled { id, remaining: r.qty, reason: CancelReason::UserRequested });
            }
            None => out.push(Event::Rejected { id, reason: RejectReason::UnknownOrder }),
        }
    }

    fn amend(&mut self, id: OrderId, price: Price, qty: Qty, out: &mut Vec<Event>) {
        let Some(i) = self.orders.iter().position(|r| r.id == id) else {
            return out.push(Event::Rejected { id, reason: RejectReason::UnknownOrder });
        };
        if qty == 0 {
            return out.push(Event::Rejected { id, reason: RejectReason::ZeroQuantity });
        }
        if price <= 0 {
            return out.push(Event::Rejected { id, reason: RejectReason::InvalidPrice });
        }
        if self.orders[i].price == price && qty <= self.orders[i].qty {
            self.orders[i].qty = qty;
            return out.push(Event::Amended { id, price, qty });
        }
        let side = self.orders.remove(i).side;
        out.push(Event::Amended { id, price, qty });
        let rem = self.match_incoming(id, side, Some(price), qty, out);
        if rem > 0 {
            self.rest(id, side, price, rem, out);
        }
    }

    /// Resting orders on one side in priority order, to compare with the real book.
    fn resting(&self, side: Side) -> Vec<RestingOrder> {
        let mut v: Vec<_> = self.orders.iter().filter(|o| o.side == side).copied().collect();
        v.sort_by_key(|o| (if side == Side::Buy { -o.price } else { o.price }, o.seq));
        v.into_iter().map(|o| RestingOrder { id: o.id, side: o.side, price: o.price, qty: o.qty }).collect()
    }
}

#[derive(Clone, Debug)]
enum Op {
    Submit { id_choice: u8, side: bool, price: Option<Price>, qty: Qty, tif: u8 },
    Cancel { id_choice: u8 },
    Amend { id_choice: u8, price: Price, qty: Qty },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    // A narrow price band (95..=105) forces lots of crossing, partial fills and
    // shared levels. Prices <= 0 and qty 0 occasionally exercise rejections.
    let price = prop_oneof![20 => 95i64..=105, 1 => -1i64..=0];
    let qty = prop_oneof![20 => 1u64..=20, 1 => Just(0u64)];
    prop_oneof![
        6 => (any::<u8>(), any::<bool>(), prop::option::weighted(0.9, price.clone()), qty.clone(), 0u8..10)
            .prop_map(|(id_choice, side, price, qty, tif)| Op::Submit { id_choice, side, price, qty, tif }),
        2 => any::<u8>().prop_map(|id_choice| Op::Cancel { id_choice }),
        2 => (any::<u8>(), price, qty).prop_map(|(id_choice, price, qty)| Op::Amend { id_choice, price, qty }),
    ]
}

/// Map a random byte to an order id. Small id space so cancels/amends usually
/// hit real orders and new orders sometimes collide (duplicate-id path).
fn pick_id(choice: u8, next_id: u64) -> OrderId {
    if choice < 200 {
        next_id
    } else {
        (choice as u64) % next_id.max(1)
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]

    #[test]
    fn fast_book_matches_reference(ops in prop::collection::vec(op_strategy(), 1..200)) {
        let mut fast = OrderBook::new();
        let mut reference = ReferenceBook::default();
        let mut next_id: u64 = 1;
        let (mut a, mut b) = (Vec::new(), Vec::new());

        for op in ops {
            a.clear();
            b.clear();
            match op {
                Op::Submit { id_choice, side, price, qty, tif } => {
                    let id = pick_id(id_choice, next_id);
                    if id == next_id { next_id += 1; }
                    let side = if side { Side::Buy } else { Side::Sell };
                    let tif = match tif { 0 => TimeInForce::Ioc, 1 => TimeInForce::Fok, _ => TimeInForce::Gtc };
                    let tif = if price.is_none() { TimeInForce::Ioc } else { tif };
                    let order = NewOrder { id, side, price, qty, tif };
                    fast.submit(order, &mut a);
                    reference.submit(order, &mut b);
                }
                Op::Cancel { id_choice } => {
                    let id = (id_choice as u64) % next_id.max(1);
                    fast.cancel(id, &mut a);
                    reference.cancel(id, &mut b);
                }
                Op::Amend { id_choice, price, qty } => {
                    let id = (id_choice as u64) % next_id.max(1);
                    fast.amend(id, price, qty, &mut a);
                    reference.amend(id, price, qty, &mut b);
                }
            }
            prop_assert_eq!(&a, &b);
            fast.check_invariants();
        }
        prop_assert_eq!(fast.resting_orders(Side::Buy), reference.resting(Side::Buy));
        prop_assert_eq!(fast.resting_orders(Side::Sell), reference.resting(Side::Sell));
    }

    /// Quantity is conserved: what went in either traded, rested, or was cancelled.
    #[test]
    fn quantity_is_conserved(ops in prop::collection::vec(op_strategy(), 1..300)) {
        let mut book = OrderBook::new();
        let mut out = Vec::new();
        let mut next_id = 1;
        for op in ops {
            if let Op::Submit { side, price, qty, .. } = op {
                let side = if side { Side::Buy } else { Side::Sell };
                let o = match price {
                    Some(p) => NewOrder::limit(next_id, side, p, qty),
                    None => NewOrder::market(next_id, side, qty),
                };
                next_id += 1;
                out.clear();
                book.submit(o, &mut out);
                let mut accounted = 0;
                for e in &out {
                    match *e {
                        Event::Trade { taker, qty, .. } if taker == o.id => accounted += qty,
                        Event::Rested { qty, .. } | Event::Cancelled { remaining: qty, .. } => accounted += qty,
                        _ => {}
                    }
                }
                if !matches!(out[0], Event::Rejected { .. }) {
                    prop_assert_eq!(accounted, o.qty);
                }
            }
        }
    }
}
