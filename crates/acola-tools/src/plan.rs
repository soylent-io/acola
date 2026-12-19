//! A tree's plan: the presets that apply with `.acola` folded in, output directories
//! resolved against the tree, and the test of what comes back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

use crate::config::{self, Config, Error, Settings};
use crate::preset::{self, OutputDir, Preset, Pull, Rules, Transfer, Var};
use crate::pull::PullRules;

/// How the agent runs builds; some variables apply in one-shot mode only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    OneShot,
    Persistent,
}

#[derive(Debug)]
pub struct Plan {
    pub presets: Vec<Preset>,
    /// In-tree output directories, relative to the tree root, sorted and without nesting.
    pub output_dirs: Vec<PathBuf>,
    /// File globs that stay on the host in the overlay mode, relative to the tree root
    /// (overlay-mode V2): `!` entries of `pull_files` that are not directories and may name
    /// files outside every output directory (pull-list L2, L3).
    pub output_globs: Vec<String>,
    /// Directories under the output root and the variable that names each.
    pub out_of_tree: Vec<(String, String)>,
    pub push: Vec<Transfer>,
    pub tools: Vec<String>,
    pub host_caches: Vec<String>,
    pub settings: Settings,
    vars: BTreeMap<String, Var>,
    /// What comes back from the output directories.
    pulls: PullRules,
}

/// Directories the scan for module markers never enters.
const VCS: &[&str] = &[".git", ".hg", ".svn"];

/// Whether `s` has a glob character.
pub(crate) fn has_glob(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

pub(crate) fn glob(pattern: &str) -> Result<Glob, Error> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| Error(format!("pattern `{pattern}`: {e}")))
}

pub(crate) fn glob_set<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Result<GlobSet, Error> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(glob(p)?);
    }
    b.build().map_err(|e| Error(e.to_string()))
}

/// A marker rule for the tree scan.
struct Marker {
    set: usize,
    dir: String,
}

impl Plan {
    /// Reads `.acola` from `root` and makes the plan.
    pub fn load(root: &Path, host: Option<&Config>) -> Result<Plan, Error> {
        let config = Config::load(root)?.unwrap_or_default();
        Plan::new(root, &config, host)
    }

    /// The tree's own output directories, without presets: what the agent mounts while presets
    /// are not wired in.
    pub fn without_presets(root: &Path, config: &Config) -> Result<Plan, Error> {
        let own = Config {
            presets: Some(Vec::new()),
            preset: Default::default(),
            ..config.clone()
        };
        Plan::new(root, &own, None)
    }

    pub fn new(root: &Path, config: &Config, host: Option<&Config>) -> Result<Plan, Error> {
        config.check()?;
        let mut presets: Vec<Preset> = match &config.presets {
            Some(names) => names.iter().filter_map(|n| Preset::from_name(n)).collect(),
            None => preset::detect(root),
        };
        for (name, o) in &config.preset {
            let p = Preset::from_name(name).expect("checked");
            match o.enabled {
                Some(false) => presets.retain(|x| *x != p),
                Some(true) => presets.push(p),
                None => {}
            }
        }
        presets.sort();
        presets.dedup();

        // One set of rules per preset, then the tree's own.
        let mut groups: Vec<Rules> = presets
            .iter()
            .map(|&p| {
                let mut r = p.rules();
                if let Some(o) = config.preset.get(p.name()) {
                    o.apply(&mut r);
                }
                r
            })
            .collect();
        groups.push(config.rules());

        let mut owners: HashMap<PathBuf, BTreeSet<usize>> = HashMap::new();
        let mut vars = BTreeMap::new();
        let mut out_of_tree = Vec::new();
        let mut markers = Vec::new();
        let mut marker_globs = GlobSetBuilder::new();
        for (i, g) in groups.iter().enumerate() {
            for s in &g.output_dirs {
                match s {
                    OutputDir::InTree(p) => {
                        for d in resolve_in_tree(root, p)? {
                            owners.entry(d).or_default().insert(i);
                        }
                    }
                    OutputDir::InEachDirWith { marker, dir } => {
                        marker_globs.add(glob(marker)?);
                        markers.push(Marker {
                            set: i,
                            dir: dir.clone(),
                        });
                    }
                    OutputDir::OutOfTree { dir, var } => {
                        out_of_tree.push((dir.clone(), var.clone()));
                        let value = format!("{{output}}/{dir}");
                        vars.insert(
                            var.clone(),
                            Var {
                                value,
                                one_shot: false,
                            },
                        );
                    }
                }
            }
            // After the output variables, so the group's own `vars` override them.
            config::merge_vars(&mut vars, g.vars.clone());
        }
        if !markers.is_empty() {
            let globs = marker_globs.build().map_err(|e| Error(e.to_string()))?;
            scan(root, Path::new(""), &globs, &markers, &mut owners);
        }

        // A directory inside another output directory is covered by it.
        let mut output_dirs: Vec<PathBuf> = owners.keys().cloned().collect();
        output_dirs.sort();
        output_dirs.dedup_by(|inner, outer| inner.starts_with(&*outer));
        // `!` globs the overlay mode keeps; one inside an output directory keeps nothing more,
        // and stays a pull rule only.
        let mut output_globs: Vec<String> = Vec::new();
        // The tree's own: a preset's apply only in its directories.
        let kept = groups.last().into_iter().flat_map(|g| &g.pull_files);
        for p in kept.filter(|p| p.exclude) {
            let inside = output_dirs.iter().any(|d| within(&p.pattern, d));
            if !inside && !output_globs.contains(&p.pattern) {
                output_globs.push(p.pattern.clone());
            }
        }

        let pulls = pull_rules(&groups, &owners)?.with_globs(&output_globs)?;
        let flat = |f: fn(&Rules) -> &Vec<String>| {
            let mut v: Vec<String> = groups.iter().flat_map(f).cloned().collect();
            let mut seen = std::collections::HashSet::new();
            v.retain(|x| seen.insert(x.clone()));
            v
        };

        Ok(Plan {
            tools: flat(|g| &g.tools),
            host_caches: flat(|g| &g.host_caches),
            presets,
            output_dirs,
            output_globs,
            out_of_tree,
            push: config.push.clone(),
            settings: config.settings(host),
            vars,
            pulls,
        })
    }

