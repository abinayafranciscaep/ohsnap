//! `ohsnap` command-line interface.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use ohsnap::engine::{Engine, Options};
use ohsnap::error::{Error, Result};
use ohsnap::format::{Header, State, CURRENT_VERSION};
use ohsnap::merkle::{self, ChangeKind, TreeNode};
use ohsnap::meta::FileType;
use ohsnap::migrate::{migrate, MigrateOptions};

#[derive(Parser)]
#[command(
    name = "ohsnap",
    version,
    about = "OhSnap! A crash-safe, deduplicating, snapshotting filesystem",
    long_about = "OhSnap! stores files as content-addressed chunks (deduplicated), logs every \
                  metadata change to a write-ahead log (crash-safe) and takes Merkle-tree \
                  snapshots (cheap and verifiable).\n\nQuick start:\n  ohsnap init ./store\n  \
                  ohsnap put ./store /hello.txt ./some-file.txt\n  ohsnap snapshot create ./store first\n  \
                  ohsnap mount ./store ./mnt      (Linux with FUSE)"
)]
struct Cli {
    /// Cache size for chunk data, in MiB.
    #[arg(long, global = true, default_value_t = 64)]
    cache_mb: usize,
    /// Skip fsync (fast but NOT crash-safe). For benchmarks only.
    #[arg(long, global = true, hide = true)]
    no_fsync: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new, empty store.
    Init {
        store: PathBuf,
        /// On-disk format version (1 = legacy flat layout, 2 = current).
        #[arg(long, default_value_t = CURRENT_VERSION)]
        format_version: u32,
    },
    /// Mount the store as a normal folder (Linux + FUSE). Ctrl-C to unmount.
    #[cfg(feature = "fuse")]
    Mount {
        store: PathBuf,
        mountpoint: PathBuf,
        /// FUSE worker threads.
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Let other users see the mount (needs user_allow_other in /etc/fuse.conf).
        #[arg(long)]
        allow_other: bool,
    },
    /// Show format version, recovery status and sizes.
    Info { store: PathBuf },
    /// Copy a local file into the store ("-" reads stdin).
    Put {
        store: PathBuf,
        dest: String,
        src: PathBuf,
    },
    /// Copy a whole local directory tree into the store.
    Import {
        store: PathBuf,
        src: PathBuf,
        #[arg(long, default_value = "/")]
        dest: String,
    },
    /// Print a file from the store (or from a snapshot).
    Cat {
        store: PathBuf,
        path: String,
        #[arg(long, short)]
        snapshot: Option<String>,
    },
    /// List a directory (or a directory inside a snapshot).
    Ls {
        store: PathBuf,
        #[arg(default_value = "/")]
        path: String,
        #[arg(long, short)]
        snapshot: Option<String>,
    },
    /// Create a directory (and parents).
    Mkdir { store: PathBuf, path: String },
    /// Remove a file or empty directory.
    Rm { store: PathBuf, path: String },
    /// Rename / move.
    Mv {
        store: PathBuf,
        from: String,
        to: String,
    },
    /// Snapshot commands.
    #[command(subcommand)]
    Snapshot(SnapCmd),
    /// Re-hash every chunk on disk and report corruption. Exit code 1 if any.
    Scrub { store: PathBuf },
    /// Delete chunks that nothing refers to any more.
    Gc { store: PathBuf },
    /// Dedup ratio, cache hit rate, sizes.
    Stats { store: PathBuf },
    /// Upgrade (or roll back) the on-disk format. Resumable after a crash.
    Migrate {
        store: PathBuf,
        #[arg(long)]
        to: u32,
        /// Re-hash every chunk while moving it.
        #[arg(long)]
        verify: bool,
    },
    /// Run a small built-in workload and report throughput, dedup and cache numbers.
    Bench {
        store: PathBuf,
        /// Total MiB of file data to write.
        #[arg(long, default_value_t = 64)]
        mib: usize,
    },
    /// (testing) Write files forever, printing "COMMITTED i" after each one.
    #[command(hide = true)]
    Torture {
        store: PathBuf,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = u64::MAX)]
        count: u64,
    },
}

#[derive(Subcommand)]
enum SnapCmd {
    /// Take a snapshot of the current state.
    Create { store: PathBuf, name: String },
    /// List snapshots.
    List { store: PathBuf },
    /// Show what changed between two snapshots (use HEAD for "now").
    Diff {
        store: PathBuf,
        from: String,
        #[arg(default_value = "HEAD")]
        to: String,
    },
    /// Replace the live filesystem with a snapshot (take one first if unsure!).
    Restore { store: PathBuf, name: String },
    /// Re-hash every object in a snapshot from disk.
    Verify { store: PathBuf, name: String },
    /// Delete a snapshot (run gc afterwards to free space).
    Delete { store: PathBuf, name: String },
}

