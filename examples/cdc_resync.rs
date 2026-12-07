//! Measure how many chunks change after a 1-byte insertion (CDC locality).
//! Run: cargo run --release --example cdc_resync
use ohsnap::chunker::{chunks, ChunkerConfig};
use std::collections::HashSet;

fn rand_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn main() {
    for (label, cfg) in [
        ("default 2K/8K/64K", ChunkerConfig::default()),
        ("small 256/1K/4K", ChunkerConfig::new(256, 1024, 4096)),
    ] {
        let mut hist = [0u32; 40];
        let trials = 400;
        let mut total_frac = 0.0;
        for t in 0..trials {
            let data = rand_bytes(t as u64 + 1, 4 << 20);
            let pos = (t * 7919 * 13) % data.len();
            let mut ed = data.clone();
            ed.insert(pos, 0xAB);
            let before: HashSet<&[u8]> = chunks(&data, &cfg).collect();
            let after: Vec<&[u8]> = chunks(&ed, &cfg).collect();
            let changed = after.iter().filter(|c| !before.contains(*c)).count();
            hist[changed.min(39)] += 1;
            total_frac += changed as f64 / after.len() as f64;
        }
        let max = hist.iter().rposition(|&h| h > 0).unwrap();
        let mean: f64 = hist
            .iter()
            .enumerate()
            .map(|(i, &h)| i as f64 * h as f64)
            .sum::<f64>()
            / trials as f64;
        println!(
            "{label}: mean changed chunks {mean:.2}, worst {max}, mean fraction {:.4}%",
            total_frac / trials as f64 * 100.0
        );
        println!(
            "  histogram (changed -> trials): {:?}",
            hist.iter()
                .enumerate()
                .filter(|(_, &h)| h > 0)
                .collect::<Vec<_>>()
        );
    }
}
