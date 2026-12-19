//! The overlay mode's union served by the agent where the host has no union mount for a user
//! (change macos-overlay U1–U6): the client's tree as `Fs` serves it is the lower layer, never
//! written; `upper/` on the host's disk is the upper layer, in overlayfs's layout with whiteouts
//! and opacity as extended attributes, so the mode's copy-back reads it as it reads overlayfs's.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use acola_local::platform::{self as p, Stat, rename_flags};
use acola_proto::Kind;

use crate::fs::{Attr, DirItem, Done, Errno, Fs, Ino, SetAttrs, io_errno as errno};
use crate::outdirs::{attr, open_at};
use crate::xattr;

/// Nodes from the root down, each with its name.
type Branch = Vec<(Ino, Box<[u8]>)>;

/// An entry's upper directory and its name there.
type Place = (OwnedFd, Box<[u8]>);

/// The root's inode number, FUSE's and `Fs`'s.
pub const ROOT: Ino = crate::fs::ROOT;
/// A node's parent once its name is gone: only open handles still reach it.
const GONE: Ino = 0;
/// Bytes read from the lower layer at a time in a copy-up.
const CHUNK: u32 = 1 << 20;
/// Names of the union's own temporary files, never listed.
const TEMP: &[u8] = crate::overlay::UNION_TEMP;

/// The lower layer: `Fs`, or a fake in tests.
pub trait Lower: Send + Sync {
    /// LOOKUP: a node found holds one lookup until [`Lower::forget`].
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno>;
    fn forget(&self, ino: Ino, n: u64);
    fn getattr(&self, ino: Ino) -> Result<Attr, Errno>;
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno>;
    /// A directory's entries; `.` and `..` may be among them.
    fn list(&self, ino: Ino) -> Result<Arc<Vec<DirItem>>, Errno>;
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

    fn list(&self, ino: Ino) -> Result<Arc<Vec<DirItem>>, Errno> {
        let fh = wait(|d| Fs::opendir(self, ino, d))?;
        let items = Fs::readdir(self, fh);
        Fs::releasedir(self, fh);
        items.ok_or(libc::EBADF)
    }

    fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        wait(|d| Fs::read(self, ino, offset, size, d))
    }
}

/// The names of a lower listing but `.` and `..`.
fn listed(items: &[DirItem]) -> impl Iterator<Item = &DirItem> {
    items.iter().filter(|i| !matches!(&*i.name, b"." | b".."))
}

/// A lookup of the lower layer, given back when dropped.
struct Held<'a> {
    lower: &'a dyn Lower,
    attr: Attr,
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

