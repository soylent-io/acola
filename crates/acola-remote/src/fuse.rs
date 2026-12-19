//! The FUSE adapter (design.md D10): kernel requests onto [`Fs`], with replies deferred until
//! what they wait for has arrived.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use acola_proto::{Kind, NAME_MAX};
use fuser::{
    Errno as FuseErrno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::fs::{Attr, DirItem, Done, Errno, Fs, SetAttrs};
use crate::meter::{Meter, Op, Timed};
use crate::outdirs::{OutDirs, is_host};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod union;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use union::UnionFuse;

/// Kernel timeouts of entries and attributes (D10).
const TTL: Duration = Duration::from_secs(3600);

/// D10's performance options, each requested where the kernel offers it.
const OPTIONS: InitFlags = InitFlags::FUSE_ASYNC_READ
    .union(InitFlags::FUSE_PARALLEL_DIROPS)
    .union(InitFlags::FUSE_ASYNC_DIO)
    .union(InitFlags::FUSE_DO_READDIRPLUS)
    .union(InitFlags::FUSE_CACHE_SYMLINKS)
    .union(InitFlags::FUSE_MAX_PAGES)
    .union(InitFlags::FUSE_EXPLICIT_INVAL_DATA)
    .union(InitFlags::FUSE_ATOMIC_O_TRUNC)
    // Shared mmap of a direct-I/O handle (an append at a stale size); ENODEV without it.
    .union(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP);

/// An adapter's counters for `--stats`: the options the kernel did not offer, and requests per
/// opcode.
pub trait Counted {
    fn counters(&self) -> (Arc<std::sync::Mutex<Vec<String>>>, Arc<Meter>);
}

impl Counted for Fuse {
    fn counters(&self) -> (Arc<std::sync::Mutex<Vec<String>>>, Arc<Meter>) {
        (self.skipped.clone(), self.meter.clone())
    }
}

pub struct Fuse {
    fs: Arc<Fs>,
    /// Output directories this file system serves from the host's disk (fuse-outputs O3).
    out: OutDirs,
    /// The options the kernel did not offer, for `--stats`.
    pub skipped: Arc<std::sync::Mutex<Vec<String>>>,
    /// Requests per opcode, for `--stats`.
    pub meter: Arc<Meter>,
}

impl Fuse {
    pub fn new(fs: Arc<Fs>, out: OutDirs) -> Fuse {
        Fuse {
            fs,
            out,
            skipped: Arc::default(),
            meter: Arc::default(),
        }
    }

    /// The output directory `name` in the tree directory `parent`, if it is one.
    fn root_at(&self, parent: u64, name: &OsStr) -> Option<Attr> {
        let name = name.as_bytes();
        if !self.out.maybe_root(name) || is_host(parent) {
            return None;
        }
        self.out.root(&self.fs.rel_path(parent)?, name)
    }

    /// UNLINK and RMDIR: an output directory itself is busy, as a mount point.
    fn remove(&self, parent: u64, name: &OsStr, dir: bool, reply: ReplyEmpty, t: Timed) {
        if is_host(parent) {
            return reply_empty(reply, self.out.unlink(parent, name.as_bytes(), dir));
        }
        if self.root_at(parent, name).is_some() {
            return reply.error(FuseErrno::EBUSY);
        }
        self.fs
            .unlink(parent, name.as_bytes(), dir, empty(reply, t));
    }
}

fn errno(e: Errno) -> FuseErrno {
    FuseErrno::from_i32(e)
}

/// Whether a two-node request is on host nodes; across them and the tree, `EXDEV` as across a
/// mount.
fn host_pair(a: u64, b: u64) -> Result<bool, FuseErrno> {
    match (is_host(a), is_host(b)) {
        (true, true) => Ok(true),
        (false, false) => Ok(false),
        _ => Err(FuseErrno::EXDEV),
    }
}

fn reply_attr(reply: ReplyAttr, r: Result<Attr, Errno>) {
    match r {
        Ok(a) => reply.attr(&TTL, &file_attr(&a)),
        Err(e) => reply.error(errno(e)),
    }
}

fn reply_empty(reply: ReplyEmpty, r: Result<(), Errno>) {
    match r {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(e)),
    }
}

