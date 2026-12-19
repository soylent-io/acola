//! The FUSE adapter of the agent's union (change macos-overlay U1): kernel requests onto
//! [`Union`], each answered on a worker thread, since one may wait for the lower layer's
//! content.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};

use super::*;
use crate::union::Union;

/// Requests answered at once.
const WORKERS: usize = 16;

type Job = Box<dyn FnOnce() + Send>;

pub struct UnionFuse {
    u: Arc<Union>,
    jobs: Sender<Job>,
    pub skipped: Arc<Mutex<Vec<String>>>,
    pub meter: Arc<Meter>,
}

impl UnionFuse {
    pub fn new(u: Arc<Union>) -> std::io::Result<UnionFuse> {
        let (jobs, rx) = channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..WORKERS {
            let rx = rx.clone();
            std::thread::Builder::new()
                .name(format!("acola-union-{i}"))
                .spawn(move || {
                    loop {
                        let job = rx.lock().unwrap().recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => return,
                        }
                    }
                })?;
        }
        Ok(UnionFuse {
            u,
            jobs,
            skipped: Arc::default(),
            meter: Arc::default(),
        })
    }

    /// Runs `f` on a worker with the union, timed as `op`.
    fn run(&self, op: Op, f: impl FnOnce(&Union) + Send + 'static) {
        let (u, t) = (self.u.clone(), self.meter.start(op));
        let _ = self.jobs.send(Box::new(move || {
            f(&u);
            drop(t);
        }));
    }
}

fn reply_entry(reply: ReplyEntry, r: Result<Option<Attr>, Errno>) {
    match r {
        Ok(Some(a)) => reply.entry(&TTL, &file_attr(&a), Generation(0)),
        Ok(None) => reply.error(FuseErrno::ENOENT),
        Err(e) => reply.error(errno(e)),
    }
}

fn reply_open(reply: ReplyOpen, r: Result<u64, Errno>, flags: FopenFlags) {
    match r {
        Ok(fh) => reply.opened(FileHandle(fh), flags),
        Err(e) => reply.error(errno(e)),
    }
}

impl Filesystem for UnionFuse {
    fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> std::io::Result<()> {
        // Listings carry no lookups here: READDIRPLUS is not asked for.
        let wanted = OPTIONS - InitFlags::FUSE_DO_READDIRPLUS;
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
        *self.skipped.lock().unwrap() = skipped(wanted, ask, &limits);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Lookup, move |u| {
            reply_entry(reply, u.lookup(parent.0, &name))
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.meter.count(Op::Forget);
        self.u.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        self.run(Op::Getattr, move |u| {
            reply_attr(reply, u.getattr(ino.0, fh.map(|f| f.0)))
        });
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
        self.run(Op::Setattr, move |u| {
            reply_attr(reply, u.setattr(ino.0, fh.map(|f| f.0), &set))
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        self.run(Op::Readlink, move |u| match u.readlink(ino.0) {
            Ok(t) => reply.data(&t),
            Err(e) => reply.error(errno(e)),
        });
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
        self.run(Op::Mkdir, move |u| {
            entry(reply, u.mkdir(parent.0, &name, mode & !umask))
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Unlink, move |u| {
            reply_empty(reply, u.unlink(parent.0, &name, false))
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Rmdir, move |u| {
            reply_empty(reply, u.unlink(parent.0, &name, true))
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
        self.run(Op::Symlink, move |u| {
            entry(reply, u.symlink(parent.0, &name, &target))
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
        self.run(Op::Rename, move |u| {
            let r = u.rename(parent.0, &name, newparent.0, &newname, flags.bits());
            reply_empty(reply, r)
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
        self.run(Op::Link, move |u| {
            entry(reply, u.link(ino.0, newparent.0, &newname))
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
        self.run(Op::Open, move |u| {
            reply_open(reply, u.open(ino.0, flags.0), FopenFlags::FOPEN_KEEP_CACHE)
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
        self.run(Op::Read, move |u| match u.read(fh.0, offset, size) {
            Ok(b) => reply.data(&b),
            Err(e) => reply.error(errno(e)),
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
        let data = data.to_vec();
        self.run(Op::Write, move |u| match u.write(fh.0, offset, &data) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(errno(e)),
        });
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
        self.run(Op::Fsync, move |u| reply_empty(reply, u.fsync(fh.0)));
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.run(Op::Opendir, move |u| {
            reply_open(reply, u.opendir(ino.0), FopenFlags::empty())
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
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let name = name.as_bytes().to_vec();
        self.run(Op::Create, move |u| {
            match u.create(parent.0, &name, mode & !umask, flags) {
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
