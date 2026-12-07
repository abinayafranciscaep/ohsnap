//! Helpers shared by the CLI's hidden `torture` command and the crash tests.
//! Not part of the public API.

/// Deterministic pseudo-random file content for op number `i`.
/// Sizes vary from a few bytes to ~300 KiB; every 4th op reuses an earlier
/// op's content so dedup gets exercised too.
pub fn torture_content(seed: u64, i: u64) -> Vec<u8> {
    let src = if i % 4 == 3 { i / 2 } else { i };
    let mut x = seed ^ src.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xDEAD_BEEF;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let len = (next() % (300 * 1024)) as usize + 1;
    let mut v = Vec::with_capacity(len + 16);
    v.extend_from_slice(&src.to_le_bytes());
    while v.len() < len {
        v.extend_from_slice(&next().to_le_bytes());
    }
    v.truncate(len.max(8));
    v
}

/// How many file slots the torture workload cycles through.
pub const TORTURE_SLOTS: u64 = 16;

pub fn torture_path(i: u64) -> String {
    format!("/torture/slot{:02}", i % TORTURE_SLOTS)
}
