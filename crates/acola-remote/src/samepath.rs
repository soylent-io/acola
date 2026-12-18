//! The build at the client's path (change same-path): which paths are refused, how the path is
//! planned, the request the agent hands the namespace script, and the files that carry the
//! outcome back. The mounts are in `platform`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Where agents before the request went through `Launch` left it; removed.
const OLD_REQUEST: &str = "same-path";
/// What the build got: `direct`, `binds` or `off: REASON`.
pub const GOT: &str = "same-path-got";
/// The path the last session's build saw the tree at.
pub const RECORD: &str = "mount-path";
/// Host directories made for the path, one per line, removed with the tree's state.
pub const DIRS: &str = "same-path-dirs";

/// Kernel file systems a client path must not lie in, nor contain (design.md P3).
const KERNEL: &[&str] = &["/proc", "/sys", "/dev"];
/// Other directories of the host a client path must not equal or contain.
const SYSTEM: &[&str] = &[
    "/bin", "/boot", "/etc", "/lib", "/lib32", "/lib64", "/libx32", "/opt", "/run", "/sbin",
    "/tmp", "/usr", "/var",
];
/// Why the path is off when the client did not ask for it.
const NOT_ASKED: &str = "not asked by the client";

/// The agent's request, an argument of the namespace script: `on` or `off`, then `explicit` or
/// `default`, then the client's path or the reason it is off, one per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The setting was given in `.acola` or `config.toml`, not the default.
    pub explicit: bool,
    /// The client's path, or why the build stays at the host path.
    pub path: Result<PathBuf, String>,
}

impl Request {
    /// The request for a session, the client having asked for `asked` (design.md P1). The
    /// agent's arguments are UTF-8.
    pub fn new(asked: Option<PathBuf>, explicit: bool) -> Request {
        let path = match asked {
            None => Err(NOT_ASKED.into()),
            Some(p) if p.to_str().is_none() => Err("the client's path is not UTF-8".into()),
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
    // A newline would split the line-based state files.
    let plain = match p.as_os_str().as_bytes().split_first() {
        Some((b'/', rest)) => rest
            .split(|&b| b == b'/')
            .all(|s| !matches!(s, b"" | b"." | b"..") && !s.contains(&b'\n')),
        _ => false,
    };
    if !plain {
        return Some(format!("{:?} is not a plain absolute path", p));
    }
    if let Some(k) = KERNEL.iter().find(|k| p.starts_with(k)) {
        return Some(format!("{} lies in {k}", p.display()));
    }
    let hidden = protected
        .iter()
        .copied()
        .chain(KERNEL.iter().chain(SYSTEM).map(Path::new))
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

/// How the rest of a path below a host directory is reached.
enum Reach {
    /// It can exist there after making these directories.
    Made(Vec<PathBuf>),
    /// Through a view of the host directory.
    View(Node),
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
    Ok(match reach(h, Path::new("/"), &comps)? {
        Reach::Made(create) => Plan::Direct { create },
        Reach::View(node) => Plan::Root(node),
    })
}

/// How `base/rest` is reached: made as real directories where the user can, else a view.
fn reach(h: &dyn Host, base: &Path, rest: &[&OsStr]) -> Result<Reach, String> {
    match direct(h, base, rest) {
        Ok(create) => Ok(Reach::Made(create)),
        Err(Blocked::Writable(at)) => Err(format!(
            "{} on the build host is not a directory, in a directory the build writes to",
            at.display()
        )),
        Err(Blocked::NotWritable) => view(h, Some(base), rest).map(Reach::View),
    }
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
        Some(t) if !rest.is_empty() => match reach(h, t, rest)? {
            Reach::Made(create) => Node::Bind {
                host: t.clone(),
                create,
            },
            Reach::View(node) => node,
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
    let mut node = match plan {
        Plan::Direct { create } => return create.clone(),
        Plan::Root(n) => n,
    };
    // A chain of views, ending in the leaf or in a bind.
    loop {
        match node {
            Node::Leaf => return Vec::new(),
            Node::Dir { child, .. } => node = child,
            Node::Bind { create, .. } => return create.clone(),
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
    let trees = entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(crate::workdir::is_tree_id)
        })
        .map(|e| e.path());
    for dir in trees.filter(|d| d != tree) {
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
    let mut made = lines(&dir.join(DIRS));
    let Some(work_root) = dir.parent().filter(|_| !made.is_empty()) else {
        return;
    };
    let others = needed_by_others(work_root, dir);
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

/// The path the tree's last build saw, or the one this session's build is getting.
pub fn recorded(work: &Path) -> Option<PathBuf> {
    fs::read(work.join(RECORD))
        .ok()
        .map(|b| PathBuf::from(OsString::from_vec(b)))
}

/// Records `seen` as the tree's path: another tree's expiry keeps the directories on it.
pub fn record(work: &Path, seen: &Path) -> io::Result<()> {
    fs::write(work.join(RECORD), seen.as_os_str().as_bytes())
}

/// The agent's side before the build starts: drops the last session's outcome. A tree built
/// before same-path, with no recorded path, records the host path its builds saw, so that a
/// switch to the client's path is reported.
pub fn begin(work: &Path) -> io::Result<()> {
    for f in [GOT, OLD_REQUEST] {
        match fs::remove_file(work.join(f)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let src = work.join(crate::platform::SRC_DIR);
    if !work.join(RECORD).exists() && src.is_dir() {
        record(work, &src)?;
    }
    Ok(())
}

/// The agent's side after the build: what the build got, as the namespace script's helper
/// wrote it; none if the helper never ran.
pub fn outcome(work: &Path) -> Option<String> {
    fs::read_to_string(work.join(GOT)).ok()
}

/// Writes what the build got and the path it saw, and says on stderr when that path changed
/// from `last`, the one the last session saw.
pub(crate) fn report(work: &Path, base: &Path, got: &str, last: Option<PathBuf>) -> io::Result<()> {
    fs::write(work.join(GOT), got)?;
    record(work, base)?;
    if let Some(last) = last.filter(|l| l != base) {
        eprintln!(
            "acola: the build's path changed from {} to {}: output directories and in-tree build caches may hold paths of the old one; if the build fails, remove those caches (such as .build) or drop the tree's state on the host with `acola --forget HOST`",
            last.display(),
            base.display()
        );
    }
    Ok(())
}

/// The build runs at `src`, the host path, for `why`: said on stderr when the setting was
/// `explicit`, and reported.
pub(crate) fn off(
    work: &Path,
    src: &Path,
    explicit: bool,
    why: &str,
    last: Option<PathBuf>,
) -> io::Result<PathBuf> {
    if explicit {
        eprintln!(
            "acola: same_path is off: {why}; the build sees the tree at {}",
            src.display()
        );
    }
    report(work, src, &format!("off: {why}"), last).map(|()| src.to_path_buf())
}

#[cfg(test)]
#[path = "samepath_tests.rs"]
mod tests;
