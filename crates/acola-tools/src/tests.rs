use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::*;

/// A fixture tree: each entry is a file, or a directory when it ends in `/`.
fn tree(entries: &[&str]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for e in entries {
        let p = dir.path().join(e);
        if e.ends_with('/') {
            std::fs::create_dir_all(&p).unwrap();
        } else {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
    }
    dir
}

fn plan(t: &TempDir) -> Plan {
    Plan::load(t.path(), None).unwrap()
}

fn plan_with(t: &TempDir, toml: &str) -> Plan {
    std::fs::write(t.path().join(".acola"), toml).unwrap();
    plan(t)
}

fn paths(v: &[&str]) -> Vec<PathBuf> {
    v.iter().map(PathBuf::from).collect()
}

fn back(p: &Plan, rel: &str, exe: bool) -> bool {
    p.comes_back(Path::new(rel), exe)
}

#[test]
fn detects_every_row() {
    use Preset::*;
    let cases: &[(&[&str], &[Preset])] = &[
        (&["Cargo.toml"], &[Cargo]),
        (&["go.mod"], &[Go]),
        (&["Makefile"], &[Make]),
        (&["GNUmakefile"], &[Make]),
        (&["CMakeLists.txt"], &[CMake]),
        (&["pom.xml"], &[Maven]),
        (&["build.gradle"], &[Gradle]),
        (&["build.gradle.kts", "settings.gradle.kts"], &[Gradle]),
        (&["package.json"], &[Node]),
        (&["package.json", "bun.lock"], &[Bun]),
        (&["package.json", "bun.lockb"], &[Bun]),
        (&["app.sln"], &[DotNet]),
        (&["app.slnx"], &[DotNet]),
        (&["app.csproj"], &[DotNet]),
        (&["lib.fsproj"], &[DotNet]),
        (&["global.json"], &[DotNet]),
        (&["pyproject.toml"], &[Python]),
        (&["setup.py"], &[Python]),
        (&["meson.build"], &[Meson]),
        (&["build.zig"], &[Zig]),
        (&["Package.swift"], &[SwiftPm]),
        (&["build.sbt"], &[Sbt]),
        (&["mix.exs"], &[Mix]),
        (&["rebar.config"], &[Mix]),
        (&["Kbuild", "MAINTAINERS", "Makefile"], &[Make, LinuxKernel]),
        (&["Kbuild", "Makefile"], &[Make]),
        (
            &["Makefile.inc1", "sys/conf/", "Makefile"],
            &[Make, FreeBsdSrc],
        ),
        (&["Makefile.inc1"], &[]),
        (&["Cargo.toml", "Makefile"], &[Cargo, Make]),
        (&["pyproject.toml", "Cargo.toml"], &[Cargo, Python]),
        (&["README.md", "src/Cargo.toml"], &[]),
    ];
    for (files, want) in cases {
        let t = tree(files);
        assert_eq!(detect(t.path()), *want, "files {files:?}");
    }
}

#[test]
fn every_preset_has_valid_rules_and_a_name() {
    let names: Vec<String> = Preset::ALL
        .iter()
        .map(|p| format!("\"{}\"", p.name()))
        .collect();
    let t = tree(&[]);
    let p = plan_with(&t, &format!("presets = [{}]", names.join(", ")));
    assert_eq!(p.presets, Preset::ALL);
    for p in Preset::ALL {
        assert_eq!(Preset::from_name(p.name()), Some(p));
    }
}

#[test]
fn cargo_target_directory() {
    // Scenario "Cargo target directory".
    let t = tree(&["Cargo.toml", "app/Cargo.toml", "lib/Cargo.toml"]);
    let p = plan(&t);
    assert_eq!(p.output_dirs, paths(&["target"]));
    assert_eq!(p.tools, ["cargo"]);
    assert_eq!(p.host_caches, ["~/.cargo"]);
    assert!(back(&p, "target/release/app", true));
    assert!(back(&p, "target/release/libmylib.so", false));
    assert!(back(&p, "target/release/libmylib.rlib", false));
    assert!(back(
        &p,
        "target/x86_64-unknown-linux-gnu/release/app",
        true
    ));
    assert!(back(&p, "target/release/app.exe", false));
    assert!(!back(&p, "target/release/app.d", false));
    assert!(!back(&p, "target/release/deps/app-0123abcd", true));
    assert!(!back(&p, "target/release/deps/libserde-0123.rlib", false));
    assert!(!back(
        &p,
        "target/release/build/foo-0123/build-script-build",
        true
    ));
    assert!(!back(&p, "target/release/build/foo-0123/out/gen.rs", false));
    assert!(!back(
        &p,
        "target/release/.fingerprint/app-0123/bin-app",
        false
    ));
    assert!(!back(
        &p,
        "target/release/incremental/app-0123/s-x/dep-graph.bin",
        false
    ));
    assert!(!back(&p, "target/release/examples/demo", true));
    assert!(!back(
        &p,
        "target/x86_64-unknown-linux-gnu/release/deps/app-0123",
        true
    ));
    assert!(!back(&p, "target/.rustc_info.json", false));
    assert!(back(&p, "src/generated.rs", false));
}

#[test]
fn maven_modules() {
    let t = tree(&[
        "pom.xml",
        "core/pom.xml",
        "app/pom.xml",
        "app/src/Main.java",
        "docs/x.md",
    ]);
    let p = plan(&t);
    assert_eq!(
        p.output_dirs,
        paths(&["app/target", "core/target", "target"])
    );
    assert!(back(&p, "app/target/app-1.0.jar", false));
    assert!(back(&p, "target/site.war", false));
    assert!(back(&p, "core/target/core.ear", false));
    assert!(!back(&p, "app/target/classes/Main.class", false));
    assert!(!back(&p, "app/target/lib/dep.jar", false));
    assert_eq!(p.host_caches, ["~/.m2"]);
}

#[test]
fn gradle_projects() {
    let t = tree(&[
        "settings.gradle.kts",
        "build.gradle.kts",
        "lib/build.gradle.kts",
    ]);
    let p = plan(&t);
    assert_eq!(p.output_dirs, paths(&[".gradle", "build", "lib/build"]));
    assert!(back(&p, "lib/build/libs/lib.jar", false));
    assert!(back(&p, "build/distributions/app.zip", false));
    assert!(!back(&p, "lib/build/classes/kotlin/main/A.class", false));
}

#[test]
fn node_and_bun() {
    let t = tree(&["package.json", "packages/ui/package.json", "src/index.ts"]);
    let p = plan(&t);
    assert_eq!(p.presets, [Preset::Node]);
    assert_eq!(
        p.output_dirs,
        paths(&["node_modules", "packages/ui/node_modules"])
    );
    assert!(back(&p, "dist/index.js", false));
    assert!(!back(&p, "node_modules/.bin/tsc", true));

    let t = tree(&["package.json", "bun.lock"]);
    let p = plan(&t);
    assert_eq!(p.presets, [Preset::Bun]);
    assert_eq!(p.output_dirs, paths(&["node_modules"]));
    assert!(back(&p, "app", true));
    assert_eq!(p.host_caches, ["~/.bun/install/cache"]);
}

#[test]
fn dotnet_solution() {
    let t = tree(&[
        "App.sln",
        "src/App/App.csproj",
        "tests/App.Tests/App.Tests.csproj",
        "Lib/Lib.fsproj",
    ]);
    let p = plan(&t);
    assert_eq!(
        p.output_dirs,
        paths(&["Lib/obj", "src/App/obj", "tests/App.Tests/obj"])
    );
    assert!(back(&p, "src/App/bin/Release/net8.0/App.dll", false));
    assert!(!back(&p, "src/App/obj/project.assets.json", false));
    let one = p.vars(Mode::OneShot, "/s", "/m", "/l");
    assert!(one.contains(&("MSBUILDDISABLENODEREUSE".into(), "1".into())));
    assert!(one.contains(&("UseSharedCompilation".into(), "false".into())));
    assert!(one.contains(&("PathMap".into(), "/m=/l".into())));
    let kept = p.vars(Mode::Persistent, "/s", "/m", "/l");
    assert_eq!(kept, [("PathMap".to_string(), "/m=/l".to_string())]);
}

#[test]
fn python_with_extension() {
    let t = tree(&["pyproject.toml", "Cargo.toml", "src/lib.rs"]);
    let p = plan(&t);
    assert_eq!(p.presets, [Preset::Cargo, Preset::Python]);
    assert_eq!(
        p.output_dirs,
        paths(&[".nox", ".tox", ".venv", "build", "target"])
    );
    assert_eq!(
        p.out_of_tree,
        [("pycache".to_string(), "PYTHONPYCACHEPREFIX".to_string())]
    );
    let vars = p.vars(Mode::OneShot, "/h/.acola/work/t/output", "/m", "/l");
    assert_eq!(
        vars,
        [(
            "PYTHONPYCACHEPREFIX".to_string(),
            "/h/.acola/work/t/output/pycache".to_string()
        )]
    );
    assert!(back(&p, "dist/pkg-0.1-cp312-cp312-linux_x86_64.whl", false));
    assert!(!back(&p, ".venv/bin/python", true));
    assert!(!back(&p, "build/lib/pkg/_ext.so", false));
}

#[test]
fn cmake_build_directories() {
    let t = tree(&[
        "CMakeLists.txt",
        "cmake-build-debug/",
        "cmake-build-release/",
        "cmake-build-x",
    ]);
    let p = plan(&t);
    assert_eq!(
        p.output_dirs,
        paths(&["build", "cmake-build-debug", "cmake-build-release"])
    );
    assert!(back(&p, "build/hello", true));
    assert!(back(&p, "build/src/libgreet.a", false));
    assert!(back(&p, "build/libgreet.so.1.2", false));
    assert!(back(&p, "build/compile_commands.json", false));
    assert!(back(&p, "cmake-build-debug/hello", true));
    assert!(!back(&p, "build/CMakeFiles/3.28.3/CompilerIdC/a.out", true));
    assert!(!back(&p, "build/CMakeFiles/hello.dir/main.c.o", false));
    assert!(!back(&p, "build/CMakeCache.txt", false));
    assert!(!back(&p, "build/Makefile", false));
}

#[test]
fn meson_zig_swift_sbt_mix() {
    let p = plan(&tree(&["meson.build"]));
    assert_eq!(
        p.output_dirs,
        paths(&["build", "builddir", "subprojects/packagecache"])
    );
    assert!(back(&p, "builddir/app", true));
    assert!(back(&p, "build/compile_commands.json", false));
    assert!(!back(&p, "build/app.p/main.c.o", false));
    assert!(!back(&p, "build/meson-private/sanitycheckc.exe", true));

    let p = plan(&tree(&["build.zig"]));
    assert_eq!(p.output_dirs, paths(&[".zig-cache"]));
    assert!(back(&p, "zig-out/bin/app", true));

    let p = plan(&tree(&["Package.swift"]));
    assert_eq!(p.output_dirs, paths(&[".build"]));
    assert!(back(&p, ".build/release/tool", true));
    assert!(back(&p, ".build/x86_64-unknown-linux-gnu/debug/tool", true));
    assert!(!back(
        &p,
        ".build/x86_64-unknown-linux-gnu/debug/Pkg.build/main.o",
        false
    ));
    assert!(!back(&p, ".build/release/tool.swiftmodule", false));
    assert!(!back(&p, ".build/checkouts/dep/Package.swift", false));

    let p = plan(&tree(&["build.sbt", "core/build.sbt"]));
    assert_eq!(
        p.output_dirs,
        paths(&[
            "core/project/target",
            "core/target",
            "project/target",
            "target"
        ])
    );
    assert!(back(&p, "target/scala-3.3.1/app_3-0.1.jar", false));
    assert!(!back(&p, "target/scala-3.3.1/classes/A.class", false));

    let p = plan(&tree(&["mix.exs"]));
    assert_eq!(p.output_dirs, paths(&["_build", "deps"]));
    assert!(back(&p, "_build/prod/rel/app/bin/app", true));
    assert!(!back(&p, "_build/dev/lib/app/ebin/app.beam", false));
}

#[test]
fn go_and_make_keep_nothing() {
    let p = plan(&tree(&["go.mod", "Makefile"]));
    assert!(p.output_dirs.is_empty());
    assert!(back(&p, "bin/app", true));
    assert_eq!(p.host_caches, ["~/.cache/go-build", "~/go/pkg/mod"]);
}

#[test]
fn kernel_and_freebsd_out_of_tree() {
    let p = plan(&tree(&["Kbuild", "MAINTAINERS", "Makefile"]));
    assert!(p.output_dirs.is_empty());
    assert_eq!(
        p.out_of_tree,
        [("linux".to_string(), "KBUILD_OUTPUT".to_string())]
    );
    assert_eq!(
        p.vars(Mode::OneShot, "/s", "/m", "/l"),
        [("KBUILD_OUTPUT".into(), "/s/linux".into())]
    );

    let p = plan(&tree(&["Makefile.inc1", "sys/conf/", "Makefile"]));
    assert_eq!(
        p.vars(Mode::OneShot, "/s", "/m", "/l"),
        [("MAKEOBJDIRPREFIX".into(), "/s/obj".into())]
    );
}

const FULL: &str = r#"
host = "buildhost"
same_path = true
output_store = "encrypted"
output_store_fallback = "tmpfs"
presets = ["cargo", "make"]
pull_files = [
    "!out/", { pattern = "!obj/", var = "OBJDIR" }, { pattern = "!gen/**", marker = "Cargo.toml" },
    "out/*.bin", { pattern = "out/bin/*", kind = "executable" }, "!out/bin/tmp*",
]
push = [{ from = "kernel.config", to = "linux/.config" }]
vars = { CFLAGS = "-O2" }
breadth = false
git_index = false
push_files = ["**/Kconfig*"]

[preset.cargo]
pull_files = ["!target/", "!target-alt/"]
host_caches = []

[preset.make]
enabled = false

[env]
base = "ubuntu:24.04"
packages = ["libssl-dev"]
"#;

#[test]
fn config_parses() {
    let c = Config::parse(FULL).unwrap();
    assert_eq!(c.host.as_deref(), Some("buildhost"));
    assert_eq!(c.output_store, Some(Store::Encrypted));
    assert_eq!(
        c.rules().output_dirs,
        [
            OutputDir::InTree("out".into()),
            OutputDir::OutOfTree {
                dir: "obj".into(),
                var: "OBJDIR".into()
            },
            OutputDir::InEachDirWith {
                marker: "Cargo.toml".into(),
                dir: "gen".into()
            },
        ]
    );
    assert_eq!(c.pull_files.pulls[1].kind, Kind::Executable);
    assert_eq!(
        c.pull_files.pulls[0],
        Pull {
            pattern: "out/*.bin".into(),
            ..Pull::default()
        }
    );
    assert!(c.pull_files.pulls[2].exclude);
    assert_eq!(c.pull_files.pulls[2].text(), "!out/bin/tmp*");
    assert_eq!(c.push[0].to, "linux/.config");
    assert!(c.env.is_some());
    assert_eq!(c.breadth, Some(false));
    assert_eq!(c.git_index, Some(false));
    assert_eq!(Config::parse("").unwrap().git_index, None);
    assert_eq!(c.push_files, ["**/Kconfig*"]);

    let t = tree(&["Cargo.toml", "Makefile", "crates/a/Cargo.toml"]);
    let p = plan_with(&t, FULL);
    assert_eq!(p.presets, [Preset::Cargo]);
    assert_eq!(
        p.output_dirs,
        paths(&["crates/a/gen", "gen", "out", "target", "target-alt"])
    );
    assert!(p.host_caches.is_empty());
    assert_eq!(
        p.settings,
        Settings {
            store: Store::Encrypted,
            store_fallback: Store::Tmpfs,
        }
    );
    assert!(back(&p, "out/fw.bin", false));
    assert!(back(&p, "out/bin/tool", true));
    assert!(!back(&p, "out/bin/readme", false));
    assert!(!back(&p, "out/bin/tmp1", true));
    // The tree's patterns are from the tree root.
    assert!(!back(&p, "target/x.bin", false));
    assert!(!back(&p, "out/o/x.o", false));
    let vars = p.vars(Mode::OneShot, "/s", "/m", "/l");
    assert!(vars.contains(&("OBJDIR".into(), "/s/obj".into())));
    assert!(vars.contains(&("CFLAGS".into(), "-O2".into())));
}

#[test]
fn config_rejects() {
    for bad in [
        "hots = \"x\"",
        "presets = [\"cobol\"]",
        "[preset.cobol]\nenabled = true",
        "[preset.cargo]\noutput_dir = []",
        "pull_files = [\"!../up/\"]",
        "pull_files = [\"!/abs/\"]",
        "pull_files = [{ pattern = \"!o/\", var = \"A=B\" }]",
        "push = [{ from = \"/etc/passwd\", to = \"x\" }]",
        "push = [{ from = \"a\", to = \"../../x\" }]",
        "push = [{ from = \"a\", to = \"b\", mode = 1 }]",
        "pull_files = [\"../x\"]",
        "pull_files = [\"!/abs\"]",
        "pull_files = [{ pattern = \"!x\", kind = \"executable\" }]",
        "pull_files = [{ pattern = \"x\", kind = \"binary\" }]",
        "pull_files = [\"a[b\"]",
        "pull_files = [\"!./\"]",
        "pull_files = [\"!./**\"]",
        "pull_files = [{ pattern = \"!./\", marker = \"m\" }]",
        "pull_files = [{ pattern = \"!build-*/\", var = \"B\" }]",
        "pull_files = [{ pattern = \"!build-*/\", marker = \"m\" }]",
        "vars = { \"A=B\" = \"1\" }",
        "[preset.cargo]\nvars = { \"\" = \"1\" }",
        "pull_files = [{ pattern = \"!*/build/\", var = \"B\" }]",
        "pull_files = [{ pattern = \"!target/\", marker = \"app/pom.xml\" }]",
        "pull_files = [{ pattern = \"!target\", marker = \"pom.xml\" }]",
        "pull_files = [{ pattern = \"!t/\", marker = \"pom.xml\", var = \"T\" }]",
        "pull_files = [{ pattern = \"t/\", var = \"T\" }]",
        "push = [{ from = \"./\" }]",
        "output_store = \"ramdisk\"",
        "output_store_fallback = \"encrypted\"",
        "same_path = \"yes\"",
        "overlay = 1",
        "output_dirs = \"target\"",
    ] {
        assert!(Config::parse(bad).is_err(), "accepted: {bad}");
    }
    assert_eq!(Config::parse("").unwrap(), Config::default());
}

#[test]
fn overrides() {
    let t = tree(&["Cargo.toml"]);
    let p = plan_with(
        &t,
        r#"
[preset.cargo]
pull_files = [{ pattern = "target/*/app", kind = "executable" }]
vars = { CARGO_INCREMENTAL = "0" }
tools = ["cargo", "rustc"]

[preset.go]
enabled = true
"#,
    );
    assert_eq!(p.presets, [Preset::Cargo, Preset::Go]);
    assert!(back(&p, "target/release/app", true));
    assert!(!back(&p, "target/release/other", true));
    assert_eq!(p.tools, ["cargo", "rustc", "go"]);
    assert_eq!(
        p.vars(Mode::OneShot, "/s", "/m", "/l"),
        [("CARGO_INCREMENTAL".into(), "0".into())]
    );
}

#[test]
fn top_level_output_dirs_take_the_presets_pulls_too() {
    let t = tree(&["Cargo.toml"]);
    let p = plan_with(
        &t,
        "# kept\npull_files = [\"!target/\", \"!vendor/cache/**\"]\n",
    );
    assert_eq!(p.output_dirs, paths(&["target", "vendor/cache"]));
    assert!(back(&p, "target/release/app", true));
    assert!(!back(&p, "vendor/cache/x", false));
    assert!(back(&p, "vendor/other", false));
}

#[test]
fn store_resolution() {
    let host = Config::parse("output_store = \"tmpfs\"\nsame_path = true").unwrap();
    let tree_cfg = Config::parse("output_store = \"encrypted\"\nsame_path = false").unwrap();
    let s = |store| Settings {
        store,
        store_fallback: Store::Disk,
    };
    assert_eq!(tree_cfg.settings(Some(&host)), s(Store::Encrypted));
    assert_eq!(Config::default().settings(Some(&host)), s(Store::Tmpfs));
    assert_eq!(Config::default().settings(None), Settings::default());
    let p = Plan::new(tree(&[]).path(), &Config::default(), Some(&host)).unwrap();
    assert_eq!(p.settings, s(Store::Tmpfs));
}

#[test]
fn examples_detected() {
    use Preset::*;
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples");
    let cases: &[(&str, &[Preset])] = &[
        ("cargo", &[Cargo]),
        ("go", &[Go]),
        ("make", &[Make]),
        ("cmake", &[CMake]),
        ("maven", &[Maven]),
        ("gradle", &[Gradle]),
        ("npm", &[Node]),
        ("bun", &[Bun]),
        ("dotnet", &[DotNet]),
        ("python", &[Cargo, Python]),
    ];
    for (name, want) in cases {
        let root = dir.join(name);
        assert_eq!(detect(&root), *want, "{name}");
        assert!(root.join("command").is_file() && root.join("expected-artifacts").is_file());
    }
}

#[test]
fn preset_pulls_follow_overridden_output_dirs() {
    let t = tree(&["CMakeLists.txt"]);
    let p = plan_with(&t, "[preset.cmake]\npull_files = [\"!out/\"]");
    assert_eq!(p.output_dirs, paths(&["out"]));
    assert!(back(&p, "out/hello", true));
    assert!(back(&p, "out/compile_commands.json", false));
    assert!(!back(&p, "out/CMakeFiles/x.o", false));
}

#[test]
fn override_vars_keep_one_shot() {
    let t = tree(&["App.csproj"]);
    let p = plan_with(
        &t,
        "[preset.dotnet]\nvars = { UseSharedCompilation = \"true\" }",
    );
    let kept = p.vars(Mode::Persistent, "/s", "/m", "/l");
    assert_eq!(kept, [("PathMap".to_string(), "/m=/l".to_string())]);
    let one = p.vars(Mode::OneShot, "/s", "/m", "/l");
    assert!(one.contains(&("UseSharedCompilation".into(), "true".into())));
}

#[test]
fn scan_skips_output_dirs_and_vcs() {
    let t = tree(&[
        "package.json",
        "node_modules/dep/package.json",
        ".git/x/package.json",
        "pkgs/a/package.json",
        "pkgs/a/node_modules/b/package.json",
    ]);
    let p = plan(&t);
    assert_eq!(
        p.output_dirs,
        paths(&["node_modules", "pkgs/a/node_modules"])
    );
}

#[test]
fn own_output_dirs_for_the_agent() {
    let t = tree(&[
        "Cargo.toml",
        "cmake-build-a/",
        "cmake-build-b/",
        "cmake-build-c",
    ]);
    let c = Config::parse(
        r#"pull_files = ["!obj/", "!obj/inner/", "!cmake-build-*/", { pattern = "!o/", var = "O" }]
[preset.go]
enabled = true"#,
    )
    .unwrap();
    let p = Plan::without_presets(t.path(), &c).unwrap();
    assert_eq!(
        p.output_dirs,
        paths(&["cmake-build-a", "cmake-build-b", "obj"])
    );
}

#[test]
fn nested_in_a_preset_output_dir() {
    let t = tree(&["Cargo.toml"]);
    let p = plan_with(&t, "pull_files = [\"!target/release/private/\"]");
    assert_eq!(p.output_dirs, paths(&["target"]));
    assert!(!back(&p, "target/release/private/tool", true));
    assert!(back(&p, "target/release/app", true));
}

#[test]
fn override_beats_out_of_tree_var() {
    let t = tree(&["Kbuild", "MAINTAINERS"]);
    let p = plan_with(
        &t,
        "[preset.linux]\nvars = { KBUILD_OUTPUT = \"{output}/k\" }",
    );
    assert_eq!(
        p.vars(Mode::OneShot, "/s", "/m", "/l"),
        [("KBUILD_OUTPUT".into(), "/s/k".into())]
    );
}

#[cfg(unix)]
#[test]
fn symlinked_directory_is_no_marker() {
    let t = tree(&["dir/"]);
    std::os::unix::fs::symlink(t.path().join("dir"), t.path().join("build.zig")).unwrap();
    std::os::unix::fs::symlink(t.path().join("dir"), t.path().join("go.mod.d")).unwrap();
    std::fs::write(t.path().join("real.toml"), "").unwrap();
    std::os::unix::fs::symlink(t.path().join("real.toml"), t.path().join("Cargo.toml")).unwrap();
    assert_eq!(detect(t.path()), [Preset::Cargo]);
}

#[test]
fn every_variant_has_a_name() {
    // An exhaustive match: a new variant fails to compile here until it is listed.
    fn index(p: Preset) -> usize {
        use Preset::*;
        match p {
            Cargo => 0,
            Go => 1,
            Make => 2,
            CMake => 3,
            Maven => 4,
            Gradle => 5,
            Node => 6,
            Bun => 7,
            DotNet => 8,
            Python => 9,
            Meson => 10,
            Zig => 11,
            SwiftPm => 12,
            Sbt => 13,
            Mix => 14,
            LinuxKernel => 15,
            FreeBsdSrc => 16,
        }
    }
    for (i, p) in Preset::ALL.into_iter().enumerate() {
        assert_eq!(index(p), i);
        assert!(!p.name().is_empty());
    }
}

#[cfg(unix)]
#[test]
fn symlinked_module_marker() {
    let t = tree(&["pom.xml", "real/pom.xml", "mod/"]);
    std::os::unix::fs::symlink(t.path().join("real/pom.xml"), t.path().join("mod/pom.xml"))
        .unwrap();
    assert_eq!(
        plan(&t).output_dirs,
        paths(&["mod/target", "real/target", "target"])
    );
}

#[test]
fn push_files_patterns() {
    let c = Config::parse(r#"push_files = ["**/Kconfig*", "scripts/k?", "a/*.mk"]"#).unwrap();
    let m = c.push_files().unwrap().unwrap();
    for p in [
        "Kconfig",
        "Kconfig.debug",
        "arch/x86/Kconfig",
        "scripts/kc",
        "a/x.mk",
    ] {
        assert!(m.matches(Path::new(p)), "{p}");
    }
    // A pattern that names a directory names every file below it.
    assert!(m.matches(Path::new("Kconfig/x")));
    // `*` and `?` stay within one name.
    for p in ["scripts/kcx", "a/b/x.mk", "xKconfig"] {
        assert!(!m.matches(Path::new(p)), "{p}");
    }
    assert!(Config::default().push_files().unwrap().is_none());
}

#[test]
fn push_files_refuses_bad_patterns() {
    let e = Config::parse(r#"push_files = ["a[b"]"#).unwrap_err();
    assert!(e.0.contains("a[b"), "{e}");
    let e = Config::parse(r#"push_files = ["../x"]"#).unwrap_err();
    assert!(e.0.contains("push_files"), "{e}");
}

#[test]
fn exec_patterns() {
    let c = Config::parse(r#"exec = ["tools/*.sh", "gradlew"]"#).unwrap();
    let m = c.exec().unwrap().unwrap();
    assert!(m.matches(Path::new("tools/a.sh")) && m.matches(Path::new("gradlew")));
    assert!(!m.matches(Path::new("tools/a.txt")));
    assert!(Config::default().exec().unwrap().is_none());
    let e = Config::parse(r#"exec = ["../x"]"#).unwrap_err();
    assert!(e.0.contains("exec"), "{e}");
}

mod hints {
    use std::path::PathBuf;

    use crate::hints::{Context, Input, Report, Wait, analyse};
    use crate::{Config, PathPatterns};

    const RTT: u64 = 113_000;

    fn wait(path: &str, start_us: u64, wait_us: u64) -> Wait {
        Wait {
            path: Some(path.into()),
            data: true,
            start_us,
            wait_us,
        }
    }

    /// Reads of `paths` one after another, a round trip each, from `start`.
    fn chain(paths: &[String], start: u64) -> Vec<Wait> {
        paths
            .iter()
            .enumerate()
            .map(|(i, p)| wait(p, start + i as u64 * (RTT + 10), RTT))
            .collect()
    }

    fn files(list: &[(String, u64)]) -> Vec<(PathBuf, u64)> {
        list.iter().map(|(p, s)| (p.into(), *s)).collect()
    }

    fn input<'a>(waits: &'a [Wait], files: &'a [(PathBuf, u64)]) -> Input<'a> {
        Input {
            waits,
            files,
            pushed: None,
            rate: Some(6e6),
            wall_us: 60_000_000,
            file_max: 256 << 10,
        }
    }

    /// A Linux-like tree: a Kconfig and three sources in each of `dirs` directories under
    /// `arch/` and `drivers/`.
    fn linux(dirs: usize) -> (Vec<(String, u64)>, Vec<String>) {
        let mut all = Vec::new();
        let mut kconfig = Vec::new();
        for top in ["arch", "drivers"] {
            for d in 0..dirs {
                let k = format!("{top}/d{d}/Kconfig");
                all.push((k.clone(), 4_000));
                kconfig.push(k);
                for f in 0..3 {
                    all.push((format!("{top}/d{d}/f{f}.c"), 20_000));
                }
            }
        }
        all.push(("Kconfig.debug".into(), 2_000));
        (all, kconfig)
    }

    /// Every hint's counts are those of `push_files` set to its pattern, less the files
    /// `push_files` and the hints above it name.
    fn counts_match(input: &Input<'_>, report: &Report) {
        let matcher = |pattern: &str| {
            let c = Config::parse(&format!("push_files = [{pattern:?}]")).unwrap();
            c.push_files().unwrap().unwrap()
        };
        // A matching directory names every file below it.
        let names = |m: &PathPatterns, p: &std::path::Path| p.ancestors().any(|a| m.matches(a));
        let mut before: Vec<PathPatterns> = input.pushed.into_iter().cloned().collect();
        for h in &report.hints {
            let m = matcher(&h.pattern);
            let (n, bytes) = input
                .files
                .iter()
                .filter(|(p, s)| {
                    *s > 0
                        && *s <= input.file_max
                        && names(&m, p)
                        && !before.iter().any(|b| names(b, p))
                })
                .fold((0, 0), |(n, b), (_, s)| (n + 1, b + s));
            assert_eq!((h.files, h.bytes), (n, bytes), "{}", h.pattern);
            before.push(m);
        }
    }

    #[test]
    fn a_hint_is_counted_again_without_what_another_pushes() {
        // lib/** (50 MB) goes first; `**/*.mk` (40.2 MB by its estimate, 30 MB of it under lib/)
        // adds only 10.2 MB (mk/ and z.mk) once counted again.
        let mut all: Vec<(String, u64)> = Vec::new();
        all.extend((0..150).map(|i| (format!("lib/m{i}.mk"), 200_000)));
        all.extend((0..50).map(|i| (format!("mk/m{i}.mk"), 200_000)));
        all.extend((0..100).map(|i| (format!("lib/o{i}.c"), 200_000)));
        all.push(("z.mk".into(), 200_000));
        let tree = files(&all);
        let mut reads: Vec<String> = (0..150).map(|i| format!("lib/m{i}.mk")).collect();
        reads.extend((0..50).map(|i| format!("mk/m{i}.mk")));
        reads.extend((0..100).map(|i| format!("lib/o{i}.c")));
        // So `**/*.mk` beats mk/** on its own, not by the order of candidates.
        reads.push("z.mk".into());
        let waits = chain(&reads, 0);
        let mut i = input(&waits, &tree);
        (i.rate, i.wall_us) = (Some(10e6), 120_000_000);
        let r = analyse(&i);
        let p: Vec<&str> = r.hints.iter().map(|h| h.pattern.as_str()).collect();
        assert_eq!(p, ["lib/**", "**/*.mk"]);
        assert_eq!(r.hints[1].bytes, 10_200_000);
        counts_match(&i, &r);
    }

    #[test]
    fn serial_shares_split_overlaps() {
        let w = [
            wait("a", 0, 100),
            wait("b", 50, 100),
            wait("c", 1_000, 40),
            wait("d", 2_000, 0),
        ];
        let r = analyse(&input(&w, &[]));
        assert_eq!(r.serial_us, [75, 75, 40, 0]);
        assert_eq!(r.serial_total_us, 190);
    }

    #[test]
    fn a_chain_of_reads_suggests_its_stem() {
        let (all, kconfig) = linux(50);
        let tree = files(&all);
        // The config step reads every Kconfig in a chain; make then reads the sources 32 at a
        // time.
        let mut waits = chain(&kconfig, 0);
        let sources: Vec<&String> = all
            .iter()
            .map(|(p, _)| p)
            .filter(|p| p.ends_with(".c"))
            .collect();
        for (i, p) in sources.iter().enumerate() {
            waits.push(wait(p, 20_000_000 + (i as u64 / 32) * RTT, RTT));
        }
        let input = input(&waits, &tree);
        let r = analyse(&input);
        assert_eq!((r.data.count, r.data.chained), (400, 100));
        assert_eq!(r.data.chained_us, 100 * RTT);
        assert_eq!(r.listing.count, 0);
        assert!(!r.listings_dominate);
        let first = &r.hints[0];
        assert_eq!(first.pattern, "**/Kconfig*");
        assert_eq!((first.waits, first.files_read), (100, 100));
        assert_eq!(first.saved_us, 100 * RTT);
        // Kconfig.debug is matched too, though never read.
        assert_eq!((first.files, first.bytes), (101, 100 * 4_000 + 2_000));
        // arch/** and drivers/** share the Kconfig reads: neither pays after the first.
        assert!(
            r.hints.iter().all(|h| !h.pattern.starts_with("arch")),
            "{:?}",
            r.hints
        );
        counts_match(&input, &r);
        let cx = Context {
            dropped: 0,
            dir_requests: 0,
            walk: true,
        };
        let [chained, hints] = r.stats_lines(&cx);
        assert!(
            chained.starts_with("chained reads: data 100 of 400 waits (45.2 s, "),
            "{chained}"
        );
        assert!(
            hints.starts_with(r#"push_files hints: "**/Kconfig*" saves ~11 s for 0.4 MB"#),
            "{hints}"
        );
        let trace: Vec<String> = r.trace_lines(&waits).collect();
        assert_eq!(trace.len(), 1 + waits.len() + r.hints.len());
        assert!(trace[0].starts_with("# push hints"));
        assert_eq!(trace[1], "0.000000 W data 113.000 113.000 arch/d0/Kconfig");
        assert_eq!(
            trace[1 + waits.len()],
            "0 H 11.300 402000 101 100 100 **/Kconfig*"
        );
    }

    #[test]
    fn parallel_reads_are_not_chained_and_suggest_nothing() {
        let all: Vec<(String, u64)> = (0..256).map(|i| (format!("inc/h{i}.h"), 3_000)).collect();
        let tree = files(&all);
        let waits: Vec<Wait> = all
            .iter()
            .enumerate()
            .map(|(i, (p, _))| wait(p, (i as u64 / 64) * RTT, RTT))
            .collect();
        let r = analyse(&input(&waits, &tree));
        assert_eq!((r.data.count, r.data.chained), (256, 0));
        assert_eq!(r.serial_total_us, 4 * RTT);
        assert!(r.hints.is_empty(), "{:?}", r.hints);
    }

    #[test]
    fn a_pattern_that_costs_more_than_it_saves_is_skipped() {
        // 30 chained reads (3.4 s) of small files whose directory and extension also hold
        // 2,000 files of 200 KB: 400 MB, 67 s at 6 MB/s.
        let mut all: Vec<(String, u64)> = (0..30)
            .map(|i| (format!("gen/small.{i}.dat"), 100))
            .collect();
        all.extend((0..2_000).map(|i| (format!("gen/big{i}.dat"), 200_000)));
        let tree = files(&all);
        let reads: Vec<String> = (0..30).map(|i| format!("gen/small.{i}.dat")).collect();
        let waits = chain(&reads, 0);
        let i = input(&waits, &tree);
        let r = analyse(&i);
        assert_eq!(r.data.chained, 30);
        // Only the stem names the small files alone.
        let p: Vec<&str> = r.hints.iter().map(|h| h.pattern.as_str()).collect();
        assert_eq!(p, ["**/small*"]);
        counts_match(&i, &r);
    }

    #[test]
    fn files_push_files_names_are_not_suggested() {
        let (all, kconfig) = linux(50);
        let tree = files(&all);
        let waits = chain(&kconfig, 0);
        let c = Config::parse(r#"push_files = ["arch"]"#).unwrap();
        let pushed = c.push_files().unwrap().unwrap();
        let mut i = input(&waits, &tree);
        i.pushed = Some(&pushed);
        let r = analyse(&i);
        // Only the drivers' half is left, and arch's files are not counted again.
        let first = &r.hints[0];
        assert_eq!(first.pattern, "**/Kconfig*");
        assert_eq!((first.waits, first.files), (50, 51));
    }

    #[test]
    fn a_directory_a_pattern_matches_counts_whole() {
        let (mut all, kconfig) = linux(50);
        all.extend((0..10).map(|i| (format!("tools/Kconfig.d/blob{i}"), 200_000)));
        let tree = files(&all);
        let waits = chain(&kconfig, 0);
        let i = input(&waits, &tree);
        let r = analyse(&i);
        assert_eq!(r.hints[0].pattern, "**/Kconfig*");
        assert_eq!(r.hints[0].bytes, 100 * 4_000 + 2_000 + 10 * 200_000);
        counts_match(&i, &r);
    }

    #[test]
    fn the_indexes_find_what_the_pattern_names() {
        // A subtree's siblings by prefix (`sub.x/`, `sub-y/`) are not below it; a file with two
        // components the stem names (`Kconfig.d/Kconfig.x`) is counted once.
        let mut all: Vec<(String, u64)> = Vec::new();
        for d in ["sub", "sub.x", "sub-y", "subz"] {
            all.extend((0..20).map(|i| (format!("{d}/f{i}.c"), 1_000)));
        }
        all.extend((0..20).map(|i| (format!("k/Kconfig.d/Kconfig.{i}"), 1_000)));
        let tree = files(&all);
        let mut reads: Vec<String> = (0..20).map(|i| format!("sub/f{i}.c")).collect();
        reads.extend((0..20).map(|i| format!("k/Kconfig.d/Kconfig.{i}")));
        let waits = chain(&reads, 0);
        let i = input(&waits, &tree);
        let r = analyse(&i);
        let p: Vec<&str> = r.hints.iter().map(|h| h.pattern.as_str()).collect();
        assert!(p.contains(&"sub/**") && p.contains(&"**/Kconfig*"), "{p:?}");
        for h in &r.hints {
            assert_eq!((h.files, h.bytes), (20, 20_000), "{}", h.pattern);
        }
        counts_match(&i, &r);
    }

    #[test]
    fn hints_follow_push_files_of_any_size() {
        let (mut all, kconfig) = linux(50);
        all.extend((0..400).map(|i| (format!("blobs/b{i}"), 200_000)));
        let tree = files(&all);
        let waits = chain(&kconfig, 0);
        let c = Config::parse(r#"push_files = ["blobs"]"#).unwrap();
        let pushed = c.push_files().unwrap().unwrap();
        let mut i = input(&waits, &tree);
        i.pushed = Some(&pushed);
        // blobs/ names 80 MB, and the Kconfig files still fit.
        assert_eq!(analyse(&i).hints[0].pattern, "**/Kconfig*");
    }

    #[test]
    fn a_hint_covers_every_read_its_pattern_matches() {
        // `config.h` gives `**/config*`, which also names `configure`: one hint, not two.
        let reads: Vec<String> = (0..30)
            .flat_map(|i| [format!("d{i}/config.h"), format!("d{i}/configure")])
            .collect();
        let tree = files(&reads.iter().map(|p| (p.clone(), 1_000)).collect::<Vec<_>>());
        let waits = chain(&reads, 0);
        let i = input(&waits, &tree);
        let r = analyse(&i);
        let p: Vec<&str> = r.hints.iter().map(|h| h.pattern.as_str()).collect();
        assert_eq!(p, ["**/config*"]);
        assert_eq!((r.hints[0].waits, r.hints[0].files), (60, 60));
        counts_match(&i, &r);
    }

    #[test]
    fn a_pattern_is_credited_with_reads_below_a_directory_it_names() {
        // `**/Kconfig*` names Kconfig.d/ and so the 20 reads below it: one hint for all 21.
        let mut reads: Vec<String> = (0..20).map(|i| format!("Kconfig.d/f{i}")).collect();
        reads.push("a/Kconfig".into());
        let tree = files(&reads.iter().map(|p| (p.clone(), 1_000)).collect::<Vec<_>>());
        let waits = chain(&reads, 0);
        let i = input(&waits, &tree);
        let r = analyse(&i);
        assert_eq!(r.hints[0].pattern, "**/Kconfig*");
        assert_eq!(r.hints[0].waits, 21);
        counts_match(&i, &r);
    }

    #[test]
    fn listing_waits_and_unknown_nodes_give_no_hint() {
        let mut waits = chain(&(0..50).map(|i| format!("d{i}")).collect::<Vec<_>>(), 0);
        for w in &mut waits {
            w.data = false;
        }
        waits.push(Wait {
            path: None,
            data: true,
            start_us: 10_000_000,
            wait_us: 2_000_000,
        });
        let r = analyse(&input(&waits, &[]));
        assert_eq!((r.listing.chained, r.data.chained), (50, 1));
        assert!(r.hints.is_empty());
        // The walk, not a pattern, removes listing waits.
        assert!(r.listings_dominate);
        let cx = Context {
            dropped: 3,
            dir_requests: 50,
            walk: false,
        };
        let [chained, hints] = r.stats_lines(&cx);
        assert!(chained.contains("50 directory requests"), "{chained}");
        assert!(chained.ends_with("; 3 waits not logged"), "{chained}");
        assert_eq!(
            hints,
            "push_files hints: listing waits dominate (5.7 s serial): turn breadth on"
        );
    }
}

#[test]
fn old_keys_name_their_replacement() {
    for (bad, want) in [
        ("returns = [\"*.bin\"]", "`returns` is now `pull_files`"),
        ("keep = [\"tmp/**\"]", "`keep` is now a `!` entry"),
        ("fetch = [{ from = \"a\" }]", "`fetch` is gone"),
        (
            "[preset.cargo]\nreturns = []",
            "`returns` is now `pull_files`",
        ),
    ] {
        let e = Config::parse(bad).unwrap_err();
        assert!(e.0.contains(want), "{bad}: {e}");
    }
}

fn rules(dirs: &[&str], toml: &str) -> PullRules {
    let c = Config::parse(toml).unwrap();
    PullRules::new(&paths(dirs), &c.pull_files.pulls).unwrap()
}

#[test]
fn pull_files_name_bundles_and_exclude_in_order() {
    // Scenarios "Test bundle" and "Exclusion".
    let r = rules(
        &[".build", "build"],
        r#"pull_files = [".build/*/debug/*.xctest", { pattern = "build/**", kind = "artifact" },
            "!build/**/CMakeFiles", "build/CMakeFiles/keep.so"]"#,
    );
    let pulls = |rel: &str, exe| r.pulls(Path::new(rel), exe);
    let t = ".build/x86_64-apple-macosx/debug";
    assert!(pulls(
        &format!("{t}/PkgTests.xctest/Contents/MacOS/PkgTests"),
        false
    ));
    assert!(pulls(
        &format!("{t}/PkgTests.xctest/Contents/Info.plist"),
        false
    ));
    assert!(!pulls(&format!("{t}/Pkg.build/main.swift.o"), false));
    assert!(pulls("build/app", true));
    assert!(pulls("build/lib/libgreet.so.1", false));
    assert!(!pulls("build/app.o", false));
    assert!(!pulls("build/CMakeFiles/a.out", true));
    assert!(!pulls("build/sub/CMakeFiles/x/a.so", false));
    // A later positive entry takes a file back.
    assert!(pulls("build/CMakeFiles/keep.so", false));
    // Only files in output directories.
    assert!(!pulls("src/app", true));
}

#[test]
fn pull_rules_say_what_the_scan_can_skip() {
    let r = rules(
        &[".build", "target"],
        r#"pull_files = [".build/*/debug/*.xctest", "!target/**", "target/release/app"]"#,
    );
    let reaches = |rel: &str| r.reaches(Path::new(rel));
    assert!(reaches(".build"));
    assert!(reaches(".build/x86_64-apple-macosx"));
    assert!(reaches(".build/x86_64-apple-macosx/debug"));
    assert!(reaches(".build/x86_64-apple-macosx/debug/T.xctest"));
    assert!(reaches(
        ".build/x86_64-apple-macosx/debug/T.xctest/Contents"
    ));
    assert!(!reaches(".build/x86_64-apple-macosx/release"));
    assert!(reaches(".build/checkouts"));
    assert!(!reaches(".build/checkouts/dep"));
    assert!(reaches("target/release"));
    assert!(!reaches("target/debug"));
    // Braces around a `/` are not split: no pruning.
    let r = rules(&["out"], r#"pull_files = ["out/{a/b,c}"]"#);
    assert!(r.reaches(Path::new("out/zzz")));
    let r = rules(&["out"], r#"pull_files = ["**/*.jar"]"#);
    assert!(r.reaches(Path::new("out/a/b/c")));
    // Nothing positive: the scan has nothing to look for.
    let r = rules(&["out"], r#"pull_files = ["!out/x"]"#);
    assert!(!r.reaches(Path::new("out")));
}

#[test]
fn pull_rules_reach_files_kept_by_globs() {
    let r = rules(
        &["target"],
        r#"pull_files = ["**/*.o", "!vendor/**/*", "target/x"]"#,
    );
    assert!(!r.pulls(Path::new("src/a.o"), false));
    assert!(!r.keeps(Path::new("src/a.o")) && r.keeps(Path::new("target/y")));
    let r = r.with_globs(&["**/*.o".into()]).unwrap();
    assert!(r.has_globs());
    assert!(r.keeps(Path::new("src/a.o")) && !r.keeps(Path::new("src/a.c")));
    assert!(r.pulls(Path::new("src/a.o"), false));
    assert!(!r.pulls(Path::new("vendor/b.o"), false));
    // Kept by no glob: not pulled, whatever the pattern says.
    assert!(!r.pulls(Path::new("src/a.c"), false));
    assert!(r.pulls(Path::new("target/x"), false));
    assert!(r.reaches(Path::new("")) && r.reaches(Path::new("src/deep")));
    // An entry that only file globs can serve is not idle.
    let c = Config::parse(r#"pull_files = ["!**/*.o", "!**/app", "bin/app"]"#).unwrap();
    let t = tree(&[]);
    let p = Plan::without_presets(t.path(), &c).unwrap();
    assert!(p.pull_rules().idle().is_empty());
    assert!(p.pull_rules().has_globs());
}

#[test]
fn push_files_exclusions() {
    let c = Config::parse(r#"push_files = ["arch", "!arch/*/boot", "arch/x86/boot/Makefile"]"#)
        .unwrap();
    let m = c.push_files().unwrap().unwrap();
    let named = |p: &str| m.matches(Path::new(p));
    assert!(named("arch/x86/Kconfig"));
    assert!(!named("arch/x86/boot/tools/build.c"));
    assert!(named("arch/x86/boot/Makefile"));
    assert!(!named("kernel/Kconfig"));
}

#[test]
fn a_pattern_outside_the_output_dirs_is_idle() {
    let c = Config::parse(
        r#"pull_files = ["target/release/app", "dist/app", "**/*.jar", "!dist/x", "target"]"#,
    )
    .unwrap();
    let r = PullRules::new(&paths(&["target"]), &c.pull_files.pulls).unwrap();
    assert_eq!(r.idle(), ["dist/app"]);
}

#[test]
fn a_bad_pull_entry_is_named() {
    let e = Config::parse(r#"pull_files = [{ pattern = "x", knd = "executable" }]"#).unwrap_err();
    assert!(e.0.contains("unknown field `knd`"), "{e}");
    let e = Config::parse(r#"pull_files = [{ pattern = "x", kind = "binary" }]"#).unwrap_err();
    assert!(e.0.contains("unknown variant `binary`"), "{e}");
}

#[test]
fn usage_examples_parse() {
    // Every `.acola` example of docs/usage.md (the TOML blocks but the host configuration's).
    let usage = include_str!("../../../docs/usage.md");
    let blocks: Vec<&str> = (usage.split("```toml\n").skip(1))
        .map(|b| b.split("```").next().unwrap())
        .filter(|b| !b.starts_with("[hosts"))
        .collect();
    assert!(blocks.iter().any(|b| b.contains("pull_files")));
    for b in blocks {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".acola"), b).unwrap();
        Plan::load(dir.path(), None).unwrap_or_else(|e| panic!("{b}: {e}"));
    }
}

/// `!` entries of `pull_files`: directories, file globs and exclusions (change pull-list L1–L3).
#[test]
fn kept_entries_are_directories_or_file_globs() {
    let t = tree(&["Makefile", "build-x/", "obj/"]);
    let p = plan_with(
        &t,
        "pull_files = [\"!obj/\", \"!build-*/**\", \"!**/*.o\", \"!**/.deps\", \"!config.log\", \
         \"!obj/tmp\", \"!obj/**/x/**\", \"!build-x/\", \"obj/bin/*\"]\n",
    );
    assert_eq!(p.output_dirs, paths(&["build-x", "obj"]));
    // Globs inside output directories are pull rules only.
    assert_eq!(p.output_globs, ["**/*.o", "**/.deps", "config.log"]);
    assert!(back(&p, "obj/bin/app", false));
    assert!(!back(&p, "obj/tmp", false));
    assert!(!back(&p, "obj/lib.a", false));
    assert!(back(&p, "src/a.c", false));
    // A later entry takes a kept file back, below a kept directory too.
    let p = plan_with(&tree(&[]), "pull_files = [\"!**/*.o\", \"keep.o\"]");
    assert!(p.pull_rules().pulls(Path::new("keep.o"), false));
    assert!(!p.pull_rules().pulls(Path::new("other.o"), false));
    let p = plan_with(
        &tree(&[]),
        "pull_files = [\"!**/CMakeFiles/\", \"**/CMakeFiles/*.json\"]",
    );
    assert_eq!(p.output_globs, ["**/CMakeFiles"]);
    assert!(
        p.pull_rules()
            .pulls(Path::new("a/CMakeFiles/x.json"), false)
    );
    assert!(!p.pull_rules().pulls(Path::new("a/CMakeFiles/x.o"), false));
    // A `!` directory inside an earlier one excludes there; globs below a globbed directory
    // stay pull rules.
    let t = tree(&["build-x/"]);
    let p = plan_with(
        &t,
        "pull_files = [\"!build/\", \"build/**\", \"!build/cache/\", \"!build-*/\", \"!build-*/b/*.tmp\"]",
    );
    assert!(back(&p, "build/out", false));
    assert!(!back(&p, "build/cache/x", false));
    assert!(p.output_globs.is_empty());
    // A preset's `!` entries apply in its directories only.
    let p = plan_with(
        &tree(&["Cargo.toml"]),
        "[preset.cargo]\npull_files = [\"!*.log\"]",
    );
    assert!(p.output_globs.is_empty());
    // A glob above the last component of a directory, or a path out of the tree, is an error.
    for bad in [
        "pull_files = [\"!../**/*.o\"]",
        "pull_files = [\"!/**/x\"]",
        "pull_files = [\"!**/[\"]",
        "pull_files = [\"!/\"]",
    ] {
        assert!(Config::parse(bad).is_err(), "{bad}");
    }
}

/// `output_dirs` is refused with the `pull_files` that replaces it; `outputs` is unknown (L5).
#[test]
fn old_output_keys_are_refused() {
    let e = Config::parse(
        "output_dirs = [\"target\", { dir = \"obj\", var = \"O\" }, { marker = \"pom.xml\", dir = \"t\" }]",
    )
    .unwrap_err();
    assert!(
        e.0.ends_with(
            r#": pull_files = ["!target/", { pattern = "!obj/", var = "O" }, { marker = "pom.xml", pattern = "!t/" }]"#
        ),
        "{e}"
    );
    let e = Config::parse(
        "output_dirs = [\"a/\", \"**/*.o\"]\npull_files = [\"a/x\"]\n[preset.cargo]\noutput_dirs = [\"t\"]",
    )
    .unwrap_err();
    assert!(
        e.0.ends_with(
            r#": pull_files = ["!a/", "!**/*.o", "a/x"]; in [preset.cargo]: pull_files = ["!t/"]"#
        ),
        "{e}"
    );
    let e = Config::parse("outputs = [\"target\"]").unwrap_err();
    assert!(e.0.contains("unknown field `outputs`"), "{e}");
}
