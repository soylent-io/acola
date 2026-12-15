//! Linux: the mounts that give the build the client's path (change same-path), in its
//! namespaces; the plan and the request are `crate::samepath`'s.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{RUN_DIR, c, cvt, mount};
use crate::samepath::{
    GOT, Host, Kind, Node, Plan, Request, created, note_made, plan, record, recorded, refused,
    report,
};

fn rbind(src: &Path, target: &Path) -> io::Result<()> {
    mount(Some(src), target, None, libc::MS_BIND | libc::MS_REC, None)
}

/// The host as the planner sees it, from inside the build's namespaces: permissions are the
/// host user's, as the namespace's root maps to that user.
pub struct RealHost;

impl Host for RealHost {
    fn kind(&self, p: &Path) -> Kind {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => Kind::Dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Kind::Missing,
            // ENOTDIR: a file on the way.
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Kind::Missing,
            _ => Kind::Other,
        }
    }

    fn dir_target(&self, p: &Path) -> Option<PathBuf> {
        fs::canonicalize(p).ok().filter(|t| t.is_dir())
    }

    fn writable(&self, p: &Path) -> bool {
        c(p).is_ok_and(|p| {
            // SAFETY: a valid C string.
            unsafe { libc::access(p.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
        })
    }
}

/// Why the build does not get the client's path.
enum Off {
    /// The build runs at the host path.
    Fallback(String),
    /// The namespace's root already changed: the build cannot run.
    Fatal(String),
}

/// `acola agent --same-path WORK SRC REQUEST`, in the build's namespaces once everything under
/// `src` is mounted: gives the build the path the agent's request names, where it can, and
/// returns the directory the build's working directory is below. Says on stderr why the
/// path is off when the setting was explicit, and when the path changed since the last
/// session. An error means the namespace's root changed and the build cannot run.
pub fn helper(work: &Path, src: &Path, req: &[u8]) -> io::Result<PathBuf> {
    let req = Request::decode(req).ok_or_else(|| io::Error::other("bad same-path request"))?;
    let last = recorded(work);
    // Recorded before it is planned, so that no other tree's expiry removes it meanwhile.
    if let Ok(p) = &req.path {
        record(work, p)?;
    }
    let got = req
        .path
        .map_err(Off::Fallback)
        .and_then(|p| give(work, src, p));
    match got {
        Ok((p, got)) => report(work, &p, got, last).map(|()| p),
        Err(Off::Fallback(why)) => {
            if req.explicit {
                eprintln!(
                    "acola: same_path is off: {why}; the build sees the tree at {}",
                    src.display()
                );
            }
            report(work, src, &format!("off: {why}"), last).map(|()| src.to_path_buf())
        }
        Err(Off::Fatal(why)) => {
            fs::write(work.join(GOT), format!("off: {why}"))?;
            Err(io::Error::other(format!("same_path: {why}")))
        }
    }
}

/// Gives the build client path `p`: what it got, `direct` or `binds`.
fn give(work: &Path, src: &Path, p: PathBuf) -> Result<(PathBuf, &'static str), Off> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let dot_acola = work.parent().and_then(Path::parent).map(Path::to_path_buf);
    let mut protected: Vec<PathBuf> = [home, exe, dot_acola, Some(work.to_path_buf())]
        .into_iter()
        .flatten()
        .collect();
    let canonical: Vec<PathBuf> = protected
        .iter()
        .filter_map(|q| fs::canonicalize(q).ok())
        .collect();
    protected.extend(canonical);
    let protected: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
    if let Some(why) = refused(&p, &protected) {
        return Err(Off::Fallback(why));
    }
    let plan = plan(&RealHost, &p).map_err(Off::Fallback)?;
    // Listed before they exist, so that a session killed meanwhile leaves none unlisted.
    note_made(work, &created(&plan)).map_err(|e| Off::Fallback(e.to_string()))?;
    let fallback = |e: io::Error| Off::Fallback(e.to_string());
    let fatal = |e: io::Error| Off::Fatal(e.to_string());
    match &plan {
        Plan::Direct { create } => {
            create.iter().try_for_each(|d| mkdir(d)).map_err(fallback)?;
            rbind(src, &p).map_err(fallback)?;
            Ok((p, "direct"))
        }
        Plan::Root(node) => {
            pivot(&work.join(RUN_DIR).join("root")).map_err(fallback)?;
            let old = Path::new("/").join(OLD);
            build(&old, node, Path::new("/"))
                .and_then(|()| rbind(&under(&old, src), &p))
                .and_then(|()| finish(&old))
                .map_err(fatal)?;
            Ok((p, "binds"))
        }
    }
}

/// The old root's name in the new one while the view is built.
const OLD: &str = ".acola-old";

fn mkdir(d: &Path) -> io::Result<()> {
    match fs::create_dir(d) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => Ok(()),
        r => r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", d.display()))),
    }
}

