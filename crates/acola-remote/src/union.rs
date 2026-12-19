//! The overlay mode's union served by the agent where the host has no union mount for a user
//! (change macos-overlay U1–U6): the client's tree as `Fs` serves it is the lower layer, never
//! written; `upper/` on the host's disk is the upper layer, in overlayfs's layout with whiteouts
//! and opacity as extended attributes, so the mode's copy-back reads it as it reads overlayfs's.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use acola_local::platform::{self as p, Stat, rename_flags};
use acola_proto::Kind;

use crate::fs::{Attr, DirItem, Done, Errno, Fs, Ino, SetAttrs, io_errno as errno};
use crate::xattr;

/// Nodes from the root down, each with its name.
type Branch = Vec<(Ino, Box<[u8]>)>;

/// The root's inode number, FUSE's and `Fs`'s.
pub const ROOT: Ino = crate::fs::ROOT;
/// A node's parent once its name is gone: only open handles still reach it.
const GONE: Ino = 0;
/// Bytes read from the lower layer at a time in a copy-up.
const CHUNK: u32 = 1 << 20;
/// Names of the union's own temporary files, never listed.
const TEMP: &[u8] = b".acola-union-";

/// The lower layer: `Fs`, or a fake in tests.
pub trait Lower: Send + Sync {
    /// LOOKUP: a node found holds one lookup until [`Lower::forget`].
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno>;
    fn forget(&self, ino: Ino, n: u64);
    fn getattr(&self, ino: Ino) -> Result<Attr, Errno>;
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno>;
    /// A directory's entries, without `.` and `..`.
    fn list(&self, ino: Ino) -> Result<Vec<DirItem>, Errno>;
    fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>, Errno>;
}

/// Waits for `Fs`'s answer; one dropped unanswered (the session ends) is `EIO`.
fn wait<T: Send + 'static>(f: impl FnOnce(Done<T>)) -> Result<T, Errno> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    f(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    rx.recv().unwrap_or(Err(libc::EIO))
}

impl Lower for Fs {
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        wait(|d| Fs::lookup(self, parent, name, d))
    }

    fn forget(&self, ino: Ino, n: u64) {
        Fs::forget(self, ino, n)
    }

    fn getattr(&self, ino: Ino) -> Result<Attr, Errno> {
        Fs::getattr(self, ino)
    }

    fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        Fs::readlink(self, ino)
    }

    fn list(&self, ino: Ino) -> Result<Vec<DirItem>, Errno> {
        let fh = wait(|d| Fs::opendir(self, ino, d))?;
        let items = Fs::readdir(self, fh);
        Fs::releasedir(self, fh);
        let items = items.ok_or(libc::EBADF)?;
        Ok(items
            .iter()
            .filter(|i| !matches!(&*i.name, b"." | b".."))
            .cloned()
            .collect())
    }

    fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        wait(|d| Fs::read(self, ino, offset, size, d))
    }
}

/// A lookup of the lower layer, given back when dropped.
struct Held<'a> {
    lower: &'a dyn Lower,
    attr: Attr,
}

impl Held<'_> {
    /// The lookup, now the caller's to give back.
    fn keep(self) -> Ino {
        let ino = self.attr.ino;
        std::mem::forget(self);
        ino
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.lower.forget(self.attr.ino, 1);
    }
}

/// A name in an upper directory.
enum Up {
    Missing,
    Whiteout,
    Entry(Stat),
}

/// A name in the union, as both layers have it.
struct Probe<'a> {
    /// The parent's upper directory, if it has one.
    dir: Option<OwnedFd>,
    up: Up,
    /// The upper entry is an opaque directory.
    up_opaque: bool,
    /// The lower layer's entry, unless the parent's upper directory is opaque; also under a
    /// whiteout.
    lower: Option<Held<'a>>,
}

