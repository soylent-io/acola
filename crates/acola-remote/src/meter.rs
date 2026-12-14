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
            /// Stats names: requests (`FUSE_OP`), and nanoseconds to reply (`FUSE_OP_NS`).
            const NAMES: &[(&str, &str)] = &[$((concat!("fuse_op ", $name), concat!("fuse_op_ns ", $name))),*];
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

/// One opcode's counters on a cache line of their own, so readers on other CPUs counting other
/// opcodes do not contend for it.
#[derive(Debug, Default)]
#[repr(align(64))]
struct Slot {
    requests: AtomicU64,
    ns: AtomicU64,
}

#[derive(Debug, Default)]
pub struct Meter {
    slots: [Slot; Op::NAMES.len()],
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
        self.slots[op as usize]
            .requests
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Both stats of each opcode that occurred.
    pub fn list(&self) -> Vec<(&'static str, u64)> {
        let mut out = Vec::new();
        for (slot, &(requests, ns)) in self.slots.iter().zip(Op::NAMES) {
            let n = slot.requests.load(Ordering::Relaxed);
            if n > 0 {
                out.push((requests, n));
                out.push((ns, slot.ns.load(Ordering::Relaxed)));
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
        let slot = &self.meter.slots[self.op as usize];
        slot.requests.fetch_add(1, Ordering::Relaxed);
        slot.ns
            .fetch_add(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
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
        assert_eq!(get("fuse_op lookup"), Some(1));
        assert!(get("fuse_op_ns lookup").unwrap() >= 2_000_000);
        assert_eq!(get("fuse_op read"), Some(1));
        assert_eq!(get("fuse_op forget"), Some(1));
        assert_eq!(get("fuse_op_ns forget"), Some(0));
        // Opcodes that did not occur are left out.
        assert_eq!(get("fuse_op write"), None);
        assert_eq!(l.len(), 6);
    }

    #[test]
    fn names_carry_the_shared_prefixes() {
        for &(requests, ns) in Op::NAMES {
            let op = requests.strip_prefix(acola_proto::FUSE_OP).unwrap();
            assert_eq!(ns.strip_prefix(acola_proto::FUSE_OP_NS), Some(op));
        }
        assert_eq!(Op::NAMES[Op::Readdirplus as usize].0, "fuse_op readdirplus");
    }
}
