# Design: tool integration

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.
Numbers marked "est." are estimates to be replaced by measurements.

## Context

`acola HOST -- CMD` already runs any command against the local tree (native-protocol). What it
lacks is knowledge of the tools: which of their outputs are worth sending back, which belong in a
host cache, and how to make the switch between local and remote builds one setting. The tree's id,
mount path and output directories persist per tree (native-protocol D24, D25).

**Goals:** no change to a project for the common tools; one environment variable to switch; large
source trees work.

**Non-Goals:**

- Splitting one build into steps across machines (distcc's model); acola moves the whole build.
- Interactive commands (`make menuconfig`): standard input is empty (native-protocol D21).
- Installing tools on the host: that is change build-environments.

## Decisions

### T1. Unmodified builds

- `acola HOST -- CMD` runs the project's own command on the host, in the tree root found by
  native-protocol D24, in the subdirectory the user is in. No wrapper scripts, no build-file
  changes, no compiler wrappers.
- What a tool needs from the host (compilers, `cargo`, `mvn`, headers) comes from the host or from
  a build environment (build-environments). acola names a missing tool before the build starts
  when a preset knows it (`cargo` for a Cargo tree).

### T2. The switch: shims on PATH

- `acola shims` installs symlinks to `acola` named `cargo`, `go`, `make`, `gmake`, `cmake`,
  `ninja`, `ctest`, `mvn`, `gradle`, `npm`, `npx`, `yarn`, `pnpm`, `bun`, `bunx`, `pytest`, `tox`,
  `nox`, `swift` and `gotestsum` (T11), and the checkers and scanners of T9, in its shim
  directory and prints the line that puts it first in PATH. ccache's masquerade directory works the same way.
- A shim run with `ACOLA_HOST` set (or `host` in the tree's `.acola` and `ACOLA=1`) runs
  the same command on that host, as `acola $ACOLA_HOST -- <tool> <args>`. Without it, the shim
  runs the next tool of that name on PATH, locally, so leaving the directory on PATH costs nothing.
- Subcommands that only answer a question about the project (`cargo metadata`, `go list`, `npm
  view`) run locally by default; the list is in the configuration. Checks that use CPU (`cargo
  check`, `cargo clippy`, `go vet`) run remotely, as builds do (T9).
- No recursion: inside a remote build the shim directory is not on PATH, and a shim never calls
  itself (it skips its own directory when it looks up the next tool).
- Rejected: a per-compiler switch (`CC="acola cc"`). That is distcc's model, compile steps
  moved one by one, which the project does not do (project-requirements P6); it would also not
  cover Cargo, Go, Maven or npm.

### T3. Presets

A preset is detected from files in the tree root and gives defaults; `.acola` in the tree
root overrides every item:

```toml
host = "buildhost"
output_store = "encrypted"          # disk | encrypted | tmpfs
output_store_fallback = "disk"
presets = ["cargo"]                 # replaces detection
output_dirs = ["out", { dir = "obj", var = "OBJDIR" }]
pull_files = ["out/*.bin", { pattern = "out/bin/*", kind = "executable" }, "!out/tmp/**"]  # from the tree root
push = [{ from = "kernel.config", to = "linux/.config" }]
vars = { CFLAGS = "-O2" }
breadth = false                     # no listings pushed ahead (native-protocol D12)

[preset.cargo]                       # each key replaces the preset's own; vars merge
output_dirs = ["target", "target-alt"]

[preset.make]
enabled = false
```

- The project config is `.acola` (TOML, no extension) in the tree root. It replaced
  `.acola.toml`, and the plain list `.acola-scratch` became the top-level `output_dirs`. Those
  directories take the top-level `pull_files` (`!` entries exclude): with no `pull_files`, nothing of
  theirs comes back. Patterns are relative to the tree root, as `push_files` (change pull-files,
  P2); the top-level rules apply to every output directory, a preset's to its own. This replaces
  `.acola-scratch`'s sealed rule.
- A tree's `scratch/` on the host becomes its `output/` at the next build, so warm state stays. A
  tree with `.acola-scratch` or `.acola.toml` but no `.acola` builds with a warning naming `.acola`.

| Preset | Detected by | Output directories (stay on the host) | Comes back | Host caches |
|---|---|---|---|---|
| Cargo | `Cargo.toml` | `target/` | executables and libraries directly in `target/<profile>/` and `target/<triple>/<profile>/`, except a host-triple directory from a test override (T11) | `~/.cargo` |
| Go | `go.mod` | none | what the build writes into the tree | `GOCACHE`, `GOMODCACHE` |
| Make | `Makefile` | none | what the build writes | — |
| CMake | `CMakeLists.txt` | the build directory (`build/`, `cmake-build-*`) | executables, libraries, `compile_commands.json` (T5) | — |
| Maven | `pom.xml` | `target/` in each module | `*.jar`, `*.war` and `*.ear` in `target/` | `~/.m2` |
| Gradle | `build.gradle`, `build.gradle.kts` | `.gradle/`, `build/` | `build/libs/`, `build/distributions/` | `~/.gradle` |
| npm, yarn, pnpm | `package.json` | `node_modules/` | everything else the build writes (`dist/`, `build/`) | the tool's cache |
| Bun | `bun.lock` or `bun.lockb` (before `package.json`'s preset) | `node_modules/` | everything else the build writes, including `bun build --compile` executables | `~/.bun/install/cache` |
| .NET (C#, F#) | `*.sln`, `*.slnx`, `*.csproj`, `*.fsproj`, `global.json` | `obj/` in each project | `bin/` in each project; `dotnet publish` output | `~/.nuget/packages` |
| Python (uv, pip, Poetry, Hatch, PDM; maturin, scikit-build-core, setuptools extensions) | `pyproject.toml`, `setup.py` | `.venv/`, `build/`, `.tox/`, `.nox/`, `.pytest_cache/`; bytecode under the output root through `PYTHONPYCACHEPREFIX` | `dist/` (wheels, sdists) | `~/.cache/uv`, `~/.cache/pip` |
| Meson | `meson.build` | the build directory (`build/`, `builddir/`), `subprojects/packagecache/` | executables, libraries, `compile_commands.json` (T5) | — |
| Zig | `build.zig` | `.zig-cache/` | `zig-out/` | `~/.cache/zig` |
| SwiftPM | `Package.swift` | `.build/` | products named in `pull_files` (default: the executables of `.build/release/` and `.build/debug/`) | `~/.cache/org.swift.swiftpm` |
| sbt (Scala) | `build.sbt` | `target/` and `project/target/` in each module | `*.jar` in `target/scala-*/` | `~/.ivy2`, `~/.cache/coursier`, `~/.sbt` |
| Mix (Elixir), rebar3 (Erlang) | `mix.exs`, `rebar.config` | `_build/`, `deps/` | releases in `_build/<env>/rel/` | `~/.hex`, `~/.mix`, `~/.cache/rebar3` |
| Linux kernel | `Kbuild` and `MAINTAINERS` | `$ACOLA_OUTPUT/linux` as `KBUILD_OUTPUT` | what `make install INSTALL_PATH=` and `modules_install INSTALL_MOD_PATH=` put in an in-tree directory | — |
| FreeBSD src | `Makefile.inc1` and `sys/conf` | `$ACOLA_OUTPUT/obj` as `MAKEOBJDIRPREFIX` | what `installkernel` and `installworld` put in an in-tree `DESTDIR` | — |

- Presets that point a tool at the output root do it through variables the tool reads
  (`KBUILD_OUTPUT`, `MAKEOBJDIRPREFIX`), never by changing its command line.
- Host caches are the host user's own (`~/.cargo/registry`, `~/.m2`); they are not tree content
  and are shared by the user's trees, as on a local machine.
- Several presets can apply (a Cargo workspace with a `Makefile`); their output directories and pull
  rules add up.
- .NET: MSBuild's worker nodes and the Roslyn compiler server (`VBCSCompiler`) outlive a build. In
  one-shot mode the preset sets `MSBUILDDISABLENODEREUSE=1` and `UseSharedCompilation=false`
  (MSBuild reads environment variables as properties), so nothing is left running; in persistent
  mode they stay as kept processes (persistent-mode `keep_processes`) and warm builds reuse them.
  `PathMap` maps the mount path to the local one in PDBs and `CallerFilePath` (T5). The apphost in
  `bin/` is built for the host; `-r osx-arm64` builds one for the local machine
  (build-environments E5).
- Python: a `.venv` made on the host holds the host's paths and binaries, so it stays there as
  an output directory; the editor keeps its own local environment. Extensions built in place
  (`pip install -e .`, `maturin develop`) are host binaries; wheels for the local machine come
  from targets (build-environments E5).
- Without a preset yet, configured in `.acola` until users ask for one: Android (Gradle with
  the Android SDK from a build environment), Haskell (cabal's `dist-newstyle/`, stack's
  `.stack-work/`), OCaml (dune's `_build/`), Dart and Flutter (`.dart_tool/`, `build/`), and Bazel
  (unchanged; its output base is in the host user's cache, so nothing of it comes back unless the
  output base is placed in the tree).

### T4. The persistent output root

- Each tree has one output root on the host, `~/.acola/work/<tree id>/output/`, kept between
  sessions until the tree's host state expires (native-protocol D24). The build gets its path as
  `ACOLA_OUTPUT`.
- In-tree output directories (`target/`, `node_modules/`) are directories under it, mounted at their
  place in the tree (native-protocol D23). Out-of-tree outputs (a kernel's output directory,
  FreeBSD's object tree, a CMake `-B` directory outside the tree) go under it by preset or by the
  user's variables.
- Nothing of an out-of-tree output directory comes back: it has no tree path, so `pull_files`
  cannot name it (change pull-files, P1, which replaced `fetch` rules). What is wanted locally is
  what the build's install step writes into the tree (`DESTDIR`, `INSTALL_PATH`), which comes
  back as any result does.
- `acola --clean-output [HOST]` empties a tree's output root.

### T10. Where output directories are stored

Output directories hold outputs (object files, `node_modules/`), and outputs can hold source
text. The setting `output_store` per host or tree picks the store:

| Store | Who can read it | Kept between sessions | Cost |
|---|---|---|---|
| `disk` (default) | the user; root; anyone with the disk, its backups or snapshots | yes | none |
| `encrypted` | the user and root, only while a session of the tree runs; ciphertext at rest | yes | the file system's inline encryption, a few percent of CPU (est.) [?] task 2.5 |
| `tmpfs` | the session's processes and root, while the session runs; gone after | no: incremental builds start cold | RAM (a Rust `target/` reaches several GiB), counted against the session's memory limit |

- `encrypted` on Linux uses fscrypt (ext4 and f2fs) with a v2 policy on the tree's output root.
  The key is derived from the tree key (native-protocol D11), which only the client holds; the
  agent adds it to the file system's keyring when the tree's first session starts
  (`FS_IOC_ADD_ENCRYPTION_KEY`, no root for v2 policies) and removes it when the last one ends,
  after its processes have ended; a persistent session lasts until its idle limit
  (persistent-mode D9), so an edit-build loop keeps the output directories warm. File
  contents and names are then ciphertext on disk. It needs the file system's `encrypt` feature,
  which root turns on once (`tune2fs -O encrypt`); `acola --explain` names that step when it is
  missing. XFS and btrfs have no fscrypt [?] task 2.5 (the 2-CPU host below has only ext4 mounted).
- [v] A 2-CPU Ubuntu 22.04 build host (kernel 6.8), 2026-12-04, read-only (task 1.3): the root file system, which holds `/home` and
  `/tmp`, is ext4 (`findmnt`); the kernel (Ubuntu 22.04's 6.8,
  `CONFIG_FS_ENCRYPTION=y`) supports fscrypt (`/sys/fs/ext4/features/encryption` reads
  `supported`), but the file system's `encrypt` feature is off: `FS_IOC_GET_ENCRYPTION_POLICY_EX`
  on a new directory and `FS_IOC_ADD_ENCRYPTION_KEY` with a v2 key both fail with `EOPNOTSUPP`,
  which ext4 returns only without the feature; the key was not added. Mount options do not show
  the feature, and `tune2fs -l` is not readable (the device is `root:disk 0660`). So the user
  cannot add a v2 key on that host and `encrypted` falls back. To turn it on, root runs
  `tune2fs -O encrypt <device>` once; the cost against plain output directories is measured then.
- On macOS hosts, `encrypted` is an encrypted sparse disk image (`hdiutil create -encryption`,
  attached by the user without root) with the key passed on standard input. On FreeBSD, a ZFS
  dataset with native encryption, if root has delegated `create`, `mount` and `load-key` to the
  user (`zfs allow`) [?] task 5.1.
- No store that acola can make hides files from root on the same host: root can read the build's
  memory, enter its namespaces and read the key from the kernel's keyring while the session runs.
  Hiding a build from the host's root and hypervisor takes a confidential VM (AMD SEV-SNP, Intel
  TDX) as the build host, checked by remote attestation; that is a later option
  (project-requirements P4), not a store.
- `tmpfs` is mounted inside the session's user and mount namespaces: it is in no other mount
  table and no path reaches it, not even from the user's own processes outside the session (the
  PID namespace and Yama keep them from `/proc/<pid>/root`). It needs no root.
- tmpfs has no encryption of its own; at rest it is exposed only through swap, which the agent
  checks (project-requirements P4).
- A work directory on a dm-crypt volume (LUKS, made and unlocked by root) is ciphertext only while
  the volume is off; it stacks with `encrypted`. One probe, used by `acola --explain` and
  `acola-server check`, reports fscrypt support on the work directory's file system and dm-crypt
  under it (project-requirements P4's `CRYPT-` check).
- Where `encrypted` cannot be set up, acola falls back to the store named in
  `output_store_fallback` (default `disk`) and prints one line saying so.

### T5. Paths in outputs

- The build sees the tree at its mount path on the host, so absolute paths in outputs name that
  path. `compile_commands.json` that comes back has the mount path replaced by the local root, so
  editors and clangd find the files. SARIF reports (T9) and JUnit XML, lcov and Cobertura test
  reports (T11) get the same rewrite. No other file is rewritten: rewriting bytes of arbitrary
  outputs would change them.
- Change same-path designs `same_path` in full (on by default, the read-only view, refused paths,
  fallback, path changes) and is its task 2.3 for the setting; the first sketch follows.
- On Linux hosts, `same_path = true` mounts the tree at the local machine's path: the agent builds
  a private root of bind mounts of the host's top-level directories, adds the local path's missing
  parents on a tmpfs, and pivots into it, all inside the build's user and mount namespaces.
  Debug information and error messages then name local paths. A local path that collides with a
  host directory (`/usr/...`) is refused.
- [v] A 2-CPU Ubuntu 22.04 build host (kernel 6.8), 2026-12-04 (task 1.2): works without root. As the unprivileged host user,
  `unshare -Urm` (no sudo; `kernel.apparmor_restrict_unprivileged_userns = 0`), then: a tmpfs
  mounted on a directory under `/tmp`; for each top-level entry of `/`, a directory with
  `mount --rbind` (`/proc`, `/sys`, `/dev`, `/root` and `/lost+found` included) or the same
  symlink (`/bin -> usr/bin`); `/Users/user/work/x` created on the tmpfs with a tree bind-mounted
  there; `pivot_root . .old` and `umount -l /.old`. Inside, the working directory is
  `/Users/user/work/x`, the tree reads and writes (a file written there was on the host's
  directory afterwards), `/usr` and `/proc` work, and `cc` compiles and runs a program from
  `/tmp`. The host's `/` got no `/Users`; the mounts ended with the namespace and the directory
  under `/tmp` was removed. Inside, the user is uid 0 of the namespace, mapped to the host user.
- Elsewhere, C, C++ and Rust users can map paths themselves (`-ffile-prefix-map`,
  `--remap-path-prefix`); the examples show how.

### T6. Large source trees

- Case: the Linux kernel has names that differ only in case
  (`include/uapi/linux/netfilter/xt_CONNMARK.h` and `xt_connmark.h`), so on macOS its tree must be
  on a case-sensitive volume. With the Linux kernel or FreeBSD src preset on a case-insensitive
  volume, acola stops before the build and says how to make a case-sensitive APFS volume.
- Linux kernel: `make` with `KBUILD_OUTPUT` under the output root, so the source tree stays clean (Kbuild
  refuses an out-of-tree build when the source tree has a `.config`). The configuration lives in
  the output directory: `make defconfig`, `make olddefconfig` with a `.config` copied there by a
  pull rule in reverse (`push = [{ from = "kernel.config", to = "linux/.config" }]`), or a
  `KCONFIG_CONFIG` file in the tree. Images and modules come back through `make install
  INSTALL_PATH=` and `modules_install INSTALL_MOD_PATH=` into a directory in the tree; whether
  `make install` calls a distribution's `installkernel` on the host, which may need root [?]
  task 4.2. Cross builds use `ARCH` and `CROSS_COMPILE` or `LLVM=1` from a
  build environment (build-environments E5).
- FreeBSD: on a FreeBSD host, `make buildworld buildkernel` with `MAKEOBJDIRPREFIX` under the output root. On
  Linux and macOS hosts, FreeBSD's own cross-build path, `tools/build/make.py`, with LLVM from a
  build environment [?] task 4.3. Installing goes to a staging root in the tree
  (`DESTDIR`) with `-DNO_ROOT` and a metadata log, never to the host's `/`, so the installed
  kernel and world come back as results.
- Scale: about 80,000 files (Linux) and 100,000 (FreeBSD src) [?] task 4.1; a first build reads
  tens of thousands of headers. Metadata cache, kept outputs and predictive push
  (native-protocol M2–M4) carry these builds; symlinks and hard links in the trees pass as such.

### T7. `acola init` and `--explain`

- `acola init` detects presets and writes a commented `.acola` with the host, output directory,
  pull, test (T11) and environment entries that apply, each commented out where the default is
  right.
- `acola --explain [HOST] [-- CMD]` prints, for the build it would run: the tree root and id,
  presets, output directories and pull rules, the environment (build-environments), and which shim or
  command runs. When CMD is a test stage (T11), it also prints the target the tests will run for,
  any override or fallback, and where each report will land.

### T8. Examples

- `docs/examples/<tool>/` holds a small project per preset and per cross target, each with the
  one command that builds it. They are the integration tests: CI runs every example against a
  Linux build host.

### T9. Checks and scans

- Linters, type checkers and security scanners use CPU for every file they read and write little:
  text, an exit code, sometimes a report file. They move to a host as builds do, through the same
  shims and `ACOLA_HOST` (T2), with no change to how they are called.

| Tool | Reached through | Kept on the host | Comes back |
|---|---|---|---|
| `go vet`, golangci-lint, staticcheck | `go` shim; `golangci-lint`, `staticcheck` shims | Go caches, golangci-lint's cache in the host user's home | output, report files |
| govulncheck | `govulncheck` shim | module cache, vulnerability database | output, `-format sarif` or `json` files |
| `cargo check`, `cargo clippy`, cargo-audit, cargo-deny | `cargo` shim | `target/` (output directory), advisory database | output |
| tsc (`--noEmit`), ESLint | `npx`, `npm`, `bunx`, `bun`, `tsc` and `eslint` shims | `node_modules/` (output directory), ESLint's cache under the output root | output, report files |
| mypy, Ruff, Pylint | `mypy`, `ruff`, `pylint` shims | `.mypy_cache/`, `.ruff_cache/` as output directories | output |
| `dotnet format --verify-no-changes`, Roslyn analyzers, `dotnet list package --vulnerable` | `dotnet` shim | `obj/` (output directory), NuGet caches | output, SARIF from `-p:ErrorLog=` |
| pip-audit, Bandit | `uv` shim (`uv run`), `pip-audit` and `bandit` shims | — | output, JSON reports |
| Credo, Dialyzer | `mix` shim | `_build/` with Dialyzer's PLTs (output directory) | output |
| clang-tidy, cppcheck | `clang-tidy`, `cppcheck` shims | the build directory with the host's `compile_commands.json` | output, fix files |
| Trivy, Grype, Semgrep, gitleaks, ShellCheck, hadolint | a shim each | vulnerability and rule databases in the host user's cache | output, SARIF and JSON reports |

- A report file the tool writes into the tree (`-o report.sarif`) comes back as any output does;
  paths inside it name the mount path unless `same_path` is on (T5), and acola rewrites the mount
  prefix in SARIF reports as it does in `compile_commands.json`.
- Exit codes and both output streams pass through unchanged (native-protocol D21), so git hooks,
  `pre-commit`, Makefile targets and CI scripts that call these tools keep working; they inherit
  PATH and so the shims.
- Scanners read every file of the tree. Without persistent mode each run reads the tree's content
  over the link again, since sources are not kept on the host's disk (native-protocol D25);
  persistent mode keeps it in RAM between runs (persistent-mode D4). `acola --explain` says which
  applies.
- Databases (Trivy's, Grype's, govulncheck's) are fetched by the host, so the local machine never
  downloads them.
- Language servers stay local: an editor needs answers within milliseconds.
- The tools come from the host or a build environment (build-environments E4).
- Examples: `docs/examples/checks/` runs golangci-lint and govulncheck on a Go project, clippy
  and cargo-audit on a Rust project, tsc and ESLint on a TypeScript project, mypy and Ruff on a
  Python project, clang-tidy on a CMake project, and Trivy and Semgrep on a whole tree, each with
  the one command that runs it.

### T11. Unit tests on the build host

A test stage is a build that also runs what it built. It moves to the host the way a build does
(T1, T2): `acola HOST -- cargo test`, or `cargo test` with `ACOLA_HOST` set. The one new question
is whether the host can run the test binaries. Usually it can, because the host's toolchain
builds for the host and nobody sets a target.

**The test stage in presets.** Each preset (T3) names the commands that run its tests and the
reports they write. acola uses the list for three things: pulling reports back and path rewriting,
the target check below, and `--explain`. Any other command runs as a build does.

| Preset | Test stage | Reports in output directories that come back |
|---|---|---|
| Cargo | `cargo test`, `cargo nextest run`, `cargo llvm-cov` | `target/nextest/*/junit.xml`, `target/llvm-cov/` |
| Go | `go test`, `gotestsum` | none: `-coverprofile` and gotestsum's `--junitfile` write where the user says, and `-json` goes to stdout |
| Maven | the `test` phase and every later one (`package`, `integration-test`, `verify`, `install`, `deploy`), unless `-DskipTests` or `-Dmaven.test.skip=true`; `jacoco:report` | `target/surefire-reports/`, `target/failsafe-reports/`, `target/site/jacoco/` in each module |
| Gradle | the tasks `test`, `check`, `build`, `jacocoTestReport`, `connectedAndroidTest` and `connectedCheck`, unless `-x test` | `build/test-results/`, `build/reports/` in each project |
| npm, yarn, pnpm, Bun | `npm test`, `npm t`, `npm run test*`, `yarn test`, `yarn run test*`, `pnpm test`, `pnpm run test*`, `bun test`, `bun run test*`, and `vitest` or `jest` through `npx`, `bunx`, `yarn exec` or `pnpm exec` | none: `coverage/` and `junit.xml` are not under `node_modules/` |
| Python | `pytest`, `python -m pytest` (through `acola HOST --` only: there is no `python` shim), `uv run pytest`, `tox`, `nox` | none: `--junitxml`, `coverage.xml` and `htmlcov/` are in the tree |
| .NET | `dotnet test` | none: `TestResults/` is outside `obj/` |
| CMake | `ctest`, `cmake --build <dir> --target test` | `--output-junit` files, relative to the test directory (`--test-dir`, or the working directory) |
| SwiftPM | `swift test` | none: `--xunit-output` writes where the user says |
| Make | `make test`, `make check` | none |

- `[test] commands` in `.acola` replaces a preset's list, as every `.acola` entry
  overrides its preset (T3). For example, it can take `package` out of Maven's list, or add a
  project's own `make unit`.
- A preset's report paths are those in the table, plus reports in the tree and the files named
  by report flags (as `--flag=value` or `--flag value`). Each has a format, which decides the
  rewrite below:
  - JUnit XML: `TEST-*.xml` under `surefire-reports/`, `failsafe-reports/` and
    `build/test-results/`; nextest's `junit.xml`; `junit*.xml` at any depth; and the files named
    by pytest's `--junitxml` or `--junit-xml`, gotestsum's `--junitfile`, SwiftPM's
    `--xunit-output` and CTest's `--output-junit`.
  - lcov: `lcov.info` at any depth, and cargo-llvm-cov's `--output-path` with `--lcov`.
  - Cobertura: `coverage.xml`, `cobertura-coverage.xml` and `*.cobertura.xml` at any depth,
    pytest's `--cov-report=xml:`, and cargo-llvm-cov's `--output-path` with `--cobertura`.
  - Anything else at a report path (HTML, JaCoCo XML, text, JSON) comes back unrewritten.

  `[test] reports` adds globs relative to the tree root, as `{ path, format }`. Report paths
  under an output directory come back like pulled files (T4), and the rest come back as any output
  does.
- Build-only forms (`cargo test --no-run`, `go test -c`) keep any pinned target, with neither
  override nor fallback, since they run nothing.
- The output and the exit code pass through as they do for builds (native-protocol D21). Pull
  rules, and so the reports, run whatever the exit code, since reports matter most when tests
  fail. acola still exits with the command's code. Snapshot files the tool writes in the tree
  (insta's `.snap.new`, Jest's `__snapshots__/`) come back as any output does.
- Paths in reports name the mount path, as in T5, and are already local with `same_path`. Without
  it, acola rewrites the mount prefix to the local root in report files of the three formats
  above, and only in those; it sniffs no content. The rewrite happens on the client after the
  build. A report in an output directory keeps the mount path in the host's copy; a report in the tree has
  only the local copy, which then names the local root. A report then compares equal to one from
  the same command run directly on the host, apart from that prefix. Paths in the test output itself are not rewritten (T5).
- Go's cover profiles name packages, not paths. coverage.py's `.coverage` is a database that
  acola does not rewrite; its `relative_files = true` setting covers it, and `--explain` says so.

**The target the tests run for.**

- Default: acola sets nothing, so the host's toolchain builds for the host's own arch and OS,
  and those binaries run there. `--explain` prints that target.
- Any pinned target gets a check before the test stage starts. The preset resolves the target as
  its tool would, in the build's environment on the host:
  - Cargo: `--target` or `--config` on the command line, then `CARGO_BUILD_TARGET`, then
    `build.target` in the config files from the working directory up and in `$CARGO_HOME`.
    `build.target` may be a list.
  - Go: `go env GOOS GOARCH`, which reads the variables and the `go env -w` file. A build script
    that sets them itself is not seen, and its settings win.
  - .NET: the evaluated `RuntimeIdentifier` of each test project
    (`dotnet msbuild -getProperty:RuntimeIdentifier`), which takes `Directory.Build.props` into
    account. A framework-dependent test assembly may still run with another OS's runtime
    identifier, since `dotnet` starts it [?] task 3.4. So only a self-contained project, or one
    with native assets, counts as pinned.
  - CMake: `CMAKE_CROSSCOMPILING`, `CMAKE_SYSTEM_NAME` and `CMAKE_SYSTEM_PROCESSOR` as the
    build directory's `CMakeFiles/<version>/CMakeSystem.cmake` records them. A toolchain file that
    does not cross-compile, such as vcpkg's without a chainloaded one, is not a pin.
  - Maven, Gradle, Python, Bun, npm: none at test time. The JVM, the interpreter or Bun is the
    target, and native parts in output directories are built on the host. Package managers that pin an OS or
    CPU (npm's `os` and `cpu`, `supportedArchitectures` in yarn and pnpm) act at install time,
    which is a build.
- The host can run a target if one of these holds:
  - it is the host's own;
  - it has the same OS, an arch the host runs natively (i686 on x86-64), and either the target's
    loader and libraries on the host or static linking (Rust's musl targets, Go with cgo off);
  - it has a runner the project configured: Cargo's `target.<triple>.runner`, CMake's
    `CMAKE_CROSSCOMPILING_EMULATOR`, Go's `-exec` flag or a `go_<GOOS>_<GOARCH>_exec` on PATH;
  - it has the same OS and a qemu-user handler in `binfmt_misc` for its arch, which the
    administrator registered, with the target's loader and libraries on the host [?] task 5.3.

  A CPU level pinned above the host's (`GOAMD64=v4`, `-C target-cpu`) is not checked. The tests
  then fail with an illegal instruction, as they would directly on the host.
- A pinned target the host can run is kept. For one it cannot run, `[test] target` decides:
  - `build-host` (default): acola builds the tests for the host's target and prints one line to
    stderr. The line names the pinned target, the target the tests ran for, and that tests only
    for the pinned OS or arch did not run. A list in `build.target` with any entry the host
    cannot run is narrowed to the host's triple alone, since `CARGO_BUILD_TARGET` holds one.
  - `pinned`: acola keeps the target and treats the tests as tests that cannot run remotely
    (below).

  `[test] target` has nothing to do with build-environments' `targets` (E5).
- What `build-host` sets per tool. It changes only the target selection: the host's default
  toolchain and linker stay, and the target's own settings from E5 (linker, `CC`) are not used.
  It edits no project file:

  | Tool | Override |
  |---|---|
  | Cargo | `CARGO_BUILD_TARGET=<host triple>`, which beats `build.target` in config files [v] below; outputs go to `target/<host triple>/`, which the Cargo pull rules leave out for that run (T3), since they do not run on the client |
  | Go | `GOOS` and `GOARCH` set to `go env GOHOSTOS GOHOSTARCH`, which beats the `go env -w` file. `GOARM`, `GOAMD64`, `CC` and `CGO_ENABLED` are unset in the variables; values from the `go env -w` file stay, and the override line names them |
  | .NET | `-p:RuntimeIdentifier=<host rid>` added to `dotnet test`: a global property, which beats one set in a project file, while a variable does not. Whether it works on a solution as well as on a project is [?] task 3.4 |
  | CMake | the one exception to "variables only": acola configures a second build directory under the output root with the original cache entries minus `CMAKE_TOOLCHAIN_FILE`, `CMAKE_SYSTEM_NAME`, `CMAKE_SYSTEM_PROCESSOR`, `CMAKE_SYSTEM_VERSION`, `CMAKE_CROSSCOMPILING_EMULATOR`, `CMAKE_FIND_ROOT_PATH*` and the compiler and sysroot entries, builds there, and runs `ctest --test-dir` there, even for a plain `ctest`; the override line says so. Reports come from that directory and land where they would from the original build directory. With vcpkg, its toolchain file stays, the chainloaded one goes, and `VCPKG_TARGET_TRIPLET` becomes the host's triplet |

- A target on the command line is explicit and never overridden: acola's `--target` (E5);
  Cargo's `--target`, `--config build.target` and `env CARGO_BUILD_TARGET=... cargo test`;
  `env GOOS=... go test`; `dotnet test` with `-r`, `--runtime`, `--arch`, `--os` or
  `-p:RuntimeIdentifier=`; and CMake's `--toolchain` or `-DCMAKE_TOOLCHAIN_FILE` in a configure
  that acola ran, which it records per build directory. Without such a record, a toolchain in
  the cache is not explicit, and the `CMakeSystem.cmake` rule above decides whether it pins a
  target. With a target the host cannot run, the tests count as tests that
  cannot run remotely.
- Rejected:
  - Overriding silently. The host's target can skip tests for the client's OS, such as
    `#[cfg(target_os = "macos")]` and files built only for darwin, so acola always says when it
    overrides.
  - Setting up an emulator. acola does not install Wine, Darling or qemu-user, or register
    `binfmt_misc` handlers (no root). A runner or handler that is already configured is used
    (above).

**When tests cannot run remotely.** Some tests need the client: a local device (USB, serial, a
GPU, audio), the client's OS (macOS frameworks and Keychain, the Windows registry, Xcode and its
simulators), a GUI session, or a service listening on the client's loopback.

- Declared: `[test] remote = false` in `.acola`, with `[test] reason = "..."`.
- Detected: some presets know tests that the host cannot run:
  - `swift test` with a test target that links an Apple framework
    (`linkerSettings: .linkedFramework(...)`) without a platform condition, on a host that is
    not macOS;
  - `dotnet test` with a test project for `net*-windows`, Windows Forms or WPF, on a host that is
    not Windows;
  - Gradle's `connectedAndroidTest` and `connectedCheck`, which need a device.

  A pinned target under `target = "pinned"`, and an explicit `--target` the host cannot run, count
  here too.
- Then `[test] fallback` decides for the whole command. Even in a solution where only one project
  is client-only, acola does not split the command, and for Maven or Gradle that includes the
  build in it. Before it acts, acola prints one line to stderr naming the reason and what it
  does:
  - `local` (default): the same command runs on the client with the local tool, as a shim
    without `ACOLA_HOST` would (T2), and its exit code is acola's. If the client has no such
    tool, acola names it and exits 127. `ctest` and `cmake --build <dir> --target test` only run
    what a build directory holds, and that directory is an output directory on the host. So `local` runs
    them only if the client has that build directory configured; otherwise acola acts as `fail`
    and says why, since CTest without tests would exit 0.
  - `skip`: nothing runs, and acola exits 0.
  - `fail`: nothing runs, and acola exits 78, apart from its code for a lost connection (255).

  A CI that must not pass without its tests sets `local` or `fail`.
- A service the tests need can run on the host instead, through Testcontainers against the
  host's Docker or Podman, or as a build environment's package. acola does not forward the
  client's ports for tests.

**Prototype through `sshfs/acola`** (task 1.4). The client was an older Intel Mac and the build
host the development host, a Linux VM (Ubuntu 26.04, x86-64, 16 vCPUs, kernel 7.0), with
toolchains in the user's home (Rust 1.100.1, Go 1.27.4), on 2026-12-05. Nothing was set up for
tests beyond what builds need.

- [v] `cargo test --workspace` in acola's workspace, with `target` as an output directory: 11 test binaries,
  153 passed, 0 failed, exit code 0, the same as the same command run directly on the host from
  an unpacked copy of the tree. Times are rough, since the development host is not for timed
  runs. It took 148 s cold (crates downloaded and the workspace built in the output directory) against 117 s
  directly on the host. Warm, with nothing to compile, it took 140 s
  against 98 s, so the prototype added about 30–40 s (31 s cold, 42 s warm). One suite alone
  takes about 103 s in both, waiting on its own timers. Where the added time goes (Cargo's
  freshness checks, the tests' reads over sshfs) is not measured.
- [v] `go test -count=1 -v -coverprofile=cover.out ./...` in a module of two packages (one test
  reads `testdata/`, one writes to `t.TempDir()`): 5 tests passed, exit code 0, and `cover.out`
  was in the local tree afterwards, with module paths only. Run directly on the host, the same
  command gave the same results and a byte-identical `cover.out`. The tests reported
  `GOOS=linux GOARCH=amd64`, the host's own target, with nothing set.
- [v] With one test changed to fail, `go test ./...` through acola printed the failure and
  `FAIL`, and acola exited 1, as `go test` does.
- [v] A crate whose `.cargo/config.toml` sets `build.target = "aarch64-apple-darwin"`, through
  acola: `cargo test` fails to compile (E0463: no `std` for that target) and acola exits 101.
  `acola HOST -- env CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu cargo test` builds into
  `target/x86_64-unknown-linux-gnu/` and passes, with exit code 0.
- [v] Directly on the host, the same pinned crate gave the same results, and
  `cargo test --target x86_64-unknown-linux-gnu` matched the variable. So the variable beats the
  config file. No qemu-user handler was registered in `binfmt_misc`.
- Breaks and gaps:
  - The prototype sends the build's stdout to stderr (native-protocol D21), so a test runner's
    stdout, such as `go test -json`, does not reach acola's stdout there. The native version
    keeps the streams apart.
  - Without `target` as an output directory, `target/` would be written back to the client over
    the link. A test stage needs the Cargo preset's output directory as much as a build does.

### T12. `cargo acola` and crates.io

Rust users look for remote builds on crates.io (cargo-remote, cargo-offload, cargo-tess, all of
which copy the tree first) and install with `cargo install`. acola is on neither crates.io nor
lib.rs.

- `cargo-acola` is a crate in the workspace whose binary Cargo runs as `cargo acola <args>`. It
  does what `acola <host> -- cargo <args>` does in the current directory and exits with its code:
  it links the `acola` crate's client as a library and runs it in-process, so it needs no `acola`
  binary and cannot meet one of another version. The host comes from `--host HOST` (before the
  cargo arguments), else `host` in the tree's `.acola` (T3); with neither it fails before
  connecting and names both. `ACOLA_HOST` is the shims' switch (T2) and does not apply: the
  subcommand itself is the switch.
  [v] (task 3.6, 2026-12-06: from the Intel Mac client with only `cargo-acola` installed, to a
  Linux build host: `cargo acola build --release` with `host` in `.acola` left the Linux binary
  in the local `target/release/`; with no host it exited 255 naming the ways to set one; `--host`
  worked, and cargo's exit code came back. The smoke workspace's checks through
  `cargo acola`: cold build, `target/` stays remote, the incremental build compiles only the
  edited crate. smoke.sh's other checks run `make`, `go` and `sh`, which `cargo acola` cannot;
  smoke.sh itself passed with this change's client and agent.)
- It has no logic of its own beyond that: presets, output directories and pull rules are the
  `acola` client's (T3), so `cargo acola build` and `acola HOST -- cargo build` do the same.
- Unlike the `cargo` shim (T2), it needs no PATH change and no `ACOLA=1`: the subcommand itself
  is the switch.
- `cargo install` installs only the binaries of the package it names, never a dependency's, so
  `cargo install cargo-acola` gives `cargo-acola` only. `cargo acola --install [--host HOST]`
  does what `acola --install HOST` does (the host found as for a build), so a Rust user needs no
  `acola` binary at all; `acola` itself, for plain runs, is `cargo install acola`.
  [v] (task 3.10, 2026-12-06: from the Intel Mac client, `cargo acola --install --host HOST`
  copied the Linux agent beside it to a Linux host that had none, which then answered
  `acola-agent --version`.) Rejected: a second `acola` binary in `cargo-acola`,
  which collides with the `acola` package's own in the workspace's `target/` (Cargo warns, and
  rust-lang/cargo#6313 may make it an error), and finding `acola` beside `cargo-acola` or on PATH.
- Every workspace crate is published to crates.io at each release tag, in dependency order
  (`acola-proto`, `acola-link`, `acola-local`, `acola-tools`, `acola-remote`, `acola`,
  `cargo-acola`), at the workspace version; internal dependencies ask for exactly that version
  (`=X.Y.Z`, which `scripts/version.sh` checks). Publishing uses crates.io trusted publishing
  from the release workflow (no stored token) and runs after the GitHub release is drafted, so a
  failed publish leaves the binaries released. The job stays off until the repository variable
  `CRATES_IO_PUBLISH` is `true`. CI packages every crate on each push
  (`cargo package --workspace --no-verify`) and, on a tag, builds each from its package
  (`cargo publish --workspace --dry-run`), so the publish job does not verify again.
- crates.io configures trusted publishing only for a crate that exists, so the maintainer
  publishes the first version of each crate by hand with an API token, then adds the
  repository's release workflow as each crate's trusted publisher (docs/releasing.md).
- A client built by `cargo install` on macOS has no Linux agent beside it (`linux_agent` looks
  only beside the client and in `dist/`). For `acola --install HOST` such a client takes
  `acola_<version>_linux_<arch>.tar.gz` for the host's architecture from the GitHub release of
  its own version (curl, HTTPS only), checks it against that release's `SHA256SUMS`, unpacks its
  `acola` with tar, and keeps it as `~/.acola/agents/<version>/acola-linux-<arch>`. A draft
  release serves no files, so this works once the release is published. A client of an
  unreleased version (a local build) still needs `--install HOST FILE` or a binary beside it, as
  now. A run installs nothing (D5): the agent is installed with `acola --install HOST` first.
  [v] (task 3.7, 2026-12-06: from the Intel Mac client, a client with no agent beside it took
  the x86_64 agent from release v26.12.0-rc0, checked it and installed it; the second install
  came from the cache.)
- Rejected: `cargo acola` as an alias in each project's `.cargo/config.toml`. It needs a change
  to every project (T1's goal) and is not listed on crates.io.
- [v] (crates.io API, 2026-12-06): `cargo-acola`, `acola`, `acola-proto`, `acola-link`,
  `acola-local`, `acola-remote` and `acola-tools` are free.
- [v] (task 3.7, 2026-12-06): every crate packages and builds with
  `cargo publish --workspace --dry-run` (cargo 1.100, Linux), and `acola` and `cargo-acola`
  cross-build for x86_64 macOS, where `acola-remote` and fuser are not built. `aws-lc-rs` needs a
  C compiler on the installing machine, which docs/usage.md says.

## Risks / Trade-offs

- [A preset guesses wrong (an artifact kept on the host, or a huge directory sent back)] →
  `--explain` shows it, `.acola` overrides it, and statistics name the largest results.
- [Shims shadow local tools] → without `ACOLA_HOST` they run the local tool; `acola shims
  --remove` takes them out.
- [`same_path` builds a private root on Linux only] → elsewhere paths differ; the examples show
  path-mapping flags.
- [Kernel builds on a 2-CPU host are slow] → the gates measure acola against a direct build on the
  same host, not absolute time.

## Migration Plan

- After native-protocol's M1: presets, shims, output directories, pull rules, checks and scans, unit tests,
  `init`, `--explain`, examples (groups 1–3). Task 1.4 needs only the prototype.
- After M4 and build-environments' image provider: large trees (group 4).

## Open Questions

- Should `acola shims` also cover `bazel` and `bazelisk`, whose own remote execution users may
  prefer?
