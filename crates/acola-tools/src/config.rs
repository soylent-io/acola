//! The `.acola` model (TOML, in the tree root): output directories, fetch and push rules,
//! preset overrides and the output store (tool-integration design.md T3, T4, T10).
//!
//! ```toml
//! host = "buildhost"
//! output_store = "encrypted"          # disk | encrypted | tmpfs
//! output_store_fallback = "disk"
//! presets = ["cargo"]                 # replaces detection
//! output_dirs = ["out", { dir = "obj", var = "OBJDIR" }]
//! returns = ["*.bin", { pattern = "bin/*", kind = "executable" }]  # relative to `out/`
//! keep = ["tmp/**"]
//! fetch = [{ from = "linux/arch/x86/boot/bzImage", to = "out/" }]
//! push = [{ from = "kernel.config", to = "linux/.config" }]
//! vars = { CFLAGS = "-O2" }
//! breadth = false                     # no listings pushed ahead (native-protocol D12)
//! push_files = ["**/Kconfig*"]        # contents pushed with their listing (D12, source 6)
//!
//! [preset.cargo]                       # each key replaces the preset's own; vars merge
//! output_dirs = ["target", "target-alt"]
//!
//! [preset.make]
//! enabled = false
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};

use globset::GlobSet;
use serde::Deserialize;

use crate::preset::{OutputDir, Preset, Return, Rules, Transfer, Var};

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
    /// Added to the presets' output directories; `returns` and `keep` apply to these.
    #[serde(default)]
    pub output_dirs: Vec<OutputDir>,
    #[serde(default)]
    pub returns: Vec<Return>,
    #[serde(default)]
    pub keep: Vec<String>,
    #[serde(default)]
    pub fetch: Vec<Transfer>,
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
    /// Files whose contents the client pushes with their listing (D12, source 6): patterns
    /// relative to the tree root; one that names a directory names every file below it.
    #[serde(default)]
    pub push_files: Vec<String>,
}

/// Replaces items of one preset's rules; an absent key keeps the preset's default. `vars`
/// merge by name. Keys do not follow each other: `fetch` paths name output directories, so a
/// new `output_dirs` may need a new `fetch` too.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetOverride {
    /// `false` turns a detected preset off; `true` turns an undetected one on.
    pub enabled: Option<bool>,
    pub tools: Option<Vec<String>>,
    pub output_dirs: Option<Vec<OutputDir>>,
    pub returns: Option<Vec<Return>>,
    pub keep: Option<Vec<String>>,
    pub fetch: Option<Vec<Transfer>>,
    pub host_caches: Option<Vec<String>>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
}

/// `push_files` compiled: `**` crosses directories, `*`, `?` and `[...]` stay within one name.
#[derive(Clone, Debug)]
pub struct PushFiles(GlobSet);

impl PushFiles {
    /// Whether a pattern matches `path`, relative to the tree root. Files below a matched
    /// directory are the caller's to include.
    pub fn matches(&self, path: &Path) -> bool {
        self.0.is_match(path)
    }

    /// One pattern compiled, as `push_files` would compile it.
    pub(crate) fn of(pattern: &str) -> Result<PushFiles, Error> {
        crate::plan::glob_set([pattern]).map(PushFiles)
    }
}

/// Settings a tree takes from its `.acola`, else from the host's configuration, else the
/// defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub store: Store,
    pub store_fallback: Store,
    pub same_path: bool,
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
        replace!(tools, output_dirs, returns, keep, fetch, host_caches);
        merge_vars(&mut r.vars, user_vars(&self.vars));
    }
}

impl Config {
    /// Parses and checks a `.acola`.
    pub fn parse(text: &str) -> Result<Config, Error> {
        let c: Config = toml::from_str(text).map_err(|e| Error(format!("{FILE}: {e}")))?;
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
            output_dirs: self.output_dirs.clone(),
            returns: self.returns.clone(),
            keep: self.keep.clone(),
            fetch: self.fetch.clone(),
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
        check_rules(&self.output_dirs, &self.returns, &self.keep, &self.fetch)?;
        check_rules(&[], &[], &[], &self.push)?;
        self.push_files()?;
        for o in self.preset.values() {
            check_rules(
                o.output_dirs.as_deref().unwrap_or_default(),
                o.returns.as_deref().unwrap_or_default(),
                o.keep.as_deref().unwrap_or_default(),
                o.fetch.as_deref().unwrap_or_default(),
            )?;
        }
        Ok(())
    }

    /// The matcher of `push_files`; None when it is empty.
    pub fn push_files(&self) -> Result<Option<PushFiles>, Error> {
        if self.push_files.is_empty() {
            return Ok(None);
        }
        for p in &self.push_files {
            relative("push_files", p)?;
        }
        crate::plan::glob_set(self.push_files.iter().map(String::as_str))
            .map(|set| Some(PushFiles(set)))
    }

    /// The tree's settings over the host's.
    pub fn settings(&self, host: Option<&Config>) -> Settings {
        fn pick<T>(tree: &Config, host: Option<&Config>, f: fn(&Config) -> Option<T>) -> Option<T> {
            f(tree).or_else(|| host.and_then(f))
        }
        Settings {
            store: pick(self, host, |c| c.output_store).unwrap_or_default(),
            store_fallback: pick(self, host, |c| c.output_store_fallback).unwrap_or_default(),
            same_path: pick(self, host, |c| c.same_path).unwrap_or_default(),
        }
    }
}

fn check_rules(
    output_dirs: &[OutputDir],
    returns: &[Return],
    keep: &[String],
    transfers: &[Transfer],
) -> Result<(), Error> {
    for s in output_dirs {
        match s {
            OutputDir::InTree(p) => {
                relative("output_dirs", p)?;
                let parent = Path::new(p)
                    .parent()
                    .and_then(|x| x.to_str())
                    .unwrap_or_default();
                if parent.contains(['*', '?', '[', '{']) {
                    return Err(Error(format!(
                        "output_dirs `{p}`: a glob only in the last component"
                    )));
                }
            }
            OutputDir::InEachDirWith { marker, dir } => {
                if marker.is_empty() || marker.contains('/') {
                    return Err(Error(format!(
                        "output_dirs marker `{marker}` must be a file name"
                    )));
                }
                relative("output_dirs", dir)?;
            }
            OutputDir::OutOfTree { dir, var } => {
                relative("output_dirs", dir)?;
                var_name(var)?;
            }
        }
    }
    for p in returns.iter().map(|r| &r.pattern).chain(keep) {
        relative("pattern", p)?;
    }
    for t in transfers {
        relative("from", &t.from)?;
        if !t.to.is_empty() {
            relative("to", &t.to)?;
        }
    }
    Ok(())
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
