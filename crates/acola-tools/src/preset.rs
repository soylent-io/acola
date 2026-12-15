//! Presets (tool-integration design.md T3): detection from files in the tree root, and the
//! defaults each preset gives.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::Deserialize;

/// A tool whose defaults acola knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Preset {
    Cargo,
    Go,
    Make,
    CMake,
    Maven,
    Gradle,
    /// npm, yarn and pnpm.
    Node,
    Bun,
    DotNet,
    Python,
    Meson,
    Zig,
    SwiftPm,
    Sbt,
    /// Mix (Elixir) and rebar3 (Erlang).
    Mix,
    LinuxKernel,
    FreeBsdSrc,
}

/// An output directory: stays on the host, under the tree's output root.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum OutputDir {
    /// A path relative to the tree root. Its last component may be a glob (`cmake-build-*`),
    /// which matches only directories that exist when the plan is made.
    InTree(String),
    /// `dir` next to every file, at any depth, whose name matches the glob `marker`
    /// (`target/` beside each `pom.xml`).
    InEachDirWith { marker: String, dir: String },
    /// `dir` under the output root, given to the tool as the variable `var`
    /// (`KBUILD_OUTPUT`). The command line is never changed.
    OutOfTree { dir: String, var: String },
}

/// Which files a pull rule takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Every file the pattern matches.
    #[default]
    Any,
    /// Files with an execute bit, or `.exe`.
    Executable,
    /// Shared and static libraries.
    Library,
    /// Executables and libraries.
    Artifact,
}

/// An entry of `pull_files` (change pull-files P2): a glob relative to the tree root, `!`
/// first for an exclusion. In `.acola` either `"glob"` or
/// `{ pattern = "glob", kind = "executable" }`; an exclusion takes no `kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    /// Without the `!`.
    pub pattern: String,
    pub kind: Kind,
    pub exclude: bool,
}

impl Pull {
    /// The entry as `.acola` writes it.
    pub fn text(&self) -> String {
        match self.exclude {
            true => format!("!{}", self.pattern),
            false => self.pattern.clone(),
        }
    }

    /// An entry from its text, `!` first for an exclusion, which takes no kind but `any`.
    pub fn parse(text: &str, kind: Kind) -> Result<Pull, String> {
        let (pattern, exclude) = match text.strip_prefix('!') {
            Some(p) => (p.to_string(), true),
            None => (text.to_string(), false),
        };
        if exclude && kind != Kind::Any {
            return Err(format!(
                "pull_files `!{pattern}`: an exclusion takes no kind"
            ));
        }
        Ok(Pull {
            pattern,
            kind,
            exclude,
        })
    }
}

/// The table form of a `pull_files` entry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullTable {
    pattern: String,
    #[serde(default)]
    kind: Kind,
}

