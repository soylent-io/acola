//! Output directories served from the host's disk by the agent's file system, where the host has
//! no kernel mount for them (change fuse-outputs O1, O3).
//!
//! Each output directory is `upper/<dir>` of the tree's host state. Its nodes have inode numbers
//! and handles with [`HOST`] set; they are opened beneath the directory with the client's
//! platform layer, which follows no symlink and crosses no mount, and nothing done to them
//! reaches the client.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use acola_local::platform::{self as p, Stat, rename_flags};
use acola_proto::Kind;

use crate::feed::{Feed, Writing};
use crate::fs::{Attr, DirItem, Errno, Ino, SetAttrs, io_errno as errno};
use crate::stream::Event;

/// The bit of inode numbers and handles that are this module's: `Fs` counts from 1.
pub const HOST: u64 = 1 << 62;

/// Path components below an output directory.
type Names = Vec<Box<[u8]>>;

/// A node's parent once its name is gone: only its open handles still reach it.
const GONE: Ino = 0;

pub fn is_host(n: u64) -> bool {
    n & HOST != 0
}

/// A tree path that may be an output directory: relative, each part a valid name.
pub fn valid(rel: &[u8]) -> bool {
    !rel.is_empty() && rel.split(|&b| b == b'/').all(p::valid_name)
}

struct Root {
    /// The directory's path in the tree, split at its last `/`.
    parent: Box<[u8]>,
    name: Box<[u8]>,
    ino: Ino,
    /// The host directory holding it, and the directory itself.
    above: OwnedFd,
    dir: OwnedFd,
    mount: u64,
    path: PathBuf,
}

struct Node {
    root: usize,
    /// [`GONE`] once unlinked or replaced; for a root, its own inode.
    parent: Ino,
    name: Box<[u8]>,
}

/// A handle open for writing: its node, and the feed's note of it.
pub(crate) type Write = (Ino, Option<Writing>);

#[derive(Default)]
struct State {
    nodes: HashMap<Ino, Node>,
    names: HashMap<(Ino, Box<[u8]>), Ino>,
    next: u64,
    /// Each with its node when it is open for writing.
    files: HashMap<u64, (Arc<File>, Option<Write>)>,
    dirs: HashMap<u64, Arc<Vec<DirItem>>>,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next += 1;
        HOST | self.next
    }

    /// The node named `name` in `parent`, made on first sight.
    fn node(&mut self, root: usize, parent: Ino, name: &[u8]) -> Ino {
        if let Some(&ino) = self.names.get(&(parent, name.into())) {
            return ino;
        }
        let ino = self.id();
        let name: Box<[u8]> = name.into();
        self.names.insert((parent, name.clone()), ino);
        self.nodes.insert(ino, Node { root, parent, name });
        ino
    }

    /// Detaches what `name` in `parent` named.
    fn drop_name(&mut self, parent: Ino, name: &[u8]) {
        if let Some(ino) = self.names.remove(&(parent, name.into()))
            && let Some(n) = self.nodes.get_mut(&ino)
        {
            n.parent = GONE;
        }
    }
}

/// The output directories this session serves.
#[derive(Default)]
pub struct OutDirs {
    roots: Vec<Root>,
    state: Mutex<State>,
    /// Told of files closed or moved into place.
    feed: Arc<Feed>,
}

/// Whether OPEN's `flags` let the file change.
pub(crate) fn writes(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0
}

/// Attributes as the build sees them; the platform layer keeps no access time.
pub(crate) fn attr(ino: Ino, st: &Stat) -> Attr {
    Attr {
        ino,
        kind: st.kind,
        mode: st.mode,
        size: st.size,
        atime: st.mtime,
        mtime: st.mtime,
        ctime: st.ctime,
        nlink: st.nlink,
    }
}

/// Opens `name` in `dir` without following a symlink, with OPEN's or CREATE's flags.
pub(crate) fn open_at(dir: BorrowedFd, name: &[u8], flags: i32, mode: u32) -> Result<File, Errno> {
    if !p::valid_name(name) {
        return Err(libc::EINVAL);
    }
    let c = std::ffi::CString::new(name).map_err(|_| libc::EINVAL)?;
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: a valid descriptor and a NUL-terminated name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(errno(io::Error::last_os_error()));
    }
    // SAFETY: a descriptor just opened and owned by nobody else.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