    /// Whether `rel` (relative to the tree root) is in an output directory.
    pub fn is_output_dir(&self, rel: &Path) -> bool {
        self.pulls.dir_of(rel).is_some()
    }

    /// Whether a file the build wrote at `rel` comes back to the local tree in plain mode.
    /// Outside output directories every file does; inside, only what `pull_files` names there.
    pub fn comes_back(&self, rel: &Path, executable: bool) -> bool {
        !self.is_output_dir(rel) || self.pulls.pulls(rel, executable)
    }

    /// What comes back from the output directories.
    pub fn pull_rules(&self) -> &PullRules {
        &self.pulls
    }

    /// The variables for a build, with `{output}`, `{mount}` and `{local}` filled in.
    pub fn vars(
        &self,
        mode: Mode,
        output: &str,
        mount: &str,
        local: &str,
    ) -> Vec<(String, String)> {
        self.vars
            .iter()
            .filter(|(_, v)| !v.one_shot || mode == Mode::OneShot)
            .map(|(name, v)| {
                let value = v
                    .value
                    .replace("{output}", output)
                    .replace("{mount}", mount)
                    .replace("{local}", local);
                (name.clone(), value)
            })
            .collect()
    }
}

/// Whether every path glob `g` names is in directory `dir`: its leading components match
/// `dir`'s, without `**` among them.
fn within(g: &str, dir: &Path) -> bool {
    let parts: Vec<&str> = g
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let names: Vec<_> = dir.iter().collect();
    parts.len() > names.len()
        && names
            .iter()
            .zip(&parts)
            .all(|(n, c)| *c != "**" && glob(c).is_ok_and(|g| g.compile_matcher().is_match(n)))
}

/// A path, or a glob in its last component matched against existing directories.
fn resolve_in_tree(root: &Path, p: &str) -> Result<Vec<PathBuf>, Error> {
    let path: PathBuf = Path::new(p).components().collect();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !has_glob(name) {
        return Ok(vec![path]);
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let m = glob(name)?.compile_matcher();
    let Ok(entries) = std::fs::read_dir(root.join(parent)) else {
        return Ok(Vec::new());
    };
    Ok(entries
        .flatten()
        .filter(|e| m.is_match(e.file_name()) && e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| parent.join(e.file_name()))
        .collect())
}

/// One walk for all marker rules: claims `dir` beside each matching file. It does not enter
/// version-control directories or directories already claimed as output directories.
fn scan(
    root: &Path,
    rel: &Path,
    globs: &GlobSet,
    markers: &[Marker],
    owners: &mut HashMap<PathBuf, BTreeSet<usize>>,
) {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
        return;
    };
    let mut subdirs = Vec::new();
    for e in entries.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let name = e.file_name();
        if t.is_dir() {
            if !VCS.iter().any(|v| name == *v) {
                subdirs.push(rel.join(name));
            }
        } else if t.is_file() || (t.is_symlink() && e.path().is_file()) {
            for i in globs.matches(&name) {
                let m = &markers[i];
                owners.entry(rel.join(&m.dir)).or_default().insert(m.set);
            }
        }
    }
    for d in subdirs {
        if !owners.contains_key(&d) {
            scan(root, &d, globs, markers, owners);
        }
    }
}

/// The pull rules of every group, in order (presets, then the tree's): a preset's apply to its
/// own output directories, with its built-in patterns put below each of them; the tree's apply
/// to every output directory.
fn pull_rules(
    groups: &[Rules],
    owners: &HashMap<PathBuf, BTreeSet<usize>>,
) -> Result<PullRules, Error> {
    let tree = groups.len() - 1;
    let mut dirs: Vec<&PathBuf> = owners.keys().collect();
    dirs.sort();
    let mut entries: Vec<Pull> = Vec::new();
    // For each entry, the output directories it applies to; None: all of them.
    let mut only: Vec<Option<&PathBuf>> = Vec::new();
    let mut group_of: Vec<usize> = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        for &d in dirs.iter().filter(|d| owners[**d].contains(&i)) {
            let prefix = globset::escape(&d.to_string_lossy());
            for p in &g.dir_pulls {
                entries.push(Pull {
                    pattern: format!("{prefix}/{}", p.pattern),
                    ..p.clone()
                });
                only.push(Some(d));
                group_of.push(i);
            }
        }
        for p in &g.pull_files {
            entries.push(p.clone());
            only.push(None);
            group_of.push(i);
        }
    }
    let on = |d: &PathBuf| -> Vec<bool> {
        (0..entries.len())
            .map(|e| {
                let g = group_of[e];
                (g == tree || owners[d].contains(&g)) && only[e].is_none_or(|o| o == d)
            })
            .collect()
    };
    let with: Vec<(PathBuf, Vec<bool>)> = dirs.iter().map(|&d| (d.clone(), on(d))).collect();
    PullRules::with(with, &entries)
}
