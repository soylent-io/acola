//! The FUSE adapter of the agent's union (change macos-overlay U1): kernel requests onto
//! [`Union`]. A request runs on the FUSE thread until it waits for the lower layer, then on the
//! executor's threads (union-async A1).

use std::future::Future;
use std::sync::{Arc, Mutex};

use super::*;
use crate::exec::Exec;
use crate::union::Union;

/// Threads that go on with requests once the lower layer answers; they only do host-side work.
const THREADS: usize = 4;

pub struct UnionFuse {
    u: Arc<Union>,
    exec: Exec,
    pub skipped: Arc<Mutex<Vec<String>>>,
    pub meter: Arc<Meter>,
}

impl UnionFuse {
    pub fn new(u: Arc<Union>) -> std::io::Result<UnionFuse> {
        Ok(UnionFuse {
            u,
            exec: Exec::new(THREADS, "acola-union")?,
            skipped: Arc::default(),
            meter: Arc::default(),
        })
    }

    /// Runs the request `f` with the union, timed as `op`.
    fn run<F: Future<Output = ()> + Send + 'static>(
        &self,
        op: Op,
        f: impl FnOnce(Arc<Union>) -> F,
    ) {
        let (fut, t) = (f(self.u.clone()), self.meter.start(op));
        self.exec.spawn(async move {
            let _t = t;
            fut.await
        });
    }
}

fn reply_open(reply: ReplyOpen, r: Result<u64, Errno>, flags: FopenFlags) {
    match r {
        Ok(fh) => reply.opened(FileHandle(fh), flags),
        Err(e) => reply.error(errno(e)),
    }
}

impl Counted for UnionFuse {
    fn counters(&self) -> (Arc<Mutex<Vec<String>>>, Arc<Meter>) {
        (self.skipped.clone(), self.meter.clone())
    }
}

impl Filesystem for UnionFuse {
    fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> std::io::Result<()> {
        // Listings carry no lookups here: READDIRPLUS is not asked for.
        *self.skipped.lock().unwrap() = negotiate(cfg, OPTIONS - InitFlags::FUSE_DO_READDIRPLUS);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Lookup, move |u| async move {
            let r = u.lookup(parent.0, &name).await;
            entry(reply, r.and_then(|a| a.ok_or(libc::ENOENT)))
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.meter.count(Op::Forget);
        self.u.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _t = self.meter.start(Op::Getattr);
        reply_attr(reply, self.u.getattr(ino.0, fh.map(|f| f.0)));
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
        let set = SetAttrs {
            mode,
            size,
            atime: time_or_now(atime),
            mtime: time_or_now(mtime),
        };
        self.run(Op::Setattr, move |u| async move {
            reply_attr(reply, u.setattr(ino.0, fh.map(|f| f.0), &set).await)
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let _t = self.meter.start(Op::Readlink);
        match self.u.readlink(ino.0) {
            Ok(t) => reply.data(&t),
            Err(e) => reply.error(errno(e)),
        }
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
        let name = name.as_bytes().to_vec();
        self.run(Op::Mkdir, move |u| async move {
            entry(reply, u.mkdir(parent.0, &name, mode & !umask).await)
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Unlink, move |u| async move {
            reply_empty(reply, u.unlink(parent.0, &name, false).await)
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Rmdir, move |u| async move {
            reply_empty(reply, u.unlink(parent.0, &name, true).await)
        });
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
        let name = link_name.as_bytes().to_vec();
        let target = target.as_os_str().as_bytes().to_vec();
        self.run(Op::Symlink, move |u| async move {
            entry(reply, u.symlink(parent.0, &name, &target).await)
        });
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
        let (name, newname) = (name.as_bytes().to_vec(), newname.as_bytes().to_vec());
        self.run(Op::Rename, move |u| async move {
            let r = u.rename(parent.0, &name, newparent.0, &newname, flags.bits());
            reply_empty(reply, r.await)
        });
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let newname = newname.as_bytes().to_vec();
        self.run(Op::Link, move |u| async move {
            entry(reply, u.link(ino.0, newparent.0, &newname).await)
        });
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        self.run(Op::Open, move |u| async move {
            let r = u.open(ino.0, flags.0).await;
            reply_open(reply, r, FopenFlags::FOPEN_KEEP_CACHE)
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        // Reads and writes of the upper layer wait for nothing: answered here.
        if let Some(r) = self.u.read_upper(fh.0, offset, size) {
            let _t = self.meter.start(Op::Read);
            return match r {
                Ok(b) => reply.data(&b),
                Err(e) => reply.error(errno(e)),
            };
        }
        self.run(Op::Read, move |u| async move {
            match u.read(fh.0, offset, size).await {
                Ok(b) => reply.data(&b),
                Err(e) => reply.error(errno(e)),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _t = self.meter.start(Op::Write);
        match self.u.write(fh.0, offset, data) {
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
        self.meter.count(Op::Flush);
        reply.ok();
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
        self.u.release(fh.0);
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
        reply_empty(reply, self.u.fsync(fh.0));
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.run(Op::Opendir, move |u| async move {
            reply_open(reply, u.opendir(ino.0).await, FopenFlags::empty())
        });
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
        list(reply, self.u.readdir(fh.0), offset);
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
        self.u.releasedir(fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let _t = self.meter.start(Op::Statfs);
        statfs(reply, self.u.disk());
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
        let name = name.as_bytes().to_vec();
        self.run(Op::Create, move |u| async move {
            match u.create(parent.0, &name, mode & !umask).await {
                Ok((a, fh)) => reply.created(
                    &TTL,
                    &file_attr(&a),
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::FOPEN_KEEP_CACHE,
                ),
                Err(e) => reply.error(errno(e)),
            }
        });
    }
}
