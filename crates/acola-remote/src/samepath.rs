//! The build at the client's path (change same-path): which paths are refused, how the path is
//! made in the build's mount namespace, and the files that carry the request and the outcome
//! between the agent and the namespace script.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The agent's request for the session, in the tree's host directory: `on` or `off`, then
/// `explicit` or `default`, then the client's path or the reason it is off.
pub const REQUEST: &str = "same-path";
/// What the build got: `direct`, `binds` or `off: REASON`.
pub const GOT: &str = "same-path-got";
/// The path the last session's build saw the tree at.
pub const RECORD: &str = "mount-path";
/// Host directories made for the path, one per line, removed with the tree's state.
pub const DIRS: &str = "same-path-dirs";

/// Directories of the host a client path must not equal or contain (design.md P3).
const SYSTEM: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/libx32", "/opt", "/proc",
    "/run", "/sbin", "/sys", "/tmp", "/usr", "/var",
];
/// Kernel file systems a client path must not lie in.
const KERNEL: &[&str] = &["/proc", "/sys", "/dev"];

/// The agent's request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The setting was given in `.acola` or `config.toml`, not the default.
    pub explicit: bool,
    /// The client's path, or why the build stays at the host path.
    pub path: Result<PathBuf, String>,
}

impl Request {
    /// The request for a session of the tree at `work`, the client having asked for `asked`.
    /// A tree with host state from before same-path, which never recorded a path, keeps the
    /// host path unless the setting was explicit (design.md P1).
    pub fn for_tree(work: &Path, asked: Option<PathBuf>, explicit: bool) -> Request {
        let older = work.join("src").exists() && !work.join(RECORD).exists();
        let path = match asked {
            None => Err("not asked by the client".into()),
            Some(_) if older && !explicit => {
                Err("kept the host path of a tree built before same_path".into())
            }
            Some(p) => Ok(p),
        };
        Request { explicit, path }
    }

    pub fn encode(&self) -> Vec<u8> {
        let (state, rest) = match &self.path {
            Ok(p) => ("on", p.as_os_str().as_bytes()),
            Err(why) => ("off", why.as_bytes()),
        };
        let how = if self.explicit { "explicit" } else { "default" };
        [format!("{state}\n{how}\n").as_bytes(), rest].concat()
    }

    pub fn decode(b: &[u8]) -> Option<Request> {
        let mut parts = b.splitn(3, |&c| c == b'\n');
        let state = parts.next()?;
        let explicit = match parts.next()? {
            b"explicit" => true,
            b"default" => false,
            _ => return None,
        };
        let rest = parts.next()?;
        let path = match state {
            b"on" => Ok(PathBuf::from(OsString::from_vec(rest.to_vec()))),
            b"off" => Err(String::from_utf8_lossy(rest).into_owned()),
            _ => return None,
        };
        Some(Request { explicit, path })
    }
}

/// The reason `p` is refused, if it is: not a plain absolute path, `/`, a path that would hide
/// one of `protected` or a system directory, or one inside a kernel file system.
pub fn refused(p: &Path, protected: &[&Path]) -> Option<String> {
    if p == Path::new("/") {
        return Some("the tree root is /".into());
    }
    // Checked on the bytes: `Path::components` drops `.` and a trailing slash.
    let plain = match p.as_os_str().as_bytes().split_first() {
        Some((b'/', rest)) => rest
            .split(|&b| b == b'/')
            .all(|s| !matches!(s, b"" | b"." | b"..")),
        _ => false,
    };
    if !plain {
        return Some(format!("{} is not a plain absolute path", p.display()));
    }
    if p.as_os_str().as_bytes().contains(&b'\n') {
        return Some("the path holds a newline".into());
    }
    if let Some(k) = KERNEL.iter().find(|k| p.starts_with(k)) {
        return Some(format!("{} lies in {k}", p.display()));
    }
    let hidden = protected
        .iter()
        .copied()
        .chain(SYSTEM.iter().map(Path::new))
        .find(|q| q.starts_with(p));
    hidden.map(|q| {
        format!(
            "{} would hide {} on the build host",
            p.display(),
            q.display()
        )
    })
}

/// What a host path is, as the planner needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A directory, not reached through a symlink in its last component.
    Dir,
    Missing,
    /// A symlink, a file, or something the user cannot look at.
    Other,
}