/// Where a node is now.
enum Where {
    /// In the upper layer: its directory there and its name, none for the root.
    Upper(Stat, Option<Place>),
    Lower(Ino),
    Gone,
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

impl Node {
    /// The lower node and the lookups of it held, now the caller's to give back.
    fn take_lower(&mut self) -> Option<(Ino, u64)> {
        let refs = std::mem::take(&mut self.lower_refs);
        self.lower.take().filter(|_| refs > 0).map(|l| (l, refs))
    }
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
    /// Nodes being copied up: a second copy of one would rename over the first's.
    copying: Mutex<HashSet<Ino>>,
    copied: Condvar,
}

/// Opens the directory `name` in `dir`, or `dir` itself for an empty name.
fn open_dir(dir: BorrowedFd, name: &[u8]) -> Result<OwnedFd, Errno> {
    match name {
        b"" => dir.try_clone_to_owned().map_err(errno),
        name => Ok(open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?.into()),
    }
}

/// Whether the directory `name` in `dir` (or `dir` itself, for an empty name) is opaque.
fn opaque_at(dir: &OwnedFd, name: &[u8]) -> bool {
    open_dir(dir.as_fd(), name).is_ok_and(|d| xattr::is_opaque(d.as_fd()))
}

/// Marks the directory `name` in `dir` opaque.
fn make_opaque(dir: &OwnedFd, name: &[u8]) -> Result<(), Errno> {
    xattr::set_opaque(open_dir(dir.as_fd(), name)?.as_fd(), true).map_err(errno)
}

/// Whether `name` in `dir`, with `st` its attributes, is a whiteout.
fn whiteout(dir: BorrowedFd, name: &[u8], st: &Stat) -> bool {
    st.kind == Kind::File
        && st.size == 0
        && open_at(dir, name, libc::O_RDONLY, 0).is_ok_and(|f| xattr::is_whiteout(f.as_fd()))
}

fn up_at(dir: &OwnedFd, name: &[u8]) -> Result<Up, Errno> {
    match p::stat_at(dir.as_fd(), name) {
        Ok(st) if whiteout(dir.as_fd(), name, &st) => Ok(Up::Whiteout),
        Ok(st) => Ok(Up::Entry(st)),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(Up::Missing),
        Err(e) => Err(errno(e)),
    }
}

/// Writes `name` in `dir` whole or not at all: `fill` writes a temporary file renamed over it.
fn put_atomic(
    dir: &OwnedFd,
    name: &[u8],
    fill: impl FnOnce(&File, &[u8]) -> Result<(), Errno>,
) -> Result<(), Errno> {
    let mut r = [0u8; 8];
    crate::staging::random(&mut r);
    let tmp = [TEMP, acola_proto::hex(&r).as_bytes()].concat();
    let done = (|| {
        let f = p::create_excl_at(dir.as_fd(), &tmp, 0o600).map_err(errno)?;
        fill(&f, &tmp)?;
        p::rename_at(dir.as_fd(), &tmp, dir.as_fd(), name, 0).map_err(errno)
    })();
    if done.is_err() {
        let _ = p::unlink_at(dir.as_fd(), &tmp, false);
    }
    done
}

fn put_whiteout(dir: &OwnedFd, name: &[u8]) -> Result<(), Errno> {
    put_atomic(dir, name, |f, _| {
        xattr::set(f.as_fd(), xattr::WHITEOUT, b"y").map_err(errno)
    })
}

/// The whiteouts in the upper directory `dir`; ENOTEMPTY if it holds anything else.
fn whiteouts_only(dir: &OwnedFd, mount: u64) -> Result<Vec<Vec<u8>>, Errno> {
    let mut found = Vec::new();
    for e in p::list_portable(dir.as_fd(), mount).map_err(errno)? {
        if !whiteout(dir.as_fd(), &e.name, &e.stat) {
            return Err(libc::ENOTEMPTY);
        }
        found.push(e.name);
    }
    Ok(found)
}

/// A time for `futimens`: none leaves it.
fn timespec(ns: Option<i64>) -> libc::timespec {
    match ns {
        Some(ns) => libc::timespec {
            tv_sec: ns.div_euclid(1_000_000_000) as libc::time_t,
            tv_nsec: ns.rem_euclid(1_000_000_000) as _,
        },
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT as _,
        },
    }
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
                lower: Some(ROOT),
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
            copying: Mutex::default(),
            copied: Condvar::new(),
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