use acola_proto::{system_time as time, wire_time as ns};

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
        Kind::Fifo => FileType::NamedPipe,
        Kind::Socket => FileType::Socket,
        Kind::CharDevice => FileType::CharDevice,
        Kind::BlockDevice => FileType::BlockDevice,
    }
}

/// The owner every file shows: the build's user (`platform::owner`).
fn owner() -> (u32, u32) {
    static OWNER: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *OWNER.get_or_init(crate::platform::owner)
}

/// The kernel's view: owned by the build's user.
fn file_attr(a: &Attr) -> FileAttr {
    FileAttr {
        ino: INodeNo(a.ino),
        size: a.size,
        blocks: a.size.div_ceil(512),
        atime: time(a.atime),
        mtime: time(a.mtime),
        ctime: time(a.ctime),
        crtime: time(a.ctime),
        kind: file_type(a.kind),
        perm: (a.mode & 0o7777) as u16,
        nlink: a.nlink,
        uid: owner().0,
        gid: owner().1,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn entry(reply: ReplyEntry, r: Result<Attr, Errno>) {
    match r {
        Ok(a) => reply.entry(&TTL, &file_attr(&a), Generation(0)),
        Err(e) => reply.error(errno(e)),
    }
}

fn time_or_now(t: Option<TimeOrNow>) -> Option<i64> {
    t.map(|t| match t {
        TimeOrNow::SpecificTime(t) => ns(t),
        TimeOrNow::Now => ns(SystemTime::now()),
    })
}

/// The options to ask for: all of `OPTIONS` but `ATOMIC_O_TRUNC` where the kernel opens files
/// itself, as it would skip the truncation it believes OPEN did (N1).
fn wanted(no_open: bool) -> InitFlags {
    if no_open {
        OPTIONS - InitFlags::FUSE_ATOMIC_O_TRUNC
    } else {
        OPTIONS
    }
}

/// Asks the kernel for `wanted` and D10's limits; what it did not get, for `--stats`.
fn negotiate(cfg: &mut KernelConfig, wanted: InitFlags) -> Vec<String> {
    let mut ask = wanted & cfg.capabilities();
    if let Err(refused) = cfg.add_capabilities(ask) {
        ask -= refused;
        let _ = cfg.add_capabilities(ask);
    }
    let limits = [
        ("max_write", cfg.set_max_write(1 << 20).err()),
        ("max_readahead", cfg.set_max_readahead(1 << 20).err()),
    ];
    let _ = cfg.set_max_background(64);
    skipped(wanted, ask, &limits)
}

/// What `init` asked for and did not get: the `wanted` options missing from `granted`, and each
/// limit the kernel capped, as `(name, the kernel's limit)`.
fn skipped(wanted: InitFlags, granted: InitFlags, limits: &[(&str, Option<u32>)]) -> Vec<String> {
    let mut out: Vec<String> = (wanted - granted)
        .iter_names()
        .map(|(n, _)| n.to_string())
        .collect();
    for (name, limit) in limits {
        if let Some(got) = limit {
            out.push(format!("{name} (kernel limit {got})"));
        }
    }
    out
}

impl Filesystem for Fuse {
    fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> std::io::Result<()> {
        let offered = cfg.capabilities();
        // Linux only: the mode's kernel behaviour is verified there (fuse-no-open N1).
        let no_open =
            cfg!(target_os = "linux") && offered.contains(InitFlags::FUSE_NO_OPEN_SUPPORT);
        self.fs.set_no_open(no_open);
        *self.skipped.lock().unwrap() = negotiate(cfg, wanted(no_open));
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let t = self.meter.start(Op::Lookup);
        let host = match is_host(parent.0) {
            true => Some(self.out.lookup(parent.0, name.as_bytes())),
            false => self.root_at(parent.0, name).map(|a| Ok(Some(a))),
        };
        let done: Done<Option<Attr>> = timed(
            t,
            Box::new(move |r| match r {
                Ok(Some(a)) => reply.entry(&TTL, &file_attr(&a), Generation(0)),
                // A negative entry, cached by the kernel (D10).
                Ok(None) => {
                    let none = file_attr(&Attr {
                        ino: 0,
                        kind: Kind::File,
                        mode: 0,
                        size: 0,
                        atime: 0,
                        mtime: 0,
                        ctime: 0,
                        nlink: 0,
                    });
                    reply.entry_with_ttls(&Duration::ZERO, &TTL, &none, Generation(0))
                }
                Err(e) => reply.error(errno(e)),
            }),
        );
        match host {
            Some(r) => done(r),
            None => self.fs.lookup(parent.0, name.as_bytes(), done),
        }
    }

    /// Also called for each node of a BATCH_FORGET.
    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.meter.count(Op::Forget);
        // Host nodes stay for the session.
        if !is_host(ino.0) {
            self.fs.forget(ino.0, nlookup);
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _t = self.meter.start(Op::Getattr);
        if is_host(ino.0) {
            return reply_attr(reply, self.out.getattr(ino.0, fh.map(|f| f.0)));
        }
        match self.fs.getattr(ino.0) {
            Ok(a) => reply.attr(&TTL, &file_attr(&a)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let t = self.meter.start(Op::Setattr);
        let set = SetAttrs {
            mode,
            size,
            atime: time_or_now(atime),
            mtime: time_or_now(mtime),
        };
        if is_host(ino.0) {
            return reply_attr(reply, self.out.setattr(ino.0, fh.map(|f| f.0), &set));
        }
        self.fs.setattr(
            ino.0,
            set,
            timed(
                t,
                Box::new(move |r| match r {
                    Ok(a) => reply.attr(&TTL, &file_attr(&a)),
                    Err(e) => reply.error(errno(e)),
                }),
            ),
        );
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let _t = self.meter.start(Op::Readlink);
        let r = match is_host(ino.0) {
            true => self.out.readlink(ino.0),
            false => self.fs.readlink(ino.0),
        };
        match r {
            Ok(t) => reply.data(&t),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let _t = self.meter.start(Op::Mknod);
        reply.error(FuseErrno::EPERM);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let t = self.meter.start(Op::Mkdir);
        if is_host(parent.0) {
            return entry(
                reply,
                self.out.mkdir(parent.0, name.as_bytes(), mode & !umask),
            );
        }
        self.fs.mkdir(
            parent.0,
            name.as_bytes(),
            mode & !umask,
            timed(t, Box::new(move |r| entry(reply, r))),
        );
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let t = self.meter.start(Op::Unlink);
        self.remove(parent.0, name, false, reply, t);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let t = self.meter.start(Op::Rmdir);
        self.remove(parent.0, name, true, reply, t);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let t = self.meter.start(Op::Symlink);
        if is_host(parent.0) {
            let target = target.as_os_str().as_bytes();
            return entry(
                reply,
                self.out.symlink(parent.0, link_name.as_bytes(), target),
            );
        }
        self.fs.symlink(
            parent.0,
            link_name.as_bytes(),
            target.as_os_str().as_bytes(),
            timed(t, Box::new(move |r| entry(reply, r))),
        );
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
        let t = self.meter.start(Op::Rename);
        match host_pair(parent.0, newparent.0) {
            Ok(true) => {
                let r = self.out.rename(
                    parent.0,
                    name.as_bytes(),
                    newparent.0,
                    newname.as_bytes(),
                    flags.bits(),
                );
                return reply_empty(reply, r);
            }
            Ok(false) => {}
            Err(e) => return reply.error(e),
        }
        if self.root_at(parent.0, name).is_some() || self.root_at(newparent.0, newname).is_some() {
            return reply.error(FuseErrno::EBUSY);
        }
        self.fs.rename(
            parent.0,
            name.as_bytes(),
            newparent.0,
            newname.as_bytes(),
            flags.bits(),
            empty(reply, t),
        );
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let t = self.meter.start(Op::Link);
        match host_pair(ino.0, newparent.0) {
            Ok(true) => return entry(reply, self.out.link(ino.0, newparent.0, newname.as_bytes())),
            Ok(false) => {}
            Err(e) => return reply.error(e),
        }
        self.fs.link(
            ino.0,
            newparent.0,
            newname.as_bytes(),
            timed(t, Box::new(move |r| entry(reply, r))),
        );
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let t = self.meter.start(Op::Open);
        if is_host(ino.0) {
            return match self.out.open(ino.0, flags.0) {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
                Err(e) => reply.error(errno(e)),
            };
        }
        if self.fs.no_open() {
            // The kernel opens the file itself from now on, with handle 0 and no RELEASE.
            return reply.error(FuseErrno::ENOSYS);
        }
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        let truncate = flags.0 & libc::O_TRUNC != 0;
        let append = flags.0 & libc::O_APPEND != 0;
        self.fs.open(
            ino.0,
            write,
            truncate,
            append,
            // Direct I/O only for an append at a size the kernel may have wrong
            // (`State::open`); without KEEP_CACHE the open also drops the pages it cached
            // at that size. Not covered: `O_APPEND` set later with `fcntl`, `pwritev2` with
            // `RWF_APPEND` on a handle without it, `pwritev2` with `RWF_NOAPPEND` on a
            // direct I/O append handle, and the file offset after an append on one, which
            // follows the kernel's size.
            timed(
                t,
                Box::new(move |r| match r {
                    Ok(o) if o.direct_io => {
                        reply.opened(FileHandle(o.fh), FopenFlags::FOPEN_DIRECT_IO);
                    }
                    Ok(o) => reply.opened(FileHandle(o.fh), FopenFlags::FOPEN_KEEP_CACHE),
                    Err(e) => reply.error(errno(e)),
                }),
            ),
        );
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let t = self.meter.start(Op::Read);
        if is_host(ino.0) {
            return match self.out.read(ino.0, fh.0, offset, size) {
                Ok(b) => reply.data(&b),
                Err(e) => reply.error(errno(e)),
            };
        }
        self.fs.read(
            ino.0,
            offset,
            size,
            timed(
                t,
                Box::new(move |r| match r {
                    Ok(b) => reply.data(&b),
                    Err(e) => reply.error(errno(e)),
                }),
            ),
        );
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let t = self.meter.start(Op::Write);
        if is_host(ino.0) {
            return match self.out.write(ino.0, fh.0, offset, data) {
                Ok(n) => reply.written(n),
                Err(e) => reply.error(errno(e)),
            };
        }
        let append = flags.0 & libc::O_APPEND != 0;
        if fh.0 == 0 {
            // Opened by the kernel itself (N2); the agent's handles start at 1.
            return self.fs.write_ino(
                ino.0,
                offset,
                append,
                data,
                timed(
                    t,
                    Box::new(move |r| match r {
                        Ok(n) => reply.written(n),
                        Err(e) => reply.error(errno(e)),
                    }),
                ),
            );
        }
        // The kernel appends at the size it has, which may be stale: see `open`.
        let r = if append {
            self.fs.append(fh.0, offset, data)
        } else {
            self.fs.write(fh.0, offset, data)
        };
        match r {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // Writes need no flush: ENOSYS makes the kernel stop sending FLUSH for the session
        // (`no_flush`). It still writes back dirty pages at close.
        let _t = self.meter.start(Op::Flush);
        reply.error(FuseErrno::ENOSYS);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let _t = self.meter.start(Op::Release);
        match is_host(fh.0) {
            true => self.out.release(fh.0),
            false => self.fs.release(fh.0),
        }
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _t = self.meter.start(Op::Fsync);
        match is_host(fh.0) {
            true => reply_empty(reply, self.out.fsync(fh.0)),
            false => reply.ok(),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let t = self.meter.start(Op::Opendir);
        if is_host(ino.0) {
            return match self.out.opendir(ino.0) {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
                Err(e) => reply.error(errno(e)),
            };
        }
        self.fs.opendir(
            ino.0,
            timed(
                t,
                Box::new(move |r| match r {
                    Ok(fh) => reply.opened(
                        FileHandle(fh),
                        FopenFlags::FOPEN_KEEP_CACHE | FopenFlags::FOPEN_CACHE_DIR,
                    ),
                    Err(e) => reply.error(errno(e)),
                }),
            ),
        );
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        let _t = self.meter.start(Op::Readdir);
        let items = match is_host(fh.0) {
            true => self.out.readdir(fh.0),
            false => self.fs.readdir(fh.0),
        };
        list(reply, items, offset);
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let _t = self.meter.start(Op::Readdirplus);
        let host = is_host(fh.0);
        let items = match host {
            true => self.out.readdir(fh.0),
            false => self.fs.readdir(fh.0),
        };
        let Some(items) = items else {
            return reply.error(FuseErrno::EBADF);
        };
        for (i, it) in items.iter().enumerate().skip(offset as usize) {
            // A client entry holds a lookup to give back if the kernel does not take it; an output
            // directory is the host's, not the client's (fuse-outputs O4).
            let (attr, held) = match host {
                true => (it.attr.clone(), false),
                false => match self.root_at(ino.0, OsStr::from_bytes(&it.name)) {
                    Some(a) => (a, false),
                    None => match self.fs.entry_now(ino.0, it) {
                        Some(a) => (a, true),
                        None => continue,
                    },
                },
            };
            let a = file_attr(&attr);
            if reply.add(
                a.ino,
                i as u64 + 1,
                OsStr::from_bytes(&it.name),
                &TTL,
                &a,
                Generation(0),
            ) {
                // No room: the kernel did not take it.
                if held && !matches!(&*it.name, b"." | b"..") {
                    self.fs.forget(attr.ino, 1);
                }
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let _t = self.meter.start(Op::Releasedir);
        match is_host(fh.0) {
            true => self.out.releasedir(fh.0),
            false => self.fs.releasedir(fh.0),
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        let _t = self.meter.start(Op::Statfs);
        // The space builds can write: staging's file system, or an output directory's.
        statfs(
            reply,
            self.out.disk_of(ino.0).unwrap_or(self.fs.staging_dir()),
        );
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let t = self.meter.start(Op::Create);
        if is_host(parent.0) {
            return match self
                .out
                .create(parent.0, name.as_bytes(), mode & !umask, flags)
            {
                Ok((a, fh)) => reply.created(
                    &TTL,
                    &file_attr(&a),
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::FOPEN_KEEP_CACHE,
                ),
                Err(e) => reply.error(errno(e)),
            };
        }
        self.fs.create(
            parent.0,
            name.as_bytes(),
            mode & !umask,
            timed(
                t,
                Box::new(move |r| match r {
                    Ok((a, fh)) => reply.created(
                        &TTL,
                        &file_attr(&a),
                        Generation(0),
                        FileHandle(fh),
                        FopenFlags::FOPEN_KEEP_CACHE,
                    ),
                    Err(e) => reply.error(errno(e)),
                }),
            ),
        );
    }
}

/// READDIR from a listing's snapshot.
fn list(mut reply: ReplyDirectory, items: Option<Arc<Vec<DirItem>>>, offset: u64) {
    let Some(items) = items else {
        return reply.error(FuseErrno::EBADF);
    };
    for (i, it) in items.iter().enumerate().skip(offset as usize) {
        let name = OsStr::from_bytes(&it.name);
        if reply.add(
            INodeNo(it.attr.ino),
            i as u64 + 1,
            file_type(it.attr.kind),
            name,
        ) {
            break;
        }
    }
    reply.ok();
}

/// STATFS of the file system holding `disk`.
fn statfs(reply: ReplyStatfs, disk: &Path) {
    let Some(st) = crate::platform::statvfs(disk) else {
        return reply.statfs(0, 0, 0, 0, 0, 4096, NAME_MAX as u32, 4096);
    };
    reply.statfs(
        st.blocks,
        st.bfree,
        st.bavail,
        st.files,
        st.ffree,
        st.bsize as u32,
        NAME_MAX as u32,
        st.frsize as u32,
    );
}

/// A reply callback that records its request's time when it is done with.
fn timed<T: 'static>(t: Timed, f: Done<T>) -> Done<T> {
    Box::new(move |r| {
        f(r);
        drop(t);
    })
}

fn empty(reply: ReplyEmpty, t: Timed) -> Done<()> {
    timed(
        t,
        Box::new(move |r| match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_lists_refused_options_and_capped_limits() {
        let granted = OPTIONS - InitFlags::FUSE_MAX_PAGES - InitFlags::FUSE_ASYNC_DIO;
        assert_eq!(
            skipped(
                OPTIONS,
                granted,
                &[("max_write", None), ("max_readahead", Some(131072))]
            ),
            [
                "FUSE_ASYNC_DIO",
                "FUSE_MAX_PAGES",
                "max_readahead (kernel limit 131072)"
            ]
        );
        assert!(skipped(OPTIONS, OPTIONS, &[("max_write", None)]).is_empty());
        // Where the kernel opens files itself, no ATOMIC_O_TRUNC, and none missed.
        assert!(!wanted(true).contains(InitFlags::FUSE_ATOMIC_O_TRUNC));
        assert_eq!(wanted(false), OPTIONS);
    }
}
