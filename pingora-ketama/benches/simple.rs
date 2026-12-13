use pingora_ketama::{Bucket, Continuum};

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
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
        b.iter_batched_ref(
            buckets,
            |buckets| Continuum::new(buckets),
            BatchSize::LargeInput,
        )
    });

    c.bench_function("continuum_hash", |b| {
        let continuum = Continuum::new(&buckets());

        b.iter_batched_ref(
            random_string,
            |key| continuum.node(key.as_bytes()),
            BatchSize::SmallInput,
        )
    });
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
