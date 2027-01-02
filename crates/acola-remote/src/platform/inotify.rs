//! The watcher of the build's results on Linux and FreeBSD (overlay-mode V3, pull-files P4).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
use freebsd as sys;
#[cfg(target_os = "linux")]
use libc as sys;

use super::{c, cvt};
use crate::hostfile::HostFile;
use crate::overlay::join;
use crate::pull::path_of;
use crate::stream::{Event, Stamp, Watcher};

const MASK: u32 = sys::IN_CLOSE_WRITE
    | sys::IN_MOVED_TO
    | sys::IN_CREATE
    | sys::IN_ONLYDIR
    | sys::IN_DONT_FOLLOW
    | sys::IN_EXCL_UNLINK;
/// FreeBSD looks every entry of a directory up before it watches it, and fails with ENOENT when
/// one is gone by then, or is a whiteout.
const WATCH_TRIES: u32 = if cfg!(target_os = "freebsd") { 10 } else { 1 };
/// An event without its name.
const HEAD: usize = size_of::<sys::inotify_event>();

/// inotify on the directories below `root`.
pub struct Inotify {
    root: PathBuf,
    file: File,
    /// The path of each watched directory; a moved one is watched again, which keeps its
    /// number.
    dirs: HashMap<i32, Vec<u8>>,
    /// Where nullfs shows the directories below `root` to the build.
    #[cfg(target_os = "freebsd")]
    mount: Option<(PathBuf, sys::Looker)>,
}

impl Inotify {
    pub fn new(root: PathBuf) -> io::Result<Inotify> {
        // SAFETY: no memory is passed; the descriptor is ours.
        let file = unsafe {
            let fd = cvt(sys::inotify_init1(sys::IN_NONBLOCK | sys::IN_CLOEXEC))?;
            File::from_raw_fd(fd)
        };
        Ok(Inotify {
            root,
            file,
            dirs: HashMap::new(),
            #[cfg(target_os = "freebsd")]
            mount: None,
        })
    }

    /// The build writes to the directories below the root through bind mounts, or nullfs, on the
    /// same paths below `mount`. nullfs learns of a watch below it only with the next operation
    /// on the directory, and the kernel reports no close of a file made before that.
    #[cfg_attr(
        target_os = "linux",
        allow(
            unused_mut,
            unused_variables,
            reason = "a bind mount shows the same directory"
        )
    )]
    pub fn through(mut self, mount: PathBuf) -> Inotify {
        #[cfg(target_os = "freebsd")]
        {
            self.mount = sys::Looker::new().ok().map(|l| (mount, l));
        }
        self
    }

    /// The file's metadata. FreeBSD reports a file's close to the directories its name cache has
    /// it in, and unionfs leaves a new file out: this lookup puts it there.
    fn look_up(&self, rel: &[u8]) -> io::Result<fs::Metadata> {
        fs::symlink_metadata(self.path(rel))
    }

    fn path(&self, rel: &[u8]) -> PathBuf {
        self.root.join(path_of(rel))
    }

    fn event(&mut self, wd: i32, mask: u32, name: &[u8]) -> Option<Event> {
        if mask & sys::IN_Q_OVERFLOW != 0 {
            return Some(Event::Lost);
        }
        if mask & sys::IN_IGNORED != 0 {
            self.dirs.remove(&wd);
            return None;
        }
        let rel = join(self.dirs.get(&wd)?, name);
        if mask & sys::IN_ISDIR != 0 {
            return Some(Event::Dir(rel));
        }
        // A new file is whole only once closed; a link to another raises no more than this.
        let whole = mask & sys::IN_CREATE == 0 || self.look_up(&rel).is_ok_and(|m| m.nlink() > 1);
        whole.then_some(Event::File(rel))
    }
}

impl Watcher for Inotify {
    fn watch(&mut self, dir: &[u8]) -> io::Result<()> {
        // Through a symlink above it, this would be the watch of another directory, which would
        // report under this path from now on.
        let at = HostFile::new(&self.root, dir);
        if !at.meta()?.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        let p = c(&at.path())?;
        let mut tries = WATCH_TRIES;
        let wd = loop {
            tries -= 1;
            // SAFETY: a valid descriptor and C string.
            match cvt(unsafe { sys::inotify_add_watch(self.file.as_raw_fd(), p.as_ptr(), MASK) }) {
                Err(e)
                    if e.raw_os_error() == Some(libc::ENOENT) && tries > 0 && at.meta().is_ok() => {
                }
                r => break r?,
            }
        };
        self.dirs.insert(wd, dir.to_vec());
        #[cfg(target_os = "freebsd")]
        if let Some((mount, looker)) = &mut self.mount {
            looker.look(mount.join(path_of(dir)));
        }
        Ok(())
    }

    fn list(&mut self, dir: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        (fs::read_dir(self.path(dir))?)
            .map(|e| {
                let e = e?;
                let (name, is_dir) = (e.file_name().into_vec(), e.file_type()?.is_dir());
                if cfg!(target_os = "freebsd") && !is_dir {
                    let _ = self.look_up(&join(dir, &name));
                }
                Ok((name, is_dir))
            })
            .collect()
    }

    fn changed(&mut self, rel: &[u8]) -> io::Result<i64> {
        Ok(Stamp::of(&self.look_up(rel)?).ctime)
    }