impl OutDirs {
    /// Serves each of `dirs` (tree paths, [`valid`]) from `upper/<dir>`, made if missing, and
    /// tells `feed` of the build's files there.
    pub fn new(upper: &Path, dirs: &[Vec<u8>], feed: Arc<Feed>) -> io::Result<OutDirs> {
        let mut out = OutDirs {
            feed,
            ..OutDirs::default()
        };
        for rel in dirs.iter().filter(|r| valid(r)) {
            let path = upper.join(std::ffi::OsStr::from_bytes(rel));
            std::fs::create_dir_all(&path)?;
            let dir = p::open_root(&path)?;
            let above = p::open_root(path.parent().unwrap())?;
            let mount = p::fstat(dir.as_fd())?.mount;
            let (parent, name) = match rel.iter().rposition(|&b| b == b'/') {
                Some(i) => (&rel[..i], &rel[i + 1..]),
                None => (&rel[..0], &rel[..]),
            };
            let root = out.roots.len();
            let mut st = out.state.lock().unwrap();
            let ino = st.id();
            st.nodes.insert(
                ino,
                Node {
                    root,
                    parent: ino,
                    name: name.into(),
                },
            );
            drop(st);
            out.roots.push(Root {
                parent: parent.into(),
                name: name.into(),
                ino,
                above,
                dir,
                mount,
                path,
            });
        }
        Ok(out)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Whether `name` may name an output directory: worth finding its parent's path.
    pub fn maybe_root(&self, name: &[u8]) -> bool {
        self.roots.iter().any(|r| *r.name == *name)
    }

    /// The output directory named `name` in the tree directory `parent`, if one is.
    pub fn root(&self, parent: &[u8], name: &[u8]) -> Option<Attr> {
        let r = self
            .roots
            .iter()
            .find(|r| *r.parent == *parent && *r.name == *name)?;
        p::fstat(r.dir.as_fd()).ok().map(|st| attr(r.ino, &st))
    }

    /// The node's root and its path below it; ENOENT once its name is gone.
    fn locate(&self, ino: Ino) -> Result<(usize, Names), Errno> {
        let st = self.lock();
        let mut path = Vec::new();
        let mut cur = ino;
        loop {
            let n = st.nodes.get(&cur).ok_or(libc::ESTALE)?;
            if n.parent == cur {
                path.reverse();
                return Ok((n.root, path));
            }
            if n.parent == GONE {
                return Err(libc::ENOENT);
            }
            path.push(n.name.clone());
            cur = n.parent;
        }
    }

    /// The directory at `path` below root `root`.
    fn open_dir(&self, root: usize, path: &[Box<[u8]>]) -> Result<OwnedFd, Errno> {
        let r = &self.roots[root];
        let names: Vec<&[u8]> = path.iter().map(|n| &**n).collect();
        let (fd, _) = p::open_beneath(r.dir.as_fd(), r.mount, &names).map_err(errno)?;
        Ok(fd)
    }

    /// A directory node, opened, with its root.
    fn dir_of(&self, ino: Ino) -> Result<(usize, OwnedFd), Errno> {
        let (root, path) = self.locate(ino)?;
        Ok((root, self.open_dir(root, &path)?))
    }

    /// The node's root, the directory holding it and its name there: for a root, the host
    /// directory above it.
    fn place(&self, ino: Ino) -> Result<(usize, OwnedFd, Box<[u8]>), Errno> {
        let (root, mut path) = self.locate(ino)?;
        match path.pop() {
            Some(name) => Ok((root, self.open_dir(root, &path)?, name)),
            None => {
                let r = &self.roots[root];
                Ok((root, r.above.try_clone().map_err(errno)?, r.name.clone()))
            }
        }
    }

    pub fn getattr(&self, ino: Ino, fh: Option<u64>) -> Result<Attr, Errno> {
        let st = match fh.and_then(|fh| self.file(fh)) {
            Some(f) => p::fstat(f.as_fd()),
            None => {
                let (_, dir, name) = self.place(ino)?;
                p::stat_at(dir.as_fd(), &name)
            }
        };
        Ok(attr(ino, &st.map_err(errno)?))
    }

    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        let (root, dir) = self.dir_of(parent)?;
        match p::stat_at(dir.as_fd(), name) {
            Ok(st) => Ok(Some(attr(self.lock().node(root, parent, name), &st))),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
            Err(e) => Err(errno(e)),
        }
    }

    /// Stats `name` in `parent` after an operation made it.
    fn made(&self, root: usize, parent: Ino, dir: &OwnedFd, name: &[u8]) -> Result<Attr, Errno> {
        let st = p::stat_at(dir.as_fd(), name).map_err(errno)?;
        Ok(attr(self.lock().node(root, parent, name), &st))
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        let (_, dir, name) = self.place(ino)?;
        p::read_link_at(dir.as_fd(), &name).map_err(errno)
    }

