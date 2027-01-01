//! Linux's watcher of the build's results (overlay-mode V3, pull-files P4).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use super::{c, cvt};
use crate::overlay::join;
use crate::pull::path_of;
use crate::stream::{Event, Stamp, Watcher};

const MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;
/// An event without its name.
const HEAD: usize = size_of::<libc::inotify_event>();

/// inotify on the directories below `root`.
pub struct Inotify {
    root: PathBuf,
    file: File,
    /// The path of each watched directory; a moved one is watched again, which keeps its
    /// number.
    dirs: HashMap<i32, Vec<u8>>,
}

impl Inotify {
    pub fn new(root: PathBuf) -> io::Result<Inotify> {
        // SAFETY: no memory is passed; the descriptor is ours.
        let file = unsafe {
            let fd = cvt(libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC))?;
            File::from_raw_fd(fd)
        };
        let dirs = HashMap::new();
        Ok(Inotify { root, file, dirs })
    }

    fn path(&self, rel: &[u8]) -> PathBuf {
        self.root.join(path_of(rel))
    }

    fn event(&mut self, wd: i32, mask: u32, name: &[u8]) -> Option<Event> {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            return Some(Event::Lost);
        }
        if mask & libc::IN_IGNORED != 0 {
            self.dirs.remove(&wd);
            return None;
        }
        let rel = join(self.dirs.get(&wd)?, name);
        if mask & libc::IN_ISDIR != 0 {
            return Some(Event::Dir(rel));
        }
        // A new file is whole only once closed; a link to another raises no more than this.
        let whole = mask & libc::IN_CREATE == 0
            || fs::symlink_metadata(self.path(&rel)).is_ok_and(|m| m.nlink() > 1);
        whole.then_some(Event::File(rel))
    }
}

impl Watcher for Inotify {
    fn watch(&mut self, dir: &[u8]) -> io::Result<()> {
        let p = c(&self.path(dir))?;
        // SAFETY: a valid descriptor and C string.
        let wd = cvt(unsafe { libc::inotify_add_watch(self.file.as_raw_fd(), p.as_ptr(), MASK) })?;
        self.dirs.insert(wd, dir.to_vec());
        Ok(())
    }

    fn list(&mut self, dir: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        (fs::read_dir(self.path(dir))?)
            .map(|e| {
                let e = e?;
                Ok((e.file_name().into_vec(), e.file_type()?.is_dir()))
            })
            .collect()
    }

    fn changed(&mut self, rel: &[u8]) -> io::Result<i64> {
        Ok(Stamp::of(&fs::symlink_metadata(self.path(rel))?).ctime)
    }

    fn events(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 << 10];
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) => return out,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return out,
                Err(_) => {
                    out.push(Event::Lost);
                    return out;
                }
            };
            let mut b = &buf[..n];
            while b.len() >= HEAD {
                // SAFETY: HEAD bytes of plain data, at any alignment.
                let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(b.as_ptr().cast()) };
                let end = HEAD + e.len as usize;
                let name = b.get(HEAD..end).unwrap_or_default();
                let name = name.split(|&b| b == 0).next().unwrap_or_default();
                out.extend(self.event(e.wd, e.mask, name));
                b = b.get(end..).unwrap_or_default();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's own events, for what builds do.
    #[test]
    fn inotify_reports_what_builds_do() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("d")).unwrap();
        let mut w = Inotify::new(root.into()).unwrap();
        w.watch(b"").unwrap();
        w.watch(b"d").unwrap();
        let file = |p: &str| Event::File(p.into());

        fs::write(root.join("d/f"), "x").unwrap();
        assert_eq!(w.events(), [file("d/f")]);
        fs::rename(root.join("d/f"), root.join("g")).unwrap();
        assert_eq!(w.events(), [file("g")]);
        fs::hard_link(root.join("g"), root.join("d/h")).unwrap();
        assert_eq!(w.events(), [file("d/h")]);
        fs::read(root.join("g")).unwrap();
        assert!(w.events().is_empty());

        // A watched directory renamed: watched again, it reports under its new path.
        fs::rename(root.join("d"), root.join("e")).unwrap();
        assert_eq!(w.events(), [Event::Dir(b"e".to_vec())]);
        w.watch(b"e").unwrap();
        fs::write(root.join("e/h"), "y").unwrap();
        assert_eq!(w.events(), [file("e/h")]);
        assert_eq!(w.list(b"e").unwrap(), [(b"h".to_vec(), false)]);
        assert!(w.changed(b"e/h").unwrap() > 0);

        fs::remove_dir_all(root.join("e")).unwrap();
        assert!(w.events().is_empty());
        assert!(w.watch(b"e").is_err());
    }
}
