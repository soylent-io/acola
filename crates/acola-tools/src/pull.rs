//! Ordered patterns with `!` exclusions, for `push_files` and `pull_files` (change pull-files
//! P2), and the test of which files of output directories are pulled.

use std::path::{Path, PathBuf};

use globset::{GlobMatcher, GlobSet};

use crate::config::Error;
use crate::preset::{Kind, Pull};

/// Globs read in order: the last entry that names a path, or a directory above it, decides,
/// and an entry starting with `!` excludes. `**` crosses directories; `*`, `?`, `[...]` and
/// `{a,b}` stay within one name.
#[derive(Clone, Debug)]
pub(crate) struct Patterns {
    set: GlobSet,
    exclude: Vec<bool>,
    /// Each entry's components, for [`Patterns::reaches`]; None: it may reach any directory.
    parts: Vec<Option<Vec<Part>>>,
}

#[derive(Clone, Debug)]
enum Part {
    /// `**`.
    Any,
    Name(GlobMatcher),
}

impl Patterns {
    /// Compiles entries: each a glob and whether it excludes.
    pub(crate) fn new<'a>(
        entries: impl IntoIterator<Item = (&'a str, bool)>,
    ) -> Result<Patterns, Error> {
        let (globs, exclude): (Vec<&str>, Vec<bool>) = entries.into_iter().unzip();
        Ok(Patterns {
            set: crate::plan::glob_set(globs.iter().copied())?,
            parts: globs.iter().map(|g| parts(g)).collect(),
            exclude,
        })
    }

    /// The last entry that `ok` accepts and that names `path` or a directory above it.
    fn last(&self, path: &Path, ok: impl Fn(usize) -> bool) -> Option<usize> {
        path.ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .flat_map(|a| self.set.matches(a))
            .filter(|&i| ok(i))
            .max()
    }

    /// The last entry that names `path` itself, not a directory above it.
    pub(crate) fn last_here(&self, path: &Path) -> Option<usize> {
        self.set.matches(path).into_iter().max()
    }

    /// Whether entry `i` excludes.
    pub(crate) fn excludes(&self, i: usize) -> bool {
        self.exclude[i]
    }

    /// Whether `path` (relative to the tree root) is named.
    pub(crate) fn matches(&self, path: &Path) -> bool {
        self.last(path, |_| true).is_some_and(|i| !self.exclude[i])
    }

    /// Whether an entry `ok` accepts that does not exclude may name something below `dir`, or
    /// `dir` itself: false means the walk can skip it.
    fn reaches(&self, dir: &Path, ok: impl Fn(usize) -> bool) -> bool {
        let names: Vec<&std::ffi::OsStr> = dir.iter().collect();
        (0..self.exclude.len()).any(|i| {
            !self.exclude[i] && ok(i) && self.parts[i].as_ref().is_none_or(|p| reaches(p, &names))
        })
    }
}

/// A glob's components; None when a `/` is inside braces or brackets, where splitting would
/// change it.
fn parts(glob: &str) -> Option<Vec<Part>> {
    let mut depth = 0i32;
    for c in glob.chars() {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            '/' if depth != 0 => return None,
            _ => {}
        }
    }
    glob.split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(|c| match c {
            "**" => Some(Part::Any),
            _ => crate::plan::glob(c)
                .ok()
                .map(|g| Part::Name(g.compile_matcher())),
        })
        .collect()
}

/// Whether a pattern of `parts` can name `names` or something below it.
fn reaches(parts: &[Part], names: &[&std::ffi::OsStr]) -> bool {
    match (parts.first(), names.first()) {
        // The pattern names a directory at or above `names`, or `names` is a prefix of it.
        (None, _) | (_, None) | (Some(Part::Any), _) => true,
        (Some(Part::Name(g)), Some(n)) => g.is_match(n) && reaches(&parts[1..], &names[1..]),
    }
}

/// What comes back from output directories (`pull_files`): for each in-tree output directory,
/// the entries that apply to it.
#[derive(Clone, Debug)]
pub struct PullRules {
    patterns: Patterns,
    entries: Vec<Pull>,
    /// Output directories relative to the tree root, and which entries apply in each.
    dirs: Vec<(PathBuf, Vec<bool>)>,
    /// File globs of host outputs in the overlay mode (change pull-files P8), and the entries
    /// that apply there: those that apply in every output directory.
    globs: Option<(GlobSet, Vec<bool>)>,
}

impl PullRules {
    /// Every entry applies to every directory of `dirs`.
    pub fn new(dirs: &[PathBuf], entries: &[Pull]) -> Result<PullRules, Error> {
        let all = vec![true; entries.len()];
        PullRules::with(dirs.iter().map(|d| (d.clone(), all.clone())), entries)
    }