impl Probe<'_> {
    /// What the build sees at the name.
    fn kind(&self) -> Option<Kind> {
        match &self.up {
            Up::Entry(st) => Some(st.kind),
            Up::Whiteout => None,
            Up::Missing => self.lower.as_ref().map(|h| h.attr.kind),
        }
    }

    /// A directory whose lower entries show: renaming it would need overlayfs's `redirect_dir`.
    fn merged_dir(&self) -> bool {
        let lower_dir = self
            .lower
            .as_ref()
            .is_some_and(|l| l.attr.kind == Kind::Dir);
        lower_dir
            && match &self.up {
                Up::Entry(st) => st.kind == Kind::Dir && !self.up_opaque,
                Up::Whiteout => false,
                Up::Missing => true,
            }
    }
}

struct Node {
    /// [`GONE`] once unlinked or replaced; the root is its own parent.
    parent: Ino,
    name: Box<[u8]>,
    /// The lower layer's node at the same path, and the lookups of it the union holds.
    lower: Option<Ino>,
    lower_refs: u64,
    /// The kernel's lookups.
    nlookup: u64,
}

enum Handle {
    Upper(Arc<File>),
    Lower(Ino),
}

#[derive(Default)]
struct State {
    nodes: HashMap<Ino, Node>,
    names: HashMap<(Ino, Box<[u8]>), Ino>,
    next: u64,
    files: HashMap<u64, Arc<Handle>>,
    dirs: HashMap<u64, Arc<Vec<DirItem>>>,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The node named `name` in `parent`, made on first sight.
    fn node(&mut self, parent: Ino, name: &[u8]) -> Ino {
        if let Some(&ino) = self.names.get(&(parent, name.into())) {
            return ino;
        }
        let ino = self.id();
        let name: Box<[u8]> = name.into();
        self.names.insert((parent, name.clone()), ino);
        self.nodes.insert(
            ino,
            Node {
                parent,
                name,
                lower: None,
                lower_refs: 0,
                nlookup: 0,
            },
        );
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

/// The union of one session.
pub struct Union {
    lower: Arc<dyn Lower>,
    upper: OwnedFd,
    mount: u64,
    path: PathBuf,
    state: Mutex<State>,
    /// One copy-up at a time: two of one file would each rename their copy over the other's.
    copying: Mutex<()>,
}

/// Attributes as the build sees them; the platform layer keeps no access time.
fn attr(ino: Ino, st: &Stat) -> Attr {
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

/// Opens `name` in `dir` without following a symlink.
fn open_at(dir: BorrowedFd, name: &[u8], flags: i32, mode: u32) -> Result<File, Errno> {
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

/// Whether the directory `name` in `dir` (or `dir` itself, for an empty name) is opaque.
fn opaque_at(dir: &OwnedFd, name: &[u8]) -> bool {
    let v = match name {
        b"" => xattr::get(dir.as_fd(), xattr::OPAQUE),
        name => match open_at(dir.as_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Ok(d) => xattr::get(d.as_fd(), xattr::OPAQUE),
            Err(_) => return false,
        },
    };
    matches!(v, Ok(Some(v)) if v == b"y")
}

/// Whether `name` in `dir`, an empty regular file, is a whiteout.
fn is_whiteout(dir: BorrowedFd, name: &[u8]) -> bool {
    open_at(dir, name, libc::O_RDONLY, 0)
        .is_ok_and(|f| matches!(xattr::get(f.as_fd(), xattr::WHITEOUT), Ok(Some(_))))
}

fn up_at(dir: &OwnedFd, name: &[u8]) -> Result<Up, Errno> {
    match p::stat_at(dir.as_fd(), name) {
        Ok(st) if st.kind == Kind::File && st.size == 0 && is_whiteout(dir.as_fd(), name) => {
            Ok(Up::Whiteout)
        }
        Ok(st) => Ok(Up::Entry(st)),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(Up::Missing),
        Err(e) => Err(errno(e)),
    }
}

/// A fresh name for a temporary file of the union.
fn temp_name() -> Vec<u8> {
    let mut r = [0u8; 8];
    crate::staging::random(&mut r);
    [TEMP, acola_proto::hex(&r).as_bytes()].concat()
}

/// Puts a whiteout at `name` in `dir`, whole or not at all.
fn put_whiteout(dir: &OwnedFd, name: &[u8]) -> Result<(), Errno> {
    let tmp = temp_name();
    let made = (|| {
        let f = open_at(
            dir.as_fd(),
            &tmp,
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )?;
        xattr::set(f.as_fd(), xattr::WHITEOUT, b"y").map_err(errno)?;
        p::rename_at(dir.as_fd(), &tmp, dir.as_fd(), name, 0).map_err(errno)
    })();
    if made.is_err() {
        let _ = p::unlink_at(dir.as_fd(), &tmp, false);
    }
    made
}

/// Removes every whiteout in the upper directory `dir`; ENOTEMPTY if it holds anything else.
fn clear_dir(dir: &OwnedFd, mount: u64) -> Result<Vec<Vec<u8>>, Errno> {
    let mut gone = Vec::new();
    for e in p::list_portable(dir.as_fd(), mount).map_err(errno)? {
        let wh = e.stat.kind == Kind::File && e.stat.size == 0 && is_whiteout(dir.as_fd(), &e.name);
        if !wh {
            return Err(libc::ENOTEMPTY);
        }
        gone.push(e.name);
    }
    Ok(gone)
}

impl Union {
    /// The union of `lower` and the upper directory `upper`.
    pub fn new(lower: Arc<dyn Lower>, upper: &Path) -> io::Result<Union> {
        std::fs::create_dir_all(upper)?;
        let dir = p::open_root(upper)?;
        let mount = p::fstat(dir.as_fd())?.mount;
        let mut st = State {
            next: ROOT,
            ..State::default()
        };
        st.nodes.insert(
            ROOT,
            Node {
                parent: ROOT,
                name: Box::default(),
                lower: Some(crate::fs::ROOT),
                lower_refs: 0,
                nlookup: 1,
            },
        );
        Ok(Union {
            lower,
            upper: dir,
            mount,
            path: upper.to_path_buf(),
            state: Mutex::new(st),
            copying: Mutex::new(()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The nodes from the root down to `ino`, each with its name; ENOENT once a name is gone.
    fn path(&self, ino: Ino) -> Result<Branch, Errno> {
        let st = self.lock();
        let mut path = Vec::new();
        let mut cur = ino;
        while cur != ROOT {
            let n = st.nodes.get(&cur).ok_or(libc::ESTALE)?;
            if n.parent == GONE {
                return Err(libc::ENOENT);
            }
            path.push((cur, n.name.clone()));
            cur = n.parent;
        }
        path.reverse();
        Ok(path)
    }

    /// The upper directory at `path`; none where the upper layer has no directory there.
    fn upper_dir(&self, path: &[(Ino, Box<[u8]>)]) -> Result<Option<OwnedFd>, Errno> {
        let names: Vec<&[u8]> = path.iter().map(|(_, n)| &**n).collect();
        if names.is_empty() {
            return self.upper.try_clone().map(Some).map_err(errno);
        }
        match p::open_beneath(self.upper.as_fd(), self.mount, &names) {
            Ok((fd, _)) => Ok(Some(fd)),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(None),
            Err(e) => Err(errno(e)),
        }
    }

    /// The upper directory of a directory node, made by a copy-up if missing.
    fn dir_of(&self, ino: Ino) -> Result<OwnedFd, Errno> {
        self.copy_up(ino)?;
        self.upper_dir(&self.path(ino)?)?.ok_or(libc::ENOENT)
    }

    fn lower_of(&self, ino: Ino) -> Option<Ino> {
        self.lock().nodes.get(&ino).and_then(|n| n.lower)
    }

    /// `name` in the directory node `parent`, in both layers.
    fn probe(&self, parent: Ino, name: &[u8]) -> Result<Probe<'_>, Errno> {
        let dir = self.upper_dir(&self.path(parent)?)?;
        let up = match &dir {
            Some(d) => up_at(d, name)?,
            None => Up::Missing,
        };
        let up_opaque = match (&dir, &up) {
            (Some(d), Up::Entry(st)) if st.kind == Kind::Dir => opaque_at(d, name),
            _ => false,
        };
        let hidden = dir.as_ref().is_some_and(|d| opaque_at(d, b""));
        let lower = match self.lower_of(parent).filter(|_| !hidden) {
            Some(l) => self.lower.lookup(l, name)?.map(|attr| Held {
                lower: &*self.lower,
                attr,
            }),
            None => None,
        };
        Ok(Probe {
            dir,
            up,
            up_opaque,
            lower,
        })
    }

    /// The node `name` in `parent` after the kernel learned of it, with `lower` held for it.
    fn learned(&self, parent: Ino, name: &[u8], lower: Option<Ino>) -> Ino {
        let mut old = None;
        let ino = {
            let mut st = self.lock();
            let ino = st.node(parent, name);
            let n = st.nodes.get_mut(&ino).unwrap();
            n.nlookup += 1;
            if let Some(l) = lower {
                if n.lower == Some(l) {
                    n.lower_refs += 1;
                } else {
                    old = n.lower.zip(Some(n.lower_refs));
                    (n.lower, n.lower_refs) = (Some(l), 1);
                }
            }
            ino
        };
        if let Some((l, refs)) = old.filter(|(_, r)| *r > 0) {
            self.lower.forget(l, refs);
        }
        ino
    }

    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        let pr = self.probe(parent, name)?;
        match pr.up {
            Up::Whiteout => Ok(None),
            Up::Missing => {
                let Some(l) = pr.lower else {
                    return Ok(None);
                };
                let a = l.attr.clone();
                let ino = self.learned(parent, name, Some(l.keep()));
                Ok(Some(Attr { ino, ..a }))
            }
            Up::Entry(st) => {
                // A directory in both layers is merged: its lower entries are listed through
                // the lower node it keeps.
                let merged = st.kind == Kind::Dir && !pr.up_opaque;
                let l = pr
                    .lower
                    .filter(|l| merged && l.attr.kind == Kind::Dir)
                    .map(Held::keep);
                Ok(Some(attr(self.learned(parent, name, l), &st)))
            }
        }
    }

    /// The kernel dropped `n` lookups of `ino`.
    pub fn forget(&self, ino: Ino, n: u64) {
        let held = {
            let mut st = self.lock();
            let Some(node) = st.nodes.get_mut(&ino).filter(|_| ino != ROOT) else {
                return;
            };
            node.nlookup = node.nlookup.saturating_sub(n);
            if node.nlookup > 0 || node.lower_refs == 0 {
                return;
            }
            let refs = std::mem::take(&mut node.lower_refs);
            node.lower.take().map(|l| (l, refs))
        };
        if let Some((l, refs)) = held {
            self.lower.forget(l, refs);
        }
    }

    /// Where the node is now: its upper entry, its lower node, or neither.
    fn at(&self, ino: Ino) -> Result<Result<Stat, Option<Ino>>, Errno> {
        if ino == ROOT {
            return p::fstat(self.upper.as_fd()).map(Ok).map_err(errno);
        }
        let mut path = self.path(ino)?;
        let (_, name) = path.pop().unwrap();
        let Some(dir) = self.upper_dir(&path)? else {
            return Ok(Err(self.lower_of(ino)));
        };
        match up_at(&dir, &name)? {
            Up::Entry(st) => Ok(Ok(st)),
            Up::Whiteout => Ok(Err(None)),
            Up::Missing if opaque_at(&dir, b"") => Ok(Err(None)),
            Up::Missing => Ok(Err(self.lower_of(ino))),
        }
    }

    /// The node's upper directory and name there; ENOENT without an upper entry.
    fn place(&self, ino: Ino) -> Result<(OwnedFd, Box<[u8]>), Errno> {
        let mut path = self.path(ino)?;
        let (_, name) = path.pop().ok_or(libc::EISDIR)?;
        Ok((self.upper_dir(&path)?.ok_or(libc::ENOENT)?, name))
    }

    fn handle(&self, fh: u64) -> Option<Arc<Handle>> {
        self.lock().files.get(&fh).cloned()
    }

    pub fn getattr(&self, ino: Ino, fh: Option<u64>) -> Result<Attr, Errno> {
        if let Some(h) = fh.and_then(|fh| self.handle(fh))
            && let Handle::Upper(f) = &*h
        {
            return Ok(attr(ino, &p::fstat(f.as_fd()).map_err(errno)?));
        }
        match self.at(ino)? {
            Ok(st) => Ok(attr(ino, &st)),
            Err(Some(l)) => Ok(Attr {
                ino,
                ..self.lower.getattr(l)?
            }),
            Err(None) => Err(libc::ENOENT),
        }
    }

    /// Copies the node, and the directories above it, from the lower layer to the upper one
    /// unless the upper layer has it (U4).
    fn copy_up(&self, ino: Ino) -> Result<(), Errno> {
        let path = self.path(ino)?;
        let _one = self.copying.lock().unwrap();
        let mut dir = self.upper.try_clone().map_err(errno)?;
        for (i, (node, name)) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            match up_at(&dir, name)? {
                Up::Entry(_) if last => return Ok(()),
                Up::Entry(st) if st.kind == Kind::Dir => {}
                Up::Entry(_) => return Err(libc::ENOTDIR),
                Up::Whiteout => return Err(libc::ENOENT),
                Up::Missing => {
                    let l = self.lower_of(*node).ok_or(libc::ENOENT)?;
                    let a = self.lower.getattr(l)?;
                    match a.kind {
                        Kind::Dir => {
                            p::mkdir_at(dir.as_fd(), name, a.mode & 0o7777).map_err(errno)?
                        }
                        _ if !last => return Err(libc::ENOTDIR),
                        Kind::Symlink => {
                            let target = self.lower.readlink(l)?;
                            p::symlink_at(&target, dir.as_fd(), name).map_err(errno)?;
                        }
                        Kind::File => self.copy_file(&dir, name, l, &a)?,
                        _ => return Err(libc::EPERM),
                    }
                    if last {
                        return Ok(());
                    }
                }
            }
            dir = open_at(dir.as_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?.into();
        }
        Ok(())
    }

    /// Copies the lower file `l` whole to `name` in `dir`, with its mode and mtime.
    fn copy_file(&self, dir: &OwnedFd, name: &[u8], l: Ino, a: &Attr) -> Result<(), Errno> {
        let tmp = temp_name();
        let done = (|| {
            let f = open_at(
                dir.as_fd(),
                &tmp,
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                0o600,
            )?;
            let mut at = 0;
            loop {
                let b = self.lower.read(l, at, CHUNK)?;
                if b.is_empty() {
                    break;
                }
                f.write_all_at(&b, at).map_err(errno)?;
                at += b.len() as u64;
            }
            p::set_mode_at(dir.as_fd(), &tmp, a.mode & 0o7777).map_err(errno)?;
            p::set_times_at(dir.as_fd(), &tmp, Some(a.atime), Some(a.mtime)).map_err(errno)?;
            p::rename_at(dir.as_fd(), &tmp, dir.as_fd(), name, 0).map_err(errno)
        })();
        if done.is_err() {
            let _ = p::unlink_at(dir.as_fd(), &tmp, false);
        }
        done
    }

    fn keep(&self, h: Handle) -> u64 {
        let mut st = self.lock();
        let fh = st.id();
        st.files.insert(fh, Arc::new(h));
        fh
    }

    /// OPEN: for writing, the file is copied up first.
    pub fn open(&self, ino: Ino, flags: i32) -> Result<u64, Errno> {
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0;
        if write {
            self.copy_up(ino)?;
        }
        match self.at(ino)? {
            Ok(_) => {
                let (dir, name) = self.place(ino)?;
                let flags = flags & (libc::O_ACCMODE | libc::O_TRUNC);
                Ok(self.keep(Handle::Upper(Arc::new(open_at(
                    dir.as_fd(),
                    &name,
                    flags,
                    0,
                )?))))
            }
            Err(Some(l)) => Ok(self.keep(Handle::Lower(l))),
            Err(None) => Err(libc::ENOENT),
        }
    }

    pub fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        match &*self.handle(fh).ok_or(libc::EBADF)? {
            Handle::Upper(f) => {
                let mut buf = vec![0u8; size as usize];
                let n = crate::fs::read_at(f, &mut buf, offset).map_err(errno)?;
                buf.truncate(n);
                Ok(buf)
            }
            Handle::Lower(l) => self.lower.read(*l, offset, size),
        }
    }

    pub fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        match &*self.handle(fh).ok_or(libc::EBADF)? {
            Handle::Upper(f) => {
                f.write_all_at(data, offset).map_err(errno)?;
                Ok(data.len() as u32)
            }
            Handle::Lower(_) => Err(libc::EBADF),
        }
    }

    pub fn release(&self, fh: u64) {
        self.lock().files.remove(&fh);
    }

    pub fn fsync(&self, fh: u64) -> Result<(), Errno> {
        match self.handle(fh).as_deref() {
            Some(Handle::Upper(f)) => f.sync_all().map_err(errno),
            _ => Ok(()),
        }
    }

    pub fn setattr(&self, ino: Ino, fh: Option<u64>, set: &SetAttrs) -> Result<Attr, Errno> {
        self.copy_up(ino)?;
        if let Some(size) = set.size {
            match fh.and_then(|fh| self.handle(fh)).as_deref() {
                Some(Handle::Upper(f)) => f.set_len(size).map_err(errno)?,
                _ => {
                    let (dir, name) = self.place(ino)?;
                    open_at(dir.as_fd(), &name, libc::O_WRONLY, 0)?
                        .set_len(size)
                        .map_err(errno)?;
                }
            }
        }
        let times = set.atime.is_some() || set.mtime.is_some();
        if set.mode.is_some() || times {
            match self.place(ino) {
                Ok((dir, name)) => {
                    if let Some(mode) = set.mode {
                        p::set_mode_at(dir.as_fd(), &name, mode & 0o7777).map_err(errno)?;
                    }
                    if times {
                        p::set_times_at(dir.as_fd(), &name, set.atime, set.mtime).map_err(errno)?;
                    }
                }
                // The root: the upper directory itself.
                Err(libc::EISDIR) => {
                    if let Some(mode) = set.mode {
                        let c = crate::platform::c(&self.path).map_err(errno)?;
                        // SAFETY: a valid C string.
                        crate::platform::cvt(unsafe {
                            libc::chmod(c.as_ptr(), (mode & 0o7777) as libc::mode_t)
                        })
                        .map_err(errno)?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        self.getattr(ino, fh)
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        match self.at(ino)? {
            Ok(_) => {
                let (dir, name) = self.place(ino)?;
                p::read_link_at(dir.as_fd(), &name).map_err(errno)
            }
            Err(Some(l)) => self.lower.readlink(l),
            Err(None) => Err(libc::ENOENT),
        }
    }

    /// The parent's upper directory for a new entry `name`; true where it covers a whiteout,
    /// now gone.
    fn prepare(&self, parent: Ino, name: &[u8]) -> Result<(OwnedFd, bool), Errno> {
        if !p::valid_name(name) {
            return Err(libc::EINVAL);
        }
        let dir = self.dir_of(parent)?;
        let pr = self.probe(parent, name)?;
        match pr.up {
            Up::Entry(_) => Err(libc::EEXIST),
            Up::Whiteout => {
                p::unlink_at(dir.as_fd(), name, false).map_err(errno)?;
                Ok((dir, true))
            }
            Up::Missing if pr.lower.is_some() => Err(libc::EEXIST),
            Up::Missing => Ok((dir, false)),
        }
    }

    /// Stats `name` in `parent` after an operation made it.
    fn made(&self, parent: Ino, dir: &OwnedFd, name: &[u8]) -> Result<Attr, Errno> {
        let st = p::stat_at(dir.as_fd(), name).map_err(errno)?;
        Ok(attr(self.learned(parent, name, None), &st))
    }

    pub fn create(
        &self,
        parent: Ino,
        name: &[u8],
        mode: u32,
        flags: i32,
    ) -> Result<(Attr, u64), Errno> {
        let (dir, _) = self.prepare(parent, name)?;
        let _ = flags;
        let f = open_at(
            dir.as_fd(),
            name,
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            mode,
        )?;
        let a = self.made(parent, &dir, name)?;
        Ok((a, self.keep(Handle::Upper(Arc::new(f)))))
    }

    /// MKDIR: over a whiteout, an opaque directory (U5).
    pub fn mkdir(&self, parent: Ino, name: &[u8], mode: u32) -> Result<Attr, Errno> {
        let (dir, covers) = self.prepare(parent, name)?;
        p::mkdir_at(dir.as_fd(), name, mode).map_err(errno)?;
        if covers {
            let d = open_at(dir.as_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            xattr::set(d.as_fd(), xattr::OPAQUE, b"y").map_err(errno)?;
        }
        self.made(parent, &dir, name)
    }

    pub fn symlink(&self, parent: Ino, name: &[u8], target: &[u8]) -> Result<Attr, Errno> {
        let (dir, _) = self.prepare(parent, name)?;
        p::symlink_at(target, dir.as_fd(), name).map_err(errno)?;
        self.made(parent, &dir, name)
    }

    pub fn link(&self, ino: Ino, parent: Ino, name: &[u8]) -> Result<Attr, Errno> {
        self.copy_up(ino)?;
        let (dir, _) = self.prepare(parent, name)?;
        let (from, old) = self.place(ino)?;
        p::link_at(from.as_fd(), &old, dir.as_fd(), name).map_err(errno)?;
        self.made(parent, &dir, name)
    }

    /// UNLINK and RMDIR: a whiteout stays where the lower layer has the name (U5).
    pub fn unlink(&self, parent: Ino, name: &[u8], is_dir: bool) -> Result<(), Errno> {
        let pr = self.probe(parent, name)?;
        let kind = pr.kind().ok_or(libc::ENOENT)?;
        match (kind == Kind::Dir, is_dir) {
            (true, false) => return Err(libc::EISDIR),
            (false, true) => return Err(libc::ENOTDIR),
            _ => {}
        }
        // A directory goes only when neither layer has an entry left in it.
        let mut whiteouts = Vec::new();
        if is_dir {
            let mut opaque = false;
            if let (Up::Entry(_), Some(d)) = (&pr.up, &pr.dir) {
                let child = open_at(d.as_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                let child = OwnedFd::from(child);
                opaque = opaque_at(&child, b"");
                whiteouts = clear_dir(&child, self.mount)?;
            }
            if let Some(l) = pr.lower.as_ref().filter(|_| !opaque) {
                let hidden: HashSet<&[u8]> = whiteouts.iter().map(|n| &**n).collect();
                if self
                    .lower
                    .list(l.attr.ino)?
                    .iter()
                    .any(|i| !hidden.contains(&*i.name))
                {
                    return Err(libc::ENOTEMPTY);
                }
            }
        }
        let lower = pr.lower.is_some();
        let dir = match (&pr.up, pr.dir) {
            (Up::Entry(_), Some(d)) => {
                if is_dir {
                    let child: OwnedFd =
                        open_at(d.as_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?.into();
                    for w in &whiteouts {
                        p::unlink_at(child.as_fd(), w, false).map_err(errno)?;
                    }
                }
                p::unlink_at(d.as_fd(), name, is_dir).map_err(errno)?;
                Some(d)
            }
            (_, d) => d,
        };
        if lower {
            let dir = match dir {
                Some(d) => d,
                None => self.dir_of(parent)?,
            };
            put_whiteout(&dir, name)?;
        }
        self.lock().drop_name(parent, name);
        Ok(())
    }

    /// RENAME (U5): `EXDEV` for a directory with lower entries; the source is copied up and a
    /// whiteout stays at its old name where the lower layer has it.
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
        if !p::valid_name(to_name) {
            return Err(libc::EINVAL);
        }
        if (parent, name) == (to_parent, to_name) {
            return Ok(());
        }
        let src = self.probe(parent, name)?;
        let kind = src.kind().ok_or(libc::ENOENT)?;
        let to = self.probe(to_parent, to_name)?;
        let to_kind = to.kind();
        if to_kind.is_some() && flags & rename_flags::NOREPLACE != 0 {
            return Err(libc::EEXIST);
        }
        if src.merged_dir() || to.merged_dir() {
            return Err(libc::EXDEV);
        }
        match (kind == Kind::Dir, to_kind.map(|k| k == Kind::Dir)) {
            (false, Some(true)) => return Err(libc::EISDIR),
            (true, Some(false)) => return Err(libc::ENOTDIR),
            _ => {}
        }
        let (src_lower, to_lower) = (src.lower.is_some(), to.lower.is_some());
        let to_whiteout = matches!(to.up, Up::Whiteout);
        drop((src, to));
        // The kernel looked the source up before renaming it.
        let ino = self.lock().names.get(&(parent, name.into())).copied();
        let ino = ino.ok_or(libc::ENOENT)?;
        self.copy_up(ino)?;
        let from = self.dir_of(parent)?;
        let into = self.dir_of(to_parent)?;
        if to_whiteout {
            p::unlink_at(into.as_fd(), to_name, false).map_err(errno)?;
        }
        p::rename_at(from.as_fd(), name, into.as_fd(), to_name, flags).map_err(errno)?;
        // A directory over a name the lower layer has hides what is there.
        if kind == Kind::Dir && to_lower {
            let d = open_at(into.as_fd(), to_name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            xattr::set(d.as_fd(), xattr::OPAQUE, b"y").map_err(errno)?;
        }
        if src_lower {
            put_whiteout(&from, name)?;
        }
        let old = {
            let mut st = self.lock();
            st.drop_name(to_parent, to_name);
            st.names.remove(&(parent, name.into()));
            let to_name: Box<[u8]> = to_name.into();
            st.names.insert((to_parent, to_name.clone()), ino);
            let n = st.nodes.get_mut(&ino).unwrap();
            (n.parent, n.name) = (to_parent, to_name);
            // Its old path's lower node no longer shows through it.
            let refs = std::mem::take(&mut n.lower_refs);
            n.lower.take().map(|l| (l, refs))
        };
        if let Some((l, refs)) = old.filter(|(_, r)| *r > 0) {
            self.lower.forget(l, refs);
        }
        Ok(())
    }

    /// OPENDIR (U6): the upper directory without whiteouts, then the lower one's other names
    /// unless the upper one is opaque.
    pub fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let own = self.getattr(ino, None)?;
        if own.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        let dir = self.upper_dir(&self.path(ino)?)?;
        let mut upper = Vec::new();
        let mut seen = HashSet::new();
        let mut opaque = false;
        if let Some(d) = &dir {
            opaque = opaque_at(d, b"");
            for e in p::list_portable(d.as_fd(), self.mount).map_err(errno)? {
                if e.name.starts_with(TEMP) {
                    continue;
                }
                seen.insert(e.name.clone());
                if e.stat.kind == Kind::File && e.stat.size == 0 && is_whiteout(d.as_fd(), &e.name)
                {
                    continue;
                }
                upper.push((e.name, e.stat));
            }
        }
        let lower = match self.lower_of(ino).filter(|_| !opaque) {
            Some(l) => self.lower.list(l)?,
            None => Vec::new(),
        };
        let mut st = self.lock();
        let mut items = Vec::with_capacity(upper.len() + lower.len() + 2);
        for name in [&b"."[..], b".."] {
            items.push(DirItem {
                name: name.into(),
                attr: own.clone(),
            });
        }
        for (name, s) in upper {
            let a = attr(st.node(ino, &name), &s);
            items.push(DirItem {
                name: name.into(),
                attr: a,
            });
        }
        for it in lower.into_iter().filter(|i| !seen.contains(&*i.name)) {
            let a = Attr {
                ino: st.node(ino, &it.name),
                ..it.attr
            };
            items.push(DirItem {
                name: it.name,
                attr: a,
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

    /// The upper directory, for STATFS.
    pub fn disk(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests;
