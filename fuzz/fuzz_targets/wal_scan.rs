//! Fuzz WAL recovery: scanning arbitrary bytes must never panic, the good
//! prefix must be within bounds, and LSNs must come back strictly increasing.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let (records, good) = ohsnap::wal::scan(data);
    assert!(good <= data.len());
    for w in records.windows(2) {
        assert!(w[0].0 < w[1].0);
    }
    // Re-framing what we recovered reproduces exactly the good prefix.
    let mut rebuilt = Vec::new();
    for (lsn, op) in &records {
        rebuilt.extend(ohsnap::wal::frame(*lsn, &op.encode()));
    }
    assert_eq!(&rebuilt[..], &data[..good]);
});
