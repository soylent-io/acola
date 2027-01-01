//! The `.acola` model (TOML, in the tree root): pull and push rules, preset overrides and the
//! output store (tool-integration design.md T3, T4, T10; changes pull-files, pull-list).
//! `pull_files` says what stays on the host (`!` entries) and what comes back from there.
//!
//! ```toml
//! host = "buildhost"
//! output_store = "encrypted"          # disk | encrypted | tmpfs
//! output_store_fallback = "disk"
//! presets = ["cargo"]                 # replaces detection
//! pull_files = [
//!     "!out/", "!**/*.o",                  # stay on the host; file globs in the overlay mode
//!     { pattern = "!obj/", var = "OBJDIR" }, # under the output root, named by OBJDIR
//!     { pattern = "!target/", marker = "pom.xml" }, # target/ beside each pom.xml
//!     "out/*.bin", { pattern = "out/bin/*", kind = "executable" }, "!out/tmp",
//! ]
//! overlay = false                     # no overlay; on Linux hosts the overlay is the default
//! push = [{ from = "kernel.config", to = "linux/.config" }]
//! vars = { CFLAGS = "-O2" }
//! breadth = false                     # no listings pushed ahead (native-protocol D12)
//! git_index = false                   # git indexes as they are on the client (git-index GI6)
//! push_files = ["**/Kconfig*", "!scripts/**"]  # contents pushed with their listing (D12)
//! exec = ["tools/*.sh"]               # executable files of a Windows client, beside git's
//!
//! [preset.cargo]                       # each key replaces the preset's own; vars merge
//! pull_files = ["!target/", "!target-alt/"]
//!
//! [preset.make]
//! enabled = false
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::plan::has_glob;
use crate::preset::{Kind, OutputDir, Preset, Pull, Rules, Transfer, Var};
use crate::pull::{Patterns, PullRules};

/// The project config in the tree root.
pub const FILE: &str = ".acola";

/// Where the output root is stored (T10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Store {
    #[default]
    Disk,
    Encrypted,
    Tmpfs,
}

/// A parsed `.acola`. Absent entries are `None` or empty, and the defaults apply.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub host: Option<String>,
    pub same_path: Option<bool>,
    pub output_store: Option<Store>,
    pub output_store_fallback: Option<Store>,
    /// When set, these presets apply instead of the detected ones.
    pub presets: Option<Vec<String>>,
    /// `false`: no overlay. `true`: the build runs on an overlay where the build host allows it;
    /// absent: so on a Linux build host, which takes the mode by default (overlay-mode V1).
    pub overlay: Option<bool>,
    /// What stays on the host (`!` entries) and what of it comes back, relative to the tree
    /// root; everything else the build writes comes back. They apply to every output
    /// directory, the presets' too (changes pull-files P2, pull-list L1).
    #[serde(default)]
    pub pull_files: PullList,
    #[serde(default)]
    pub push: Vec<Transfer>,
    /// Variables for the build, overriding the presets'.
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    /// Per-preset overrides, by preset name.
    #[serde(default)]
    pub preset: BTreeMap<String, PresetOverride>,
    /// The build environment (change build-environments); not read here.
    pub env: Option<toml::Table>,
    /// `false`: the client pushes no listings ahead of the build (native-protocol D12).
    pub breadth: Option<bool>,
    /// `false`: the build reads git indexes as they are on the client (change git-index GI6).
    pub git_index: Option<bool>,
    /// Files whose contents the client pushes with their listing (D12, source 6): patterns
    /// relative to the tree root, `!` first excluding; one that names a directory names every
    /// file below it.
    #[serde(default)]
    pub push_files: Vec<String>,
    /// Files that are executable on the build host though Windows has no such bit and git's index
    /// does not say so (change windows-client W4): patterns like `push_files`'. Other clients
    /// take the files' own modes.
    #[serde(default)]
    pub exec: Vec<String>,
}

/// Keys `.acola` no longer takes, and what replaced them: added to the unknown key's error.
const OLD_KEYS: [(&str, &str); 4] = [
    (
        "returns",
        "`returns` is now `pull_files`, with patterns from the tree root",
    ),
    ("keep", "`keep` is now a `!` entry of `pull_files`"),
    (
        "fetch",
        "`fetch` is gone: `pull_files` names files of in-tree output directories, which come \
         back at their own paths",
    ),
    (
        "output_dirs",
        "`output_dirs` is now `!` entries of `pull_files`, each directory ending in `/`",
    ),
];