    /// A read lease is refused while the file is open for writing. Held for a moment: an open for
    /// writing meanwhile waits for its end.
    #[cfg(target_os = "linux")]
    fn at_rest(&mut self, rel: &[u8]) -> bool {
        /// Not in `libc` for every target.
        const F_SETSIG: libc::c_int = 10;
        let f = HostFile::new(&self.root, rel).open();
        // SAFETY: a valid descriptor, which ends the lease when it is closed. The signal of that
        // open, SIGIO by default, would end the agent: SIGURG is ignored.
        f.is_ok_and(|f| unsafe {
            libc::fcntl(f.as_raw_fd(), F_SETSIG, libc::SIGURG) == 0
                && libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) == 0
        })
    }

    /// FreeBSD does not tell: a later close or move does, or the end sends the file.
    #[cfg(target_os = "freebsd")]
    fn at_rest(&mut self, _: &[u8]) -> bool {
        false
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
                let e: sys::inotify_event = unsafe { std::ptr::read_unaligned(b.as_ptr().cast()) };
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

    /// What `cmd` prints; none when it fails.
    pub(super) fn run(cmd: &str, args: &[&str]) -> Option<String> {
        let _g = crate::platform::spawn_guard();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        (out.status.success()).then(|| String::from_utf8(out.stdout).unwrap())
    }

    /// The next events, waited for: a process another test starts meanwhile has a written file
    /// open too, until its exec, and the close comes then.
    pub(super) fn next(w: &mut Inotify) -> Vec<Event> {
        for _ in 0..1000 {
            let e = w.events();
            if !e.is_empty() {
                return e;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Vec::new()
    }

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
        assert_eq!(next(&mut w), [file("d/f")]);
        fs::rename(root.join("d/f"), root.join("g")).unwrap();
        assert_eq!(next(&mut w), [file("g")]);
        fs::hard_link(root.join("g"), root.join("d/h")).unwrap();
        assert_eq!(next(&mut w), [file("d/h")]);
        fs::read(root.join("g")).unwrap();
        assert!(w.events().is_empty());

        // A watched directory renamed: watched again, it reports under its new path.
        fs::rename(root.join("d"), root.join("e")).unwrap();
        assert_eq!(next(&mut w), [Event::Dir(b"e".to_vec())]);
        w.watch(b"e").unwrap();
        fs::write(root.join("e/h"), "y").unwrap();
        // FreeBSD reports its other name too.
        assert!(next(&mut w).contains(&file("e/h")));
        assert_eq!(w.list(b"e").unwrap(), [(b"h".to_vec(), false)]);
        assert!(w.changed(b"e/h").unwrap() > 0);

        // Not watched through a symlink above it, which would rename the first watch.
        fs::create_dir(root.join("e/x")).unwrap();
        w.watch(b"e/x").unwrap();
        std::os::unix::fs::symlink("e", root.join("l")).unwrap();
        for l in [&b"l/x"[..], b"l"] {
            let e = w.watch(l).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
        }
        w.events();
        fs::write(root.join("e/x/f"), "x").unwrap();
        assert_eq!(next(&mut w), [file("e/x/f")]);

        fs::remove_dir_all(root.join("e")).unwrap();
        assert!(w.events().is_empty());
        assert!(w.watch(b"e").is_err());
    }

    /// Also while a build opens the file for writing again and again: neither it nor the agent is
    /// disturbed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_open_for_writing_is_not_at_rest() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        let mut w = Inotify::new(dir.path().into()).unwrap();
        // A process another test starts meanwhile has the file open too, until its exec.
        let rests = |w: &mut Inotify| {
            (0..500).any(|_| {
                w.at_rest(b"f") || {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    false
                }
            })
        };
        let held = File::create(&p).unwrap();
        assert!(!w.at_rest(b"f"));
        drop(held);
        assert!(rests(&mut w));
        let _read = File::open(&p).unwrap();
        assert!(rests(&mut w));
        assert!(!w.at_rest(b"gone"));
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                for _ in 0..2000 {
                    File::options().append(true).open(&p).unwrap();
                }
            });
            while !writer.is_finished() {
                w.at_rest(b"f");
            }
        });
        assert!(rests(&mut w));
    }

    /// A build makes and removes files in the directory meanwhile.
    #[test]
    fn a_busy_directory_is_watched() {
        let dir = tempfile::tempdir().unwrap();
        let busy = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|s| {
            s.spawn(|| {
                while busy.load(std::sync::atomic::Ordering::Relaxed) {
                    for n in 0..8 {
                        fs::write(dir.path().join(n.to_string()), "").unwrap();
                    }
                    for n in 0..8 {
                        fs::remove_file(dir.path().join(n.to_string())).unwrap();
                    }
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            });
            let failed = (0..200)
                .filter(|_| (Inotify::new(dir.path().into()).unwrap().watch(b"")).is_err())
                .count();
            busy.store(false, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(failed, 0);
        });
    }

    /// More events than the kernel's queue holds: some are lost, and it says so.
    #[test]
    fn a_full_queue_is_lost_events() {
        let max = match cfg!(target_os = "linux") {
            true => fs::read_to_string("/proc/sys/fs/inotify/max_queued_events").ok(),
            false => run("sysctl", &["-n", "vfs.inotify.max_queued_events"]),
        };
        let max = max.unwrap();
        let max: usize = max.trim().parse().unwrap();
        if max > 1 << 17 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut w = Inotify::new(dir.path().into()).unwrap();
        w.watch(b"").unwrap();
        // Two names, or equal events in a row count once.
        let names = [dir.path().join("a"), dir.path().join("b")];
        fs::write(&names[0], "").unwrap();
        for i in 0..=max {
            fs::rename(&names[i % 2], &names[(i + 1) % 2]).unwrap();
        }
        assert!(w.events().contains(&Event::Lost));
    }
}
