//! Crash injection.
//!
//! Code calls `fault::point("name")` at interesting moments (after a chunk is
//! written, after a WAL record is fsynced, halfway through a checkpoint...).
//! Normally this does nothing. If the environment variable
//! `OHSNAP_CRASH_AT=name` (or `name:N` for "the N-th time") is set, the
//! process calls `abort()` right there: no destructors, no buffered writes,
//! no clean shutdown. That is as close to pulling the power cord as a test
//! can get without a VM.
//!
//! The crash tests in `tests/crash.rs` run the real `ohsnap` binary as a child
//! process with this variable set, then reopen the store and check that
//! recovery produced a consistent filesystem.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const ENV: &str = "OHSNAP_CRASH_AT";

/// Every crash point that exists, so tests can iterate over them.
pub const POINTS: &[&str] = &[
    "chunk_after_tmp_write",
    "chunk_after_rename",
    "wal_before_append",
    "wal_torn_write",
    "wal_after_append",
    "apply_after",
    "checkpoint_after_tmp",
    "checkpoint_after_rename",
    "checkpoint_before_wal_reset",
    "migrate_mid",
];

struct Target {
    name: String,
    nth: u64,
}

fn target() -> &'static Option<Target> {
    static T: OnceLock<Option<Target>> = OnceLock::new();
    T.get_or_init(|| {
        let v = std::env::var(ENV).ok()?;
        let (name, nth) = match v.split_once(':') {
            Some((n, k)) => (n.to_string(), k.parse().unwrap_or(1)),
            None => (v, 1),
        };
        Some(Target { name, nth })
    })
}

static HITS: AtomicU64 = AtomicU64::new(0);

/// Returns true if *this* call is the one that should crash.
pub fn armed(name: &str) -> bool {
    match target() {
        Some(t) if t.name == name => HITS.fetch_add(1, Ordering::SeqCst) + 1 == t.nth,
        _ => false,
    }
}

/// Abort the process if this crash point is armed.
pub fn point(name: &str) {
    if armed(name) {
        crash(name);
    }
}

pub fn crash(name: &str) -> ! {
    eprintln!("ohsnap: injected crash at '{name}'");
    std::process::abort();
}
