//! Fuzz the chunker: for ANY input, chunks must re-assemble to the input,
//! respect the size bounds, and be deterministic.
#![no_main]
use libfuzzer_sys::fuzz_target;
use ohsnap::chunker::{chunks, ChunkerConfig};

fuzz_target!(|data: &[u8]| {
    let cfg = ChunkerConfig::new(64, 256, 1024);
    let parts: Vec<&[u8]> = chunks(data, &cfg).collect();
    let joined: Vec<u8> = parts.iter().flat_map(|c| c.iter().copied()).collect();
    assert_eq!(joined, data);
    for (i, c) in parts.iter().enumerate() {
        assert!(!c.is_empty() && c.len() <= cfg.max);
        if i + 1 < parts.len() {
            assert!(c.len() >= cfg.min);
        }
    }
    let again: Vec<&[u8]> = chunks(data, &cfg).collect();
    assert_eq!(parts, again);
});
