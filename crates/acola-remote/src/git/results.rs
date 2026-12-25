//! What comes back from a checkout after the build (change git-source G5): files that are
//! untracked or differ from the index, outside what `.acola` keeps on the host, and what
//! `pull_files` names inside it. They go through the pull path, so `checkout.sent` says what
//! came back and a file gone since is removed on the client.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use acola_proto::wire_time;
use acola_tools::PullRules;

use super::{CHECKOUT, Git, SENT};
use crate::pull::{self, Client, Counts, Entry};

/// Paths of git's `-z` output.
fn paths(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|&b| b == 0).filter(|p| !p.is_empty())
}

/// The index of the checkout: tracked paths and submodules (gitlinks).
struct Index {
    tracked: BTreeSet<Vec<u8>>,
    gitlinks: BTreeSet<Vec<u8>>,
    modified: BTreeSet<Vec<u8>>,
}

fn index(git: &Git, dir: &Path) -> Result<Index, String> {
    // Exits 1 when a file differs; its stat data is what counts.
    let _ = git.out(dir, &["update-index", "-q", "--refresh"]);
    let staged = git.out(dir, &["ls-files", "-z", "-s"])?;
    let mut tracked = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    for line in paths(&staged) {
        let Some(tab) = line.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let path = line[tab + 1..].to_vec();
        if line.starts_with(b"160000 ") {
            gitlinks.insert(path.clone());
        }
        tracked.insert(path);
    }
    let changed = git.out(dir, &["diff-files", "--name-only", "-z"])?;
    Ok(Index {
        tracked,
        gitlinks,
        modified: paths(&changed).map(<[u8]>::to_vec).collect(),
    })
}

/// The results in the checkout `dir`, by path relative to it.
pub fn walk(
    git: &Git,
    dir: &Path,
    rules: &PullRules,
    warn: &mut dyn FnMut(String),
) -> Result<Vec<(Vec<u8>, Entry)>, String> {
    let index = index(git, dir)?;
    let mut found = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let entries = match fs::read_dir(dir.join(&rel)) {
            Ok(e) => e,
            Err(e) => {
                warn(format!("results: {}: {e}", rel.display()));
                continue;
            }
        };
        for e in entries.flatten() {
            if rel.as_os_str().is_empty() && e.file_name() == ".git" {
                continue;
            }
            let rel = rel.join(e.file_name());
            match result(&index, rules, &rel, &e) {
                Ok(Some(Found::Dir)) => stack.push(rel),
                Ok(Some(Found::File(entry))) => {
                    found.push((rel.as_os_str().as_bytes().to_vec(), entry))
                }
                Ok(None) => {}
                Err(err) => warn(format!("results: {}: {err}", rel.display())),
            }
        }
    }
    Ok(found)
}

enum Found {
    Dir,
    File(Entry),
}

fn result(
    index: &Index,
    rules: &PullRules,
    rel: &Path,
    e: &fs::DirEntry,
) -> io::Result<Option<Found>> {
    let key = rel.as_os_str().as_bytes();
    let t = e.file_type()?;
    if t.is_dir() {
        let skip = index.gitlinks.contains(key) || (rules.keeps(rel) && !rules.reaches(rel));
        return Ok((!skip).then_some(Found::Dir));
    }
    let entry = if t.is_symlink() {
        Entry::Symlink(fs::read_link(e.path())?.as_os_str().as_bytes().to_vec())
    } else if t.is_file() {
        let m = e.metadata()?;
        Entry::File {
            mode: m.permissions().mode() & 0o7777,
            size: m.len(),
            mtime: wire_time(m.modified()?),
        }
    } else {
        return Ok(None);
    };
    let comes_back = match rules.keeps(rel) {
        true => rules.pulls(rel, entry.executable()),
        false => !index.tracked.contains(key) || index.modified.contains(key),
    };
    Ok(comes_back.then_some(Found::File(entry)))
}

/// Sends the results of the checkout under `work` to `client`, as pulls go (G5).
pub fn send(
    git: &Git,
    work: &Path,
    rules: &PullRules,
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
    stop: &dyn Fn() -> bool,
) -> Result<Counts, String> {
    let dir = work.join(CHECKOUT);
    let found = walk(git, &dir, rules, warn)?;
    let scope = pull::Checkout { dir: &dir };
    Ok(pull::sync(
        &scope,
        &work.join(SENT),
        found,
        &[],
        client,
        warn,
        stop,
    ))
}
