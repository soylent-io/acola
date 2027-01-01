//! Tree identity (design.md D24): the tree root rule and the client's tree registry.
//!
//! The registry maps a tree root's (volume id, file id) to the tree id, the tree key and the
//! root's last path. It lives in the client's data directory; nothing is written into the tree.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::platform::{self, AsFd};
use acola_proto::{Secret, hex, unhex};

/// The file that marks a tree root: the project config. A directory of that name (`~/.acola`)
/// does not.
const MARKER: &str = ".acola";

/// The root of the tree `cwd` belongs to: the nearest ancestor with [`MARKER`] or `.git`, else
/// `cwd` itself. A marker above the git work tree does not count, so a work tree nested in
/// another tree (a git worktree, a submodule) is a tree of its own.
pub fn tree_root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|a| fs::metadata(a.join(MARKER)).is_ok_and(|m| m.is_file()) || has_git(a))
        .unwrap_or(cwd)
        .to_path_buf()
}

/// The git work tree `path` is in.
pub fn git_top(path: &Path) -> Option<&Path> {
    path.ancestors().find(|a| has_git(a))
}

fn has_git(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// A tree as the registry knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub id: [u8; 16],
    /// Key of the tree's metadata cache and kept outputs (D11, D25).
    pub key: Secret<32>,
    pub volume: [u8; 16],
    pub file_id: u64,
    /// The root's path when the tree last built.
    pub path: PathBuf,
    /// Seconds since the epoch of the last build.
    pub used: u64,
}

impl TreeEntry {
    pub fn id_hex(&self) -> String {
        hex(&self.id)
    }
}

/// The client's tree registry: a file `trees` in its directory.
pub struct Registry {
    dir: PathBuf,
}

const HEADER: &str = "acola-trees 1";

impl Registry {
    pub fn at(dir: impl Into<PathBuf>) -> Registry {
        Registry { dir: dir.into() }
    }

    /// The client's data directory: `~/Library/Application Support/acola` on macOS,
    /// `%LOCALAPPDATA%\acola` on Windows, `$XDG_DATA_HOME/acola` or `~/.local/share/acola`
    /// elsewhere.
    pub fn default_dir() -> io::Result<PathBuf> {
        Ok(platform::data_dir(platform::home_dir()?))
    }

    /// The tree rooted at `root`: its entry, found by (volume id, file id), taken over by path
    /// from an entry whose own root is gone, or new. Records the path and `now`.
    pub fn identify(&self, root: &Path, now: u64) -> io::Result<TreeEntry> {
        let (volume, file_id) = root_key(root)?;
        self.update(|entries| {
            let found = entries
                .iter()
                .position(|e| e.volume == volume && e.file_id == file_id)
                .or_else(|| entries.iter().position(|e| e.path == root && root_gone(e)));
            let i = match found {
                Some(i) => i,
                None => {
                    let mut id = [0u8; 16];
                    let mut key = Secret([0u8; 32]);
                    platform::random_bytes(&mut id)?;
                    platform::random_bytes(&mut key.0)?;
                    entries.push(TreeEntry {
                        id,
                        key,
                        volume,
                        file_id,
                        path: PathBuf::new(),
                        used: 0,
                    });
                    entries.len() - 1
                }
            };
            let e = &mut entries[i];
            (e.volume, e.file_id, e.path, e.used) = (volume, file_id, root.to_path_buf(), now);
            Ok(e.clone())
        })
    }

    /// Removes the entry of the tree rooted at `root`, if there is one.
    pub fn forget(&self, root: &Path) -> io::Result<Option<TreeEntry>> {
        let (volume, file_id) = root_key(root)?;
        self.update(|entries| {
            let i = entries
                .iter()
                .position(|e| e.volume == volume && e.file_id == file_id);
            Ok(i.map(|i| entries.remove(i)))
        })
    }

    pub fn entries(&self) -> io::Result<Vec<TreeEntry>> {
        let _lock = self.lock()?;
        self.load()
    }