/// A string or a table; serde's own errors name a bad key or kind.
impl<'de> Deserialize<'de> for Pull {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Pull, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Pull;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a pattern or { pattern, kind }")
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Pull, E> {
                Pull::parse(s, Kind::Any).map_err(E::custom)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, m: A) -> Result<Pull, A::Error> {
                let t = PullTable::deserialize(serde::de::value::MapAccessDeserializer::new(m))?;
                Pull::parse(&t.pattern, t.kind).map_err(serde::de::Error::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// A variable a preset sets for the build. `{output}`, `{mount}` and `{local}` in the value
/// stand for the output root, the tree's mount path on the host and the local tree root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Var {
    pub value: String,
    /// Set only in one-shot mode; persistent mode keeps the processes it would stop.
    pub one_shot: bool,
}

/// A copy from the local tree into the output root before the build (`push`): `from` relative
/// to the tree root, `to` to the output root. A `to` that is empty or ends in `/` is a
/// directory, and each file keeps its name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    pub from: String,
    #[serde(default)]
    pub to: String,
}

/// A preset's defaults; every field can be replaced in `.acola`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    /// Commands the preset expects on the host, named before the build when missing (T1).
    pub tools: Vec<String>,
    pub output_dirs: Vec<OutputDir>,
    /// What comes back from the preset's output directories, relative to each of them; the
    /// plan puts each output directory's path in front. Outside output directories, everything
    /// the build writes comes back.
    pub dir_pulls: Vec<Pull>,
    /// What comes back from the output directories, relative to the tree root: `.acola`'s.
    pub pull_files: Vec<Pull>,
    /// The host user's caches the tool uses; not tree content.
    pub host_caches: Vec<String>,
    /// By name.
    pub vars: BTreeMap<String, Var>,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn in_tree(v: &[&str]) -> Vec<OutputDir> {
    v.iter().map(|x| OutputDir::InTree(x.to_string())).collect()
}

fn each(marker: &str, dir: &str) -> OutputDir {
    OutputDir::InEachDirWith {
        marker: marker.into(),
        dir: dir.into(),
    }
}

fn out_of_tree(dir: &str, var: &str) -> OutputDir {
    OutputDir::OutOfTree {
        dir: dir.into(),
        var: var.into(),
    }
}

fn pull(pattern: &str, kind: Kind) -> Pull {
    Pull {
        pattern: pattern.into(),
        kind,
        exclude: false,
    }
}

fn except(pattern: &str) -> Pull {
    Pull {
        pattern: pattern.into(),
        kind: Kind::Any,
        exclude: true,
    }
}

fn one_shot(vars: &[(&str, &str, bool)]) -> BTreeMap<String, Var> {
    vars.iter()
        .map(|(n, v, one_shot)| {
            (
                n.to_string(),
                Var {
                    value: v.to_string(),
                    one_shot: *one_shot,
                },
            )
        })
        .collect()
}

/// Cargo's own directories inside `target/<profile>/`; they stay on the host.
const CARGO_INTERNAL: &str = "{deps,build,incremental,.fingerprint,examples}";

/// The presets with their names in `.acola` (`presets = [...]`, `[preset.<name>]`).
const NAMES: [(Preset, &str); 17] = [
    (Preset::Cargo, "cargo"),
    (Preset::Go, "go"),
    (Preset::Make, "make"),
    (Preset::CMake, "cmake"),
    (Preset::Maven, "maven"),
    (Preset::Gradle, "gradle"),
    (Preset::Node, "node"),
    (Preset::Bun, "bun"),
    (Preset::DotNet, "dotnet"),
    (Preset::Python, "python"),
    (Preset::Meson, "meson"),
    (Preset::Zig, "zig"),
    (Preset::SwiftPm, "swiftpm"),
    (Preset::Sbt, "sbt"),
    (Preset::Mix, "mix"),
    (Preset::LinuxKernel, "linux"),
    (Preset::FreeBsdSrc, "freebsd"),
];

/// A preset that takes the files of others: Bun's lock file takes `package.json` from npm.
const SUPERSEDES: &[(Preset, Preset)] = &[(Preset::Bun, Preset::Node)];

/// The file names in a tree root, read once for detection.
pub struct RootFiles<'a> {
    root: &'a Path,
    files: HashSet<String>,
}

impl<'a> RootFiles<'a> {
    pub fn read(root: &'a Path) -> RootFiles<'a> {
        let files = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| match e.file_type() {
                Ok(t) if t.is_symlink() => e.path().is_file(),
                Ok(t) => t.is_file(),
                Err(_) => false,
            })
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        RootFiles { root, files }
    }

    fn has(&self, name: &str) -> bool {
        self.files.contains(name)
    }

    fn any(&self, names: &[&str]) -> bool {
        names.iter().any(|n| self.has(n))
    }

    fn any_extension(&self, exts: &[&str]) -> bool {
        self.files
            .iter()
            .any(|f| f.rsplit_once('.').is_some_and(|(_, x)| exts.contains(&x)))
    }
}

