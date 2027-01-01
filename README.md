# acola

Run a build on a faster remote machine against the source tree on your own machine, without
copying the tree there. The build sees your tree through a file system served over the
connection; its outputs come back into your tree before `acola` exits with the build's exit code.

```sh
cd my-project
acola buildhost -- make        # or cargo build, mvn package, npm run build, ./build.sh …
```

## Installation

Download a release, or install with cargo; then put the agent on each build host.

**A release** from [GitHub](https://github.com/soylent-io/acola/releases/latest), for Linux
(x86_64, aarch64), macOS (Intel, Apple silicon) and, experimental, Windows (x86_64, aarch64), and
the FreeBSD (x86_64) agent:

- macOS: `acola_<version>_macos_<arch>.zip`; Linux: `acola_<version>_linux_<arch>.tar.gz`. Unpack
  it and put `acola` on your PATH, keeping the `acola-linux-*` and `acola-freebsd-*` agents
  beside it.
- Windows 11, **experimental**: `acola_<version>_windows_<arch>.zip`.
  Unpack it and put its directory on your PATH. The client passes its tests on Windows, but no
  build from a real Windows machine has been checked yet: see
  [what is open](docs/usage.md#windows-experimental).
- Linux packages: `sudo apt install ./acola_<version>_linux_<arch>.deb` (Ubuntu 22.04+,
  Debian 12+), or `sudo dnf install ./acola_<version>_linux_<arch>.rpm` (Fedora 40+).
- `SHA256SUMS` lists every file's checksum: `sha256sum -c --ignore-missing SHA256SUMS`
  (`shasum -a 256` on macOS).

**With cargo**, from crates.io (needs a C compiler; on macOS the Xcode command line tools):

```sh
cargo install cargo-acola        # `cargo acola build`; `cargo install acola` adds acola itself
```

**The agent.** `acola --install buildhost`, or `cargo acola --install --host buildhost`, copies
the agent for the host's system and architecture to the host's `~/.acola/bin/`: `acola` itself on
a client of the same kind, else the agent beside it, else the one of its own version from the
GitHub release, checked against its `SHA256SUMS`. The host needs Linux with FUSE and
unprivileged user namespaces, or FreeBSD (amd64) with `fusefs` and `nullfs` loaded and
`vfs.usermount=1`; nothing else is installed there. More in [docs/usage.md](docs/usage.md#install).

## How it compares

Distributed compilers (distcc, icecream, sccache-dist) send compilation units one at a time, a
model that fits C and C++ but not Go, Java, C#, Rust and others, whose compilers work on whole
packages, modules or crates; remote-execution systems (Bazel, Buildbarn, BuildBuddy) need the
build declared in their terms; sync tools (mutagen, rsync) copy the tree to the host. acola runs
the whole, unchanged build on the host's toolchain against the live local tree. The full
comparison is in [openspec/reference/project/requirements.md](openspec/reference/project/requirements.md).

`sshfs/` is a naïve proof of concept: POSIX sh with `sftp-server` and `sshfs`, written
to show that an unchanged build can run against a tree served over ssh, and not meant for real
use. Its examples (C, Go, Rust, Java) build on a Linux host. See [sshfs/README.md](sshfs/README.md).

## Using acola

acola works out of the box: run any build through it as you would locally, and everything the
build writes into the tree comes back before `acola` exits. What comes back crosses the link,
though, so for builds with bulky intermediate output we recommend:

1. Keep intermediate files (objects, caches, dependencies) in their own directories and list them
   in `.acola` in the tree root. They stay on the build host's disk, kept for the next build,
   and are never sent back:

   ```toml
   # .acola
   pull_files = ["!target/", "!node_modules/", "!build/"]
   ```

2. Have the build copy its final artifacts into a separate directory, such as `dist/`, outside
   those directories. Only that comes back:

   ```sh
   acola buildhost -- sh -c 'cargo build --release && mkdir -p dist && cp target/release/app dist/'
   ```

More in [docs/usage.md](docs/usage.md#output-directories).

### With cargo-acola

`cargo acola ARGS` runs `cargo ARGS` on the build host, without the `acola` binary. The host comes
from `--host HOST`, given before the cargo arguments, else from `host` in the tree's `.acola`:

```sh
cargo acola --install --host buildhost   # once per host: the agent of the same version
cargo acola --host buildhost build --release
```

```toml
# .acola
host = "buildhost"
pull_files = ["!target/"]
```

With that `.acola`, `cargo acola build`, `cargo acola test` or `cargo acola clippy` need no
`--host`; `target/` stays on the host. More in [docs/usage.md](docs/usage.md#install).

### Building a commit without a clone

`acola --git REPO@REV HOST -- CMD` builds a repository's commit without a local clone, on a Linux
build host for now: the host fetches it itself, in one compressed transfer over its own link, and
only the results cross yours. `REPO` is `OWNER/REPO` on GitHub or an `https://` URL; `REV` is a
full commit hash, a branch or a tag (acola prints the hash a branch or tag names now).

```sh
acola --git antirez/kilo@master buildhost -- make   # results in ./kilo
acola --git https://github.com/antirez/kilo@0099562d0e79aea0c6deedfa1ee0ef4a3a8883b7 --out kilo-old --stats buildhost -- make
```

Results come back to `--out DIR`, by default a directory named after the repository; acola
refuses a directory with files that it did not make for the same repository. Files the build
creates or changes come back, except what the commit's `.acola` keeps on the host;
`--pull PATTERN` adds `pull_files` entries for repositories without one
(`--pull '!target/' --pull 'target/release/app'`). Building the next commit into the same
directory rewrites only the files that changed, so builds are incremental.

A private repository needs a credential only when its server refuses an anonymous fetch. acola
takes it from `credential_command` in `~/.config/acola/config.toml`, else from git's credential
helper, and sends it over the session to that server only; use a fine-grained, read-only token:

```toml
# ~/.config/acola/config.toml
[git."github.com"]
credential_command = "gh auth token"
```

The build host needs `git` (and `git-lfs` for commits that use it), no FUSE. Unlike a local tree,
the fetched source stays on the host's disk, readable by its account only: a cache per repository
in `~/.acola/git` and a checkout per results directory, removed by `acola --forget HOST` in that
directory or after 30 days unused. The credential is never written there. Linux build hosts for
now. More in [git-source](openspec/changes/git-source/proposal.md).

## Status

- **Design** ([DESIGN.md](docs/DESIGN.md)): how acola works as built: the agent's FUSE file system,
  the native protocol, and how results are copied back.
- **Specs and plan** ([openspec/](openspec/)): the design decisions, specs and tasks of each
  change, and the order of work across them in the
  [execution plan](openspec/reference/project/execution-plan.md).
- **File-system correctness** ([tests/fsx/FSX.md](tests/fsx/FSX.md)): pjdfstest, fsx,
  fsstress and a write-back scenario through native acola, with the issues found ranked by their
  effect on builds: two open (no fallocate, no FIFOs or sockets in the tree) and those fixed
  since.
- **Benchmarks** ([tests/bench/BENCHMARKS.md](tests/bench/BENCHMARKS.md); these figures are from the
  [32-CPU builder](tests/bench/BENCHMARKS-32cpu.md)): clean builds of a corpus of projects on the builder, locally, through the prototype and through native acola, from a LAN and a WAN client.
  Over the LAN, builds that keep their outputs on the host take 0–12% longer than local and are
  faster than the prototype on every row; over the WAN, native acola is 1.4 to 14.5 times faster
  than the prototype on the 8 rows run through both.

## Features

✅ marks what is done, ⏳ what is in progress, 🗓️ what is planned; in a group that is in progress,
each feature has its own mark.

⏳ **acola.fuse**: the file system on the build host, part of native-protocol
([design](openspec/changes/native-protocol/design.md); D-numbers are its decisions). On a LAN
acola costs little more than a local disk.

- ✅ **Few round trips** (D1, D10): whole directory listings and small files move in one reply,
  so open plus read of a small file costs at most one round trip, and the remote answers
  lookups of missing names itself.
- ✅ **Parallel requests** (D9): a parallel build's requests are in flight together.
- ✅ **Results in the background** (D13): writes complete on the host's disk, are sent back
  while the build runs (in the overlay mode, the default on Linux build hosts, only files are,
  and the rest at the build's end) and applied as they arrive, each new or replaced file whole or
  absent (a file with other hard links is rewritten in place). See [exit status](docs/usage.md#use) for
  what acola returns.
- ⏳ **Requests stay in the kernel** (D10, D28): long kernel cache timeouts for entries,
  attributes and negative lookups (done), invalidated on local change (M2), so a known file's
  system calls never reach acola.
- 🗓️ **Metadata cache** (D11, M2): listings and attributes kept on the host per tree, encrypted
  with a key only your machine holds, and validated from the local change journal in the first
  flight (FSEvents, USN journal, or a bulk check).
- 🗓️ **Kept outputs** (D25, M2): an incremental build reads last build's outputs from the host,
  not back over the link.
- 🗓️ **Scale-out and kernel paths** (M6): more lanes and threads where measurements show a
  gain; `LD_PRELOAD` and QUIC are measured before they are ruled out. overlayfs was measured
  and is the default write path on Linux build hosts (overlay mode).

⏳ **Native protocol** ([native-protocol](openspec/changes/native-protocol/proposal.md), M1–M6): a
build over a WAN link waits on the network as little as possible.

- ✅ **Fast start**: the build starts right after the handshake; nothing is copied first.
- ✅ **Commands as they are**: the command, stdout and stderr as separate streams, and Ctrl-C
  over every transport; output is complete before the exit code.
- ✅ **ssh** (D4, D20): your own ssh configuration, the cheapest cipher for your machine and a reused
  master connection; any way in through a custom ssh command or a connect command such as
  `virtctl ssh` or `kubectl exec`.
- ✅ **Observability**: `--stats` per build.
- ✅ **Priority classes** (D7): demand traffic always preempts pushes and uploads, in both
  directions; within a class the shortest job goes first, round-robin across files.
- ✅ **Pacing** (D8): bulk is paced at the bandwidth-delay product from the measured RTT and
  rate, so it fills the link without queueing ahead of demand.
- ✅ **Compression only where it pays** (D6): per frame, zstd on slow links and LZ4 on fast
  ones, only when it shortens delivery.
- ✅ **Metadata breadth** (D12, 7.8): from the build's start, every directory listing is pushed
  in the background, the working directory's first, so a first build waits for no listing. Over
  a WAN link Linux's config step takes half as long (209 s against 440 s); `breadth = false` in
  `.acola` or per host turns it off.
- ✅ **Pattern push** (D12, 7.9): `push_files` in `.acola` names files a build reads one after
  another, such as `**/Kconfig*`; the walk pushes their contents after their listings, and the
  build reads them from the build host's memory. Over a WAN link Linux's config step takes 11 s
  against 219 s with listings alone. There is no size cap: with `include/**` and
  `arch/**/include/**` too (69.7 MB), `defconfig` takes 136 s against 254 s. Pushes may fill
  the agent's whole content store, and a full store evicts unread pushes first; `store_size` per
  host sets the store (`"8G"`, default min(25% of RAM, 4 GiB)).
- ✅ **The client's path** (same-path): on a Linux build host the build sees the tree at the
  client's path, so paths in outputs are valid on the client; `same_path = false` in `.acola` or
  per host turns it off.
- ✅ **FreeBSD build hosts** (freebsd-host): amd64 hosts with fusefs, without root; builds of one
  tree take turns, and the client's path is off there. The overlay mode runs through unionfs,
  on hosts whose unionfs has the `rmdir` fix (freebsd-overlay).
- ⏳ **Incremental builds**: a tree keeps its mount path and persistent output directories (done),
  an encrypted metadata cache and its kept outputs (M2) on the host between sessions, identified
  by a local id, not its path.
- 🗓️ **Direct sockets** (M5): TLS sockets without ssh (keys added once on both sides), an
  explicit trusted mode, a LAN profile, and direct sessions through forwarded ports.
- 🗓️ **Predictive push** (D12, M3–M4): changed files first, then previous runs' access traces,
  references in the sources and directory structure, filling bandwidth the build does not use.

⏳ **Tool integration** ([tool-integration](openspec/changes/tool-integration/proposal.md))

- ⏳ **Builds as they are**: Cargo, Go, Make, CMake, Maven, Gradle, npm, Bun, .NET (C#, F#) and
  Python projects build without changes (the corpus in [tests/bench/BENCHMARKS.md](tests/bench/BENCHMARKS.md)); Meson, Zig,
  SwiftPM, sbt and Mix follow.
- ⏳ **Presets** keep bulky outputs (`target/`, `node_modules/`) on the host and bring artifacts back.
- ⏳ **Large trees**: the Linux kernel, FreeBSD's userland and kernel (on a FreeBSD host, or
  cross-built from Linux), with out-of-tree output directories on the host.
- 🗓️ **A switch like `CC=distcc`**: with acola's shims on PATH, `ACOLA_HOST=buildhost cargo build`
  builds remotely and plain `cargo build` locally.
- 🗓️ **Checks and scans**: linters, type checkers and security scanners (golangci-lint, govulncheck,
  clippy, tsc, ESLint, mypy, `dotnet format`, clang-tidy, Trivy, Semgrep) offload the same way,
  with their output, exit codes and reports unchanged; git hooks and CI scripts keep working.

🗓️ **Build environments** ([build-environments](openspec/changes/build-environments/proposal.md))

- 🗓️ **Declared environments**: a project declares its base image, OS packages, toolchains and
  cross targets in `.acola`; acola installs them on the host without root, as the agent's user,
  and reuses them.
- 🗓️ **Cross builds** for Rust, Go, C/C++, the kernel and FreeBSD, with examples.

🗓️ **Persistent mode** ([persistent-mode](openspec/changes/persistent-mode/proposal.md))

- A local daemon per user and long-lived remote sessions per tree: the mount, metadata, file
  contents in RAM and tool daemons (Gradle) stay between builds, until an idle limit.
- Changes are pushed on save; a barrier at each build's start makes sure the build sees them.
- Several terminals build in one tree at once; one connection per host carries all sessions.

🗓️ **Server mode** ([server-mode](openspec/changes/server-mode/proposal.md))

- `acola-server` under the user's own account, without root, serving several clients of that
  user (laptop, desktop, CI runners) at once.
- Each client isolated (namespaces, cgroups), with limits, a fair queue and drain for maintenance.
- Prometheus `/metrics`, `/healthz` and `/readyz`; `acola-server check` names missing
  prerequisites.

🗓️ **Cluster mode** ([cluster-mode](openspec/changes/cluster-mode/proposal.md))

- A coordinator keeps the fleet's registry and picks a server per session: constraints, affinity
  to a warm session, load, site. It is never on the data path.
- Servers and clients register by key over TLS 1.3, without a CA; clients use `@fleet` as the host.
- Capacity-based distribution, as DMUCS does for distcc: servers report usable CPUs, speed and
  load; the coordinator answers with the servers that have the most capacity left for the build.
- In persistent mode one client holds sessions on several servers, and the coordinator picks the
  one to use per build.
- Running builds go on when the coordinator is down.

🗓️ **Container hosts** ([container-hosts](openspec/changes/container-hosts/proposal.md))

- Builders on demand: a Docker or Podman container, or a Kubernetes pod, started from an image on
  the first build, reused while warm and removed when idle; work directories kept in volumes.

🧪 **Windows client**, experimental ([windows-client](openspec/changes/windows-client/proposal.md))

- A native client on Windows 10/11 (x86-64 and arm64), trees on NTFS and ReFS, Windows' own
  OpenSSH; Linux build hosts.

## Platforms

- Build hosts: Unix with FUSE. Linux (x86_64 and arm64), FreeBSD (amd64) and macOS with macFUSE
  (Intel and Apple silicon; [macos-host](openspec/changes/macos-host/proposal.md)). No root on the
  host for one-shot and persistent modes.

## Security

- Encrypted and authenticated by default (ssh, or TLS 1.3 against pinned keys).
- Source content is never written to the host's disk: it stays in RAM for the session. Only
  output directories, staged outputs and kept outputs (encrypted with a key only your machine
  holds) are on disk. The exception is a commit built with `--git`, which the host fetches
  itself and keeps, readable by its account only.
- A server keeps its clients apart (namespaces, cgroups and limits per client) and shares no
  tree data between them.

## Layout

| Path | What |
|---|---|
| `crates/` | the Cargo workspace's crates: `acola` (the binary), `cargo-acola` (`cargo acola`), `acola-proto`, `acola-link`, `acola-local`, `acola-remote`, `acola-tools` |
| `docs/` | [usage](docs/usage.md) (install, use, limits, tests), [design](docs/DESIGN.md) (how acola works), [releasing](docs/releasing.md) and the generated [protocol](docs/protocol.md) |
| `tests/smoke/` | the smoke suite: `smoke.sh` and its Cargo workspace |
| `tests/fsx/` | file-system correctness: [FSX.md](tests/fsx/FSX.md), the issues by severity, and the run reports |
| `tests/bench/` | the benchmark corpus and scripts; results in [BENCHMARKS.md](tests/bench/BENCHMARKS.md) |
| `docs/examples/` | example projects per build tool, also integration tests |
| `tests/checks/`, `tests/fuzz/`, `scripts/` | platform checks, the decoder fuzz target, build scripts |
| `sshfs/` | the naïve proof of concept ("the prototype"), its examples and smoke tests |
| `openspec/changes/` | the changes in progress: native-protocol, tool-integration, build-environments, persistent-mode, server-mode, cluster-mode, container-hosts, windows-client, project-requirements |
| `openspec/reference/project/` | the project requirements, the comparison and the execution plan |

## License

MIT, see [LICENSE](LICENSE).
