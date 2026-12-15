## ADDED Requirements

### Requirement: Unmodified builds of popular tools
Projects built with Cargo, Go, Make, CMake, Meson, Maven, Gradle, sbt, npm, yarn, pnpm, Bun, .NET,
Python build backends, Zig, SwiftPM or Mix SHALL build with
`acola HOST -- CMD`, where CMD is the project's usual command, without any change to the project.
The artifacts the user needs locally SHALL land in the local tree.

#### Scenario: Example projects
- **WHEN** each example project under `docs/examples/` builds with its usual command through
  acola against the build host
- **THEN** every build succeeds, and its artifacts (a binary, a jar, `dist/`) are in the local
  tree

### Requirement: Switch with one variable
With acola's shim directory first in PATH, a supported tool SHALL run on the host named by
`ACOLA_HOST` when that variable is set, and SHALL run the local tool of the same name when it is
not. A shim SHALL NOT call itself.

#### Scenario: Remote with the variable
- **WHEN** `ACOLA_HOST=buildhost cargo build --release` runs in a Cargo project
- **THEN** the build runs on the build host, and the release binary is in the local `target/release/`

#### Scenario: Local without it
- **WHEN** `cargo build` runs in the same shell without `ACOLA_HOST`
- **THEN** the local `cargo` runs, and no connection to a host is made

### Requirement: Cargo subcommand
`cargo acola <args>` SHALL run `cargo <args>` on the build host as `acola HOST -- cargo <args>`
does, with HOST from `--host`, else `host` in `.acola`, and SHALL fail before connecting, naming
both, when neither is set. `cargo acola --install` SHALL install the agent on that host as
`acola --install HOST` does. It SHALL need no `acola` binary, and acola and `cargo-acola` SHALL
be installable from crates.io with `cargo install`.

#### Scenario: Remote through the subcommand
- **WHEN** `cargo acola build --release` runs in a Cargo project whose `.acola` sets `host`
- **THEN** the build runs on that host, and the release binary is in the local `target/release/`

#### Scenario: No host
- **WHEN** `cargo acola build` runs with no `--host` and no `host` in `.acola`
- **THEN** it exits non-zero without connecting, and its message names both ways to set a host

#### Scenario: Agent installed through the subcommand
- **WHEN** `cargo acola --install --host HOST` runs on a client with only `cargo-acola` installed,
  against a Linux build host with no agent
- **THEN** the agent for the host's architecture is installed there, and `cargo acola build`
  after it runs on that host

#### Scenario: Installed from crates.io
- **WHEN** `cargo install cargo-acola` runs on a macOS client, `cargo acola --install --host HOST`
  then runs against a Linux build host that has no agent yet, and `cargo acola build` after it
- **THEN** the client takes the agent of its own version from the GitHub release, checks its
  checksum, installs it, and the build succeeds

### Requirement: Checks and scans offloaded
Linters, type checkers and security scanners (such as golangci-lint, govulncheck, clippy, tsc,
ESLint, mypy, clang-tidy, Trivy and Semgrep) SHALL run on the build host through the same switch as
builds, unchanged, and SHALL give the same output, exit code and report files as a local run, with
local paths in SARIF reports.

#### Scenario: Go checks
- **WHEN** `ACOLA_HOST=buildhost golangci-lint run ./...` and `ACOLA_HOST=buildhost govulncheck ./...`
  run in a Go project with one lint finding and one known vulnerable dependency
- **THEN** both report the finding with the local file paths and exit non-zero, as they would
  locally

#### Scenario: Scan report
- **WHEN** `ACOLA_HOST=buildhost trivy fs --format sarif -o trivy.sarif .` runs in a tree
- **THEN** `trivy.sarif` is in the local tree, its locations name local paths, and the local
  machine downloaded no vulnerability database

### Requirement: Unit tests on the build host
A supported tool's test stage (`cargo test`, `go test`, `pytest` and others, as each preset
names them) SHALL run on the build host through the same switch as builds. Output, exit code and
reports SHALL be those of the same command run directly on the build host, with local paths in
JUnit XML, lcov and Cobertura reports. Reports SHALL come back whatever the exit code, and
`acola --explain` SHALL name the test stage, its target and each report's place.