    /// Ids of the trees whose folder is deleted at `now` (change deleted-trees C2).
    pub fn deleted(&self, now: u64) -> io::Result<Vec<[u8; 16]>> {
        Ok(crate::deleted::deleted(
            &crate::deleted::Real,
            &self.entries()?,
            now,
        ))
    }

    fn lock(&self) -> io::Result<File> {
        platform::private_dir(&self.dir)?;
        let f = platform::private_file(OpenOptions::new().create(true).truncate(false).write(true))
            .open(self.dir.join("trees.lock"))?;
        f.lock()?;
        Ok(f)
    }

    fn update<T>(&self, f: impl FnOnce(&mut Vec<TreeEntry>) -> io::Result<T>) -> io::Result<T> {
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        let out = f(&mut entries)?;
        self.save(&entries)?;
        Ok(out)
    }

    fn load(&self) -> io::Result<Vec<TreeEntry>> {
        let mut text = String::new();
        match File::open(self.dir.join("trees")) {
            Ok(mut f) => f.read_to_string(&mut text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut lines = text.lines();
        if lines.next().is_some_and(|h| h != HEADER) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tree registry: unknown format",
            ));
        }
        // The error names the line, not its text: it holds the tree's key.
        lines
            .enumerate()
            .filter(|(_, l)| !l.is_empty())
            .map(|(i, l)| {
                parse(l).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("tree registry: line {} is malformed", i + 2),
                    )
                })
            })
            .collect()
    }

    fn save(&self, entries: &[TreeEntry]) -> io::Result<()> {
        let mut text = format!("{HEADER}\n");
        for e in entries {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\n",
                hex(&e.id),
                hex(&e.volume),
                e.file_id,
                hex(&e.key.0),
                e.used,
                escape(&platform::name_bytes(e.path.as_os_str()))
            ));
        }
        let tmp = self.dir.join("trees.tmp");
        let mut f =
            platform::private_file(OpenOptions::new().create(true).truncate(true).write(true))
                .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(tmp, self.dir.join("trees"))
    }
}

/// A root's (volume id, file id).
fn root_key(root: &Path) -> io::Result<([u8; 16], u64)> {
    let fd = platform::open_root(root)?;
    Ok((
        platform::volume_id(fd.as_fd())?,
        platform::fstat(fd.as_fd())?.ino,
    ))
}

/// Whether the entry's root is no longer at its path: the path holds another directory or
/// nothing. A root moved elsewhere on its volume cannot be found by file id without privileges,
/// so it counts as gone too.
fn root_gone(e: &TreeEntry) -> bool {
    root_key(&e.path).map_or(true, |k| k != (e.volume, e.file_id))
}

fn parse(line: &str) -> Option<TreeEntry> {
    let mut f = line.splitn(6, '\t');
    let id = unhex(f.next()?)?;
    let volume = unhex(f.next()?)?;
    let file_id = f.next()?.parse().ok()?;
    let key = Secret(unhex(f.next()?)?);
    let used = f.next()?.parse().ok()?;
    let path = PathBuf::from(&*platform::name_os(&unescape(f.next()?)?));
    Some(TreeEntry {
        id,
        key,
        volume,
        file_id,
        path,
        used,
    })
}

/// Path bytes as one line: `\` escapes itself, tab, newline and bytes that are not UTF-8.
fn escape(b: &[u8]) -> String {
    let mut out = String::new();
    for chunk in b.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        for x in chunk.invalid() {
            out.push_str(&format!("\\x{x:02x}"));
        }
    }
    out
}

fn unescape(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut it = s.bytes();
    while let Some(b) = it.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match it.next()? {
            b'\\' => out.push(b'\\'),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'x' => {
                let h = [it.next()?, it.next()?];
                out.push(u8::from_str_radix(std::str::from_utf8(&h).ok()?, 16).ok()?);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(all(test, unix))]
pub(crate) fn escape_round_trip(b: &[u8]) -> Option<Vec<u8>> {
    unescape(&escape(b))
}
