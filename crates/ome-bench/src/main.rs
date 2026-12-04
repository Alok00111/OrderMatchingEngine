//! Benchmark harness. Run with:
//!
//! ```text
//! cargo run --release -p ome-bench -- [--orders N] [--symbols N] [--max-shards N] [--seed N]
//! ```
//!
//! Prints Markdown tables, ready to paste into the README.

use std::time::Instant;

use hdrhistogram::Histogram;
use ome_bench::{apply, FlowGenerator, FlowMix};
use ome_core::{Command, Event, OrderBook, ShardedEngine, SymbolId};

struct Args {
    orders: usize,
    symbols: u32,
    max_shards: usize,
    seed: u64,
}

fn parse_args() -> Args {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut args = Args { orders: 10_000_000, symbols: 64, max_shards: cores, seed: 42 };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--orders" => args.orders = value().replace('_', "").parse().expect("--orders"),
            "--symbols" => args.symbols = value().parse().expect("--symbols"),
            "--max-shards" => args.max_shards = value().parse().expect("--max-shards"),
            "--seed" => args.seed = value().parse().expect("--seed"),
            "-h" | "--help" => {
                println!("usage: ome-bench [--orders N] [--symbols N] [--max-shards N] [--seed N]");
                std::process::exit(0);
            }
            other => panic!("unknown flag {other}"),
        }
    }
    args
}

fn fmt_rate(per_sec: f64) -> String {
    if per_sec >= 1e6 {
        format!("{:.2} M/s", per_sec / 1e6)
    } else {
        format!("{:.0} k/s", per_sec / 1e3)
    }
}

fn main() {
    let args = parse_args();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    println!("# ome-bench\n");
    println!(
        "{} commands per run, seed {}, {} logical CPUs, flow mix {:?}\n",
        args.orders,
        args.seed,
        cores,
        FlowMix::default()
    );

    single_book_throughput(&args);
    single_book_latency(&args);
    sharded_scaling(&args);
}

/// How many commands per second one book (one core) can process.
fn single_book_throughput(args: &Args) {
    let warmup = FlowGenerator::new(args.seed ^ 0xABCD, FlowMix::default()).take(args.orders / 10);
    let flow = FlowGenerator::new(args.seed, FlowMix::default()).take(args.orders);

    let mut book = OrderBook::with_capacity(1 << 16);
    let mut events: Vec<Event> = Vec::with_capacity(256);
    for cmd in warmup {
        apply(&mut book, cmd, &mut events);
        events.clear();
    }

    let mut trades = 0u64;
    let mut event_count = 0u64;
    let start = Instant::now();
    for &cmd in &flow {
        apply(&mut book, cmd, &mut events);
        event_count += events.len() as u64;
        trades += events.iter().filter(|e| matches!(e, Event::Trade { .. })).count() as u64;
        events.clear();
    }
    let elapsed = start.elapsed();
    let rate = flow.len() as f64 / elapsed.as_secs_f64();
    let (bid_levels, ask_levels) = book.level_count();

    println!("## Single order book (1 core)\n");
    println!("| Commands | Time | Throughput | Mean per command | Trades | Events | Resting orders at end | Price levels at end |");
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|");
    println!(
        "| {} | {:.2} s | **{}** | {:.0} ns | {} | {} | {} | {} |\n",
        flow.len(),
        elapsed.as_secs_f64(),
        fmt_rate(rate),
        elapsed.as_nanos() as f64 / flow.len() as f64,
        trades,
        event_count,
        book.len(),
        bid_levels + ask_levels
    );
}

