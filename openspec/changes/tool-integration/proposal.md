# Proposal: tool integration

## Why

acola runs any command, but a build is easy to move only if nothing in the project has to change
for it, and if switching between a local and a remote build is one setting, as `CC=distcc` is for
distcc. Popular tools also differ in where their outputs and caches go: Cargo's `target/` holds
gigabytes that should stay on the host, a Maven jar or a CMake executable has to come back. Large
source trees (the Linux kernel, FreeBSD's userland and kernel) add more: names that differ only in
case, out-of-tree output directories, and tens of thousands of files read per build.

## What Changes

- Builds with no change to the project for Rust/Cargo, Go, C/C++ with Make and CMake, Maven and
  npm (also yarn, pnpm, Bun and Gradle), .NET and Python; then Meson, Zig, SwiftPM, sbt and Mix:
  `acola HOST -- CMD`.
- A switch like `CC=distcc`: shims for `cargo`, `go`, `make`, `cmake`, `ninja`, `mvn`, `gradle`,
  `npm`, `bun`, `dotnet`, `uv` and friends on PATH; with `ACOLA_HOST` set they build remotely, without it they run the
  local tool.
- `cargo acola <args>`, a Cargo subcommand that runs the cargo command on the build host, and
  every crate published to crates.io, so `cargo install cargo-acola` installs acola.
- Presets per tool, detected from the tree: what stays on the host in output directories, which artifacts come
  back, which caches live in the host user's home.
- A persistent output root per tree on the host (`$ACOLA_OUTPUT`), for in-tree output
  directories and for out-of-tree outputs such as a kernel's `O=` directory or FreeBSD's
  `MAKEOBJDIRPREFIX`, with rules that pull chosen artifacts back (`pull_files`, change pull-files).
- Local paths in outputs that name files (`compile_commands.json`), and on Linux hosts an option to
  mount the tree at the same path as on the local machine.
- Large trees: the Linux kernel, FreeBSD's buildworld and buildkernel (on a FreeBSD host, or
  cross-built from a Linux host with FreeBSD's `tools/build/make.py`).
- Unit tests on the build host: each preset names its test stage (`cargo test`, `go test`,
  `mvn test`, `pytest`, `dotnet test`, `ctest` and others). Output, exit code and reports are
  those of the same command run directly on the host, with local paths in reports. By default no
  target is set, so tests run for the host's own arch. A pinned target the host cannot run is
  overridden with the host's target (unless the project keeps it), and acola says so. Tests that
  need the client run locally, are skipped, or fail, with a message.
- `acola init` writes a commented `.acola` from what it detects; `acola --explain` shows
  what applies to a build.
- Example projects for each tool, which are also the integration tests.

## Capabilities

### New Capabilities

- `build-tool-integration`: unmodified builds of popular tools, the shim switch, the Cargo subcommand, presets, the
  persistent output directories, artifact pulling, paths in outputs, unit tests on the build
  host, and large source trees.

### Modified Capabilities

None: the capabilities this builds on are not archived yet.

## Impact

- Code: presets, shims, `acola init` and `--explain` in the client; the output root, pull rules
  and the same-path mount in the agent.
- Users: nothing to change in projects; an optional `.acola`.
- Hosts: the tools themselves come from the host or from a build environment (change
  build-environments).
- Order: after native-protocol's M1, large trees after M4
  (`openspec/reference/project/execution-plan.md`, step S11).