    /// Gives back lookups of the lower layer.
    fn give_back(&self, held: Option<(Ino, u64)>) {
        if let Some((l, refs)) = held {
            self.lower.forget(l, refs);
        }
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
                    old = n.take_lower();
                    (n.lower, n.lower_refs) = (Some(l), 1);
                }
            }
            ino
        };
        self.give_back(old);
        ino
    }

    /// LOOKUP: the lower layer is asked only where the upper one leaves the answer to it, or
    /// for the lower half of a merged directory.
    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        let dir = self.upper_dir(&self.path(parent)?)?;
        let up = match &dir {
            Some(d) => up_at(d, name)?,
            None => Up::Missing,
        };
        let lower = |hidden: bool| match self.lower_of(parent).filter(|_| !hidden) {
            Some(l) => self.lower.lookup(l, name),
            None => Ok(None),
        };
        match up {
            Up::Whiteout => Ok(None),
            Up::Missing => {
                let Some(a) = lower(dir.as_ref().is_some_and(|d| opaque_at(d, b"")))? else {
                    return Ok(None);
                };
                let ino = self.learned(parent, name, Some(a.ino));
                Ok(Some(Attr { ino, ..a }))
            }
            Up::Entry(st) => {
                let d = dir.as_ref().unwrap();
                let merged = st.kind == Kind::Dir && !opaque_at(d, name) && !opaque_at(d, b"");
                let l = match merged {
                    true => match lower(false)? {
                        Some(a) if a.kind == Kind::Dir => Some(a.ino),
                        Some(a) => {
                            self.lower.forget(a.ino, 1);
                            None
                        }
                        None => None,
                    },
                    false => None,
                };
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
            match node.nlookup {
                0 => node.take_lower(),
                _ => None,
            }
        };
        self.give_back(held);
    }

    /// Where the node is now.
    fn at(&self, ino: Ino) -> Result<Where, Errno> {
        if ino == ROOT {
            return Ok(Where::Upper(
                p::fstat(self.upper.as_fd()).map_err(errno)?,
                None,
            ));
        }
        let mut path = self.path(ino)?;
        let (_, name) = path.pop().unwrap();
        let Some(dir) = self.upper_dir(&path)? else {
            return Ok(self.lower_of(ino).map_or(Where::Gone, Where::Lower));
        };
        Ok(match up_at(&dir, &name)? {
            Up::Entry(st) => Where::Upper(st, Some((dir, name))),
            Up::Whiteout => Where::Gone,
            Up::Missing if opaque_at(&dir, b"") => Where::Gone,
            Up::Missing => self.lower_of(ino).map_or(Where::Gone, Where::Lower),
        })
    }

    /// The node's upper directory and name there, after a copy-up; none for the root.
    fn upper_place(&self, ino: Ino) -> Result<Option<Place>, Errno> {
        self.copy_up(ino)?;
        match self.at(ino)? {
            Where::Upper(_, place) => Ok(place),
            _ => Err(libc::ENOENT),
        }
    }

    fn handle(&self, fh: u64) -> Option<Arc<Handle>> {
        self.lock().files.get(&fh).cloned()
    }

    /// The handle's file in the upper layer, if it is one.
    fn upper_file(&self, fh: u64) -> Option<Arc<Handle>> {
        self.handle(fh).filter(|h| matches!(**h, Handle::Upper(_)))
    }

    pub fn getattr(&self, ino: Ino, fh: Option<u64>) -> Result<Attr, Errno> {
        if let Some(h) = fh.and_then(|fh| self.upper_file(fh))
            && let Handle::Upper(f) = &*h
        {
            return Ok(attr(ino, &p::fstat(f.as_fd()).map_err(errno)?));
        }
        match self.at(ino)? {
            Where::Upper(st, _) => Ok(attr(ino, &st)),
            Where::Lower(l) => Ok(Attr {
                ino,
                ..self.lower.getattr(l)?
            }),
            Where::Gone => Err(libc::ENOENT),
        }
    }

    /// Waits until no other copy-up holds `ino`, then holds it.
    fn claim(&self, ino: Ino) -> CopyClaim<'_> {
        let mut c = self.copying.lock().unwrap();
        while c.contains(&ino) {
            c = self.copied.wait(c).unwrap();
        }
        c.insert(ino);
        CopyClaim { u: self, ino }
    }

    /// Copies the node, and the directories above it, from the lower layer to the upper one
    /// unless the upper layer has it (U4).
    fn copy_up(&self, ino: Ino) -> Result<(), Errno> {
        if matches!(self.at(ino)?, Where::Upper(..)) {
            return Ok(());
        }
        let path = self.path(ino)?;
        let mut dir = self.upper.try_clone().map_err(errno)?;
        // The lower directory above; looked up again where the kernel forgot a node's.
        let mut above = Some(ROOT);
        let mut held = Vec::new();
        for (i, (node, name)) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            let _claim = self.claim(*node);
            let up = up_at(&dir, name)?;
            let l = match (self.lower_of(*node), above) {
                (Some(l), _) => Some(l),
                (None, Some(a)) if !matches!(up, Up::Whiteout) => {
                    self.lower.lookup(a, name)?.map(|attr| {
                        let l = attr.ino;
                        held.push(Held {
                            lower: &*self.lower,
                            attr,
                        });
                        l
                    })
                }
                _ => None,
            };
            above = l;
            match up {
                Up::Entry(_) if last => return Ok(()),
                Up::Entry(st) if st.kind == Kind::Dir => {
                    if opaque_at(&dir, name) {
                        above = None;
                    }
                }
                Up::Entry(_) => return Err(libc::ENOTDIR),
                Up::Whiteout => return Err(libc::ENOENT),
                Up::Missing => {
                    let l = l.ok_or(libc::ENOENT)?;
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
            dir = open_dir(dir.as_fd(), name)?;
        }
        Ok(())
    }

    /// Copies the lower file `l` whole to `name` in `dir`, with its mode and mtime.
    fn copy_file(&self, dir: &OwnedFd, name: &[u8], l: Ino, a: &Attr) -> Result<(), Errno> {
        put_atomic(dir, name, |f, tmp| {
            let mut at = 0;
            loop {
                let b = self.lower.read(l, at, CHUNK)?;
                if b.is_empty() {
                    break;
                }
                f.write_all_at(&b, at).map_err(errno)?;
                at += b.len() as u64;
            }
            p::set_mode_at(dir.as_fd(), tmp, a.mode & 0o7777).map_err(errno)?;
            p::set_times_at(dir.as_fd(), tmp, Some(a.atime), Some(a.mtime)).map_err(errno)
        })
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
            Where::Upper(_, Some((dir, name))) => {
                let flags = flags & (libc::O_ACCMODE | libc::O_TRUNC);
                let f = open_at(dir.as_fd(), &name, flags, 0)?;
                Ok(self.keep(Handle::Upper(Arc::new(f))))
            }
            Where::Upper(_, None) => Err(libc::EISDIR),
            Where::Lower(l) => Ok(self.keep(Handle::Lower(l))),
            Where::Gone => Err(libc::ENOENT),
        }
    }

    /// READ of a handle in the upper layer, which waits for nothing; none for another handle.
    pub fn read_upper(&self, fh: u64, offset: u64, size: u32) -> Option<Result<Vec<u8>, Errno>> {
        let h = self.upper_file(fh)?;
        let Handle::Upper(f) = &*h else {
            return None;
        };
        let mut buf = vec![0u8; size as usize];
        Some(match crate::fs::read_at(f, &mut buf, offset) {
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(e) => Err(errno(e)),
        })
    }

    pub fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        if let Some(r) = self.read_upper(fh, offset, size) {
            return r;
        }
        match &*self.handle(fh).ok_or(libc::EBADF)? {
            Handle::Lower(l) => self.lower.read(*l, offset, size),
            Handle::Upper(_) => unreachable!(),
        }
    }

    pub fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        match self.upper_file(fh).as_deref() {
            Some(Handle::Upper(f)) => {
                f.write_all_at(data, offset).map_err(errno)?;
                Ok(data.len() as u32)
            }
            _ => Err(libc::EBADF),
        }
    }

    pub fn release(&self, fh: u64) {
        self.lock().files.remove(&fh);
    }

    pub fn fsync(&self, fh: u64) -> Result<(), Errno> {
        match self.upper_file(fh).as_deref() {
            Some(Handle::Upper(f)) => f.sync_all().map_err(errno),
            _ => Ok(()),
        }
    }

    pub fn setattr(&self, ino: Ino, fh: Option<u64>, set: &SetAttrs) -> Result<Attr, Errno> {
        // The root's attributes are the upper directory's own.
        let place = self.upper_place(ino)?;
        if let Some(size) = set.size {
            match fh.and_then(|fh| self.upper_file(fh)).as_deref() {
                Some(Handle::Upper(f)) => f.set_len(size).map_err(errno)?,
                _ => {
                    let (dir, name) = place.as_ref().ok_or(libc::EISDIR)?;
                    open_at(dir.as_fd(), name, libc::O_WRONLY, 0)?
                        .set_len(size)
                        .map_err(errno)?;
                }
            }
        }
        let times = set.atime.is_some() || set.mtime.is_some();
        match &place {
            Some((dir, name)) => {
                if let Some(mode) = set.mode {
                    p::set_mode_at(dir.as_fd(), name, mode & 0o7777).map_err(errno)?;
                }
                if times {
                    p::set_times_at(dir.as_fd(), name, set.atime, set.mtime).map_err(errno)?;
                }
            }
            None => {
                let fd = self.upper.as_raw_fd();
                if let Some(mode) = set.mode {
                    // SAFETY: a valid descriptor.
                    let r = unsafe { libc::fchmod(fd, (mode & 0o7777) as libc::mode_t) };
                    crate::platform::cvt(r).map_err(errno)?;
                }
                if times {
                    let ts = [timespec(set.atime), timespec(set.mtime)];
                    // SAFETY: a valid descriptor and two timespecs.
                    let r = unsafe { libc::futimens(fd, ts.as_ptr()) };
                    crate::platform::cvt(r).map_err(errno)?;
                }
            }
        }
        self.getattr(ino, fh)
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        match self.at(ino)? {
            Where::Upper(_, Some((dir, name))) => {
                p::read_link_at(dir.as_fd(), &name).map_err(errno)
            }
            Where::Upper(_, None) => Err(libc::EINVAL),
            Where::Lower(l) => self.lower.readlink(l),
            Where::Gone => Err(libc::ENOENT),
        }
    }

    /// The parent's upper directory for a new entry `name`; true where it covers a whiteout,
    /// now gone.
    fn prepare(&self, parent: Ino, name: &[u8]) -> Result<(OwnedFd, bool), Errno> {
        if !p::valid_name(name) {
            return Err(libc::EINVAL);
        }
        let dir = self.dir_of(parent)?;
        match up_at(&dir, name)? {
            Up::Entry(_) => Err(libc::EEXIST),
            Up::Whiteout => {
                p::unlink_at(dir.as_fd(), name, false).map_err(errno)?;
                Ok((dir, true))
            }
            Up::Missing => {
                let hidden = opaque_at(&dir, b"");
                if let Some(l) = self.lower_of(parent).filter(|_| !hidden)
                    && let Some(a) = self.lower.lookup(l, name)?
                {
                    self.lower.forget(a.ino, 1);
                    return Err(libc::EEXIST);
                }
                Ok((dir, false))
            }
        }
    }

    /// Stats `name` in `parent` after an operation made it.
    fn made(&self, parent: Ino, dir: &OwnedFd, name: &[u8]) -> Result<Attr, Errno> {
        let st = p::stat_at(dir.as_fd(), name).map_err(errno)?;
        Ok(attr(self.learned(parent, name, None), &st))
    }

    pub fn create(&self, parent: Ino, name: &[u8], mode: u32) -> Result<(Attr, u64), Errno> {
        let (dir, _) = self.prepare(parent, name)?;
        let f = p::create_excl_at(dir.as_fd(), name, mode).map_err(errno)?;
        let a = self.made(parent, &dir, name)?;
        Ok((a, self.keep(Handle::Upper(Arc::new(f)))))
    }

    /// MKDIR: over a whiteout, an opaque directory (U5).
    pub fn mkdir(&self, parent: Ino, name: &[u8], mode: u32) -> Result<Attr, Errno> {
        let (dir, covers) = self.prepare(parent, name)?;
        p::mkdir_at(dir.as_fd(), name, mode).map_err(errno)?;
        if covers {
            make_opaque(&dir, name)?;
        }
        self.made(parent, &dir, name)
    }

    pub fn symlink(&self, parent: Ino, name: &[u8], target: &[u8]) -> Result<Attr, Errno> {
        let (dir, _) = self.prepare(parent, name)?;
        p::symlink_at(target, dir.as_fd(), name).map_err(errno)?;
        self.made(parent, &dir, name)
    }

    pub fn link(&self, ino: Ino, parent: Ino, name: &[u8]) -> Result<Attr, Errno> {
        let (from, old) = self.upper_place(ino)?.ok_or(libc::EPERM)?;
        let (dir, _) = self.prepare(parent, name)?;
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
        if is_dir {
            if let (Up::Entry(_), Some(d)) = (&pr.up, &pr.dir) {
                let child = open_dir(d.as_fd(), name)?;
                let gone = whiteouts_only(&child, self.mount)?;
                if let Some(l) = pr.lower.as_ref().filter(|_| !pr.up_opaque) {
                    let hidden: HashSet<&[u8]> = gone.iter().map(|n| &**n).collect();
                    if listed(&self.lower.list(l.attr.ino)?).any(|i| !hidden.contains(&*i.name)) {
                        return Err(libc::ENOTEMPTY);
                    }
                }
                for w in &gone {
                    p::unlink_at(child.as_fd(), w, false).map_err(errno)?;
                }
            } else if let Some(l) = &pr.lower
                && listed(&self.lower.list(l.attr.ino)?).next().is_some()
            {
                return Err(libc::ENOTEMPTY);
            }
        }
        let lower = pr.lower.is_some();
        let dir = match (&pr.up, pr.dir) {
            (Up::Entry(_), Some(d)) => {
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
        if flags & !rename_flags::NOREPLACE != 0 || !p::valid_name(to_name) {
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
        let (from, _) = self.upper_place(ino)?.ok_or(libc::EBUSY)?;
        let into = self.dir_of(to_parent)?;
        if to_whiteout {
            p::unlink_at(into.as_fd(), to_name, false).map_err(errno)?;
        }
        p::rename_at(from.as_fd(), name, into.as_fd(), to_name, flags).map_err(errno)?;
        // A directory over a name the lower layer has hides what is there.
        if kind == Kind::Dir && to_lower {
            make_opaque(&into, to_name)?;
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
            n.take_lower()
        };
        self.give_back(old);
        Ok(())
    }

    /// OPENDIR (U6): the upper directory without whiteouts, then the lower one's other names
    /// unless the upper one is opaque.
    pub fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let (own, dir) = match self.at(ino)? {
            Where::Upper(st, place) => {
                let dir = match place {
                    Some((d, name)) => open_dir(d.as_fd(), &name)?,
                    None => self.upper.try_clone().map_err(errno)?,
                };
                (attr(ino, &st), Some(dir))
            }
            Where::Lower(l) => (
                Attr {
                    ino,
                    ..self.lower.getattr(l)?
                },
                None,
            ),
            Where::Gone => return Err(libc::ENOENT),
        };
        if own.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        let mut upper = Vec::new();
        let mut seen = HashSet::new();
        let mut opaque = false;
        if let Some(d) = &dir {
            opaque = xattr::is_opaque(d.as_fd());
            for e in p::list_portable(d.as_fd(), self.mount).map_err(errno)? {
                if e.name.starts_with(TEMP) {
                    continue;
                }
                seen.insert(e.name.clone());
                if !whiteout(d.as_fd(), &e.name, &e.stat) {
                    upper.push((e.name, e.stat));
                }
            }
        }
        let lower = match self.lower_of(ino).filter(|_| !opaque) {
            Some(l) => self.lower.list(l)?,
            None => Arc::default(),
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
        for it in listed(&lower).filter(|i| !seen.contains(&*i.name)) {
            let a = Attr {
                ino: st.node(ino, &it.name),
                ..it.attr.clone()
            };
            items.push(DirItem {
                name: it.name.clone(),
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

/// A node held by one copy-up until dropped.
struct CopyClaim<'a> {
    u: &'a Union,
    ino: Ino,
}

impl Drop for CopyClaim<'_> {
    fn drop(&mut self) {
        self.u.copying.lock().unwrap().remove(&self.ino);
        self.u.copied.notify_all();
    }
}

#[cfg(test)]
mod tests;