impl Preset {
    pub const ALL: [Preset; 17] = {
        let mut all = [Preset::Cargo; 17];
        let mut i = 0;
        while i < NAMES.len() {
            all[i] = NAMES[i].0;
            i += 1;
        }
        all
    };

    /// The name used in `.acola`.
    pub fn name(self) -> &'static str {
        NAMES
            .iter()
            .find(|(p, _)| *p == self)
            .map(|(_, n)| *n)
            .unwrap_or_default()
    }

    pub fn from_name(name: &str) -> Option<Preset> {
        NAMES.iter().find(|(_, n)| *n == name).map(|(p, _)| *p)
    }

    /// Whether the preset's own files are in the root; [`detect`] also applies precedence.
    pub fn detected_in(self, root: &RootFiles) -> bool {
        match self {
            Preset::Cargo => root.has("Cargo.toml"),
            Preset::Go => root.has("go.mod"),
            // GNU make reads all three.
            Preset::Make => root.any(&["Makefile", "makefile", "GNUmakefile"]),
            Preset::CMake => root.has("CMakeLists.txt"),
            Preset::Maven => root.has("pom.xml"),
            Preset::Gradle => root.any(&["build.gradle", "build.gradle.kts"]),
            Preset::Node => root.has("package.json"),
            Preset::Bun => root.any(&["bun.lock", "bun.lockb"]),
            Preset::DotNet => {
                root.has("global.json") || root.any_extension(&["sln", "slnx", "csproj", "fsproj"])
            }
            Preset::Python => root.any(&["pyproject.toml", "setup.py"]),
            Preset::Meson => root.has("meson.build"),
            Preset::Zig => root.has("build.zig"),
            Preset::SwiftPm => root.has("Package.swift"),
            Preset::Sbt => root.has("build.sbt"),
            Preset::Mix => root.any(&["mix.exs", "rebar.config"]),
            Preset::LinuxKernel => root.has("Kbuild") && root.has("MAINTAINERS"),
            Preset::FreeBsdSrc => root.has("Makefile.inc1") && root.root.join("sys/conf").is_dir(),
        }
    }

    pub fn rules(self) -> Rules {
        use Kind::*;
        let mut r = Rules::default();
        match self {
            Preset::Cargo => {
                r.tools = s(&["cargo"]);
                r.output_dirs = in_tree(&["target"]);
                // Directly in `<profile>/` and `<triple>/<profile>/`.
                r.dir_pulls = vec![
                    pull("*/*", Artifact),
                    pull("*/*/*", Artifact),
                    except(&format!("*/{CARGO_INTERNAL}")),
                    except(&format!("*/*/{CARGO_INTERNAL}")),
                ];
                r.host_caches = s(&["~/.cargo"]);
            }
            Preset::Go => {
                r.tools = s(&["go"]);
                r.host_caches = s(&["~/.cache/go-build", "~/go/pkg/mod"]);
            }
            Preset::Make => r.tools = s(&["make"]),
            Preset::CMake => {
                r.tools = s(&["cmake"]);
                r.output_dirs = in_tree(&["build", "cmake-build-*"]);
                r.dir_pulls = vec![
                    pull("**", Artifact),
                    pull("compile_commands.json", Any),
                    except("**/CMakeFiles"),
                ];
            }
            Preset::Maven => {
                r.tools = s(&["mvn", "java"]);
                r.output_dirs = vec![each("pom.xml", "target")];
                r.dir_pulls = vec![pull("*.{jar,war,ear}", Any)];
                r.host_caches = s(&["~/.m2"]);
            }
            Preset::Gradle => {
                r.tools = s(&["java"]);
                r.output_dirs = vec![
                    OutputDir::InTree(".gradle".into()),
                    each("build.gradle{,.kts}", "build"),
                ];
                r.dir_pulls = vec![pull("{libs,distributions}", Any)];
                r.host_caches = s(&["~/.gradle"]);
            }
            Preset::Node => {
                r.tools = s(&["node"]);
                r.output_dirs = vec![each("package.json", "node_modules")];
                r.host_caches = s(&["~/.npm", "~/.cache/yarn", "~/.local/share/pnpm"]);
            }
            Preset::Bun => {
                r.tools = s(&["bun"]);
                r.output_dirs = vec![each("package.json", "node_modules")];
                r.host_caches = s(&["~/.bun/install/cache"]);
            }
            Preset::DotNet => {
                r.tools = s(&["dotnet"]);
                r.output_dirs = vec![each("*.{csproj,fsproj,vbproj}", "obj")];
                r.host_caches = s(&["~/.nuget/packages"]);
                r.vars = one_shot(&[
                    ("MSBUILDDISABLENODEREUSE", "1", true),
                    ("UseSharedCompilation", "false", true),
                    ("PathMap", "{mount}={local}", false),
                ]);
            }
            Preset::Python => {
                r.tools = s(&["python3"]);
                r.output_dirs = in_tree(&[".venv", "build", ".tox", ".nox"]);
                r.output_dirs
                    .push(out_of_tree("pycache", "PYTHONPYCACHEPREFIX"));
                r.host_caches = s(&["~/.cache/uv", "~/.cache/pip"]);
            }
            Preset::Meson => {
                r.tools = s(&["meson", "ninja"]);
                r.output_dirs = in_tree(&["build", "builddir", "subprojects/packagecache"]);
                r.dir_pulls = vec![
                    pull("**", Artifact),
                    pull("compile_commands.json", Any),
                    except("**/{meson-private,meson-logs,*.p}"),
                ];
            }
            Preset::Zig => {
                r.tools = s(&["zig"]);
                r.output_dirs = in_tree(&[".zig-cache"]);
                r.host_caches = s(&["~/.cache/zig"]);
            }
            Preset::SwiftPm => {
                r.tools = s(&["swift"]);
                r.output_dirs = in_tree(&[".build"]);
                // `debug` and `release` are symlinks to `<triple>/debug` and `<triple>/release`.
                r.dir_pulls = vec![
                    pull("{release,debug}/*", Executable),
                    pull("*/{release,debug}/*", Executable),
                ];
                r.host_caches = s(&["~/.cache/org.swift.swiftpm"]);
            }
            Preset::Sbt => {
                r.tools = s(&["sbt"]);
                r.output_dirs = vec![
                    each("build.sbt", "target"),
                    each("build.sbt", "project/target"),
                ];
                r.dir_pulls = vec![pull("scala-*/*.jar", Any)];
                r.host_caches = s(&["~/.ivy2", "~/.cache/coursier", "~/.sbt"]);
            }
            Preset::Mix => {
                r.tools = s(&["erl"]);
                r.output_dirs = in_tree(&["_build", "deps"]);
                r.dir_pulls = vec![pull("*/rel", Any)];
                r.host_caches = s(&["~/.hex", "~/.mix", "~/.cache/rebar3"]);
            }
            Preset::LinuxKernel => {
                r.tools = s(&["make"]);
                r.output_dirs = vec![out_of_tree("linux", "KBUILD_OUTPUT")];
            }
            Preset::FreeBsdSrc => {
                r.output_dirs = vec![out_of_tree("obj", "MAKEOBJDIRPREFIX")];
            }
        }
        r
    }
}

/// The presets whose files are in `root`, in [`Preset::ALL`] order. Several can apply; their
/// rules add up.
pub fn detect(root: &Path) -> Vec<Preset> {
    let files = RootFiles::read(root);
    let mut found: Vec<Preset> = Preset::ALL
        .into_iter()
        .filter(|p| p.detected_in(&files))
        .collect();
    for (winner, loser) in SUPERSEDES {
        if found.contains(winner) {
            found.retain(|p| p != loser);
        }
    }
    found
}