    pub(crate) fn with(
        dirs: impl IntoIterator<Item = (PathBuf, Vec<bool>)>,
        entries: &[Pull],
    ) -> Result<PullRules, Error> {
        Ok(PullRules {
            patterns: Patterns::new(entries.iter().map(|e| (e.pattern.as_str(), e.exclude)))?,
            entries: entries.to_vec(),
            dirs: dirs.into_iter().collect(),
            globs: None,
        })
    }

    /// Adds the file globs of host outputs (`!` entries that are not directories): their files
    /// outside output directories come back too, as the overlay mode keeps them (P8).
    pub fn with_globs(mut self, globs: &[String]) -> Result<PullRules, Error> {
        if !globs.is_empty() {
            let on = (0..self.entries.len())
                .map(|i| self.dirs.iter().all(|(_, on)| on[i]))
                .collect();
            self.globs = Some((crate::plan::glob_set(globs.iter().map(String::as_str))?, on));
        }
        Ok(self)
    }

    /// Whether file globs of host outputs apply.
    pub fn has_globs(&self) -> bool {
        self.globs.is_some()
    }

    /// The in-tree output directories, relative to the tree root.
    pub fn dirs(&self) -> impl Iterator<Item = &Path> {
        self.dirs.iter().map(|(d, _)| d.as_path())
    }

    /// The innermost output directory holding `rel`, and the entries that apply there.
    fn dir(&self, rel: &Path) -> Option<&(PathBuf, Vec<bool>)> {
        self.dirs
            .iter()
            .filter(|(d, _)| rel.starts_with(d))
            .max_by_key(|(d, _)| d.components().count())
    }

    /// The innermost output directory holding `rel`.
    pub fn dir_of(&self, rel: &Path) -> Option<&Path> {
        self.dir(rel).map(|(d, _)| d.as_path())
    }

    /// Whether the file at `rel` (relative to the tree root), in an output directory or kept by
    /// a file glob, comes back; `executable`: it has an execute bit. False elsewhere.
    pub fn pulls(&self, rel: &Path, executable: bool) -> bool {
        let on = match (self.dir(rel), &self.globs) {
            (Some((_, on)), _) => on,
            // A glob keeps what it names and what is below it.
            (None, Some((set, on))) if rel.ancestors().any(|a| set.is_match(a)) => on,
            _ => return false,
        };
        let p = &self.patterns;
        p.last(rel, |i| {
            on[i] && (p.exclude[i] || kind_matches(self.entries[i].kind, rel, executable))
        })
        .is_some_and(|i| !p.exclude[i])
    }

    /// Whether `rel` is kept on the host: in an output directory, or named by a file glob of
    /// host outputs. What [`PullRules::pulls`] decides for.
    pub fn keeps(&self, rel: &Path) -> bool {
        self.dir(rel).is_some()
            || (self.globs.as_ref())
                .is_some_and(|(set, _)| rel.ancestors().any(|a| set.is_match(a)))
    }

    /// Whether a file below the directory `rel` of an output directory, or `rel` itself, can
    /// come back: false means the scan can skip it.
    pub fn reaches(&self, rel: &Path) -> bool {
        match self.dir(rel) {
            Some((_, on)) => self.patterns.reaches(rel, |i| on[i]),
            None => {
                self.globs
                    .as_ref()
                    .is_some_and(|(_, on)| self.patterns.reaches(rel, |i| on[i]))
                    || (self.dirs.iter())
                        .any(|(d, on)| d.starts_with(rel) && self.patterns.reaches(d, |i| on[i]))
            }
        }
    }

    /// The entries that pull and can name nothing in the output directories they apply to, nor
    /// files kept by file globs, as `.acola` writes them: a warning's matter.
    pub fn idle(&self) -> Vec<String> {
        (0..self.entries.len())
            .filter(|&i| !self.globs.as_ref().is_some_and(|(_, on)| on[i]))
            .filter(|&i| {
                !self
                    .dirs
                    .iter()
                    .any(|(d, on)| self.patterns.reaches(d, |j| j == i && on[i]))
            })
            .filter(|&i| !self.entries[i].exclude)
            .map(|i| self.entries[i].text())
            .collect()
    }
}

/// Whether a file is of `kind`: by its name, and for executables also its execute bit.
fn kind_matches(kind: Kind, rel: &Path, executable: bool) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let ext = rel.extension().and_then(|e| e.to_str()).unwrap_or_default();
    let library =
        matches!(ext, "so" | "dylib" | "dll" | "a" | "lib" | "rlib") || name.contains(".so.");
    let exe = ext == "exe" || (executable && !library);
    match kind {
        Kind::Any => true,
        Kind::Executable => exe,
        Kind::Library => library,
        Kind::Artifact => exe || library,
    }
}
