use pingora_pool::{ConnectionMeta, ConnectionPool};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn concurrent_put_and_pop_closed_does_not_underflow_lru_len() {
    let pool = Arc::new(ConnectionPool::<()>::new(64));
    let stop = Arc::new(AtomicBool::new(false));
    let meta = ConnectionMeta::new(1, 0);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let pool = pool.clone();
        let stop = stop.clone();
        let meta = meta.clone();
        handles.push(std::thread::spawn(move || {
            while !stop.load(Relaxed) {
                let _ = pool.put(&meta, ());
                pool.pop_closed(&meta);
            }
        }));
    }

    let deadline = Instant::now() + Duration::from_millis(750);
    while Instant::now() < deadline {
        std::thread::yield_now();
    }
    stop.store(true, Relaxed);

    for handle in handles {
        handle.join().expect("pool thread panicked");
    }
}
