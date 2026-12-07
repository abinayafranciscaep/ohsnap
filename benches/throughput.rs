//! Criterion benchmarks. Run with `cargo bench`; HTML reports land in
//! target/criterion/report/index.html.
//!
//! What we measure and why:
//! * chunker      - raw CDC speed (bytes/s), the floor for write throughput
//! * blake3       - hashing speed, the other per-byte cost on writes and reads
//! * write_file   - full write path (chunk + hash + store + WAL), fsync off
//! * dedup_write  - writing data that already exists (should be ~hash speed)
//! * read_hot/cold- read path with the LRU cache warm vs disabled
//! * lru          - cache get/insert cost

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use ohsnap::cache::Lru;
use ohsnap::chunker::{chunks, ChunkerConfig};
use ohsnap::engine::{Engine, Options};

fn data(len: usize) -> Vec<u8> {
    let mut x = 0x1234_5678_9abc_def0u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn engine(cache_bytes: usize) -> (tempfile::TempDir, Engine) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("s");
    Engine::init(&root, 2).unwrap();
    let e = Engine::open(
        &root,
        Options {
            fsync: false,
            cache_bytes,
            ..Options::default()
        },
    )
    .unwrap();
    (d, e)
}

fn bench_chunker(c: &mut Criterion) {
    let buf = data(16 << 20);
    let mut g = c.benchmark_group("chunker");
    g.throughput(Throughput::Bytes(buf.len() as u64));
    g.sample_size(20);
    g.bench_function("fastcdc_default_8k", |b| {
        let cfg = ChunkerConfig::default();
        b.iter(|| chunks(black_box(&buf), &cfg).count())
    });
    g.bench_function("blake3_16MiB", |b| b.iter(|| blake3::hash(black_box(&buf))));
    g.finish();
}

fn bench_write(c: &mut Criterion) {
    let mut g = c.benchmark_group("write_file");
    g.sample_size(15);
    for size in [64 << 10, 1 << 20, 8 << 20] {
        g.throughput(Throughput::Bytes(size as u64));
        g.bench_with_input(BenchmarkId::new("unique", size), &size, |b, &size| {
            let (_d, e) = engine(64 << 20);
            let mut n = 0u64;
            b.iter(|| {
                let mut buf = data(size);
                buf[..8].copy_from_slice(&n.to_le_bytes()); // make every write unique
                n += 1;
                e.write_file("/f", &buf).unwrap();
            })
        });
        g.bench_with_input(BenchmarkId::new("dedup", size), &size, |b, &size| {
            let (_d, e) = engine(64 << 20);
            let buf = data(size);
            e.write_file("/f", &buf).unwrap();
            b.iter(|| e.write_file("/g", black_box(&buf)).unwrap())
        });
    }
    g.finish();
}

fn bench_read(c: &mut Criterion) {
    let size = 8 << 20;
    let mut g = c.benchmark_group("read_file");
    g.throughput(Throughput::Bytes(size as u64));
    g.sample_size(20);
    g.bench_function("hot_cache", |b| {
        let (_d, e) = engine(64 << 20);
        e.write_file("/f", &data(size)).unwrap();
        e.read_file("/f").unwrap();
        b.iter(|| e.read_file("/f").unwrap())
    });
    g.bench_function("no_cache_verify_every_read", |b| {
        let (_d, e) = engine(0);
        e.write_file("/f", &data(size)).unwrap();
        b.iter(|| e.read_file("/f").unwrap())
    });
    g.finish();
}

fn bench_lru(c: &mut Criterion) {
    c.bench_function("lru_get_insert_10k", |b| {
        let mut lru: Lru<u64, u64> = Lru::new(5_000);
        b.iter(|| {
            for i in 0..10_000u64 {
                let k = i.wrapping_mul(2654435761) % 8_000;
                if lru.get(&k).is_none() {
                    lru.insert(k, i, 1);
                }
            }
        })
    });
}

criterion_group!(benches, bench_chunker, bench_write, bench_read, bench_lru);
criterion_main!(benches);
