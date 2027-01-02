//! `sys/inotify.h` (FreeBSD 15.0 and later), which `libc` lacks. Linux's interface and values,
//! but for the flags of `inotify_init1`. Looked up when used: an agent starts without them.

use std::ffi::CStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use libc::{c_char, c_int};

use crate::fs::{CopyThread, Spawn};

pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_Q_OVERFLOW: u32 = 0x4000;
pub const IN_IGNORED: u32 = 0x8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_NONBLOCK: c_int = libc::O_NONBLOCK;
pub const IN_CLOEXEC: c_int = libc::O_CLOEXEC;

#[repr(C)]
#[allow(non_camel_case_types, reason = "the C name, as in libc on Linux")]
pub struct inotify_event {
    pub wd: c_int,
    pub mask: u32,
    pub cookie: u32,
    pub len: u32,
}

/// `name` in the C library, as an `F`; none with errno ENOSYS.
///
/// # Safety
/// `F` is the type of a pointer to that function.
unsafe fn symbol<F: Copy>(name: &CStr) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<*mut libc::c_void>()) };
    // SAFETY: a valid C string; errno is this thread's; the type as the caller ensures.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if f.is_null() {
            *libc::__error() = libc::ENOSYS;
            return None;
        }
        Some(std::mem::transmute_copy(&f))
    }
}

type Init = unsafe extern "C" fn(c_int) -> c_int;
type AddWatch = unsafe extern "C" fn(c_int, *const c_char, u32) -> c_int;

/// # Safety
/// None needed: as `inotify_init1(2)`.
pub unsafe fn inotify_init1(flags: c_int) -> c_int {
    // SAFETY: its type in sys/inotify.h.
    unsafe { symbol::<Init>(c"inotify_init1").map_or(-1, |f| f(flags)) }
}

/// # Safety
/// `path` is a C string.
pub unsafe fn inotify_add_watch(fd: c_int, path: *const c_char, mask: u32) -> c_int {
    // SAFETY: its type in sys/inotify.h; `path` as the caller ensures.
    unsafe { symbol::<AddWatch>(c"inotify_add_watch").map_or(-1, |f| f(fd, path, mask)) }
}

/// A look at a directory through the mount takes this long at most.
const LOOK: Duration = Duration::from_secs(1);

/// Looks at directories through the build's mount, on a thread of its own: the agent serves the
/// file system above them, and must not wait for it when its session ends.
pub struct Looker {
    thread: CopyThread,
    /// Tells when a look that took too long is over.
    late: Option<mpsc::Receiver<()>>,
}

impl Looker {
    pub fn new() -> io::Result<Looker> {
        let thread = CopyThread::new("acola-look")?;
        Ok(Looker { thread, late: None })
    }

    /// Looks at `dir`, unless an earlier look still hangs. One the mount does not have, or not
    /// yet, needs none.
    pub fn look(&mut self, dir: PathBuf) {
        if (self.late.as_ref()).is_some_and(|l| l.try_recv() == Err(mpsc::TryRecvError::Empty)) {
            return;
        }
        let (tell, done) = mpsc::channel();
        self.thread.spawn(Box::new(move || {
            let _ = fs::symlink_metadata(dir);
            let _ = tell.send(());
        }));
        self.late = done.recv_timeout(LOOK).is_err().then_some(done);
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::platform::Inotify;
    use crate::platform::inotify::tests::{next, run};
    use crate::stream::{Event, Watcher};

    /// `upper` shown at `seen` by a file system of type `fs`, until dropped; none where a user
    /// may not mount it.
    struct Mounted(tempfile::TempDir);

    impl Mounted {
        fn new(fs: &str) -> Option<Mounted> {
            let t = tempfile::tempdir().unwrap();
            let (upper, seen) = (t.path().join("upper"), t.path().join("seen"));
            fs::create_dir_all(upper.join("d")).unwrap();
            fs::create_dir(&seen).unwrap();
            let (upper, seen) = (upper.to_str().unwrap(), seen.to_str().unwrap());
            run("mount", &["-t", fs, upper, seen]).map(|_| Mounted(t))
        }

        fn at(&self, p: &str) -> PathBuf {
            self.0.path().join(p)
        }
    }

    impl Drop for Mounted {
        fn drop(&mut self) {
            run("umount", &[self.at("seen").to_str().unwrap()]);
        }
    }

    /// The plain mode's output directories: also the first file in a directory nullfs showed
    /// before it was watched.
    #[test]
    fn closes_through_nullfs_are_reported() {
        let Some(m) = Mounted::new("nullfs") else {
            eprintln!("skipped: nullfs cannot be mounted");
            return;
        };
        fs::read_dir(m.at("seen/d")).unwrap();
        let mut w = Inotify::new(m.at("upper")).unwrap().through(m.at("seen"));
        for dir in ["", "d"] {
            w.watch(dir.as_bytes()).unwrap();
        }
        let file = |p: &str| Event::File(p.into());
        for f in ["f", "d/f"] {
            fs::write(m.at("seen").join(f), "x").unwrap();
            assert_eq!(next(&mut w), [file(f)]);
            fs::write(m.at("seen").join(f), "y").unwrap();
            assert_eq!(next(&mut w), [file(f)], "again");
        }
        fs::create_dir(m.at("seen/new")).unwrap();
        assert_eq!(next(&mut w), [Event::Dir(b"new".to_vec())]);
        w.watch(b"new").unwrap();
        fs::write(m.at("seen/new/f"), "x").unwrap();
        assert_eq!(next(&mut w), [file("new/f")]);
        // Reported twice, by nullfs and below it.
        fs::rename(m.at("seen/f"), m.at("seen/g")).unwrap();
        assert!(w.events().iter().all(|e| *e == file("g")));
    }

    /// The overlay mode's upper layer: files moved into place, and those written again or held
    /// open after the watcher saw them. The first close of a new file is not.
    #[test]
    fn what_unionfs_reports() {
        let Some(m) = Mounted::new("unionfs") else {
            eprintln!("skipped: unionfs cannot be mounted");
            return;
        };
        let mut w = Inotify::new(m.at("upper")).unwrap();
        w.watch(b"").unwrap();
        let file = |p: &str| Event::File(p.into());
        fs::write(m.at("seen/tmp"), "x").unwrap();
        fs::rename(m.at("seen/tmp"), m.at("seen/f")).unwrap();
        // Where unionfs_create() tells, or the close comes late, `tmp` is reported too.
        let mut seen = next(&mut w);
        seen.retain(|e| *e != file("tmp"));
        assert_eq!(seen, [file("f")]);

        let mut held = File::create(m.at("seen/held")).unwrap();
        assert!(w.events().is_empty());
        io::Write::write_all(&mut held, b"x").unwrap();
        assert!(w.events().is_empty());
        drop(held);
        assert_eq!(next(&mut w), [file("held")]);
        fs::write(m.at("seen/held"), "y").unwrap();
        assert_eq!(next(&mut w), [file("held")]);
    }
}