fn human(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < units.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[u])
    }
}

fn open(store: &Path, cli: &Cli) -> Result<Engine> {
    let opts = Options {
        fsync: !cli.no_fsync,
        cache_bytes: cli.cache_mb << 20,
        ..Options::default()
    };
    let e = Engine::open(store, opts)?;
    let r = e.recovery();
    if r.replayed > 0 || r.torn_bytes > 0 {
        eprintln!(
            "ohsnap: recovered after an unclean shutdown: replayed {} logged op(s), discarded {} byte(s) of torn log tail",
            r.replayed, r.torn_bytes
        );
    }
    Ok(e)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ohsnap: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<ExitCode> {
    match &cli.cmd {
        Cmd::Init {
            store,
            format_version,
        } => {
            Engine::init(store, *format_version)?;
            println!(
                "Initialised OhSnap! store (format v{format_version}) at {}",
                store.display()
            );
        }
        #[cfg(feature = "fuse")]
        Cmd::Mount {
            store,
            mountpoint,
            threads,
            allow_other,
        } => {
            let engine = std::sync::Arc::new(open(store, cli)?);
            std::fs::create_dir_all(mountpoint)?;
            println!(
                "Mounted {} at {} ({threads} threads). Press Ctrl-C (or run `fusermount -u {}`) to unmount.",
                store.display(),
                mountpoint.display(),
                mountpoint.display()
            );
            ohsnap::fuse::mount(engine.clone(), mountpoint, *threads, *allow_other)?;
            engine.flush_all()?;
            engine.checkpoint()?;
            let s = engine.stats()?;
            println!(
                "Unmounted. Session: wrote {} ({:.1} MiB/s), read {} ({:.1} MiB/s), cache hit rate {:.1}%, dedup ratio {:.2}x",
                human(s.bytes_written),
                s.write_mib_s,
                human(s.bytes_read),
                s.read_mib_s,
                s.cache_hit_rate * 100.0,
                s.dedup_ratio
            );
        }
        Cmd::Info { store } => {
            let h = Header::read(store)?;
            println!("store:          {}", store.display());
            println!(
                "format version: v{} (this build writes v{CURRENT_VERSION})",
                h.version
            );
            match h.state {
                State::Clean => println!("state:          clean"),
                State::Migrating { to } => {
                    println!("state:          MIGRATION TO v{to} INTERRUPTED - run `ohsnap migrate {} --to {to}`", store.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
            let e = open(store, cli)?;
            println!("layout:         {:?}", e.store().layout());
            let s = e.stats()?;
            println!("files/dirs:     {} / {}", s.files, s.dirs);
            println!("snapshots:      {}", s.snapshots);
            println!(
                "store on disk:  {} in {} objects",
                human(s.store_bytes),
                s.store_objects
            );
        }
        Cmd::Put { store, dest, src } => {
            let data = if src.as_os_str() == "-" {
                let mut v = Vec::new();
                std::io::stdin().read_to_end(&mut v)?;
                v
            } else {
                std::fs::read(src)?
            };
            let e = open(store, cli)?;
            e.write_file(dest, &data)?;
            println!("{dest}: {}", human(data.len() as u64));
        }
        Cmd::Import { store, src, dest } => {
            let e = open(store, cli)?;
            let t = Instant::now();
            let (mut files, mut bytes) = (0u64, 0u64);
            import_dir(&e, src, dest.trim_end_matches('/'), &mut files, &mut bytes)?;
            let s = e.stats()?;
            println!(
                "Imported {files} files, {} in {:.2}s. Dedup ratio now {:.2}x ({} new chunks, {} deduplicated).",
                human(bytes),
                t.elapsed().as_secs_f64(),
                s.dedup_ratio,
                s.new_chunks,
                s.deduped_chunks
            );
        }
        Cmd::Cat {
            store,
            path,
            snapshot,
        } => {
            let e = open(store, cli)?;
            let data = match snapshot {
                Some(s) => e.snapshot_read(s, path)?,
                None => e.read_file(path)?,
            };
            std::io::stdout().write_all(&data)?;
        }
        Cmd::Ls {
            store,
            path,
            snapshot,
        } => {
            let e = open(store, cli)?;
            match snapshot {
                None => {
                    for (name, a) in e.list(path)? {
                        let t = match a.ftype {
                            FileType::Dir => "d",
                            FileType::File => "-",
                            FileType::Symlink => "l",
                        };
                        println!(
                            "{t}{:o} {:>10}  {name}{}",
                            a.mode,
                            a.size,
                            if a.ftype == FileType::Dir { "/" } else { "" }
                        );
                    }
                }
                Some(s) => {
                    let root = e.tree_root(s)?;
                    match merkle::resolve(e.store(), &root, path)? {
                        TreeNode::Dir { entries, .. } => {
                            for (name, id) in entries {
                                let n = merkle::load(e.store(), &id)?;
                                match n {
                                    TreeNode::Dir { .. } => println!("d {:>10}  {name}/", "-"),
                                    TreeNode::File { size, .. } => println!("- {size:>10}  {name}"),
                                    TreeNode::Symlink { target, .. } => {
                                        println!("l {:>10}  {name} -> {target}", "-")
                                    }
                                }
                            }
                        }
                        _ => return Err(Error::NotADirectory(path.clone())),
                    }
                }
            }
        }
        Cmd::Mkdir { store, path } => {
            open(store, cli)?.mkdir_p(path)?;
        }
        Cmd::Rm { store, path } => open(store, cli)?.remove_path(path)?,
        Cmd::Mv { store, from, to } => open(store, cli)?.rename_path(from, to)?,
        Cmd::Snapshot(sc) => return snapshot_cmd(sc, cli),
        Cmd::Scrub { store } => {
            let e = open(store, cli)?;
            let t = Instant::now();
            let r = e.scrub()?;
            println!(
                "Scrubbed {} chunks ({}) in {:.2}s",
                r.chunks_checked,
                human(r.bytes_checked),
                t.elapsed().as_secs_f64()
            );
            for c in &r.corrupt {
                println!("  CORRUPT  {c}");
            }
            for m in &r.missing {
                println!("  MISSING  chunk {m}");
            }
            for f in &r.fsck {
                println!("  METADATA {f}");
            }
            for s in &r.stray_files {
                println!("  STRAY    {s}");
            }
            if r.unreferenced > 0 {
                println!(
                    "  {} unreferenced chunk(s) can be reclaimed with `ohsnap gc`",
                    r.unreferenced
                );
            }
            if r.is_clean() {
                println!("OK: no corruption found.");
            } else {
                println!(
                    "PROBLEMS FOUND. Restore damaged files from a backup or an older snapshot."
                );
                return Ok(ExitCode::FAILURE);
            }
        }
        Cmd::Gc { store } => {
            let r = open(store, cli)?.gc()?;
            println!(
                "Removed {} unreferenced chunk(s), freed {}. Kept {}.",
                r.chunks_removed,
                human(r.bytes_freed),
                r.chunks_kept
            );
        }
        Cmd::Stats { store } => {
            let e = open(store, cli)?;
            print_stats(&e.stats()?);
        }
        Cmd::Migrate { store, to, verify } => {
            let r = migrate(
                store,
                *to,
                &MigrateOptions {
                    verify: *verify,
                    stop_after: None,
                },
            )?;
            if r.nothing_to_do {
                println!("Store is already at format v{to}; nothing to do.");
            } else {
                println!(
                    "Migrated v{} -> v{} ({} chunk files moved{}).",
                    r.from,
                    r.to,
                    r.moved,
                    if r.resumed {
                        ", resumed an interrupted run"
                    } else {
                        ""
                    }
                );
            }
        }
        Cmd::Bench { store, mib } => bench(store, *mib, cli)?,
        Cmd::Torture { store, seed, count } => {
            let e = open(store, cli)?;
            let mut out = std::io::stdout().lock();
            for i in 0..*count {
                let data = ohsnap::testkit::torture_content(*seed, i);
                e.write_file(&ohsnap::testkit::torture_path(i), &data)?;
                writeln!(out, "COMMITTED {i}")?;
                out.flush()?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn snapshot_cmd(sc: &SnapCmd, cli: &Cli) -> Result<ExitCode> {
    match sc {
        SnapCmd::Create { store, name } => {
            let e = open(store, cli)?;
            let t = Instant::now();
            let s = e.snapshot_create(name)?;
            println!(
                "Snapshot '{}' created in {:.1} ms: {} files, {}, root {}",
                s.name,
                t.elapsed().as_secs_f64() * 1000.0,
                s.files,
                human(s.logical_bytes),
                s.root.short()
            );
        }
        SnapCmd::List { store } => {
            let e = open(store, cli)?;
            let list = e.snapshot_list();
            if list.is_empty() {
                println!("(no snapshots)");
            }
            for s in list {
                let secs = s.created / 1_000_000_000;
                println!(
                    "{:<24} {:>6} files {:>10}  root {}  created @{secs}",
                    s.name,
                    s.files,
                    human(s.logical_bytes),
                    s.root.short()
                );
            }
        }
        SnapCmd::Diff { store, from, to } => {
            let e = open(store, cli)?;
            let changes = e.snapshot_diff(from, to)?;
            if changes.is_empty() {
                println!("No differences.");
            }
            for c in changes {
                let sym = match c.kind {
                    ChangeKind::Added => "+",
                    ChangeKind::Removed => "-",
                    ChangeKind::Modified => "M",
                };
                println!("{sym} {}", c.path);
            }
        }
        SnapCmd::Restore { store, name } => {
            open(store, cli)?.snapshot_restore(name)?;
            println!("Restored live filesystem to snapshot '{name}'.");
        }
        SnapCmd::Verify { store, name } => {
            let e = open(store, cli)?;
            let r = e.snapshot_verify(name)?;
            println!(
                "Verified {} tree nodes and {} chunks ({}).",
                r.nodes,
                r.chunks,
                human(r.bytes)
            );
            if r.errors.is_empty() {
                println!("OK: snapshot '{name}' is intact.");
            } else {
                for err in &r.errors {
                    println!("  DAMAGED {err}");
                }
                return Ok(ExitCode::FAILURE);
            }
        }
        SnapCmd::Delete { store, name } => {
            open(store, cli)?.snapshot_delete(name)?;
            println!("Deleted snapshot '{name}'. Run `ohsnap gc` to free space.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn import_dir(e: &Engine, src: &Path, dest: &str, files: &mut u64, bytes: &mut u64) -> Result<()> {
    e.mkdir_p(dest)?;
    let mut entries: Vec<_> = std::fs::read_dir(src)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let name = ent.file_name().to_string_lossy().to_string();
        let path = format!("{dest}/{name}");
        let ft = ent.file_type()?;
        if ft.is_dir() {
            import_dir(e, &ent.path(), &path, files, bytes)?;
        } else if ft.is_file() {
            let data = std::fs::read(ent.path())?;
            e.write_file(&path, &data)?;
            *files += 1;
            *bytes += data.len() as u64;
        }
    }
    Ok(())
}

fn print_stats(s: &ohsnap::engine::Stats) {
    println!(
        "Files:            {} ({} dirs, {} symlinks)",
        s.files, s.dirs, s.symlinks
    );
    println!("Snapshots:        {}", s.snapshots);
    println!("Logical size:     {}", human(s.logical_bytes));
    println!(
        "Unique data:      {} in {} chunks",
        human(s.unique_bytes),
        s.unique_chunks
    );
    println!("Dedup ratio:      {:.2}x", s.dedup_ratio);
    println!(
        "Store on disk:    {} in {} objects (incl. snapshot-only data and tree nodes)",
        human(s.store_bytes),
        s.store_objects
    );
    println!("WAL size:         {}", human(s.wal_bytes));
}

fn bench(store: &Path, mib: usize, cli: &Cli) -> Result<()> {
    if !store.join(ohsnap::format::HEADER_FILE).exists() {
        Engine::init(store, CURRENT_VERSION)?;
    }
    let e = open(store, cli)?;
    // Half unique data, half copies of earlier files with small edits:
    // a realistic "many versions of similar files" workload.
    let file_size = 1 << 20;
    let n = mib.max(2);
    let mut x: u64 = 0x5eed;
    let mut rnd = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    let mut originals = Vec::new();
    let t = Instant::now();
    let mut written = 0u64;
    for i in 0..n {
        let data = if i % 2 == 0 {
            let d = rnd(file_size);
            originals.push(d.clone());
            d
        } else {
            let mut d = originals[i / 2 % originals.len()].clone();
            let at = (i * 7919) % (file_size - 64);
            d.splice(at..at, rnd(37)); // insert 37 bytes in the middle
            d
        };
        written += data.len() as u64;
        e.write_file(&format!("/bench/file{i:04}"), &data)?;
    }
    let wt = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let mut read = 0u64;
    for _round in 0..3 {
        for i in 0..n {
            read += e.read_file(&format!("/bench/file{i:04}"))?.len() as u64;
        }
    }
    let rt = t.elapsed().as_secs_f64();
    let s = e.stats()?;
    println!(
        "Wrote {} in {wt:.2}s  -> {:.1} MiB/s (fsync {})",
        human(written),
        written as f64 / wt / 1048576.0,
        if cli.no_fsync { "off" } else { "on" }
    );
    println!(
        "Read  {} in {rt:.2}s  -> {:.1} MiB/s (3 passes)",
        human(read),
        read as f64 / rt / 1048576.0
    );
    println!(
        "Dedup ratio {:.2}x: {} logical stored as {} unique",
        s.dedup_ratio,
        human(s.logical_bytes),
        human(s.unique_bytes)
    );
    println!(
        "Cache: {} hits / {} misses = {:.1}% hit rate ({} MiB cache)",
        s.cache_hits,
        s.cache_misses,
        s.cache_hit_rate * 100.0,
        cli.cache_mb
    );
    Ok(())
}
