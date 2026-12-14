//! FUSE requests per opcode and their time to reply (fuse-dispatch design.md F1).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

macro_rules! ops {
    ($($op:ident $name:literal),* $(,)?) => {
        /// The opcodes counted.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Op { $($op),* }

        impl Op {
            pub const ALL: &[Op] = &[$(Op::$op),*];
            /// Stats names: requests, and nanoseconds to reply.
            const NAMES: &[(&str, &str)] = &[$((concat!("fuse_", $name), concat!("fuse_", $name, "_ns"))),*];
        }
    };
}

ops! {
    Lookup "lookup", Forget "forget", Getattr "getattr", Setattr "setattr",
    Readlink "readlink", Mknod "mknod", Mkdir "mkdir", Unlink "unlink", Rmdir "rmdir",
    Symlink "symlink", Rename "rename", Link "link", Open "open", Read "read", Write "write",
    Flush "flush", Release "release", Fsync "fsync", Opendir "opendir", Readdir "readdir",
    Readdirplus "readdirplus", Releasedir "releasedir", Statfs "statfs", Create "create",
}

const N: usize = Op::ALL.len();

#[derive(Debug, Default)]
pub struct Meter {
    requests: [AtomicU64; N],
    ns: [AtomicU64; N],
}

impl Meter {
    /// Times a request from now until the guard drops: after its reply, or with it unsent.
    pub fn start(self: &Arc<Self>, op: Op) -> Timed {
        Timed {
            meter: self.clone(),
            op,
            start: Instant::now(),
        }
    }

    /// Counts a request that has no reply (FORGET).
    pub fn count(&self, op: Op) {
        self.requests[op as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// `fuse_<op>` and `fuse_<op>_ns` for each opcode that occurred.
    pub fn list(&self) -> Vec<(&'static str, u64)> {
        let mut out = Vec::new();
        for (i, &(requests, ns)) in Op::NAMES.iter().enumerate() {
            let n = self.requests[i].load(Ordering::Relaxed);
            if n > 0 {
                out.push((requests, n));
                out.push((ns, self.ns[i].load(Ordering::Relaxed)));
            }
        }
        out
    }
}

/// A request in flight; moved into its reply callback.
pub struct Timed {
    meter: Arc<Meter>,
    op: Op,
    start: Instant,
}

impl Drop for Timed {
    fn drop(&mut self) {
        let i = self.op as usize;
        self.meter.requests[i].fetch_add(1, Ordering::Relaxed);
        self.meter.ns[i].fetch_add(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_each_request_once_with_its_time() {
        let m = Arc::new(Meter::default());
        let t = m.start(Op::Lookup);
        std::thread::sleep(std::time::Duration::from_millis(2));
        drop(t);
        // A reply callback dropped without being called still counts once.
        let done: Box<dyn FnOnce()> = {
            let t = m.start(Op::Read);
            Box::new(move || drop(t))
        };
        drop(done);
        m.count(Op::Forget);
        let l = m.list();
        let get = |n: &str| l.iter().find(|(k, _)| *k == n).map(|&(_, v)| v);
        assert_eq!(get("fuse_lookup"), Some(1));
        assert!(get("fuse_lookup_ns").unwrap() >= 2_000_000);
        assert_eq!(get("fuse_read"), Some(1));
        assert_eq!(get("fuse_forget"), Some(1));
        assert_eq!(get("fuse_forget_ns"), Some(0));
        // Opcodes that did not occur are left out.
        assert_eq!(get("fuse_write"), None);
        assert_eq!(l.len(), 6);
    }

    #[test]
    fn names_follow_the_opcodes() {
        assert_eq!(Op::NAMES.len(), Op::ALL.len());
        assert_eq!(Op::NAMES[Op::Readdirplus as usize].0, "fuse_readdirplus");
    }
}
