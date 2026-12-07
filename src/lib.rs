//! # OhSnap!
//!
//! A crash-safe, deduplicating, snapshotting filesystem.
//!
//! The crate is split so that every interesting piece can be tested without
//! mounting anything:
//!
//! | module      | what it does                                                     |
//! |-------------|------------------------------------------------------------------|
//! | [`chunker`] | content-defined chunking with a gear rolling hash (FastCDC-style)|
//! | [`hash`]    | BLAKE3 content ids                                               |
//! | [`store`]   | content-addressed chunk store, hash-verified reads               |
//! | [`cache`]   | hand-written sharded LRU cache with hit/miss counters            |
//! | [`meta`]    | inode table and the deterministic `Op`s that change it           |
//! | [`wal`]     | write-ahead log: framed, checksummed, torn-tail tolerant         |
//! | [`merkle`]  | Merkle-tree snapshots, diff, verify, restore                     |
//! | [`format`]  | on-disk header with format version                               |
//! | [`migrate`] | resumable v1 -> v2 migration and v2 -> v1 rollback               |
//! | [`engine`]  | the filesystem itself (thread-safe, FUSE-independent)            |
//! | [`fault`]   | crash-injection points used by the crash tests                   |
//! | `fuse`      | thin adapter from `fuser` callbacks to the engine                |

pub mod cache;
pub mod chunker;
pub mod codec;
pub mod engine;
pub mod error;
pub mod fault;
pub mod format;
pub mod hash;
pub mod merkle;
pub mod meta;
pub mod migrate;
pub mod store;
pub mod wal;

#[doc(hidden)]
pub mod testkit;

#[cfg(feature = "fuse")]
pub mod fuse;

pub use engine::{Engine, Options};
pub use error::{Error, Result};
pub use hash::ChunkId;
