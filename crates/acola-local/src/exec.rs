//! Executable files of a client whose file system has no executable bit (change windows-client
//! W4): those git's index records as 100755, its submodules' included, and those `exec` names.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use acola_proto::{Kind, git_index};

use crate::identity::git_top;
use crate::platform::{Stat, name_os, path_bytes};

const EXECUTABLE: u32 = 0o100755;
const SUBMODULE: u32 = 0o160000;
/// Indexes are looked at again this long after the last time.
const AGAIN: Duration = Duration::from_millis(500);
/// How often and after what pause an index that cannot be read is tried again.
const READ_TRIES: u32 = 10;
const READ_PAUSE: Duration = Duration::from_millis(50);
/// Submodules within submodules.
const MAX_DEPTH: usize = 8;

/// A test of a path relative to the tree root.
pub type Names = Box<dyn Fn(&Path) -> bool + Send + Sync>;

/// A repository whose work tree holds the tree, or lies in it.
struct Repo {
    /// Its work tree.
    top: PathBuf,
    /// Before its paths, to make them the tree's: `sub/` for one in the tree.
    add: Vec<u8>,
    /// What its paths in the tree start with: the tree's place in the work tree.
    strip: Vec<u8>,
}

/// An index as last read: a new size or time means a new one.
type Stamp = Option<(SystemTime, u64)>;

#[derive(Default)]
struct State {
    /// Paths relative to the tree root.
    files: Arc<HashSet<Vec<u8>>>,
    indexes: Arc<Vec<(PathBuf, Stamp)>>,
    checked: Option<Instant>,
    warned: bool,
}

pub struct Executables {
    repo: Option<Repo>,
    names: Option<Names>,
    state: Mutex<State>,
}

impl Executables {
    /// For the tree at `root`, an absolute path; `names`: the `exec` patterns.
    pub fn new(root: &Path, names: Option<Names>) -> Executables {
        let repo = git_top(root).map(|top| {
            let mut strip =
                path_bytes(root.strip_prefix(top).unwrap_or(Path::new(""))).into_owned();
            if !strip.is_empty() {
                strip.push(b'/');
            }
            Repo {
                top: top.to_path_buf(),
                add: Vec::new(),
                strip,
            }
        });
        Executables {
            repo,
            names,
            state: Mutex::default(),
        }
    }

    /// For the entries of directory `dir`, `/`-separated below the root.
    pub(crate) fn of(&self, dir: &[u8]) -> Dir<'_> {
        let mut prefix = dir.to_vec();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        Dir {
            files: self.files(Instant::now()),
            names: self.names.as_ref(),
            prefix,
        }
    }

    fn files(&self, now: Instant) -> Arc<HashSet<Vec<u8>>> {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(repo) = &self.repo else {
            return s.files.clone();
        };
        if s.checked.is_some_and(|t| now.duration_since(t) < AGAIN) {
            return s.files.clone();
        }
        // The first read holds up the other threads; later ones have the last answer meanwhile.
        let mut read = Read::default();
        if s.checked.replace(now).is_none() {
            read.repo(repo, 0);
        } else {
            let (files, indexes) = (s.files.clone(), s.indexes.clone());
            drop(s);
            if indexes.iter().all(|(p, was)| stamp(p) == *was) {
                return files;
            }
            read.repo(repo, 0);
            s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        }
        if read.unknown && !s.warned {
            s.warned = true;
            eprintln!(
                "acola: git's index has a form acola cannot read (a split index?): files are executable only where `exec` in .acola names them"
            );
        }
        s.indexes = Arc::new(read.indexes);
        // Until every index can be read, what was executable stays so.
        if read.failed {
            read.files.extend(s.files.iter().cloned());
        }
        s.files = Arc::new(read.files);
        s.files.clone()
    }
}

/// The executable files among one directory's entries.
pub(crate) struct Dir<'a> {
    files: Arc<HashSet<Vec<u8>>>,
    names: Option<&'a Names>,
    prefix: Vec<u8>,
}