/// `old` + the absolute host path `p`.
fn under(old: &Path, p: &Path) -> PathBuf {
    old.join(p.strip_prefix("/").unwrap_or(p))
}

/// Mounts a tmpfs at `root` and pivots into it, the old root at `/OLD`.
fn pivot(root: &Path) -> io::Result<()> {
    mkdir(root)?;
    mount(
        None,
        root,
        Some(c"tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(c"mode=0755"),
    )?;
    fs::create_dir(root.join(OLD))?;
    std::env::set_current_dir(root)?;
    let (new, put_old) = (c(Path::new("."))?, c(Path::new(OLD))?);
    // SAFETY: valid C strings.
    let r = unsafe { libc::syscall(libc::SYS_pivot_root, new.as_ptr(), put_old.as_ptr()) };
    cvt(r as libc::c_int)
        .map(drop)
        .map_err(|e| io::Error::new(e.kind(), format!("pivot_root: {e}")))?;
    std::env::set_current_dir("/")
}

/// Builds `node` at `at` in the new root, from the host's directories under `old`.
fn build(old: &Path, node: &Node, at: &Path) -> io::Result<()> {
    match node {
        Node::Leaf => Ok(()),
        Node::Dir { host, name, child } => {
            if let Some(h) = host {
                bind_entries(&under(old, h), at, name);
            }
            let next = at.join(name);
            mkdir(&next)?;
            build(old, child, &next)
        }
        Node::Bind { host, create } => {
            rbind(&under(old, host), at)?;
            for d in create {
                mkdir(&at.join(d.strip_prefix(host).unwrap_or(d)))?;
            }
            Ok(())
        }
    }
}

/// Binds every entry of `from` but `skip` into `to`; symlinks are copied. An entry that
/// cannot be bound is left out, as one the user cannot reach.
fn bind_entries(from: &Path, to: &Path, skip: &OsStr) {
    let Ok(entries) = fs::read_dir(from) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        if name == skip {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            let _ = fs::read_link(&src).and_then(|t| std::os::unix::fs::symlink(t, &dst));
        } else if ft.is_dir() {
            if fs::create_dir(&dst)
                .and_then(|()| rbind(&src, &dst))
                .is_err()
            {
                let _ = fs::remove_dir(&dst);
            }
        } else if fs::File::create(&dst)
            .and_then(|_| rbind(&src, &dst))
            .is_err()
        {
            let _ = fs::remove_file(&dst);
        }
    }
}

/// Detaches the old root and makes the new one read-only.
fn finish(old: &Path) -> io::Result<()> {
    let o = c(old)?;
    // SAFETY: a valid C string.
    cvt(unsafe { libc::umount2(o.as_ptr(), libc::MNT_DETACH) })
        .map(drop)
        .map_err(|e| io::Error::new(e.kind(), format!("detaching the old root: {e}")))?;
    fs::remove_dir(old)?;
    mount(
        None,
        Path::new("/"),
        None,
        libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
        None,
    )
}
