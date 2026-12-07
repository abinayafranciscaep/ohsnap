//! FUSE adapter: translates kernel requests (via the `fuser` crate) into
//! [`Engine`] calls. All the real logic lives in the engine; this file is
//! just type conversion and error mapping.
//!
//! `fuser` 0.19 calls our handlers through `&self` from `n_threads` worker
//! threads at once, so the engine's locking strategy is exercised for real
//! when you mount with `--threads 4`.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType as FT, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow, WriteFlags,
};

use crate::engine::{Attr, Engine};
use crate::error::Error;
use crate::meta::FileType;

const TTL: Duration = Duration::from_secs(1);

pub struct OhSnapFuse {
    engine: Arc<Engine>,
}

impl OhSnapFuse {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
    }
}

fn ts(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

fn kind(t: FileType) -> FT {
    match t {
        FileType::File => FT::RegularFile,
        FileType::Dir => FT::Directory,
        FileType::Symlink => FT::Symlink,
    }
}

fn to_attr(a: &Attr) -> FileAttr {
    FileAttr {
        ino: INodeNo(a.ino),
        size: a.size,
        blocks: a.size.div_ceil(512),
        atime: ts(a.atime),
        mtime: ts(a.mtime),
        ctime: ts(a.ctime),
        crtime: ts(a.ctime),
        kind: kind(a.ftype),
        perm: (a.mode & 0o7777) as u16,
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn errno(e: Error) -> Errno {
    if matches!(e, Error::Corrupt(_)) {
        // Make corruption visible in the mount's log, not just as EIO.
        eprintln!("ohsnap: {e}");
    }
    Errno::from_i32(e.errno())
}

fn name_str(n: &OsStr) -> Result<&str, Errno> {
    n.to_str().ok_or(Errno::EINVAL)
}

fn time_ns(t: Option<TimeOrNow>) -> Option<u64> {
    t.map(|t| match t {
        TimeOrNow::Now => crate::engine::now_ns(),
        TimeOrNow::SpecificTime(st) => st
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    })
}

fn ids(req: &Request) -> (u32, u32) {
    (req.uid().unwrap_or(0), req.gid().unwrap_or(0))
}

impl Filesystem for OhSnapFuse {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let r = name_str(name).and_then(|n| self.engine.lookup(parent.0, n).map_err(errno));
        match r {
            Ok(a) => reply.entry(&TTL, &to_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.engine.getattr(ino.0) {
            Ok(a) => reply.attr(&TTL, &to_attr(&a)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        match self
            .engine
            .setattr(ino.0, mode, uid, gid, size, time_ns(atime), time_ns(mtime))
        {
            Ok(a) => reply.attr(&TTL, &to_attr(&a)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.engine.readlink(ino.0) {
            Ok(t) => reply.data(t.as_bytes()),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        // Only regular files; no device nodes, FIFOs or sockets.
        #[allow(clippy::unnecessary_cast)] // mode_t is u16 on macOS
        if mode & libc::S_IFMT as u32 != libc::S_IFREG as u32 {
            return reply.error(Errno::from_i32(libc::EPERM));
        }
        let (uid, gid) = ids(req);
        let r = name_str(name).and_then(|n| {
            self.engine
                .create(parent.0, n, mode & !umask, uid, gid)
                .map_err(errno)
        });
        match r {
            Ok(a) => reply.entry(&TTL, &to_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let (uid, gid) = ids(req);
        let r = name_str(name).and_then(|n| {
            self.engine
                .mkdir(parent.0, n, mode & !umask, uid, gid)
                .map_err(errno)
        });
        match r {
            Ok(a) => reply.entry(&TTL, &to_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match name_str(name).and_then(|n| self.engine.unlink(parent.0, n).map_err(errno)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match name_str(name).and_then(|n| self.engine.rmdir(parent.0, n).map_err(errno)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let (uid, gid) = ids(req);
        let r = name_str(link_name).and_then(|n| {
            let t = target.to_str().ok_or(Errno::EINVAL)?;
            self.engine.symlink(parent.0, n, t, uid, gid).map_err(errno)
        });
        match r {
            Ok(a) => reply.entry(&TTL, &to_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return reply.error(Errno::EINVAL);
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let r = name_str(name).and_then(|a| {
            let b = name_str(newname)?;
            self.engine
                .rename(parent.0, a, newparent.0, b, no_replace)
                .map_err(errno)
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if let Err(e) = self.engine.open_file(ino.0) {
            return reply.error(errno(e));
        }
        if flags.0 & libc::O_TRUNC != 0 {
            if let Err(e) = self
                .engine
                .setattr(ino.0, None, None, None, Some(0), None, None)
            {
                let _ = self.engine.release(ino.0);
                return reply.error(errno(e));
            }
        }
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let (uid, gid) = ids(req);
        let r = name_str(name).and_then(|n| {
            let a = self
                .engine
                .create(parent.0, n, mode & !umask, uid, gid)
                .map_err(errno)?;
            self.engine.open_file(a.ino).map_err(errno)?;
            Ok(a)
        });
        match r {
            Ok(a) => reply.created(
                &TTL,
                &to_attr(&a),
                Generation(0),
                FileHandle(0),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.engine.read(ino.0, offset, size) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.engine.write(ino.0, offset, data) {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        match self.engine.flush(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.engine.flush(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        match self.engine.release(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.engine.readdir(ino.0) {
            Ok(e) => e,
            Err(e) => return reply.error(errno(e)),
        };
        let parent = self.engine.parent_of(ino.0).unwrap_or(ino.0);
        let all = [
            (".".to_string(), ino.0, FileType::Dir),
            ("..".to_string(), parent, FileType::Dir),
        ]
        .into_iter()
        .chain(entries);
        for (i, (name, child, t)) in all.enumerate().skip(offset as usize) {
            if reply.add(INodeNo(child), (i + 1) as u64, kind(t), &name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // Report the free space of the disk holding the store.
        let (blocks, bfree, bavail, files, ffree, bsize) = disk_stats(self.engine.root());
        reply.statfs(blocks, bfree, bavail, files, ffree, bsize, 255, bsize);
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        // Permission checks are done by the kernel (default_permissions).
        reply.ok();
    }

    fn destroy(&mut self) {
        let _ = self.engine.flush_all();
        let _ = self.engine.checkpoint();
    }
}

fn disk_stats(p: &Path) -> (u64, u64, u64, u64, u64, u32) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(p.as_os_str().as_bytes()) else {
        return (0, 0, 0, 0, 0, 4096);
    };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and s is a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return (0, 0, 0, 0, 0, 4096);
    }
    let f = s.f_frsize.max(1) as u64;
    let scale = |n: u64| n * f / 4096;
    (
        scale(s.f_blocks as u64),
        scale(s.f_bfree as u64),
        scale(s.f_bavail as u64),
        s.f_files as u64,
        s.f_ffree as u64,
        4096,
    )
}

/// Mount and serve until unmounted (`fusermount -u`) or Ctrl-C / SIGTERM.
pub fn mount(
    engine: Arc<Engine>,
    mountpoint: &Path,
    threads: usize,
    allow_other: bool,
) -> io::Result<()> {
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("ohsnap".into()),
        MountOption::Subtype("ohsnap".into()),
        MountOption::DefaultPermissions,
    ];
    if allow_other {
        cfg.acl = fuser::SessionACL::All;
    }
    cfg.n_threads = Some(threads.max(1));

    // Block SIGINT/SIGTERM in every thread; a dedicated thread waits for
    // them and unmounts cleanly, which ends the session below.
    // SAFETY: plain libc signal-mask calls on a zeroed sigset.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    let session = fuser::spawn_mount(OhSnapFuse::new(engine), mountpoint, &cfg)?;
    let mp = mountpoint.to_path_buf();
    std::thread::spawn(move || {
        let mut sig: libc::c_int = 0;
        // SAFETY: `set` is initialised above; `sig` is a valid out-pointer.
        unsafe { libc::sigwait(&set, &mut sig) };
        eprintln!(
            "\nohsnap: got signal {sig}, unmounting {} ...",
            mp.display()
        );
        unmount(&mp);
    });
    session.join()
}

/// Ask the kernel to unmount (tries fusermount3, fusermount, umount).
pub fn unmount(mp: &Path) {
    for (cmd, args) in [
        ("fusermount3", vec!["-u", "-z"]),
        ("fusermount", vec!["-u", "-z"]),
        ("umount", vec!["-l"]),
    ] {
        let ok = std::process::Command::new(cmd)
            .args(&args)
            .arg(mp)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return;
        }
    }
    eprintln!(
        "ohsnap: could not unmount {}; run `fusermount -u {}`",
        mp.display(),
        mp.display()
    );
}
