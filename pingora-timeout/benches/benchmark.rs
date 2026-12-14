// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use pingora_timeout::fast_timeout;
use pingora_timeout::timer::TimerManager;
use std::future::Future;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio::time::timeout as tokio_timeout;

const LOOP_SIZE: u32 = 100000;

async fn measure_timeout<F, E>(name: &str, make_timeout: impl Fn() -> F)
where
    F: Future<Output = Result<u32, E>>,
    E: std::fmt::Debug,
{
    let mut n = 0;
    let before = Instant::now();
    for _ in 0..LOOP_SIZE {
        n += black_box(make_timeout()).await.unwrap();
    }
    let elapsed = before.elapsed();
    assert_eq!(n, LOOP_SIZE);
    println!(
        "{name} {elapsed:?} total, {:?} avg per iteration",
        elapsed / LOOP_SIZE
    );
}

async fn bench_timeouts<F: Future<Output = u32>>(work: impl Fn() -> F) {
    let duration = Duration::from_secs(1);
    measure_timeout("pingora lazy Tokio timeout", || {
        pingora_timeout::tokio_timeout(duration, work())
    })
    .await;
    measure_timeout("pingora fast timeout", || {
        fast_timeout::fast_timeout(duration, work())
    })
    .await;
    measure_timeout("tokio timeout", || tokio_timeout(duration, work())).await;
}

async fn bench_timers<T: Send + 'static>(
    name: &str,
    tasks: usize,
    make_timer: impl Fn() -> T + Clone + Send + 'static,
) {
    let phase = Arc::new(Barrier::new(tasks));
    let mut workers = JoinSet::new();
    for _ in 0..tasks {
        let phase = phase.clone();
        let make_timer = make_timer.clone();
        workers.spawn(async move {
            let mut timers = Vec::with_capacity(LOOP_SIZE as usize);
            phase.wait().await;
            let start = Instant::now();
            for _ in 0..LOOP_SIZE {
                timers.push(make_timer());
            }
            let create = start.elapsed();

            // Keep all timers alive until every task has finished creating its batch.
            phase.wait().await;
            let start = Instant::now();
            drop(timers);
            (create, start.elapsed())
        });
    }

    // Printing from a worker would compete with tasks still being timed.
    let mut samples = Vec::with_capacity(tasks);
    while let Some(result) = workers.join_next().await {
        samples.push(result.unwrap());
    }
    for (create, drop) in samples {
        for (action, elapsed) in [("create", create), ("drop", drop)] {
            println!(
                "{name} timer {action} {elapsed:?} total, {:?} avg per iteration",
                elapsed / LOOP_SIZE
            );
        }
    }
}

#[tokio::main(worker_threads = 4)]
async fn main() {
    println!("Ready on first poll");
    bench_timeouts(|| async { 1 }).await;

    // Pingora initializes the timer only after the wrapped future returns Pending.
    println!("Pending once (includes Tokio yield)");
    bench_timeouts(|| async {
        tokio::task::yield_now().await;
        1
    })
    .await;

    let duration = Duration::from_secs(1);
    for (tasks, label) in [(1, "single task"), (4, "four tasks")] {
        println!("Timer creation and drop ({label})");
        let tm = Arc::new(TimerManager::new());
        bench_timers("pingora", tasks, move || tm.register_timer(duration)).await;
        bench_timers("tokio", tasks, move || sleep(duration)).await;
    }
}
