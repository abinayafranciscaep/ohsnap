//! Content-defined chunking (CDC) with a gear rolling hash, in the style of
//! FastCDC (Xia et al., USENIX ATC '16).
//!
//! ## Why not fixed-size chunks?
//! With fixed 8 KiB blocks, inserting one byte at the start of a file shifts
//! every block boundary, so every block hashes differently and dedup is lost.
//! CDC instead puts a boundary wherever the *content* of a small sliding
//! window matches a pattern. An insertion only disturbs the boundaries near
//! it; after a chunk or two the cut points re-synchronise.
//!
//! ## The gear hash
//! `h = (h << 1) + GEAR[byte]`. Shifting left by one each step means a byte's
//! influence falls off the top after 64 steps, so the *top* bits of `h`
//! depend on (roughly) the last 64 bytes: a rolling window for free, one
//! shift + one add + one table lookup per byte.
//!
//! ## Normalised chunking
//! Between `min` and `avg` we use a *harder* mask (more bits must be zero),
//! after `avg` an *easier* one. This squeezes the chunk-size distribution
//! towards `avg`, which is better for dedup than the plain exponential
//! distribution.

/// Chunking parameters, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkerConfig {
    pub min: usize,
    pub avg: usize,
    pub max: usize,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            min: 2 * 1024,
            avg: 8 * 1024,
            max: 64 * 1024,
        }
    }
}

impl ChunkerConfig {
    pub fn new(min: usize, avg: usize, max: usize) -> Self {
        assert!(min >= 64, "min chunk size must be >= 64");
        assert!(min < avg && avg < max, "need min < avg < max");
        assert!(avg.is_power_of_two(), "avg must be a power of two");
        Self { min, avg, max }
    }

    fn masks(&self) -> (u64, u64) {
        let bits = self.avg.trailing_zeros();
        // Use the *top* bits of the hash: those depend on the widest window.
        let top = |n: u32| -> u64 {
            let n = n.clamp(1, 63);
            ((1u64 << n) - 1) << (64 - n)
        };
        (top(bits + 2), top(bits.saturating_sub(2)))
    }
}

/// 256 pseudo-random 64-bit values, generated at compile time with
/// SplitMix64 so the table is deterministic across builds and platforms
/// (chunk boundaries are part of the on-disk format's dedup behaviour).
pub static GEAR: [u64; 256] = gear_table();

const fn gear_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut x: u64 = 0x6f68_736e_6170_2121; // "ohsnap!!"
    let mut i = 0;
    while i < 256 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
}

/// Length of the next chunk at the start of `data`.
pub fn next_cut(data: &[u8], cfg: &ChunkerConfig) -> usize {
    let n = data.len();
    if n <= cfg.min {
        return n;
    }
    let (mask_hard, mask_easy) = cfg.masks();
    let max = n.min(cfg.max);
    let normal = max.min(cfg.avg);
    let mut h: u64 = 0;
    // Skip the first `min` bytes entirely: no cut can happen there, and
    // not hashing them is a big part of why FastCDC is fast. We do warm the
    // hash with the 64 bytes before `min` so the window is full.
    let mut i = cfg.min.saturating_sub(64);
    while i < cfg.min {
        h = (h << 1).wrapping_add(GEAR[data[i] as usize]);
        i += 1;
    }
    while i < normal {
        h = (h << 1).wrapping_add(GEAR[data[i] as usize]);
        if h & mask_hard == 0 {
            return i + 1;
        }
        i += 1;
    }
    while i < max {
        h = (h << 1).wrapping_add(GEAR[data[i] as usize]);
        if h & mask_easy == 0 {
            return i + 1;
        }
        i += 1;
    }
    max
}

/// Iterator over the chunks of a buffer.
pub struct Chunks<'a> {
    data: &'a [u8],
    cfg: ChunkerConfig,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.data.is_empty() {
            return None;
        }
        let cut = next_cut(self.data, &self.cfg);
        let (head, tail) = self.data.split_at(cut);
        self.data = tail;
        Some(head)
    }
}

pub fn chunks<'a>(data: &'a [u8], cfg: &ChunkerConfig) -> Chunks<'a> {
    Chunks { data, cfg: *cfg }
}

/// End offsets of every chunk (handy for tests and tooling).
pub fn cut_points(data: &[u8], cfg: &ChunkerConfig) -> Vec<usize> {
    let mut out = Vec::new();
    let mut off = 0;
    for c in chunks(data, cfg) {
        off += c.len();
        out.push(off);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn empty_and_small() {
        let cfg = ChunkerConfig::default();
        assert_eq!(chunks(&[], &cfg).count(), 0);
        assert_eq!(cut_points(&[1, 2, 3], &cfg), vec![3]);
    }

    #[test]
    fn average_size_is_roughly_avg() {
        let cfg = ChunkerConfig::default();
        let data = pseudo_random(8 << 20, 42);
        let n = chunks(&data, &cfg).count();
        let avg = data.len() / n;
        assert!(
            (cfg.avg / 2..cfg.avg * 2).contains(&avg),
            "average chunk {avg} too far from {}",
            cfg.avg
        );
    }

    #[test]
    fn insertion_only_changes_nearby_chunks() {
        let cfg = ChunkerConfig::default();
        let data = pseudo_random(1 << 20, 7);
        let mut edited = vec![0xAB];
        edited.extend_from_slice(&data);
        let a: std::collections::HashSet<_> = chunks(&data, &cfg).collect();
        let b: Vec<_> = chunks(&edited, &cfg).collect();
        let shared = b.iter().filter(|c| a.contains(*c)).count();
        assert!(
            shared + 3 >= b.len(),
            "only {shared}/{} chunks survived a 1-byte insert",
            b.len()
        );
    }
}
