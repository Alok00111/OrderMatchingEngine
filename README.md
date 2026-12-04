# OrderMatchingEngine

[![CI](https://github.com/Alok00111/OrderMatchingEngine/actions/workflows/ci.yml/badge.svg)](https://github.com/Alok00111/OrderMatchingEngine/actions/workflows/ci.yml)

A limit order book and matching engine, the core component of a stock or crypto exchange, written in **Rust** with **Python bindings**.

It matches buy and sell orders by **price-time priority**: best price first, then first come, first served. It supports limit, market, IOC and FOK orders, plus cancel and amend. It processes **12+ million commands per second on a single core** and scales to **25+ million per second across 4 cores** by sharding instruments across threads.

| | |
|---|---|
| **Throughput (1 core)** | **12.4 M commands/s** (81 ns mean per command) |
| **Throughput (4 cores, 64 symbols)** | **25.8 M commands/s** |
| **Latency** | p50 **88 ns**, p99 **523 ns**, p99.9 **1.1 µs** |
| **Correctness** | Checked against a simple reference model on 2,000 random scenarios of up to 200 commands each, on every CI run |

## Contents
- [Features](#features)
- [Benchmarks](#benchmarks)
- [Design](#design)
- [How correctness is tested](#how-correctness-is-tested)
- [Quick start](#quick-start)
- [Project layout](#project-layout)
- [Limitations and next steps](#limitations-and-next-steps)

## Features

- **Order types:** limit (GTC), market, immediate-or-cancel (IOC), fill-or-kill (FOK)
- **Commands:** submit, cancel and amend. Amend follows exchange rules: reducing size keeps your place in the queue, while a price change or size increase sends the order to the back.
- **Events:** each command reports `Accepted`, `Rejected`, `Trade`, `Rested`, `Cancelled` and `Amended` events, in order. Replaying the stream rebuilds the book exactly.
- **Validation:** rejects zero quantity, prices at or below zero, duplicate live order IDs, and cancels or amends of unknown orders.
- **Market data:** best bid and ask, spread, depth snapshots for N levels, and order lookup.
- **Multi-core engine:** `ShardedEngine` assigns each symbol to a worker thread, with no locks on the matching path.
- **Python API:** `import ome`, built with PyO3 and maturin as a single abi3 wheel that works on Python 3.9 and later.

## Benchmarks

Reproduce with `cargo run --release -p ome-bench -- --orders 10_000_000`.

**Machine:** cloud VM, Intel Xeon @ 2.10 GHz, 4 vCPUs, Linux. **Order flow:** the generator creates realistic flow around a drifting mid price: 50% passive limit orders, 8% aggressive limit orders that cross the spread, 2% market orders, 35% cancels and 5% amends. Flow is generated before timing starts, so the numbers measure only the engine.

### Single order book (1 core)

| Commands | Time | Throughput | Mean per command | Trades | Resting orders at end |
|---:|---:|---:|---:|---:|---:|
| 10,000,000 | 0.81 s | **12.37 M/s** | 81 ns | 5,143,267 | 208,583 |

### Latency per command

Each command is timed individually, so every sample also includes about 20–40 ns for reading the clock. Treat these as upper bounds.

| Command | p50 | p90 | p99 | p99.9 |
|---|---:|---:|---:|---:|
| all | 88 ns | 220 ns | 523 ns | 1,084 ns |
| submit | 101 ns | 227 ns | 556 ns | 1,147 ns |
| cancel | 50 ns | 192 ns | 455 ns | 763 ns |
| amend | 57 ns | 259 ns | 588 ns | 1,222 ns |

The rare spikes in the millisecond range (the max column in the raw output) come from the operating system pausing the thread or from memory page faults on a shared VM, not from the matching logic. Pinning the thread to a dedicated core and pre-loading memory would remove them.

### Scaling across cores (64 symbols)

| Shards (threads) | Throughput | Speed-up |
|---:|---:|---:|
| 1 | 5.72 M/s | 1.00x |
| 2 | 12.80 M/s | 2.24x |
| 4 | **25.77 M/s** | **4.51x** |

The speed-up is slightly *better* than linear. With one shard, a single core juggles all 64 order books, and they don't fit in its CPU caches. Each extra shard holds fewer books, so more of its working data stays in cache. The same effect explains why one shard with 64 books (5.7 M/s) is slower than one hot book (12.4 M/s). Exact numbers vary by a few percent between runs on a shared VM.

## Design

```
            ┌───────────────────────────── ShardedEngine ─────────────────────────────┐
 commands   │  route by symbol            ┌──────── shard 0 (thread) ────────┐        │
 ─────────► │  symbol % N ──► bounded ──► │ HashMap<Symbol, OrderBook>       │ ──► events
 (batched)  │                 channel     └──────────────────────────────────┘        │
            │                ──► bounded ──► shard 1 ... shard N-1                    │
            └─────────────────────────────────────────────────────────────────────────┘

 OrderBook (one per symbol, single-threaded)
 ┌───────────────────────────────────────────────────────────────────────────────┐
 │ bids: BTreeMap<Price, Level>    asks: BTreeMap<Price, Level>                  │
 │ Level { queue: VecDeque<slot>, total_qty, live_count }  ◄── FIFO = time prio  │
 │ slots: Vec<Order> + free list   (slab: no allocation per order when warm)     │
 │ index: FxHashMap<OrderId, slot> (O(1) lookup for cancel / amend)              │
 └───────────────────────────────────────────────────────────────────────────────┘
```

**Key decisions:**

- **Integer prices and quantities:** prices are `i64` ticks and quantities are `u64` lots. Floating-point numbers can't represent prices exactly, so real exchanges use integers too.
- **Price levels in a `BTreeMap`:** finding the best price costs O(log L), where L is the number of *price levels* (hundreds), not the number of orders (hundreds of thousands). Levels stay sorted, so depth snapshots are free.
- **Slab storage:** orders live in a `Vec` with a free list, so a warm book places new orders without allocating memory.
- **O(1) cancels with tombstones:** a cancel looks the order up in the hash index and marks it dead instead of searching its queue. Matching drops dead entries as it reaches them. A level compacts itself when dead entries outnumber live ones, so heavy cancelling, which is the norm on real exchanges, can't make queues grow without limit.
- **Safe slot reuse:** a slot goes back on the free list only after its index has left the level queue. That makes it impossible for a recycled slot to be mistaken for a stale queue entry.
- **One thread per book, sharded by symbol:** a single instrument's orders must be processed strictly in sequence, so one book is single-threaded by design, which also means no locks. Scaling comes from running independent books on separate cores. Bounded channels give back-pressure, and batching keeps the cost of passing work between threads low.
- **No I/O inside the engine:** the engine only appends events to a buffer. Networking, journaling and market data feeds plug in around it.

## How correctness is tested

```bash
cargo test --release      # 16 unit tests, 2 property tests, 1 doc test, 2 generator tests
```

- **Unit tests** cover price priority, time priority, partial fills, market, IOC and FOK orders, cancels, amends (including how priority is kept or lost), rejections, ID reuse and queue compaction.
- **Property test against a reference model** (`crates/ome-core/tests/reference_model.rs`): a second, deliberately simple book stores every order in a flat list and scans it to find the best match. `proptest` generates 2,000 random sequences of submits, cancels and amends, across a narrow price band chosen to force many crosses. The fast book must produce **exactly the same event stream** and the same final book as the simple one. When a test fails, proptest automatically shrinks the input to the smallest sequence that still fails.
  - To check this test is effective, I deliberately broke time priority by queuing new orders at the front instead of the back. The test caught it immediately and printed a minimal failing case.
- **Invariant checks** (`OrderBook::check_invariants`) run after every step in the tests: the best bid is always below the best ask, level totals and counts match their orders, no level is empty, and the index matches the book.
- **Quantity conservation:** every order's quantity ends up traded, resting or cancelled, and none is ever lost.
- **Python tests** (`pytest`) run against the compiled extension.

CI runs formatting, clippy (with warnings as errors), every test, a 1-million-command benchmark smoke run, and the Python build and tests.

## Quick start

### Rust

```rust
use ome_core::{NewOrder, OrderBook, Side, TimeInForce};

let mut book = OrderBook::new();
let mut events = Vec::new();

book.submit(NewOrder::limit(1, Side::Sell, 10_050, 100), &mut events);
book.submit(NewOrder::limit(2, Side::Buy, 10_060, 40).with_tif(TimeInForce::Ioc), &mut events);
book.cancel(1, &mut events);

for e in &events {
    println!("{e:?}");
}
```

### Python

```bash
cd crates/ome-py
pip install maturin
maturin develop --release
python ../../examples/demo.py
```

```python
import ome

book = ome.OrderBook()
book.limit(1, "sell", 10_050, 100)
book.limit(2, "sell", 10_060, 200)
book.limit(3, "buy", 10_060, 150)
# [{'type': 'accepted', 'id': 3},
#  {'type': 'trade', 'taker': 3, 'maker': 1, 'taker_side': 'buy', 'price': 10050, 'qty': 100},
#  {'type': 'trade', 'taker': 3, 'maker': 2, 'taker_side': 'buy', 'price': 10060, 'qty': 50}]
book.depth("sell")      # [(10060, 150)]
book.limit(4, "buy", 10_060, 1_000, tif="FOK")   # not enough liquidity -> cancelled, nothing trades
```

### Benchmarks

```bash
cargo run --release -p ome-bench -- --orders 10_000_000 --symbols 64 --max-shards 4
```

## Project layout

```
crates/
  ome-core/     the engine: order book, matching, sharded multi-core engine
    src/book.rs           order book + matching (the heart of the project)
    src/sharded.rs        symbol-sharded multi-threaded engine
    tests/reference_model.rs   property tests against a simple reference book
  ome-bench/    deterministic order-flow generator + benchmark harness
  ome-py/       Python bindings (PyO3 + maturin) and pytest suite
examples/demo.py
.github/workflows/ci.yml
```

## Limitations and next steps

These are left out on purpose to keep the scope focused. They're the natural next steps:

- **Network gateway:** a TCP or WebSocket front end using a binary protocol (similar to the FIX or ITCH protocols exchanges use) and per-client sessions.
- **Journaling and recovery:** write every command to an append-only log before processing it, so the book can be rebuilt after a crash. The engine is already deterministic, which makes this straightforward.
- **Self-trade prevention, iceberg orders and stop orders.**
- **Price-level array:** for instruments with a narrow tick range, a flat array indexed by price would replace the `BTreeMap` and give O(1) access to the best price.
- **Core pinning and huge pages:** these would remove the operating-system latency spikes described above.

## License

MIT