/// Replaces items of one preset's rules; an absent key keeps the preset's default. `vars`
/// merge by name. `pull_files` here are relative to the tree root and replace the preset's.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetOverride {
    /// `false` turns a detected preset off; `true` turns an undetected one on.
    pub enabled: Option<bool>,
    pub tools: Option<Vec<String>>,
    /// Its `!` directory entries, if any, replace the preset's output directories; its other
    /// entries, if any, the preset's pull rules.
    pub pull_files: Option<PullList>,
    pub host_caches: Option<Vec<String>>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
}

/// `push_files` or `exec` compiled ([`Patterns`]).
#[derive(Clone, Debug)]
pub struct PathPatterns(Patterns);

impl PathPatterns {
    /// Whether `path`, relative to the tree root, is named: by the last entry that names it or
    /// a directory above it.
    pub fn matches(&self, path: &Path) -> bool {
        self.0.matches(path)
    }

    /// The last entry that names `path` itself, not a directory above it; `above`: the one
    /// that names the directory `path` is in, or one above it. Walks keep `above` per directory
    /// rather than match every directory above each file.
    pub fn last(&self, path: &Path, above: Option<usize>) -> Option<usize> {
        self.0.last_here(path).max(above)
    }

    /// Whether the entry `last` returned names its path: true unless it excludes.
    pub fn names(&self, last: Option<usize>) -> bool {
        last.is_some_and(|i| !self.0.excludes(i))
    }

    /// One pattern compiled, as `push_files` would compile it.
    pub(crate) fn of(pattern: &str) -> Result<PathPatterns, Error> {
        Patterns::new([entry(pattern)]).map(PathPatterns)
    }
}

/// Settings a tree takes from its `.acola`, else from the host's configuration, else the
/// defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub store: Store,
    pub store_fallback: Store,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn user_vars(vars: &BTreeMap<String, String>) -> impl Iterator<Item = (String, Var)> + '_ {
    vars.iter().map(|(k, v)| {
        (
            k.clone(),
            Var {
                value: v.clone(),
                one_shot: false,
            },
        )
    })
}

/// Sets values by name; a variable already there keeps whether it is one-shot only.
pub(crate) fn merge_vars(
    into: &mut BTreeMap<String, Var>,
    vars: impl IntoIterator<Item = (String, Var)>,
) {
    for (k, v) in vars {
        into.entry(k)
            .and_modify(|x| x.value.clone_from(&v.value))
            .or_insert(v);
    }
}

impl PresetOverride {
    pub fn apply(&self, r: &mut Rules) {
        macro_rules! replace {
            ($($f:ident),*) => { $(if let Some(v) = &self.$f { r.$f = v.clone(); })* };
        }
        replace!(tools, host_caches);
        if let Some(list) = &self.pull_files {
            if !list.dirs.is_empty() {
                r.output_dirs = list.dirs.clone();
            }
            if !list.pulls.is_empty() {
                r.pull_files = list.pulls.clone();
                r.dir_pulls.clear();
            }
        }
        merge_vars(&mut r.vars, user_vars(&self.vars));
    }
}

impl Config {
    /// Parses and checks a `.acola`.
    pub fn parse(text: &str) -> Result<Config, Error> {
        let c: Config = toml::from_str(text).map_err(|e| {
            let e = e.to_string();
            match OLD_KEYS
                .iter()
                .find(|(k, _)| e.contains(&format!("unknown field `{k}`")))
            {
                Some((k, why)) => {
                    let instead = match *k {
                        "output_dirs" => replace_output_dirs(text),
                        _ => None,
                    };
                    let instead = instead.map(|p| format!(": {p}")).unwrap_or_default();
                    Error(format!("{FILE}: {why}{instead}"))
                }
                None => Error(format!("{FILE}: {e}")),
            }
        })?;
        c.check()?;
        Ok(c)
    }

