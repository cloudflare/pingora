use pingora_ketama::{Bucket, Continuum};

use criterion::{criterion_group, criterion_main, Criterion};
use rand::{
    distr::{Alphanumeric, SampleString},
    rng,
};

#[cfg(feature = "heap-prof")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn buckets() -> Vec<Bucket> {
    let mut b = Vec::new();

    for i in 1..101 {
        b.push(Bucket::new(format!("127.0.0.{i}:6443").parse().unwrap(), 1));
    }

    b
}

fn random_string() -> String {
    let mut rand = rng();
    Alphanumeric.sample_string(&mut rand, 30)
}

pub fn criterion_benchmark(c: &mut Criterion) {
    #[cfg(feature = "heap-prof")]
    let _profiler = dhat::Profiler::new_heap();

    c.bench_function("create_continuum", |b| {
        b.iter(|| Continuum::new(&buckets()))
    });

    c.bench_function("continuum_hash", |b| {
        let continuum = Continuum::new(&buckets());

        b.iter(|| continuum.node(random_string().as_bytes()))
    });

    c.bench_function("lookup_100_buckets", |b| {
        let continuum = Continuum::new(&buckets());
        let keys: Vec<String> = (0..4096).map(|i| format!("key-{i}-payload")).collect();
        let mut idx = 0usize;
        b.iter(|| {
            let res = continuum.node(keys[idx & 4095].as_bytes());
            idx = idx.wrapping_add(1);
            res
        })
    });

    c.bench_function("lookup_large_ring_400k", |b| {
        let large: Vec<Bucket> = (1..254)
            .map(|i| Bucket::new(format!("127.0.0.{i}:6443").parse().unwrap(), 10))
            .collect();
        let continuum = Continuum::new(&large);
        let keys: Vec<String> = (0..4096).map(|i| format!("key-{i}-payload")).collect();
        let mut idx = 0usize;
        b.iter(|| {
            let res = continuum.node(keys[idx & 4095].as_bytes());
            idx = idx.wrapping_add(1);
            res
        })
    });
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
