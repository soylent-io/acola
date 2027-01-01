//! Results made again through the file system: each entry is made in [`Fs`] as the build would
//! have made it through FUSE, so it is staged, journaled and uploaded as any other result
//! (native-protocol D13), and the client's applier checks it the same way. The overlay mode's
//! copy-back (change overlay-mode V3) and pulls from output directories (change pull-files) both
//! go through [`Replay`].

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use acola_proto::Kind;

use crate::fs::{Attr, Done, Errno, Fs, Ino, ROOT, SetAttrs, UPLOAD_PIECE};
use crate::hostfile::HostFile;
use crate::staging::Blob;
use crate::stream::{self, Stamp};
use crate::{overlay, pull};

/// How long an answer from the client may take.
const ANSWER: Duration = Duration::from_secs(600);
/// How often a wait for an answer looks at the link.
const POLL: Duration = Duration::from_secs(1);
/// How long a streamed result may stay unanswered with nothing left to upload.
const SETTLE: Duration = Duration::from_secs(10);
/// A streamed file is copied in pieces of this size, and given up between them.
const SNAPSHOT_PIECE: u64 = 8 << 20;
/// Directories made above an entry.
const DIR_MODE: u32 = 0o755;

/// The client's tree over the session's file system: what it writes are results, as the
/// build's writes through FUSE are.
pub struct Replay<'a> {
    fs: &'a Fs,
    /// Whether the link to the client is gone: then nothing waits for its answers.
    stopped: &'a dyn Fn() -> bool,
    /// Directories resolved, by path from the tree root.
    dirs: HashMap<Vec<u8>, Ino>,
    /// Files a name was taken from: the client has them linked until the new file is there.
    split: HashSet<Ino>,
    buf: Vec<u8>,
}

fn errno(e: Errno) -> io::Error {
    io::Error::from_raw_os_error(e)
}

fn seen(a: &Attr) -> overlay::Seen {
    overlay::Seen {
        kind: a.kind,
        mode: a.mode,
        size: a.size,
        mtime: a.mtime,
    }
}

/// Where `rel` is: its parent directory, its name, and what is there now.
struct Place<'r> {
    parent: Ino,
    name: &'r [u8],
    now: Option<Attr>,
}