    /// Reads `root/.acola`; `None` when there is none.
    /// A directory of that name (`~/.acola` in a tree at `~`) is not the file.
    pub fn load(root: &Path) -> Result<Option<Config>, Error> {
        let path = root.join(FILE);
        let err = |e: std::io::Error| Error(format!("{FILE}: {e}"));
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => {}
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(err(e)),
            _ => return Ok(None),
        }
        let text = std::fs::read_to_string(&path).map_err(err)?;
        Config::parse(&text).map(Some)
    }

    /// The tree's own rules: added to the presets'.
    pub fn rules(&self) -> Rules {
        Rules {
            output_dirs: self.pull_files.dirs.clone(),
            pull_files: self.pull_files.pulls.clone(),
            vars: user_vars(&self.vars).collect(),
            ..Rules::default()
        }
    }

    /// Checks names and paths; [`Config::parse`] and [`crate::Plan::new`] call it.
    pub fn check(&self) -> Result<(), Error> {
        for name in self.presets.iter().flatten().chain(self.preset.keys()) {
            if Preset::from_name(name).is_none() {
                return Err(Error(format!("unknown preset `{name}`")));
            }
        }
        if self.output_store_fallback == Some(Store::Encrypted) {
            return Err(Error("output_store_fallback cannot be `encrypted`".into()));
        }
        let override_vars = self.preset.values().flat_map(|o| o.vars.keys());
        for name in self.vars.keys().chain(override_vars) {
            var_name(name)?;
        }
        check_rules(&self.pull_files)?;
        for t in &self.push {
            relative("from", &t.from)?;
            if !t.to.is_empty() {
                relative("to", &t.to)?;
            }
        }
        self.push_files()?;
        self.exec()?;
        for o in self.preset.values() {
            if let Some(l) = &o.pull_files {
                check_rules(l)?;
            }
        }
        Ok(())
    }

    /// The matcher of `push_files`; None when it is empty.
    pub fn push_files(&self) -> Result<Option<PathPatterns>, Error> {
        patterns("push_files", &self.push_files)
    }

    /// The matcher of `exec`; None when it is empty.
    pub fn exec(&self) -> Result<Option<PathPatterns>, Error> {
        patterns("exec", &self.exec)
    }

    /// The tree's settings over the host's.
    pub fn settings(&self, host: Option<&Config>) -> Settings {
        fn pick<T>(tree: &Config, host: Option<&Config>, f: fn(&Config) -> Option<T>) -> Option<T> {
            f(tree).or_else(|| host.and_then(f))
        }
        Settings {
            store: pick(self, host, |c| c.output_store).unwrap_or_default(),
            store_fallback: pick(self, host, |c| c.output_store_fallback).unwrap_or_default(),
        }
    }
}

fn patterns(key: &str, list: &[String]) -> Result<Option<PathPatterns>, Error> {
    if list.is_empty() {
        return Ok(None);
    }
    for p in list {
        relative(key, p.strip_prefix('!').unwrap_or(p))?;
    }
    Patterns::new(list.iter().map(|p| entry(p))).map(|p| Some(PathPatterns(p)))
}

fn check_rules(list: &PullList) -> Result<(), Error> {
    PullRules::new(&[], &list.pulls).map(drop)
}

/// `pull_files`, read as what stays on the host and what comes back (change pull-list L1–L4).
/// Inside an output directory only what an entry without `!` names comes back, so the pull
/// rules are every entry but the directories, in order; the last one that names a file decides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullList {
    /// `!` entries ending in `/` or `/**`; with `marker` beside each marker file, with `var`
    /// out of the tree.
    pub dirs: Vec<OutputDir>,
    /// The other entries; a `!` one is a file glob the overlay mode keeps (L2).
    pub pulls: Vec<Pull>,
}

/// The table form of a `pull_files` entry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullTable {
    pattern: String,
    #[serde(default)]
    kind: Kind,
    marker: Option<String>,
    var: Option<String>,
}

impl PullList {
    /// Adds an entry as `.acola` writes a pattern, after the others, so it wins.
    pub fn push(&mut self, pattern: &str) -> Result<(), String> {
        self.add(PullTable {
            pattern: pattern.into(),
            kind: Kind::Any,
            marker: None,
            var: None,
        })
    }

    fn add(&mut self, t: PullTable) -> Result<(), String> {
        relative("pull_files", t.pattern.trim_start_matches('!')).map_err(|e| e.0)?;
        let mut e = Pull::parse(&t.pattern, t.kind)?;
        let what = |e: &Pull, why: &str| format!("pull_files `{}`: {why}", e.text());
        let dir = (e.pattern.strip_suffix("/**"))
            .or_else(|| e.pattern.strip_suffix('/'))
            .filter(|d| e.exclude && !d.contains("**"))
            .filter(|d| {
                !Path::new(d)
                    .parent()
                    .and_then(|p| p.to_str())
                    .is_some_and(has_glob)
            })
            .map(str::to_string);
        if let Some(d) = &dir {
            relative("pull_files", d).map_err(|_| what(&e, "names no directory of the tree"))?;
        }
        let placed = t.marker.is_some() || t.var.is_some();
        match (t.marker, t.var, dir) {
            (None, None, None) => {
                // A `!` glob ending in `/` names what is below it, as one without the `/` does.
                if e.exclude && e.pattern.ends_with('/') {
                    e.pattern.truncate(e.pattern.trim_end_matches('/').len());
                }
                self.pulls.push(e);
            }
            (None, None, Some(d)) => {
                // Inside an earlier output directory, the entry also excludes there: the last
                // entry decides.
                let inside = self.dirs.iter().any(|o| {
                    matches!(o, OutputDir::InTree(o) if Path::new(&d).starts_with(o) && *o != d)
                });
                if inside {
                    self.pulls.push(Pull {
                        pattern: d.clone(),
                        ..e
                    });
                }
                self.dirs.push(OutputDir::InTree(d));
            }
            (_, _, Some(d)) if placed && has_glob(&d) => {
                return Err(what(&e, "a directory with `marker` or `var` takes no glob"));
            }
            (Some(marker), None, Some(d)) => {
                if marker.is_empty() || marker.contains('/') {
                    return Err(what(&e, "`marker` must be a file name"));
                }
                crate::plan::glob(&marker).map_err(|e| e.0)?;
                self.dirs.push(OutputDir::InEachDirWith { marker, dir: d });
            }
            (None, Some(var), Some(d)) => {
                var_name(&var).map_err(|e| e.0)?;
                self.dirs.push(OutputDir::OutOfTree { dir: d, var });
            }
            (Some(_), Some(_), _) => return Err(what(&e, "`marker` or `var`, not both")),
            (_, _, None) => {
                return Err(what(
                    &e,
                    "`marker` and `var` are for a `!` directory, ending in `/`, without a glob",
                ));
            }
        }
        Ok(())
    }
}