    pub fn mkdir(&self, parent: Ino, name: &[u8], mode: u32) -> Result<Attr, Errno> {
        let (root, dir) = self.dir_of(parent)?;
        p::mkdir_at(dir.as_fd(), name, mode).map_err(errno)?;
        self.made(root, parent, &dir, name)
    }

    pub fn symlink(&self, parent: Ino, name: &[u8], target: &[u8]) -> Result<Attr, Errno> {
        let (root, dir) = self.dir_of(parent)?;
        p::symlink_at(target, dir.as_fd(), name).map_err(errno)?;
        self.made(root, parent, &dir, name)
    }

    pub fn create(
        &self,
        parent: Ino,
        name: &[u8],
        mode: u32,
        flags: i32,
    ) -> Result<(Attr, u64), Errno> {
        let (root, dir) = self.dir_of(parent)?;
        let flags = libc::O_CREAT | libc::O_RDWR | (flags & (libc::O_EXCL | libc::O_TRUNC));
        let f = open_at(dir.as_fd(), name, flags, mode)?;
        let st = p::fstat(f.as_fd()).map_err(errno)?;
        let a = attr(self.lock().node(root, parent, name), &st);
        let fh = self.keep(f, Some(a.ino));
        Ok((a, fh))
    }

    pub fn unlink(&self, parent: Ino, name: &[u8], is_dir: bool) -> Result<(), Errno> {
        let (_, dir) = self.dir_of(parent)?;
        p::unlink_at(dir.as_fd(), name, is_dir).map_err(errno)?;
        self.lock().drop_name(parent, name);
        Ok(())
    }

    /// A rename within one output directory; across directories, `EXDEV` as across mounts.
    /// No `RENAME_EXCHANGE`: its two names would swap nodes.
    pub fn rename(
        &self,
        parent: Ino,
        name: &[u8],
        to_parent: Ino,
        to_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        if flags & !rename_flags::NOREPLACE != 0 {
            return Err(libc::EINVAL);
        }
        let (root, from) = self.dir_of(parent)?;
        let (to_root, to) = self.dir_of(to_parent)?;
        if root != to_root {
            return Err(libc::EXDEV);
        }
        p::rename_at(from.as_fd(), name, to.as_fd(), to_name, flags).map_err(errno)?;
        let mut st = self.lock();
        st.drop_name(to_parent, to_name);
        if let Some(ino) = st.names.remove(&(parent, name.into())) {
            let to_name: Box<[u8]> = to_name.into();
            st.names.insert((to_parent, to_name.clone()), ino);
            if let Some(n) = st.nodes.get_mut(&ino) {
                n.parent = to_parent;
                n.name = to_name;
            }
        }
        drop(st);
        // Gone again already: nothing to tell.
        if let Ok(a) = self.made(root, to_parent, &to, to_name) {
            self.tell(a.ino, a.kind);
        }
        Ok(())
    }

    pub fn link(&self, ino: Ino, to_parent: Ino, to_name: &[u8]) -> Result<Attr, Errno> {
        let (root, from, name) = self.place(ino)?;
        let (to_root, to) = self.dir_of(to_parent)?;
        if root != to_root {
            return Err(libc::EXDEV);
        }
        p::link_at(from.as_fd(), &name, to.as_fd(), to_name).map_err(errno)?;
        let a = self.made(root, to_parent, &to, to_name)?;
        if let (Some(from), Some(to)) = (self.rel(ino), self.rel(a.ino)) {
            self.feed.linked(from, to);
        }
        self.tell(a.ino, a.kind);
        Ok(a)
    }

    /// A handle; `writing` is its node when it is open for writing.
    fn keep(&self, f: File, writing: Option<Ino>) -> u64 {
        let writing = writing.map(|ino| (ino, self.feed.writing(&f)));
        let mut st = self.lock();
        let fh = st.id();
        st.files.insert(fh, (Arc::new(f), writing));
        fh
    }

    /// The node's path from the tree's root, unless its name is gone.
    fn rel(&self, ino: Ino) -> Option<Vec<u8>> {
        let (root, path) = self.locate(ino).ok()?;
        let r = &self.roots[root];
        let names: Vec<&[u8]> = [&*r.parent, &*r.name]
            .into_iter()
            .filter(|n| !n.is_empty())
            .chain(path.iter().map(|n| &**n))
            .collect();
        Some(names.join(&b'/'))
    }