/// The host's directories as the planner sees them; a fake in tests.
pub trait Host {
    fn kind(&self, p: &Path) -> Kind;
    /// Where `p` leads when it resolves to a directory, symlinks followed.
    fn dir_target(&self, p: &Path) -> Option<PathBuf>;
    /// The user may create entries in directory `p`.
    fn writable(&self, p: &Path) -> bool;
}

/// How the build gets the client's path (design.md P4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The path exists on the host as real directories, after making `create` there: the tree
    /// is mounted over it.
    Direct { create: Vec<PathBuf> },
    /// A read-only root of bind mounts, pivoted into: `/` and the directories below it on the
    /// way to the path.
    Root(Node),
}

/// A directory on the way to the client's path in a root view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// The client's path: the tree is mounted here.
    Leaf,
    /// A directory of the view: the entries of `host`, if any, bound in, but `name`, which is
    /// `child`.
    Dir {
        host: Option<PathBuf>,
        name: OsString,
        child: Box<Node>,
    },
    /// A host directory the user can write, bound in whole, with `create` made in it.
    Bind { host: PathBuf, create: Vec<PathBuf> },
}

enum Blocked {
    /// The user can write the directory where the walk stopped: a view of it would make its
    /// writes fail.
    Writable(PathBuf),
    NotWritable,
}

/// The plan for client path `p`, or why the host cannot give it.
pub fn plan(h: &dyn Host, p: &Path) -> Result<Plan, String> {
    let comps: Vec<&OsStr> = p.components().skip(1).map(|c| c.as_os_str()).collect();
    match direct(h, Path::new("/"), &comps) {
        Ok(create) => Ok(Plan::Direct { create }),
        Err(Blocked::Writable(at)) => Err(not_a_dir(&at)),
        Err(Blocked::NotWritable) => view(h, Some(Path::new("/")), &comps).map(Plan::Root),
    }
}

fn not_a_dir(at: &Path) -> String {
    format!(
        "{} on the build host is not a directory, in a directory the build writes to",
        at.display()
    )
}

/// The host directories to make so that `base/rest` exists as real directories.
fn direct(h: &dyn Host, base: &Path, rest: &[&OsStr]) -> Result<Vec<PathBuf>, Blocked> {
    let mut cur = base.to_path_buf();
    for (i, c) in rest.iter().enumerate() {
        let next = cur.join(c);
        match h.kind(&next) {
            Kind::Dir => cur = next,
            Kind::Missing if h.writable(&cur) => {
                return Ok(rest[i..]
                    .iter()
                    .scan(cur, |acc, c| {
                        acc.push(c);
                        Some(acc.clone())
                    })
                    .collect());
            }
            _ if h.writable(&cur) => return Err(Blocked::Writable(next)),
            _ => return Err(Blocked::NotWritable),
        }
    }
    Ok(Vec::new())
}

/// The view of `host` (none: a new directory) holding `comps`.
fn view(h: &dyn Host, host: Option<&Path>, comps: &[&OsStr]) -> Result<Node, String> {
    let Some((c, rest)) = comps.split_first() else {
        return Ok(Node::Leaf);
    };
    if let Some(d) = host.filter(|d| h.writable(d)) {
        return Err(format!(
            "{} on the build host would be read-only for the build",
            d.display()
        ));
    }
    let target = host.and_then(|d| h.dir_target(&d.join(c)));
    let child = match &target {
        Some(t) if !rest.is_empty() => match direct(h, t, rest) {
            Ok(create) => Node::Bind {
                host: t.clone(),
                create,
            },
            Err(Blocked::Writable(at)) => return Err(not_a_dir(&at)),
            Err(Blocked::NotWritable) => view(h, Some(t), rest)?,
        },
        _ => view(h, target.as_deref(), rest)?,
    };
    Ok(Node::Dir {
        host: host.map(Path::to_path_buf),
        name: c.to_os_string(),
        child: Box::new(child),
    })
}

/// The host directories a plan makes.
pub fn created(plan: &Plan) -> Vec<PathBuf> {
    fn walk(n: &Node, out: &mut Vec<PathBuf>) {
        match n {
            Node::Leaf => {}
            Node::Dir { child, .. } => walk(child, out),
            Node::Bind { create, .. } => out.extend(create.iter().cloned()),
        }
    }
    match plan {
        Plan::Direct { create } => create.clone(),
        Plan::Root(n) => {
            let mut out = Vec::new();
            walk(n, &mut out);
            out
        }
    }
}

