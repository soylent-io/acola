//! Task 9.2: FUSE passthrough (design.md D28) with fuser and no libfuse. Serves one file, `big`,
//! backed by BACKING (created at MIB MiB if its size differs), and reads it through the mount
//! with read(2) and mmap against the backing file itself.
//! Usage: passthrough-check MOUNTPOINT BACKING [MIB [off]]; `off` replies to opens without a
//! backing file, as the baseline.
//! Run it inside the agent script's namespaces (`unshare --user --map-root-user --mount --pid
//! --fork`) and as root, to see who may register a backing file.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fuser::{
    BackingId, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData,
    ReplyEntry, ReplyOpen, Request,
};

const HOUR: Duration = Duration::from_secs(3600);
const ROOT: u64 = 1;
const BIG: u64 = 2;
const CHUNK: usize = 1 << 20;

#[derive(Default)]
struct Counters {
    opens: AtomicU64,
    reads: AtomicU64,
    passthrough: AtomicU64,
    backing_error: Mutex<Option<String>>,
    offered: Mutex<Option<bool>>,
}

struct Fs {
    backing: File,
    len: u64,
    want: bool,
    c: Arc<Counters>,
    // One backing id per inode, kept while the file is open (fuser's note on `open_backing`).
    id: Mutex<Option<BackingId>>,
}

fn attr(ino: u64, len: u64) -> FileAttr {
    let (kind, perm, size) = if ino == ROOT {
        (FileType::Directory, 0o755, 0)
    } else {
        (FileType::RegularFile, 0o644, len)
    };
    FileAttr {
        ino: INodeNo(ino),
        size,
        blocks: size.div_ceil(512),
        atime: SystemTime::UNIX_EPOCH,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: SystemTime::UNIX_EPOCH,
        crtime: SystemTime::UNIX_EPOCH,
        kind,
        perm,
        nlink: 1,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> std::io::Result<()> {
        let offered = cfg.capabilities().contains(InitFlags::FUSE_PASSTHROUGH);
        *self.c.offered.lock().unwrap() = Some(offered);
        if self.want && offered {
            cfg.add_capabilities(InitFlags::FUSE_PASSTHROUGH)
                .expect("offered");
            // The kernel takes passthrough only with a stacking depth of at least 1.
            let _ = cfg.set_max_stack_depth(1);
        }
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent.0 == ROOT && name == "big" {
            reply.entry(&HOUR, &attr(BIG, self.len), Generation(0));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match ino.0 {
            ROOT | BIG => reply.attr(&HOUR, &attr(ino.0, self.len)),
            _ => reply.error(Errno::ENOENT),
        }
    }

    fn open(&self, _req: &Request, _ino: INodeNo, _f: OpenFlags, _k: bool, reply: ReplyOpen) {
        self.c.opens.fetch_add(1, Relaxed);
        if self.want {
            let mut id = self.id.lock().unwrap();
            if id.is_none() {
                match reply.open_backing(&self.backing) {
                    Ok(b) => *id = Some(b),
                    Err(e) => *self.c.backing_error.lock().unwrap() = Some(e.to_string()),
                }
            }
            if let Some(b) = id.as_ref() {
                self.c.passthrough.fetch_add(1, Relaxed);
                return reply.opened_passthrough(FileHandle(0), FopenFlags::empty(), b);
            }
        }
        reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.c.reads.fetch_add(1, Relaxed);
        let mut buf = vec![0; size as usize];
        match self.backing.read_at(&mut buf, offset) {
            Ok(n) => reply.data(&buf[..n]),
            Err(e) => reply.error(e.into()),
        }
    }
}

/// Reads `path` to its end with 1 MiB read(2)s; returns bytes and a checksum.
fn read_all(path: &Path) -> (u64, u64) {
    let mut f = File::open(path).expect("open");
    let mut buf = vec![0u8; CHUNK];
    let (mut n, mut sum) = (0u64, 0u64);
    loop {
        let k = f.read(&mut buf).expect("read");
        if k == 0 {
            return (n, sum);
        }
        n += k as u64;
        sum = buf[..k]
            .iter()
            .step_by(4096)
            .fold(sum, |s, &b| s.wrapping_add(b as u64));
    }
}

/// Maps `path` and touches every byte; returns bytes and the same checksum as `read_all`.
fn mmap_all(path: &Path) -> (u64, u64) {
    use std::os::fd::AsRawFd;
    let f = File::open(path).expect("open");
    let len = f.metadata().expect("stat").len() as usize;
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            f.as_raw_fd(),
            0,
        )
    };
    assert_ne!(
        p,
        libc::MAP_FAILED,
        "mmap: {}",
        std::io::Error::last_os_error()
    );
    let s = unsafe { std::slice::from_raw_parts(p as *const u8, len) };
    let mut sum = 0u64;
    let mut touched = 0u64;
    for c in s.chunks(CHUNK) {
        sum = c
            .iter()
            .step_by(4096)
            .fold(sum, |s, &b| s.wrapping_add(b as u64));
        touched = c.iter().fold(touched, |t, &b| t.wrapping_add(b as u64));
    }
    std::hint::black_box(touched);
    unsafe { libc::munmap(p, len) };
    (len as u64, sum)
}