impl<'a> Replay<'a> {
    pub fn new(fs: &'a Fs, stopped: &'a dyn Fn() -> bool) -> Replay<'a> {
        Replay {
            fs,
            stopped,
            dirs: HashMap::new(),
            split: HashSet::new(),
            buf: Vec::new(),
        }
    }

    /// Runs an operation of the file system and waits for its answer, while the link lasts.
    fn call<T: Send + 'static>(&self, f: impl FnOnce(Done<T>)) -> io::Result<T> {
        let (tx, rx) = mpsc::channel();
        f(Box::new(move |r| {
            let _ = tx.send(r);
        }));
        let end = Instant::now() + ANSWER;
        loop {
            match rx.recv_timeout(POLL) {
                Ok(r) => return r.map_err(errno),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if Instant::now() < end && !(self.stopped)() => {}
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no answer from the client",
                    ));
                }
            }
        }
    }

    /// The directory `dir`; with `make`, made with the missing ones above it. None when it is
    /// missing (without `make`) or not a directory.
    fn dir(&mut self, dir: &[u8], make: bool) -> io::Result<Option<Ino>> {
        if dir.is_empty() {
            return Ok(Some(ROOT));
        }
        if let Some(&ino) = self.dirs.get(dir) {
            return Ok(Some(ino));
        }
        let Some(p) = self.place(dir, make)? else {
            return Ok(None);
        };
        let ino = match p.now {
            Some(a) if a.kind == Kind::Dir => a.ino,
            None if make => {
                self.call(|done| self.fs.mkdir(p.parent, p.name, DIR_MODE, done))?
                    .ino
            }
            _ => return Ok(None),
        };
        self.dirs.insert(dir.to_vec(), ino);
        Ok(Some(ino))
    }

    /// Resolves `rel`; with `make`, missing directories above it are made. None when a
    /// directory above it is missing (without `make`) or not a directory.
    fn place<'r>(&mut self, rel: &'r [u8], make: bool) -> io::Result<Option<Place<'r>>> {
        let (dir, name) = match rel.iter().rposition(|&b| b == b'/') {
            Some(i) => (&rel[..i], &rel[i + 1..]),
            None => (&rel[..0], rel),
        };
        let Some(parent) = self.dir(dir, make)? else {
            return Ok(None);
        };
        let now = self.call(|done| self.fs.lookup_all(parent, name, done))?;
        Ok(Some(Place { parent, name, now }))
    }

    /// Resolves `rel`, making the directories above it, and clears what is there unless it is
    /// a file and `file`. A directory there is removed with everything below it if `dirs`, else
    /// it is an error.
    fn target<'r>(&mut self, rel: &'r [u8], file: bool, dirs: bool) -> io::Result<Place<'r>> {
        let mut p = self.place(rel, true)?.ok_or_else(|| errno(libc::ENOTDIR))?;
        if let Some(a) = p.now.take_if(|a| !(file && a.kind == Kind::File)) {
            if a.kind == Kind::Dir && !dirs {
                return Err(errno(libc::EISDIR));
            }
            self.remove_tree(p.parent, rel, &a)?;
        }
        Ok(p)
    }

    fn children(&self, dir: Ino) -> io::Result<Vec<(Vec<u8>, Attr)>> {
        let fh = self.call(|done| self.fs.opendir_all(dir, done))?;
        let items = self.fs.readdir(fh).unwrap_or_default();
        self.fs.releasedir(fh);
        Ok(items
            .iter()
            .filter(|i| &*i.name != b"." && &*i.name != b"..")
            .map(|i| (i.name.to_vec(), i.attr.clone()))
            .collect())
    }

    /// Removes `rel`, in the directory `parent`: a directory with everything below it.
    fn remove_tree(&mut self, parent: Ino, rel: &[u8], attr: &Attr) -> io::Result<()> {
        let name = rel.rsplit(|&b| b == b'/').next().unwrap_or(rel);
        let dir = attr.kind == Kind::Dir;
        if dir {
            for (child, a) in self.children(attr.ino)? {
                self.remove_tree(attr.ino, &overlay::join(rel, &child), &a)?;
            }
            self.dirs.remove(rel);
        }
        self.call(|done| self.fs.unlink(parent, name, dir, done))
    }

    /// Writes all of `host`'s content, `mode` and `mtime` to `rel` (made as [`Self::target`]
    /// says) through a handle of its own, opened truncated: the upload waits for its release,
    /// and none of the old content is copied. Where the kernel opens files itself, CREATE
    /// answers no handle (fuse-no-open N2), so a new file is opened after it too.
    fn write_file(
        &mut self,
        rel: &[u8],
        host: &HostFile,
        mode: u32,
        mtime: i64,
        dirs: bool,
    ) -> io::Result<()> {
        let f = host.open()?;
        let p = self.target(rel, true, dirs)?;
        let ino = match &p.now {
            Some(a) => a.ino,
            None => {
                let (a, fh) = self.call(|done| self.fs.create(p.parent, p.name, mode, done))?;
                self.fs.release(fh);
                a.ino
            }
        };
        let fh = self
            .call(|done| self.fs.open(ino, true, true, false, done))?
            .fh;
        let mut buf = std::mem::take(&mut self.buf);
        buf.resize(UPLOAD_PIECE, 0);
        let written = self.write_from(&f, fh, &mut buf).and_then(|()| {
            let set = SetAttrs {
                mode: Some(mode),
                mtime: Some(mtime),
                ..SetAttrs::default()
            };
            self.call(|done| self.fs.setattr(ino, set, done)).map(drop)
        });
        self.fs.release(fh);
        self.buf = buf;
        written
    }

    /// Writes `host` as a new file that takes the name of the file at `rel`.
    fn replace_file(
        &mut self,
        rel: &[u8],
        host: &HostFile,
        meta: &overlay::Meta,
    ) -> io::Result<()> {
        let dir = rel.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let mut r = [0u8; 6];
        crate::staging::random(&mut r);
        let tmp = format!(".acola-0-{}.tmp", acola_proto::hex(&r));
        let tmp = [&rel[..dir], tmp.as_bytes()].concat();
        self.write_file(&tmp, host, meta.mode, meta.mtime, false)?;
        let p = self.place(&tmp, false)?;
        let p = p.ok_or_else(|| errno(libc::ENOENT))?;
        self.call(|done| (self.fs).rename(p.parent, p.name, p.parent, &rel[dir..], 0, done))
    }

    /// Writes all of `f` to the handle `fh` through `buf`.
    fn write_from(&self, f: &File, fh: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut off = 0u64;
        loop {
            let n = crate::fs::read_at(f, buf, off)?;
            if n == 0 {
                return Ok(());
            }
            let mut done = 0;
            while done < n {
                let at = off + done as u64;
                match self.fs.write(fh, at, &buf[done..n]).map_err(errno)? {
                    0 => return Err(io::ErrorKind::WriteZero.into()),
                    w => done += w as usize,
                }
            }
            off += n as u64;
        }
    }

    /// The host's file as `stamp` describes it, staged; none when it is or gets different.
    fn snapshot(
        &self,
        host: &HostFile,
        stamp: &Stamp,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Option<Blob>> {
        let f = host.open()?;
        if Stamp::of(&f.metadata()?) != *stamp {
            return Ok(None);
        }
        let (blob, to) = self.fs.staging().create()?;
        let mut copied = 0;
        loop {
            if stop() {
                return Ok(None);
            }
            match io::copy(&mut (&f).take(SNAPSHOT_PIECE), &mut &*to)? {
                0 => break,
                n => copied += n,
            }
        }
        let same = copied == stamp.size && Stamp::of(&f.metadata()?) == *stamp;
        Ok(same.then_some(blob))
    }

    /// The directory `rel` made where it is missing, with those above it; false when something
    /// else is there.
    pub fn make_dir(&mut self, rel: &[u8]) -> io::Result<bool> {
        Ok(self.dir(rel, true)?.is_some())
    }

    fn attr(&mut self, rel: &[u8]) -> io::Result<Option<Attr>> {
        Ok(self.place(rel, false)?.and_then(|p| p.now))
    }

    fn read_link(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        let a = self.attr(rel)?.ok_or_else(|| errno(libc::ENOENT))?;
        self.fs.readlink(a.ino).map_err(errno)
    }

    fn symlink(&mut self, rel: &[u8], target: &[u8], dirs: bool) -> io::Result<()> {
        let p = self.target(rel, false, dirs)?;
        self.call(|done| self.fs.symlink(p.parent, p.name, target, done))
            .map(drop)
    }
}