    /// Tells the feed that the node `ino` is whole at its path.
    fn tell(&self, ino: Ino, kind: Kind) {
        if let Some(rel) = self.rel(ino) {
            self.feed.push(Event::at(kind, rel));
        }
    }

    fn file(&self, fh: u64) -> Option<Arc<File>> {
        self.lock().files.get(&fh).map(|(f, _)| f.clone())
    }

    /// Opens a file node. Appends need no `O_APPEND`: the kernel sends their offsets.
    fn open_file(&self, ino: Ino, flags: i32) -> Result<File, Errno> {
        let (_, dir, name) = self.place(ino)?;
        open_at(
            dir.as_fd(),
            &name,
            flags & (libc::O_ACCMODE | libc::O_TRUNC),
            0,
        )
    }

    pub fn open(&self, ino: Ino, flags: i32) -> Result<u64, Errno> {
        let f = self.open_file(ino, flags)?;
        Ok(self.keep(f, writes(flags).then_some(ino)))
    }

    /// The handle's file, or the node opened for this one request (handle 0, fuse-no-open N2).
    fn handle(&self, ino: Ino, fh: u64, flags: i32) -> Result<Arc<File>, Errno> {
        match self.file(fh) {
            Some(f) => Ok(f),
            None => Ok(Arc::new(self.open_file(ino, flags)?)),
        }
    }

    pub fn read(&self, ino: Ino, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let f = self.handle(ino, fh, libc::O_RDONLY)?;
        let mut buf = vec![0u8; size as usize];
        let n = crate::fs::read_at(&f, &mut buf, offset).map_err(errno)?;
        buf.truncate(n);
        Ok(buf)
    }

    pub fn write(&self, ino: Ino, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        let f = self.handle(ino, fh, libc::O_WRONLY)?;
        std::os::unix::fs::FileExt::write_all_at(&*f, data, offset).map_err(errno)?;
        Ok(data.len() as u32)
    }

    pub fn release(&self, fh: u64) {
        let closed = self.lock().files.remove(&fh);
        if let Some((f, Some((ino, writing)))) = closed {
            drop((f, writing));
            self.tell(ino, Kind::File);
        }
    }

    pub fn fsync(&self, fh: u64) -> Result<(), Errno> {
        match self.file(fh) {
            Some(f) => f.sync_all().map_err(errno),
            None => Ok(()),
        }
    }

    pub fn setattr(&self, ino: Ino, fh: Option<u64>, set: &SetAttrs) -> Result<Attr, Errno> {
        if let Some(size) = set.size {
            let f = self.handle(ino, fh.unwrap_or(0), libc::O_WRONLY)?;
            f.set_len(size).map_err(errno)?;
        }
        let times = set.atime.is_some() || set.mtime.is_some();
        if set.mode.is_some() || times {
            let (_, dir, name) = self.place(ino)?;
            if let Some(mode) = set.mode {
                p::set_mode_at(dir.as_fd(), &name, mode & 0o7777).map_err(errno)?;
            }
            if times {
                p::set_times_at(dir.as_fd(), &name, set.atime, set.mtime).map_err(errno)?;
            }
        }
        self.getattr(ino, fh)
    }

    /// Lists a directory node with each entry's attributes.
    pub fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let (root, dir) = self.dir_of(ino)?;
        let own = attr(ino, &p::fstat(dir.as_fd()).map_err(errno)?);
        let entries = p::list_portable(dir.as_fd(), self.roots[root].mount).map_err(errno)?;
        let mut st = self.lock();
        let mut items = Vec::with_capacity(entries.len() + 2);
        for name in [&b"."[..], b".."] {
            items.push(DirItem {
                name: name.into(),
                attr: own.clone(),
            });
        }
        for e in entries {
            let attr = attr(st.node(root, ino, &e.name), &e.stat);
            items.push(DirItem {
                name: e.name.into(),
                attr,
            });
        }
        let fh = st.id();
        st.dirs.insert(fh, Arc::new(items));
        Ok(fh)
    }

    pub fn readdir(&self, fh: u64) -> Option<Arc<Vec<DirItem>>> {
        self.lock().dirs.get(&fh).cloned()
    }

    pub fn releasedir(&self, fh: u64) {
        self.lock().dirs.remove(&fh);
    }

    /// The host directory of the node's output directory, for STATFS.
    pub fn disk_of(&self, ino: Ino) -> Option<&Path> {
        let root = self.lock().nodes.get(&ino)?.root;
        Some(&self.roots[root].path)
    }
}

#[cfg(test)]
mod tests;