#### Scenario: Cargo tests on the build host
- **WHEN** `acola HOST -- cargo test --workspace` runs in a Cargo workspace with one failing test
- **THEN** the tests run on the build host, the failing test's output reaches the local
  terminal, and acola exits with `cargo test`'s exit code

#### Scenario: Reports come back
- **WHEN** `ACOLA_HOST=buildhost mvn test` runs in a Maven project of modules `a` and `b`, built
  in that order, where `b` has one failing test
- **THEN** the local `a/target/surefire-reports/` and `b/target/surefire-reports/` hold the
  reports of that run, their file paths name the local tree, and acola exits non-zero

#### Scenario: Coverage paths
- **WHEN** `acola HOST -- cargo llvm-cov --lcov --output-path lcov.info` runs in a Cargo project,
  and `acola HOST -- npm test` in a project whose Jest writes `coverage/cobertura-coverage.xml`
- **THEN** both files are in the local tree, the absolute `SF:` lines of `lcov.info` and the
  `<source>` entries of the Cobertura file name the local tree

#### Scenario: Test stage explained
- **WHEN** `acola --explain HOST -- dotnet test` runs in a .NET solution
- **THEN** it names `dotnet test` as the test stage, the target the tests will run for, and where
  each report will land

### Requirement: Target of remote tests
By default, acola SHALL set no target for a test stage, so the tests run for the build host's own
arch and OS. A pinned target the build host can run SHALL be kept. For a pinned target it cannot
run, acola SHALL build the tests for the build host's target and print one line saying so,
unless the project asks to keep the pinned target. A target given on the command line SHALL never
be overridden.

#### Scenario: No target set
- **WHEN** `cargo test` runs through acola in a workspace that sets no target
- **THEN** the test binaries are built for the build host's target and run there

#### Scenario: Target pinned to the client
- **WHEN** `cargo test` runs through acola on an x86-64 Linux build host in a workspace whose
  `.cargo/config.toml` sets `build.target = "aarch64-apple-darwin"`
- **THEN** the tests are built for `x86_64-unknown-linux-gnu` and run, and one line on stderr names
  both targets and says that tests only for macOS did not run

#### Scenario: Runnable pinned target
- **WHEN** a workspace sets `build.target = "i686-unknown-linux-gnu"` and `cargo test` runs
  through acola on an x86-64 Linux build host with the 32-bit loader, libraries and linker, and
  the i686 standard library
- **THEN** the tests are built for `i686-unknown-linux-gnu` and run, with no override line

#### Scenario: Target on the command line
- **WHEN** `acola HOST -- cargo test --target aarch64-apple-darwin` runs on an x86-64 Linux build
  host
- **THEN** acola does not override the target and handles the tests as tests that need the client

#### Scenario: Pinned target kept
- **WHEN** the workspace of "Target pinned to the client" sets `[test] target = "pinned"` in
  `.acola`
- **THEN** acola does not override the target and handles the tests as tests that need the client

### Requirement: Tests that need the client
When tests cannot run on the build host (declared, detected by the preset, or a kept or
explicit target the build host cannot run), acola SHALL print the reason. It SHALL then run the
command locally (the default), skip it and exit 0, or exit 78 without running it, as
`.acola` says. Locally, a command that would run no tests (CTest without a local build
directory) SHALL exit 78, and a missing tool 127.

#### Scenario: Declared client-only tests
- **WHEN** `acola HOST -- cargo test` runs in a project whose `.acola` has `[test] remote =
  false` and a `[test] reason`
- **THEN** acola prints the reason, runs `cargo test` with the local tool, and exits with its exit
  code

#### Scenario: Detected client-only tests
- **WHEN** `dotnet test` runs through acola on a Linux build host in a solution with a test
  project for `net8.0-windows`
- **THEN** acola prints that the project needs Windows and runs `dotnet test` with the local tool

#### Scenario: Skipped or failed with a message
- **WHEN** the project of "Declared client-only tests" sets `[test] fallback = "skip"`, or
  `"fail"`