/// A pull: a directory where a pulled file goes is an error, not removed.
impl pull::Client for Replay<'_> {
    fn requests(&self) -> u64 {
        let c = self.fs.stats();
        c.dir_requests + c.read_requests + c.copy_requests
    }

    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Attr>> {
        self.attr(rel)
    }

    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        self.read_link(rel)
    }

    fn put_file(&mut self, rel: &[u8], host: &HostFile, mode: u32, mtime: i64) -> io::Result<()> {
        self.write_file(rel, host, mode, mtime, false)
    }

    fn put_symlink(&mut self, rel: &[u8], target: &[u8]) -> io::Result<()> {
        self.symlink(rel, target, false)
    }

    fn remove_empty_tree(&mut self, rel: &[u8]) -> io::Result<bool> {
        let mut dirs = vec![rel.to_vec()];
        let mut next = 0;
        while let Some(dir) = dirs.get(next).cloned() {
            let Some(ino) = self.dir(&dir, false)? else {
                return Ok(false);
            };
            for (name, a) in self.children(ino)? {
                if a.kind != Kind::Dir {
                    return Ok(false);
                }
                dirs.push(overlay::join(&dir, &name));
            }
            next += 1;
        }
        // Each only while it is empty: a file may come meanwhile.
        for dir in dirs.iter().rev() {
            if !stream::Client::remove_dir_if_empty(self, dir)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn remove(&mut self, rel: &[u8]) -> io::Result<()> {
        match self.place(rel, false)? {
            Some(p) if p.now.is_some() => {
                self.call(|done| self.fs.unlink(p.parent, p.name, false, done))
            }
            _ => Ok(()),
        }
    }
}

impl stream::Client for Replay<'_> {
    fn stream(
        &mut self,
        rel: &[u8],
        host: &HostFile,
        stamp: &Stamp,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<bool> {
        let Some(blob) = self.snapshot(host, stamp, stop)? else {
            return Ok(false);
        };
        let p = self.place(rel, true)?.ok_or_else(|| errno(libc::ENOTDIR))?;
        self.call(|done| {
            self.fs
                .put_whole(p.parent, p.name, Arc::new(blob), *stamp, done)
        })?;
        Ok(true)
    }

    fn held(&mut self, rel: &[u8]) -> io::Result<bool> {
        let a = self.attr(rel)?;
        Ok(a.is_some_and(|a| a.nlink > 1 || self.fs.is_served(a.ino)))
    }

    fn taken(&mut self, rel: &[u8]) -> io::Result<Option<bool>> {
        Ok((self.attr(rel)?).map_or(Some(true), |a| self.fs.taken(a.ino)))
    }

    /// True where no answer comes with nothing left to upload.
    fn wait_taken(&mut self, rel: &[u8]) -> io::Result<bool> {
        let mut idle = Instant::now();
        loop {
            if let Some(taken) = self.taken(rel)? {
                return Ok(taken);
            }
            if self.fs.upload_backlog() > 0 {
                idle = Instant::now();
            }
            if (self.stopped)() || idle.elapsed() > SETTLE {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool> {
        let Some(p) = self.place(rel, false)? else {
            return Ok(false);
        };
        if p.now.is_none_or(|a| a.kind != Kind::Dir) {
            return Ok(false);
        }
        match self.call(|done| self.fs.unlink(p.parent, p.name, true, done)) {
            Ok(()) => {
                self.dirs.remove(rel);
                Ok(true)
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// The copy-back: the upper layer's entry replaces whatever the client has at its path.
impl overlay::Client for Replay<'_> {
    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        self.read_link(rel)
    }

    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<overlay::Seen>> {
        Ok(self.attr(rel)?.map(|a| seen(&a)))
    }

    fn list(&mut self, rel: &[u8]) -> io::Result<Vec<(Vec<u8>, overlay::Seen)>> {
        let dir = self.dir(rel, false)?.ok_or_else(|| errno(libc::ENOTDIR))?;
        let entries = self.children(dir)?.into_iter();
        Ok(entries.map(|(name, a)| (name, seen(&a))).collect())
    }

    fn put(&mut self, rel: &[u8], upper: &HostFile, meta: &overlay::Meta) -> io::Result<()> {
        match meta.kind {
            overlay::Kind::Whiteout => match self.place(rel, false)? {
                Some(Place {
                    parent,
                    now: Some(a),
                    ..
                }) => self.remove_tree(parent, rel, &a),
                _ => Ok(()),
            },
            overlay::Kind::Symlink => {
                let target = upper.read_link()?;
                self.symlink(rel, &target, true)
            }
            // Its other names keep their content, as in the upper layer: a new file takes the
            // name. Under a name the client hides, should a lost link leave it there.
            overlay::Kind::File => match self.attr(rel)? {
                Some(a) if a.kind == Kind::File && (a.nlink > 1 || self.split.contains(&a.ino)) => {
                    self.split.insert(a.ino);
                    self.replace_file(rel, upper, meta)
                }
                _ => self.write_file(rel, upper, meta.mode, meta.mtime, true),
            },
            _ => Err(errno(libc::EOPNOTSUPP)),
        }
    }

    fn chmod(&mut self, rel: &[u8], mode: u32) -> io::Result<()> {
        let a = self.attr(rel)?.ok_or_else(|| errno(libc::ENOENT))?;
        let set = SetAttrs {
            mode: Some(mode),
            ..SetAttrs::default()
        };
        self.call(|done| self.fs.setattr(a.ino, set, done))
            .map(drop)
    }

    fn link(&mut self, rel: &[u8], first: &[u8]) -> io::Result<()> {
        let f = self.attr(first)?.ok_or_else(|| errno(libc::ENOENT))?;
        let p = self.target(rel, false, true)?;
        self.call(|done| self.fs.link(f.ino, p.parent, p.name, done))
            .map(drop)
    }

    fn dir(&mut self, rel: &[u8], mode: u32, only: Option<&[Vec<u8>]>) -> io::Result<()> {
        let p = self.place(rel, true)?.ok_or_else(|| errno(libc::ENOTDIR))?;
        let ino = match p.now {
            Some(a) if a.kind == Kind::Dir => {
                if a.mode & 0o7777 != mode {
                    let set = SetAttrs {
                        mode: Some(mode),
                        ..SetAttrs::default()
                    };
                    self.call(|done| self.fs.setattr(a.ino, set, done))?;
                }
                a.ino
            }
            now => {
                if let Some(a) = now {
                    self.remove_tree(p.parent, rel, &a)?;
                }
                self.call(|done| self.fs.mkdir(p.parent, p.name, mode, done))?
                    .ino
            }
        };
        self.dirs.insert(rel.to_vec(), ino);
        if let Some(only) = only {
            let only: HashSet<&[u8]> = only.iter().map(|n| &n[..]).collect();
            for (child, a) in self.children(ino)? {
                if !only.contains(&child[..]) {
                    self.remove_tree(ino, &overlay::join(rel, &child), &a)?;
                }
            }
        }
        Ok(())
    }
}
