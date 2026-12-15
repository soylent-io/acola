//! A copy-back through the file system (change overlay-mode V3): each result of the upper layer
//! is made again in [`Fs`] as the build would have made it through FUSE, so it is staged,
//! journaled and uploaded as any other result (native-protocol D13), and the client's applier
//! checks it the same way.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use acola_proto::Kind;

use crate::fs::{Attr, Done, Errno, Fs, Ino, ROOT, SetAttrs};
use crate::overlay::{self, Client, Meta, Seen};

/// How long an answer from the client may take.
const ANSWER: Duration = Duration::from_secs(600);
/// How often a wait for an answer looks at the link.
const POLL: Duration = Duration::from_secs(1);
/// Content goes into the file system in pieces of this size.
const PIECE: usize = 1 << 20;

/// [`Client`] over the session's file system.
pub struct Replay<'a> {
    pub fs: &'a Fs,
    /// Whether the link to the client is gone: then nothing waits for its answers.
    pub stopped: &'a dyn Fn() -> bool,
}

fn errno(e: Errno) -> io::Error {
    io::Error::from_raw_os_error(e)
}

/// Where `rel` is: its parent directory, its name, and what is there now.
struct Place {
    parent: Ino,
    name: Vec<u8>,
    now: Option<Attr>,
}

impl Replay<'_> {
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

    fn lookup(&self, parent: Ino, name: &[u8]) -> io::Result<Option<Attr>> {
        self.call(|done| self.fs.lookup(parent, name, done))
    }

    /// Resolves `rel`; None when a directory above it is missing or not a directory.
    fn place(&self, rel: &[u8]) -> io::Result<Option<Place>> {
        let mut parent = ROOT;
        let mut names = rel.split(|&b| b == b'/').peekable();
        while let Some(name) = names.next() {
            let now = self.lookup(parent, name)?;
            if names.peek().is_none() {
                return Ok(Some(Place {
                    parent,
                    name: name.to_vec(),
                    now,
                }));
            }
            match now {
                Some(a) if a.kind == Kind::Dir => parent = a.ino,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    fn must_place(&self, rel: &[u8]) -> io::Result<Place> {
        self.place(rel)?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn children(&self, dir: Ino) -> io::Result<Vec<(Vec<u8>, Attr)>> {
        let fh = self.call(|done| self.fs.opendir(dir, done))?;
        let items = self.fs.readdir(fh).unwrap_or_default();
        self.fs.releasedir(fh);
        Ok(items
            .iter()
            .filter(|i| &*i.name != b"." && &*i.name != b"..")
            .map(|i| (i.name.to_vec(), i.attr.clone()))
            .collect())
    }

    /// Removes `name` in `parent`, a directory with everything below it.
    fn remove(&self, parent: Ino, name: &[u8], attr: &Attr) -> io::Result<()> {
        let dir = attr.kind == Kind::Dir;
        if dir {
            for (child, a) in self.children(attr.ino)? {
                self.remove(attr.ino, &child, &a)?;
            }
        }
        self.call(|done| self.fs.unlink(parent, name, dir, done))
    }

    fn clear(&self, p: &Place) -> io::Result<()> {
        match &p.now {
            Some(a) => self.remove(p.parent, &p.name, a),
            None => Ok(()),
        }
    }

    /// Writes the upper file's content into `p` without a handle, as the kernel does when it
    /// opens files itself (fuse-no-open N2): a size of 0 first for a file there, so none of its
    /// old content is copied.
    fn write_file(&self, p: Place, upper: &Path, meta: &Meta) -> io::Result<()> {
        let ino = match &p.now {
            Some(a) if a.kind == Kind::File => {
                let set = SetAttrs {
                    size: Some(0),
                    ..SetAttrs::default()
                };
                self.call(|done| self.fs.setattr(a.ino, set, done))?;
                a.ino
            }
            _ => {
                self.clear(&p)?;
                let (a, fh) =
                    self.call(|done| self.fs.create(p.parent, &p.name, meta.mode, done))?;
                self.fs.release(fh);
                a.ino
            }
        };
        let f = File::open(upper)?;
        let mut buf = vec![0u8; PIECE];
        let mut off = 0u64;
        loop {
            let n = crate::fs::read_at(&f, &mut buf, off)?;
            if n == 0 {
                break;
            }
            let mut done = 0;
            while done < n {
                let at = off + done as u64;
                let w = self.call(|d| self.fs.write_ino(ino, at, false, &buf[done..n], d))?;
                if w == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                done += w as usize;
            }
            off += n as u64;
        }
        let set = SetAttrs {
            mode: Some(meta.mode),
            mtime: Some(meta.mtime),
            ..SetAttrs::default()
        };
        self.call(|done| self.fs.setattr(ino, set, done)).map(drop)
    }
}

impl Client for Replay<'_> {
    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        let a = (self.place(rel)?.and_then(|p| p.now))
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        self.fs.readlink(a.ino).map_err(errno)
    }

    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Seen>> {
        Ok(self.place(rel)?.and_then(|p| p.now).map(|a| Seen {
            kind: a.kind,
            size: a.size,
            mtime: a.mtime,
        }))
    }

    fn put(&mut self, rel: &[u8], upper: &Path, meta: &Meta) -> io::Result<()> {
        match meta.kind {
            overlay::Kind::Whiteout => match self.place(rel)? {
                Some(p) => self.clear(&p),
                None => Ok(()),
            },
            overlay::Kind::Symlink => {
                let p = self.must_place(rel)?;
                self.clear(&p)?;
                let target = std::fs::read_link(upper)?;
                let target = std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str());
                self.call(|done| self.fs.symlink(p.parent, &p.name, target, done))
                    .map(drop)
            }
            overlay::Kind::File => {
                let p = self.must_place(rel)?;
                self.write_file(p, upper, meta)
            }
            _ => Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
        }
    }

    fn link(&mut self, rel: &[u8], first: &[u8]) -> io::Result<()> {
        let p = self.must_place(rel)?;
        let f = self
            .must_place(first)?
            .now
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        self.clear(&p)?;
        self.call(|done| self.fs.link(f.ino, p.parent, &p.name, done))
            .map(drop)
    }

    fn dir(&mut self, rel: &[u8], mode: u32, only: Option<&[Vec<u8>]>) -> io::Result<()> {
        let p = self.must_place(rel)?;
        let ino = match &p.now {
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
            _ => {
                self.clear(&p)?;
                self.call(|done| self.fs.mkdir(p.parent, &p.name, mode, done))?
                    .ino
            }
        };
        if let Some(only) = only {
            for (child, a) in self.children(ino)? {
                if !only.contains(&child) {
                    self.remove(ino, &child, &a)?;
                }
            }
        }
        Ok(())
    }
}