/// The host directories other trees under `work_root` need: those their sessions made, and
/// the parents of the paths their builds saw.
fn needed_by_others(work_root: &Path, tree: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(work_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dir in entries.flatten().map(|e| e.path()).filter(|d| d != tree) {
        out.extend(lines(&dir.join(DIRS)));
        out.extend(lines(&dir.join(RECORD)));
    }
    out
}

fn lines(p: &Path) -> Vec<PathBuf> {
    fs::read(p)
        .unwrap_or_default()
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| PathBuf::from(OsStr::from_bytes(l)))
        .collect()
}

/// Removes the host directories the tree `dir`'s sessions made, deepest first, where empty and
/// not needed by another tree. Called with the tree's lock held, before its state goes.
pub fn release(dir: &Path) {
    let Some(work_root) = dir.parent() else {
        return;
    };
    let others = needed_by_others(work_root, dir);
    let mut made = lines(&dir.join(DIRS));
    made.sort();
    made.dedup();
    for d in made.iter().rev() {
        if !others.iter().any(|o| o.starts_with(d)) {
            // Only an empty directory goes; anything else stays.
            let _ = fs::remove_dir(d);
        }
    }
}

/// Appends `dirs` to the tree's list of made directories.
pub fn note_made(work: &Path, dirs: &[PathBuf]) -> io::Result<()> {
    if dirs.is_empty() {
        return Ok(());
    }
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(work.join(DIRS))?;
    let mut buf = Vec::new();
    for d in dirs {
        buf.extend_from_slice(d.as_os_str().as_bytes());
        buf.push(b'\n');
    }
    f.write_all(&buf)
}

/// Records the path the build sees; returns the one the last session saw, if it differs.
pub fn record(work: &Path, seen: &Path) -> io::Result<Option<PathBuf>> {
    let path = work.join(RECORD);
    let last = fs::read(&path)
        .ok()
        .map(|b| PathBuf::from(OsString::from_vec(b)));
    fs::write(&path, seen.as_os_str().as_bytes())?;
    Ok(last.filter(|l| l != seen))
}