/// A list of strings or `{ pattern, kind, marker, var }`; serde's own errors name a bad key or
/// kind.
impl<'de> Deserialize<'de> for PullList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<PullList, D::Error> {
        struct Entry(PullTable);
        impl<'de> Deserialize<'de> for Entry {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Entry, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = Entry;

                    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                        f.write_str("a pattern or { pattern, kind, marker, var }")
                    }

                    fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Entry, E> {
                        Ok(Entry(PullTable {
                            pattern: s.into(),
                            kind: Kind::Any,
                            marker: None,
                            var: None,
                        }))
                    }

                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        m: A,
                    ) -> Result<Entry, A::Error> {
                        PullTable::deserialize(serde::de::value::MapAccessDeserializer::new(m))
                            .map(Entry)
                    }
                }
                d.deserialize_any(V)
            }
        }
        let mut list = PullList::default();
        for Entry(t) in Vec::<Entry>::deserialize(d)? {
            list.add(t).map_err(serde::de::Error::custom)?;
        }
        Ok(list)
    }
}

/// The `pull_files` that replaces `.acola`'s `output_dirs`, for the error that refuses it: its
/// entries ahead of the table's own `pull_files`, one per table that has `output_dirs`; None
/// when they cannot be read.
fn replace_output_dirs(text: &str) -> Option<String> {
    use toml::Value;
    let table: toml::Table = toml::from_str(text).ok()?;
    let presets = (table.get("preset").and_then(Value::as_table).into_iter()).flat_map(|t| {
        t.iter()
            .map(|(name, p)| (format!("in [preset.{name}]: "), p))
    });
    // An entry with `**` was a file glob (`outputs`); the others are directories.
    let kept = |d: &str| match d.contains("**") {
        true => format!("!{d}"),
        false => format!("!{}/", d.trim_end_matches('/')),
    };
    let lines = std::iter::once((String::new(), &Value::Table(table.clone())))
        .chain(presets)
        .filter_map(|(at, t)| {
            let old = t.get("output_dirs")?.as_array()?;
            let mut new = (old.iter())
                .map(|v| match v {
                    Value::String(d) => Some(Value::String(kept(d))),
                    Value::Table(t) => {
                        let mut e = toml::Table::new();
                        e.insert("pattern".into(), kept(t.get("dir")?.as_str()?).into());
                        for k in ["marker", "var"] {
                            if let Some(v) = t.get(k) {
                                e.insert(k.into(), v.clone());
                            }
                        }
                        Some(Value::Table(e))
                    }
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            if let Some(own) = t.get("pull_files").and_then(Value::as_array) {
                new.extend(own.iter().cloned());
            }
            Some(format!("{at}pull_files = {}", Value::Array(new)))
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| lines.join("; "))
}

/// A `push_files` entry: its glob, and whether it excludes (`!` first).
fn entry(text: &str) -> (&str, bool) {
    match text.strip_prefix('!') {
        Some(p) => (p, true),
        None => (text, false),
    }
}

/// A name that can be set in an environment.
fn var_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.contains(['=', '\0']) {
        return Err(Error(format!("bad variable name `{name}`")));
    }
    Ok(())
}

/// A path that stays inside its root: relative, not empty, no `..`.
fn relative(what: &str, p: &str) -> Result<(), Error> {
    let path = Path::new(p);
    let ok = path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        && path.components().any(|c| matches!(c, Component::Normal(_)));
    if ok {
        Ok(())
    } else {
        Err(Error(format!(
            "{what} `{p}` must be a relative path without `..`"
        )))
    }
}