- **THEN** acola prints the reason, runs nothing, and exits 0, or 78

### Requirement: Output directories and artifacts per tool
For each detected tool, acola SHALL keep the tool's bulky intermediate outputs on the host and
SHALL send back only its artifacts, as its preset defines. A project's `.acola` SHALL be able
to override every preset entry, and `acola --explain` SHALL show what applies.

#### Scenario: Cargo target directory
- **WHEN** a Cargo workspace builds in release mode through acola
- **THEN** `target/release/deps` and `target/release/build` stay on the host, and the workspace's
  binaries are in the local `target/release/`

### Requirement: Persistent output root
Each tree SHALL have one output root on the build host, given to the build as
`ACOLA_OUTPUT`, kept between sessions until the tree's host state expires.

#### Scenario: Out-of-tree output kept
- **WHEN** a build writes its objects under `$ACOLA_OUTPUT/obj`, and the same build runs again
  with no changes
- **THEN** the second run finds the objects up to date, and nothing of the output root is sent to the client

### Requirement: Output store
The output root SHALL be stored on disk, encrypted on disk with a key derived from the tree key
and loaded only while a session of the tree runs, or in tmpfs, as `output_store` says. When the
encrypted store cannot be set up, acola SHALL say so and use `output_store_fallback`.

#### Scenario: Encrypted output at rest
- **WHEN** a Cargo build with `output_store = "encrypted"` ends on a host whose file system
  supports fscrypt
- **THEN** the output root's file names and contents are unreadable on the host until the next
  session of that tree starts

#### Scenario: tmpfs output
- **WHEN** a session with `output_store = "tmpfs"` ends
- **THEN** nothing of its output root remains on the host

### Requirement: Local paths in compilation databases
A `compile_commands.json` that comes back SHALL name files by their local paths. On Linux hosts,
`same_path = true` SHALL run the build with the tree at the same absolute path as on the local
machine.

#### Scenario: clangd after a remote CMake build
- **WHEN** a CMake project configured with `CMAKE_EXPORT_COMPILE_COMMANDS=ON` builds through
  acola
- **THEN** every `file` and `directory` entry of the local `compile_commands.json` names a path
  under the local tree root

### Requirement: Linux kernel builds
A Linux kernel tree SHALL build through acola with `make`, with its output directory in the
tree's output root, and its images SHALL match a build of the same commit and configuration
made directly on the host.

#### Scenario: Kernel image
- **WHEN** `make defconfig bzImage install INSTALL_PATH=dist` runs through acola in a Linux kernel
  tree on a case-sensitive volume, with `KBUILD_BUILD_TIMESTAMP`, `KBUILD_BUILD_USER` and
  `KBUILD_BUILD_HOST` fixed
- **THEN** the image installed in the local `dist/` is byte-identical to one built directly on the host from the same
  commit and settings

#### Scenario: Case-insensitive volume
- **WHEN** a build starts in a Linux kernel tree on a case-insensitive volume
- **THEN** acola exits before the build, naming the volume and how to make a case-sensitive one

### Requirement: FreeBSD builds
A FreeBSD source tree SHALL build its kernel and userland through acola: natively on a FreeBSD
host, and on a Linux host through FreeBSD's `tools/build/make.py`, with the object tree under the
output root and installs only into a staging root.

#### Scenario: Kernel from a Linux host
- **WHEN** `tools/build/make.py TARGET=amd64 TARGET_ARCH=amd64 buildkernel installkernel
  DESTDIR=dist -DNO_ROOT` runs through acola against the build host in a FreeBSD source tree
- **THEN** the build succeeds, and the local `dist/boot/kernel/kernel` is a FreeBSD amd64 kernel

### Requirement: Easy start
`acola init` SHALL write a `.acola` for the detected tools with every entry explained, and
the project SHALL build with no further setup when the host has the tools.

#### Scenario: New project
- **WHEN** `acola init` runs in a Maven project and the user sets the host
- **THEN** `acola -- mvn package` builds it, and the jar is in the local `target/`
