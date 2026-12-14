//! Criterion benchmarks for `AsyncLru` (lock-free read path, actor-based ordering).
//!
//! Run with: `cargo bench -p pingora-lru --bench bench_async_lru`

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use pingora_lru::async_lru::AsyncLru;
use rand::distributions::WeightedIndex;
use rand::prelude::*;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::watch;

const SHARDS: usize = 32;
const ITEMS: usize = 100_000;

/// Build a weight distribution where the first `hot_count` items have `hot_weight`x access probability.
fn make_dist(n: usize, hot_count: usize, hot_weight: usize) -> WeightedIndex<usize> {
    let mut weights = vec![1usize; n];
    for w in weights.iter_mut().take(hot_count) {
        *w = hot_weight;
    }
    WeightedIndex::new(&weights).unwrap()
}

// Fields drop in declaration order. Stop and join the actors before releasing
// the last map handle so a teardown panic reaches Criterion on this thread.
struct BenchLru {
    _shutdown: watch::Sender<bool>,
    runtime: Runtime,
    lru: AsyncLru<u64, SHARDS>,
}

fn make_lru(items: usize) -> BenchLru {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // Dropping the sender stops the actors, even if the runtime is still alive.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let lru = {
        let _guard = rt.enter();
        let cb = Arc::new(|_key: u64, _weight| async {});
        let lru =
            AsyncLru::<u64, SHARDS>::builder(items * 100, cb, shutdown_rx, rt.handle().clone())
                .capacity(items / SHARDS)
                .build();
        for i in 0..items {
            lru.admit(i as u64, 1);
        }
        lru
    };
    let bench = BenchLru {
        _shutdown: shutdown_tx,
        runtime: rt,
        lru,
    };
    bench.wait_for_shards(items);
    bench
}

impl BenchLru {
    fn wait_for_shards(&self, items: usize) {
        // Weight queries follow all earlier messages in each shard's queue.
        let weight: usize = (0..SHARDS)
            .map(|shard| {
                self.runtime
                    .block_on(self.lru.shard_weight(shard))
                    .expect("shard stopped during benchmark")
            })
            .sum();
        assert_eq!(weight, items);
    }
}

// Criterion reports one operation per iteration. Split the full range so the
// sustained workload also keeps its ten-operation cycle across worker boundaries.
fn worker_range(iters: u64, threads: usize, worker: usize) -> std::ops::Range<u64> {
    let threads = threads as u64;
    let worker = worker as u64;
    let start = |i: u64| i * (iters / threads) + i.min(iters % threads);
    start(worker)..start(worker + 1)
}

fn measure(iters: u64, threads: usize, work: impl Fn(u64, &mut ThreadRng) + Sync) -> Duration {
    // Exclude workers with no iterations from the timing window.
    let active = iters.min(threads as u64) as usize;
    let barrier = Barrier::new(active);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..active)
            .map(|worker| {
                let range = worker_range(iters, threads, worker);
                let barrier = &barrier;
                let work = &work;
                scope.spawn(move || {
                    let mut rng = thread_rng();
                    barrier.wait();
                    let start = Instant::now();
                    for i in range {
                        work(i, &mut rng);
                    }
                    (start, Instant::now())
                })
            })
            .collect();

        // The first worker to start need not be the last one to finish.
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .reduce(|(start, end), (a, b)| (start.min(a), end.max(b)))
            .map_or(Duration::ZERO, |(start, end)| end - start)
    })
}

fn bench_workload(
    c: &mut Criterion,
    name: &str,
    op: impl Fn(&AsyncLru<u64, SHARDS>, u64, u64, &mut ThreadRng) + Sync,
) {
    let mut group = c.benchmark_group(name);
    let dist = make_dist(ITEMS, ITEMS / 10, 100);
    group.throughput(Throughput::Elements(1));

    for threads in [1, 4, 8, 16, 32] {
        group.bench_with_input(BenchmarkId::new("Lru", threads), &threads, |b, &threads| {
            let bench = make_lru(ITEMS);
            b.iter_custom(|iters| {
                let elapsed = measure(iters, threads, |i, rng| {
                    let key = dist.sample(rng) as u64;
                    op(&bench.lru, key, i, rng);
                });
                // Measure the caller's operations, then drain queued writes before teardown.
                bench.wait_for_shards(ITEMS);
                elapsed
            });
        });
    }
    group.finish();
}

fn bench_async_lru(c: &mut Criterion) {
    bench_workload(c, "peek", |lru, key, _, _| {
        std::hint::black_box(lru.peek(&key));
    });
    bench_workload(c, "promote", |lru, key, _, _| {
        lru.promote(&key);
    });
    bench_workload(c, "mixed_90read_10write", |lru, key, _, rng| {
        if rng.gen_ratio(1, 10) {
            lru.promote(&key);
        } else {
            std::hint::black_box(lru.peek(&key));
        }
    });
    bench_workload(c, "throughput_sustained", |lru, key, i, _| match i % 10 {
        0 => {
            lru.admit(key, 1);
        }
        1..=4 => {
            std::hint::black_box(lru.peek(&key));
        }
        _ => {
            lru.promote(&key);
        }
    });
}

criterion_group!(benches, bench_async_lru);
criterion_main!(benches);