impl Dir<'_> {
    /// Makes `st`, shown for the entry `name`, executable if it is: for who can read it.
    pub(crate) fn mark(&self, name: &[u8], st: &mut Stat) {
        if st.kind != Kind::File {
            return;
        }
        let path = [&self.prefix, name].concat();
        if self.files.contains(&path) || self.names.is_some_and(|n| n(Path::new(&name_os(&path)))) {
            st.mode |= (st.mode & 0o444) >> 2;
        }
    }
}

fn stamp(index: &Path) -> Stamp {
    let m = std::fs::metadata(index).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// The index of the repository whose work tree is `top`; `.git` is a directory, or a file that
/// names it.
fn index_of(top: &Path) -> PathBuf {
    let git = top.join(".git");
    let named = std::fs::read_to_string(&git).ok().and_then(|t| {
        let dir = t.strip_prefix("gitdir:")?.trim();
        Some(top.join(dir))
    });
    named.unwrap_or(git).join("index")
}

/// What the indexes of a repository and its submodules say.
#[derive(Default)]
struct Read {
    files: HashSet<Vec<u8>>,
    indexes: Vec<(PathBuf, Stamp)>,
    unknown: bool,
    /// An index is there but could not be read.
    failed: bool,
}

/// The bytes of an index, none if there is none. Another process, such as a virus scanner, may
/// hold it for a moment.
fn read_index(index: &Path) -> io::Result<Option<Vec<u8>>> {
    use io::ErrorKind::{NotADirectory, NotFound};
    let mut tries = 0;
    loop {
        match std::fs::read(index) {
            Ok(b) => return Ok(Some(b)),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok(None),
            Err(e) if tries == READ_TRIES => return Err(e),
            Err(_) => std::thread::sleep(READ_PAUSE),
        }
        tries += 1;
    }
}

impl Read {
    fn repo(&mut self, r: &Repo, depth: usize) {
        let index = index_of(&r.top);
        // Before the read: a change during it is seen the next time.
        let was = stamp(&index);
        let read = read_index(&index);
        self.failed |= read.is_err();
        // Without a stamp, one that could not be read is read again.
        self.indexes.push((index, was.filter(|_| read.is_ok())));
        let Ok(Some(bytes)) = read else { return };
        let mut submodules = Vec::new();
        let known = git_index::modes(&bytes, |path, mode| {
            if mode == SUBMODULE {
                submodules.extend(submodule(r, path));
            } else if mode == EXECUTABLE
                && let Some(p) = path.strip_prefix(&r.strip[..])
            {
                self.files.insert([&r.add, p].concat());
            }
        });
        self.unknown |= !known;
        if depth < MAX_DEPTH {
            for s in submodules {
                self.repo(&s, depth + 1);
            }
        }
    }
}

/// The submodule at `path` of `r`, if it is in the tree. One the tree is in has a `.git` of its
/// own, found before `r`'s.
fn submodule(r: &Repo, path: &[u8]) -> Option<Repo> {
    let p = path.strip_prefix(&r.strip[..])?;
    Some(Repo {
        top: r.top.join(name_os(path)),
        add: [&r.add, p, b"/"].concat(),
        strip: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index, version 2, of (path, mode) with zero times and ids.
    fn index(entries: &[(&str, u32)]) -> Vec<u8> {
        let mut b = b"DIRC\0\0\0\x02".to_vec();
        b.extend((entries.len() as u32).to_be_bytes());
        for (path, mode) in entries {
            let start = b.len();
            b.extend([0; 24]);
            b.extend(mode.to_be_bytes());
            b.extend([0; 12 + 20]);
            b.extend((path.len() as u16).to_be_bytes());
            b.extend(path.as_bytes());
            let len = b.len() - start;
            b.resize(start + ((len + 8) & !7), 0);
        }
        b.extend([0; 20]);
        b
    }

    fn write(path: PathBuf, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn file(mode: u32) -> Stat {
        Stat {
            ino: 1,
            mount: 0,
            kind: Kind::File,
            mode,
            size: 0,
            mtime: 0,
            ctime: 0,
            nlink: 1,
            birth: None,
        }
    }

    fn mode(e: &Executables, dir: &str, name: &str) -> u32 {
        let mut st = file(0o644);
        e.of(dir.as_bytes()).mark(name.as_bytes(), &mut st);
        st.mode
    }

    const PLAIN: u32 = 0o100644;

    #[test]
    fn git_says_what_is_executable() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let entries = [
            ("a/run", EXECUTABLE),
            ("a/text", PLAIN),
            ("gradlew", EXECUTABLE),
        ];
        write(root.join(".git/index"), &index(&entries));
        let e = Executables::new(root, None);
        assert_eq!(mode(&e, "", "gradlew"), 0o755);
        assert_eq!(mode(&e, "a", "run"), 0o755);
        assert_eq!(mode(&e, "a", "text"), 0o644);
        assert_eq!(mode(&e, "", "run"), 0o644);
        let d = e.of(b"");
        let mut ro = file(0o444);
        d.mark(b"gradlew", &mut ro);
        assert_eq!(ro.mode, 0o555);
        let mut dir = Stat {
            kind: Kind::Dir,
            ..file(0o644)
        };
        d.mark(b"gradlew", &mut dir);
        assert_eq!(dir.mode, 0o644, "files only");
    }

    #[test]
    fn a_new_index_is_read() {
        let t = tempfile::tempdir().unwrap();
        let at = t.path().join(".git/index");
        write(at.clone(), &index(&[("run", PLAIN)]));
        let e = Executables::new(t.path(), None);
        let start = Instant::now();
        assert!(e.files(start).is_empty());
        write(at, &index(&[("more", PLAIN), ("run", EXECUTABLE)]));
        assert!(e.files(start + AGAIN / 2).is_empty(), "not looked at yet");
        assert!(e.files(start + AGAIN).contains(&b"run"[..]));
    }

    #[test]
    fn an_index_that_cannot_be_read_is_tried_again() {
        let t = tempfile::tempdir().unwrap();
        let at = t.path().join(".git/index");
        write(at.clone(), &index(&[("run", EXECUTABLE)]));
        let e = Executables::new(t.path(), None);
        let start = Instant::now();
        assert!(e.files(start).contains(&b"run"[..]));
        // No file: reading it fails.
        std::fs::remove_file(&at).unwrap();
        std::fs::create_dir(&at).unwrap();
        assert!(e.files(start + AGAIN).contains(&b"run"[..]), "kept");
        std::fs::remove_dir(&at).unwrap();
        write(at, &index(&[("new", EXECUTABLE)]));
        let files = e.files(start + 2 * AGAIN);
        assert!(files.contains(&b"new"[..]) && !files.contains(&b"run"[..]));
    }

    /// A tree below the work tree's top, a submodule in it, and a `.git` file.
    #[test]
    fn work_trees_and_submodules() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path();
        let entries = [
            ("other", EXECUTABLE),
            ("x/lib", SUBMODULE),
            ("x/run", EXECUTABLE),
        ];
        write(top.join("git/wt/index"), &index(&entries));
        write(top.join("w/.git"), b"gitdir: ../git/wt\n");
        write(
            top.join("git/lib/index"),
            &index(&[("bin/tool", EXECUTABLE)]),
        );
        write(top.join("w/x/lib/.git"), b"gitdir: ../../../git/lib\n");
        let e = Executables::new(&top.join("w/x"), None);
        assert_eq!(mode(&e, "", "run"), 0o755);
        assert_eq!(mode(&e, "lib/bin", "tool"), 0o755);
        assert_eq!(mode(&e, "", "other"), 0o644);
        let e = Executables::new(&top.join("w"), None);
        assert_eq!(mode(&e, "x/lib/bin", "tool"), 0o755);
        assert_eq!(mode(&e, "", "other"), 0o755);
    }

    #[test]
    fn patterns_name_others() {
        let t = tempfile::tempdir().unwrap();
        let names: Names = Box::new(|p| p.starts_with("tools"));
        let e = Executables::new(t.path(), Some(names));
        assert_eq!(mode(&e, "tools/x", "run"), 0o755);
        assert_eq!(mode(&e, "", "run"), 0o644);
    }

    #[test]
    fn an_index_that_cannot_be_read_gives_none() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path().join(".git/index"),
            b"DIRC garbage that is long enough",
        );
        let e = Executables::new(t.path(), None);
        assert_eq!(mode(&e, "", "run"), 0o644);
        assert!(e.state.lock().unwrap().warned);
    }
}