#[cfg(target_os = "linux")]
pub use linux::{RealHost, apply, helper};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;

    fn cvt(r: libc::c_int) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn c(p: &Path) -> io::Result<CString> {
        CString::new(p.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
    }

    fn mount(
        src: Option<&Path>,
        target: &Path,
        fstype: Option<&std::ffi::CStr>,
        flags: libc::c_ulong,
        data: Option<&std::ffi::CStr>,
    ) -> io::Result<()> {
        let src = src.map(c).transpose()?;
        let target = c(target)?;
        let ptr = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        // SAFETY: valid C strings or null; the kernel copies them.
        cvt(unsafe {
            libc::mount(
                ptr(&src),
                target.as_ptr(),
                fstype.map_or(std::ptr::null(), |s| s.as_ptr()),
                flags,
                data.map_or(std::ptr::null(), |s| s.as_ptr().cast()),
            )
        })
        .map_err(|e| io::Error::new(e.kind(), format!("mount on {}: {e}", target_lossy(&target))))
    }

    fn target_lossy(c: &CString) -> String {
        String::from_utf8_lossy(c.as_bytes()).into_owned()
    }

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

    /// `acola agent --same-path WORK SRC`, in the build's namespaces once everything under
    /// `src` is mounted: gives the build the path the agent's request names, where it can, and
    /// returns the directory the build's working directory is below. Says on stderr why the
    /// path is off when the setting was explicit, and when the path changed since the last
    /// session. An error means the namespace's root changed and the build cannot run.
    pub fn helper(work: &Path, src: &Path) -> io::Result<PathBuf> {
        let req = fs::read(work.join(REQUEST))
            .ok()
            .and_then(|b| Request::decode(&b))
            .unwrap_or(Request {
                explicit: false,
                path: Err("not asked".into()),
            });
        let outcome = req.path.and_then(|p| {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let exe = std::env::current_exe().ok();
            let dot_acola = work.parent().and_then(Path::parent).map(Path::to_path_buf);
            let mut protected: Vec<PathBuf> = [home, exe, dot_acola, Some(work.to_path_buf())]
                .into_iter()
                .flatten()
                .collect();
            protected.extend(
                protected
                    .clone()
                    .iter()
                    .filter_map(|q| fs::canonicalize(q).ok()),
            );
            let protected: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
            if let Some(why) = refused(&p, &protected) {
                return Err(why);
            }
            let plan = plan(&RealHost, &p)?;
            let made = created(&plan);
            let got = match &plan {
                Plan::Direct { .. } => "direct",
                Plan::Root(_) => "binds",
            };
            // Listed before they exist, so that a session killed meanwhile leaves none unlisted.
            note_made(work, &made).map_err(|e| e.to_string())?;
            let run = work.join("run");
            match apply(&plan, src, &p, &run) {
                Ok(()) => Ok((p, got)),
                Err((true, why)) => Err(format!("!{why}")),
                Err((false, why)) => Err(why),
            }
        });
        let (base, got) = match outcome {
            Ok((p, got)) => (p, got.to_string()),
            Err(why) if why.starts_with('!') => {
                let why = &why[1..];
                fs::write(work.join(GOT), format!("off: {why}"))?;
                return Err(io::Error::other(format!("same_path: {why}")));
            }
            Err(why) => {
                if req.explicit {
                    eprintln!(
                        "acola: same_path is off: {why}; the build sees the tree at {}",
                        src.display()
                    );
                }
                (src.to_path_buf(), format!("off: {why}"))
            }
        };
        fs::write(work.join(GOT), &got)?;
        if let Some(last) = record(work, &base)? {
            eprintln!(
                "acola: the build's path changed from {} to {}: output directories may hold paths of the old one (`acola --forget HOST` drops the tree's state on the host)",
                last.display(),
                base.display()
            );
        }
        Ok(base)
    }

    /// Where the old root is while the view is built.
    const OLD: &str = "/.acola-old";

    /// Gives the build the client path `p` per `plan`, with the tree at `src`; `run` is the
    /// session's tmpfs. `Err((pivoted, why))`: `pivoted` says the namespace's root already
    /// changed, so the host path no longer works either.
    pub fn apply(plan: &Plan, src: &Path, p: &Path, run: &Path) -> Result<(), (bool, String)> {
        let err = |pivoted| move |e: io::Error| (pivoted, e.to_string());
        match plan {
            Plan::Direct { create } => {
                for d in create {
                    mkdir(d).map_err(err(false))?;
                }
                rbind(src, p).map_err(err(false))
            }
            Plan::Root(node) => {
                let root = run.join("root");
                pivot(&root).map_err(err(false))?;
                let old = Path::new(OLD);
                build(old, node, Path::new("/")).map_err(err(true))?;
                rbind(&under(old, src), p).map_err(err(true))?;
                finish(old).map_err(err(true))
            }
        }
    }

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

    /// Mounts a tmpfs at `root` and pivots into it, the old root at `OLD`.
    fn pivot(root: &Path) -> io::Result<()> {
        mkdir(root)?;
        mount(
            None,
            root,
            Some(c"tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some(c"mode=0755"),
        )?;
        fs::create_dir(root.join(OLD.trim_start_matches('/')))?;
        std::env::set_current_dir(root)?;
        let (new, put_old) = (c(Path::new("."))?, c(Path::new(&OLD[1..]))?);
        // SAFETY: valid C strings.
        let r = unsafe { libc::syscall(libc::SYS_pivot_root, new.as_ptr(), put_old.as_ptr()) };
        cvt(r as libc::c_int).map_err(|e| io::Error::new(e.kind(), format!("pivot_root: {e}")))?;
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
            let made = if ft.is_symlink() {
                fs::read_link(&src).and_then(|t| std::os::unix::fs::symlink(t, &dst))
            } else {
                let target = if ft.is_dir() {
                    fs::create_dir(&dst)
                } else {
                    fs::File::create(&dst).map(drop)
                };
                target.and_then(|()| rbind(&src, &dst)).inspect_err(|_| {
                    let _ = fs::remove_dir(&dst).or_else(|_| fs::remove_file(&dst));
                })
            };
            let _ = made;
        }
    }

    /// Detaches the old root and makes the new one read-only.
    fn finish(old: &Path) -> io::Result<()> {
        let o = c(old)?;
        // SAFETY: a valid C string.
        cvt(unsafe { libc::umount2(o.as_ptr(), libc::MNT_DETACH) })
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
}

#[cfg(test)]
#[path = "samepath_tests.rs"]
mod tests;