/// Per-command latency distribution. Each call is timed individually, which
/// adds the cost of two clock reads (~20-40 ns) to every sample, so these
/// numbers are an upper bound on the engine's real latency.
fn single_book_latency(args: &Args) {
    let n = args.orders.min(5_000_000);
    let warmup = FlowGenerator::new(args.seed ^ 0xABCD, FlowMix::default()).take(n / 10);
    let flow = FlowGenerator::new(args.seed, FlowMix::default()).take(n);

    let mut book = OrderBook::with_capacity(1 << 16);
    let mut events: Vec<Event> = Vec::with_capacity(256);
    for cmd in warmup {
        apply(&mut book, cmd, &mut events);
        events.clear();
    }

    // Separate histograms by command type: they have very different costs.
    let mut all = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3).unwrap();
    let mut submit = all.clone();
    let mut cancel = all.clone();
    let mut amend = all.clone();
    for &cmd in &flow {
        let t = Instant::now();
        apply(&mut book, cmd, &mut events);
        let ns = (t.elapsed().as_nanos() as u64).max(1);
        events.clear();
        all.saturating_record(ns);
        match cmd {
            Command::Submit(_) => submit.saturating_record(ns),
            Command::Cancel(_) => cancel.saturating_record(ns),
            Command::Amend { .. } => amend.saturating_record(ns),
        }
    }

    println!("## Latency per command (1 core, includes clock overhead)\n");
    println!("| Command | Samples | p50 | p90 | p99 | p99.9 | max |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    for (name, h) in [("all", &all), ("submit", &submit), ("cancel", &cancel), ("amend", &amend)] {
        println!(
            "| {} | {} | {} ns | {} ns | {} ns | {} ns | {} ns |",
            name,
            h.len(),
            h.value_at_quantile(0.50),
            h.value_at_quantile(0.90),
            h.value_at_quantile(0.99),
            h.value_at_quantile(0.999),
            h.max()
        );
    }
    println!();
}

/// Throughput across many symbols as shards (cores) are added.
// Indexing `flows[s][i]` across several symbols at once reads clearer than zipped iterators.
#[allow(clippy::needless_range_loop)]
fn sharded_scaling(args: &Args) {
    const BATCH: usize = 4096;
    let symbols = args.symbols.max(1);
    let per_symbol = (args.orders / symbols as usize).max(1);
    let total = per_symbol * symbols as usize;

    // Generate every symbol's flow once; each run reuses it.
    let flows: Vec<Vec<Command>> = (0..symbols)
        .map(|s| FlowGenerator::new(args.seed.wrapping_add(s as u64), FlowMix::default()).take(per_symbol))
        .collect();

    let mut shard_counts = vec![1usize];
    while shard_counts.last().unwrap() * 2 <= args.max_shards {
        shard_counts.push(shard_counts.last().unwrap() * 2);
    }
    if *shard_counts.last().unwrap() != args.max_shards {
        shard_counts.push(args.max_shards);
    }

    println!("## Sharded engine: {symbols} symbols, scaling across cores\n");
    println!("| Shards (threads) | Commands | Time | Throughput | Speed-up vs 1 shard | Trades |");
    println!("|---:|---:|---:|---:|---:|---:|");

    let mut baseline = None;
    for &shards in &shard_counts {
        // Build this run's batches up front: for each shard, interleave its
        // symbols' flows (as a real feed would) and cut into batches.
        let engine = ShardedEngine::new(shards, 64);
        let mut per_shard: Vec<Vec<Vec<(SymbolId, Command)>>> = vec![Vec::new(); shards];
        for (shard, batches) in per_shard.iter_mut().enumerate() {
            let mine: Vec<SymbolId> = (0..symbols).filter(|s| engine.shard_of(*s) == shard).collect();
            let mut current = Vec::with_capacity(BATCH);
            for i in 0..per_symbol {
                for &s in &mine {
                    current.push((s, flows[s as usize][i]));
                    if current.len() == BATCH {
                        batches.push(std::mem::replace(&mut current, Vec::with_capacity(BATCH)));
                    }
                }
            }
            if !current.is_empty() {
                batches.push(current);
            }
        }

        // One feeder thread per shard so the producer is never the bottleneck
        // being measured.
        let start = Instant::now();
        std::thread::scope(|scope| {
            for (shard, batches) in per_shard.into_iter().enumerate() {
                let engine = &engine;
                scope.spawn(move || {
                    for b in batches {
                        engine.send(shard, b);
                    }
                });
            }
        });
        let stats = engine.finish();
        let elapsed = start.elapsed();

        let rate = total as f64 / elapsed.as_secs_f64();
        let base = *baseline.get_or_insert(rate);
        let trades: u64 = stats.iter().map(|s| s.trades).sum();
        println!(
            "| {} | {} | {:.2} s | **{}** | {:.2}x | {} |",
            shards,
            total,
            elapsed.as_secs_f64(),
            fmt_rate(rate),
            rate / base,
            trades
        );
    }
    println!();
}
