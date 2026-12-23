//! `Header` の clone を criterion で計測する
//!
//! `Header` を `Bytes` にすると単発の clone が遅くなりうるため、回帰確認の
//! ために計測する。導入前後で同じベンチマーク ID を使う。

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_http3::Header;

/// `Header` の clone を計測する
fn bench_header_clone(c: &mut Criterion) {
    let mut group = c.benchmark_group("header");
    group.bench_function("header_clone", |b| {
        b.iter_batched(
            || {
                Header::new(
                    b"x-benchmark-header-name",
                    b"benchmark-header-value-0123456789abcdef",
                )
                .expect("benchmark: valid header")
            },
            |header| {
                let cloned = black_box(header.clone());
                (cloned.name().len() + cloned.value().len()) as u64
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(benches, bench_header_clone);
criterion_main!(benches);
