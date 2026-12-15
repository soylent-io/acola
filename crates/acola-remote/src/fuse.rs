//! The FUSE adapter (design.md D10): kernel requests onto [`Fs`], with replies deferred until
//! what they wait for has arrived.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use acola_proto::{Kind, NAME_MAX};
use fuser::{
    Errno as FuseErrno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::fs::{Attr, Done, Errno, Fs, SetAttrs};
use crate::meter::{Meter, Op, Timed};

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

pub struct Fuse {
    fs: Arc<Fs>,
    /// The options the kernel did not offer, for `--stats`.
    pub skipped: Arc<std::sync::Mutex<Vec<String>>>,
    /// Requests per opcode, for `--stats`.
    pub meter: Arc<Meter>,
    /// The kernel opens files itself: OPEN is answered ENOSYS (fuse-no-open N1).
    pub no_open: Arc<AtomicBool>,
}

impl Fuse {
    pub fn new(fs: Arc<Fs>) -> Fuse {
        Fuse {
            fs,
            skipped: Arc::default(),
            meter: Arc::default(),
            no_open: Arc::default(),
        }
    }
}

fn errno(e: Errno) -> FuseErrno {
    FuseErrno::from_i32(e)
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

/// The kernel's view: owned by the build's user, which is uid 0 in its namespace.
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
        uid: 0,
        gid: 0,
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
fn wanted(offered: InitFlags) -> InitFlags {
    if offered.contains(InitFlags::FUSE_NO_OPEN_SUPPORT) {
        OPTIONS - InitFlags::FUSE_ATOMIC_O_TRUNC
    } else {
        OPTIONS
    }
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
        let wanted = wanted(offered);
        let no_open = offered.contains(InitFlags::FUSE_NO_OPEN_SUPPORT);
        self.no_open.store(no_open, Ordering::Relaxed);
        self.fs.set_no_open(no_open);
        let mut ask = wanted & offered;
        if let Err(refused) = cfg.add_capabilities(ask) {
            ask -= refused;
            let _ = cfg.add_capabilities(ask);
        }
        let limits = [
            ("max_write", cfg.set_max_write(1 << 20).err()),
            ("max_readahead", cfg.set_max_readahead(1 << 20).err()),
        ];
        let _ = cfg.set_max_background(64);
        *self.skipped.lock().unwrap() = skipped(wanted, ask, &limits);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let t = self.meter.start(Op::Lookup);
        self.fs.lookup(
            parent.0,
            name.as_bytes(),
            timed(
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
            ),
        );
    }

    /// Also called for each node of a BATCH_FORGET.
    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.meter.count(Op::Forget);
        self.fs.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let _t = self.meter.start(Op::Getattr);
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
        _fh: Option<FileHandle>,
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
        match self.fs.readlink(ino.0) {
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
        self.fs.mkdir(
            parent.0,
            name.as_bytes(),
            mode & !umask,
            timed(t, Box::new(move |r| entry(reply, r))),
        );
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let t = self.meter.start(Op::Unlink);
        self.fs
            .unlink(parent.0, name.as_bytes(), false, empty(reply, t));
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let t = self.meter.start(Op::Rmdir);
        self.fs
            .unlink(parent.0, name.as_bytes(), true, empty(reply, t));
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
        if self.no_open.load(Ordering::Relaxed) {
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
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let t = self.meter.start(Op::Read);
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
        self.fs.release(fh.0);
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _t = self.meter.start(Op::Fsync);
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let t = self.meter.start(Op::Opendir);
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
        mut reply: ReplyDirectory,
    ) {
        let _t = self.meter.start(Op::Readdir);
        let Some(items) = self.fs.readdir(fh.0) else {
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

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let _t = self.meter.start(Op::Readdirplus);
        let Some(items) = self.fs.readdir(fh.0) else {
            return reply.error(FuseErrno::EBADF);
        };
        // The kernel takes a lookup of each entry but `.` and `..` (N6).
        let mut taken = Vec::new();
        for (i, it) in items.iter().enumerate().skip(offset as usize) {
            let Some(attr) = self.fs.entry_now(ino.0, it) else {
                continue;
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
                break;
            }
            if !matches!(&*it.name, b"." | b"..") {
                taken.push(attr.ino);
            }
        }
        self.fs.looked_up(&taken);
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
        self.fs.releasedir(fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let _t = self.meter.start(Op::Statfs);
        // The space builds can write: staging's file system.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let path = std::ffi::CString::new(self.fs.staging_dir().as_os_str().as_bytes())
            .unwrap_or_default();
        // SAFETY: a valid path and a zeroed buffer of the right type.
        if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
            return reply.statfs(0, 0, 0, 0, 0, 4096, NAME_MAX as u32, 4096);
        }
        reply.statfs(
            st.f_blocks,
            st.f_bfree,
            st.f_bavail,
            st.f_files,
            st.f_ffree,
            st.f_bsize as u32,
            NAME_MAX as u32,
            st.f_frsize as u32,
        );
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let t = self.meter.start(Op::Create);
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
        let no_open = InitFlags::FUSE_NO_OPEN_SUPPORT | OPTIONS;
        assert!(!wanted(no_open).contains(InitFlags::FUSE_ATOMIC_O_TRUNC));
        assert_eq!(wanted(OPTIONS), OPTIONS);
        let granted = wanted(no_open);
        assert!(skipped(wanted(no_open), granted, &[]).is_empty());
    }
}