fn timed(label: &str, f: impl FnOnce() -> (u64, u64)) -> u64 {
    let t = Instant::now();
    let (n, sum) = f();
    let s = t.elapsed().as_secs_f64();
    println!(
        "{label}: {n} bytes in {s:.3} s, {:.0} MB/s",
        n as f64 / s / 1e6
    );
    sum
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: passthrough-check MOUNTPOINT BACKING [MIB [off]]");
        std::process::exit(2);
    }
    let mnt = Path::new(&args[1]);
    let backing_path = Path::new(&args[2]);
    let mib: u64 = args.get(3).map_or(1024, |s| s.parse().expect("MIB"));
    assert!(mib > 0, "MIB must be at least 1");
    let want = args.get(4).map(String::as_str) != Some("off");
    let len = mib << 20;
    if fs::metadata(backing_path).map(|m| m.len()).ok() != Some(len) {
        let mut f = File::create(backing_path).expect("create backing");
        let mut block = vec![0u8; CHUNK];
        for i in 0..mib {
            block
                .iter_mut()
                .enumerate()
                .for_each(|(j, b)| *b = (i as usize + j / 4096) as u8);
            f.write_all(&block).expect("write backing");
        }
    }
    let c = Arc::new(Counters::default());
    let fs_ = Fs {
        backing: File::open(backing_path).expect("open backing"),
        len,
        want,
        c: c.clone(),
        id: Mutex::new(None),
    };
    let mut cfg = Config::default();
    cfg.mount_options = vec![MountOption::FSName("acola-check".into()), MountOption::RO];
    let session = fuser::spawn_mount(fs_, mnt, &cfg).expect("mount");
    println!(
        "uid {}, passthrough asked {want}, offered {:?}",
        unsafe { libc::getuid() },
        c.offered.lock().unwrap()
    );
    let big = mnt.join("big");
    let direct = timed("backing read(2)", || read_all(backing_path));
    let direct_map = timed("backing mmap", || mmap_all(backing_path));
    let fused = timed("mount read(2), first", || read_all(&big));
    let mapped = timed("mount mmap, after it", || mmap_all(&big));
    let again = timed("mount read(2), again", || read_all(&big));
    assert!(
        [direct_map, fused, mapped, again]
            .iter()
            .all(|&s| s == direct),
        "content differs"
    );
    println!(
        "opens {}, with passthrough {}, READs {}, backing error {:?}",
        c.opens.load(Relaxed),
        c.passthrough.load(Relaxed),
        c.reads.load(Relaxed),
        c.backing_error.lock().unwrap()
    );
    drop(session);
}
