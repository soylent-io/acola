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
    assert_eq!(
        p.fetch,
        [Transfer {
            from: "linux/arch/*/boot/*Image".into(),
            to: "".into()
        }]
    );

    let p = plan(&tree(&["Makefile.inc1", "sys/conf/", "Makefile"]));
    assert_eq!(
        p.vars(Mode::OneShot, "/s", "/m", "/l"),
        [("MAKEOBJDIRPREFIX".into(), "/s/obj".into())]
    );
    assert!(p.fetch.is_empty());
}

const FULL: &str = r#"
host = "buildhost"
same_path = true
output_store = "encrypted"
output_store_fallback = "tmpfs"
presets = ["cargo", "make"]
output_dirs = ["out", { dir = "obj", var = "OBJDIR" }, { marker = "Cargo.toml", dir = "gen" }]
returns = ["*.bin", { pattern = "bin/*", kind = "executable" }]
keep = ["bin/tmp*"]
fetch = [{ from = "obj/kernel", to = "out/" }]
push = [{ from = "kernel.config", to = "linux/.config" }]
vars = { CFLAGS = "-O2" }
breadth = false
push_files = ["**/Kconfig*"]

[preset.cargo]
output_dirs = ["target", "target-alt"]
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
        c.output_dirs[1],
        OutputDir::OutOfTree {
            dir: "obj".into(),
            var: "OBJDIR".into()
        }
    );
    assert_eq!(
        c.output_dirs[2],
        OutputDir::InEachDirWith {
            marker: "Cargo.toml".into(),
            dir: "gen".into()
        }
    );
    assert_eq!(c.returns[1].kind, Kind::Executable);
    assert_eq!(
        c.returns[0],
        Return {
            pattern: "*.bin".into(),
            kind: Kind::Any
        }
    );
    assert_eq!(c.push[0].to, "linux/.config");
    assert!(c.env.is_some());
    assert_eq!(c.breadth, Some(false));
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
            same_path: true
        }
    );
    assert!(back(&p, "out/fw.bin", false));
    assert!(back(&p, "out/bin/tool", true));
    assert!(!back(&p, "out/bin/readme", false));
    assert!(!back(&p, "out/bin/tmp1", true));
    // Top-level returns apply to the top-level output directories only.
    assert!(!back(&p, "target/x.bin", false));
    assert!(!back(&p, "out/o/x.o", false));
    let vars = p.vars(Mode::OneShot, "/s", "/m", "/l");
    assert!(vars.contains(&("OBJDIR".into(), "/s/obj".into())));
    assert!(vars.contains(&("CFLAGS".into(), "-O2".into())));
    assert_eq!(
        p.fetch,
        [Transfer {
            from: "obj/kernel".into(),
            to: "out/".into()
        }]
    );
}

#[test]
fn config_rejects() {
    for bad in [
        "hots = \"x\"",
        "presets = [\"cobol\"]",
        "[preset.cobol]\nenabled = true",
        "[preset.cargo]\noutput_dir = []",
        "output_dirs = [\"../up\"]",
        "output_dirs = [\"/abs\"]",
        "output_dirs = [{ dir = \"o\", var = \"A=B\" }]",
        "fetch = [{ from = \"/etc/passwd\", to = \"x\" }]",
        "push = [{ from = \"a\", to = \"../../x\" }]",
        "fetch = [{ from = \"a\", to = \"b\", mode = 1 }]",
        "returns = [\"../x\"]",
        "output_dirs = [\".\"]",
        "vars = { \"A=B\" = \"1\" }",
        "[preset.cargo]\nvars = { \"\" = \"1\" }",
        "output_dirs = [\"*/build\"]",
        "output_dirs = [{ marker = \"app/pom.xml\", dir = \"target\" }]",
        "fetch = [{ from = \"./\" }]",
        "output_store = \"ramdisk\"",
        "output_store_fallback = \"encrypted\"",
        "same_path = \"yes\"",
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
returns = [{ pattern = "*/app", kind = "executable" }]
keep = []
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
fn top_level_output_dirs_take_top_level_returns() {
    let t = tree(&["Cargo.toml"]);
    let p = plan_with(
        &t,
        "# kept\noutput_dirs = [\"target/\", \"vendor/cache\"]\n",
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
    let s = |store, same_path| Settings {
        store,
        store_fallback: Store::Disk,
        same_path,
    };
    assert_eq!(tree_cfg.settings(Some(&host)), s(Store::Encrypted, false));
    assert_eq!(
        Config::default().settings(Some(&host)),
        s(Store::Tmpfs, true)
    );
    assert_eq!(Config::default().settings(None), Settings::default());
    let p = Plan::new(tree(&[]).path(), &Config::default(), Some(&host)).unwrap();
    assert_eq!(p.settings, s(Store::Tmpfs, true));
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
fn returns_follow_overridden_output_dirs() {
    let t = tree(&["CMakeLists.txt"]);
    let p = plan_with(&t, "[preset.cmake]\noutput_dirs = [\"out\"]");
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
        r#"output_dirs = ["obj/", "obj/inner", "cmake-build-*", { dir = "o", var = "O" }]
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
    let p = plan_with(&t, "output_dirs = [\"target/release/private\"]");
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
    // `*` and `?` stay within one name.
    for p in ["Kconfig/x", "scripts/kcx", "a/b/x.mk", "xKconfig"] {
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
