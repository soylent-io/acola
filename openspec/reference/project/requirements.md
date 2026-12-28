# acola — project requirements

What acola must do in every change and mode, and why it exists next to existing tools. It is not
a spec: each requirement is stated in the spec its row names, in the change that adds it, and in
`openspec/specs/` once that change is archived. Decisions are in the changes' `design.md`; the
project-wide ones are project-requirements P1–P6.

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Purpose

acola runs a build on a remote Unix host with FUSE (Linux first) against a source tree on the local machine. The tree
is not copied to the host's disk: the build sees it through a filesystem served over the
connection, and its outputs come back into the local tree. Only the build sees the tree;
temporary files and output directories such as `node_modules` stay on the host.

Users: developers whose machine is slower than a build host, older machines like a 2020 Intel
MacBook included, and teams that share build hosts.

## Requirements

| # | Requirement | Spec | Covered by |
|---|---|---|---|
| R1 | The whole build runs on a Unix build host with FUSE against the local tree; outputs land in the local tree | remote-build | native-protocol |
| R2 | No copy of the local tree at rest on build hosts (a commit the host fetches itself, R24, stays there) | security-baseline, remote-tree-view | native-protocol, persistent-mode |
| R3 | Only the build sees the tree (on other hosts than Linux: only the build's user); no root in one-shot and persistent modes | security-baseline, remote-build | native-protocol |
| R4 | Clients: macOS (Apple Silicon, Intel), Linux and Windows 10/11 (x86-64, arm64); build hosts: Unix with FUSE, Linux (x86-64, arm64) first, then FreeBSD and macOS, with no Linux-only feature required | platform-support, windows-client | native-protocol, windows-client, project-requirements task 1.5 |
| R5 | Older machines are supported and never slower than the prototype; gates run in the environment at hand (now an older Intel Mac client against a Linux build host over a WAN link), and each further environment repeats them later without blocking | platform-support | native-protocol tasks 5.9 and 11.x, project-requirements task 1.4 |
| R6 | ssh first, with the user's own ssh configuration; the cheapest cipher by default | tree-transport | native-protocol |
| R7 | The build starts at once, demand goes first, parallel builds scale, results are local before exit | remote-build, tree-transport, remote-tree-view, result-writeback | native-protocol |
| R8 | Modes: one-shot (default), persistent, server, cluster | operating-modes | persistent-mode, server-mode, cluster-mode |
| R9 | Same results in every mode and over every transport | operating-modes | project-requirements task 1.1 |
| R10 | Encrypted and authenticated by default; trusted mode explicit; private keys never leave their machine | security-baseline | every change, project-requirements task 1.2 |
| R11 | Clients of one server isolated from each other; one user per server | security-baseline | server-mode |
| R12 | Client statistics; Prometheus metrics for long-running components; no file names in metrics | observability | native-protocol D15, server-mode, cluster-mode, project-requirements task 1.3 |
| R13 | Direct sockets without ssh: acola's listener on the build host, keys added once on both sides | tree-transport | native-protocol (M5) |
| R14 | The build's stdout and stderr reach the user as separate streams, complete before the exit code; Ctrl-C reaches the build | remote-build | native-protocol |
| R15 | Local changes are detected on every client platform: the platform's change journal where it can be read, a bulk check where not; never stale | platform-support, remote-metadata-cache | native-protocol (D22), windows-client |
| R16 | A tree is identified by a local id, not its path; its host state (mount path, persistent output directories, caches, kept outputs) survives between sessions, so incremental builds stay incremental; where the host allows, the build sees the tree at the client's own path, so absolute paths in outputs are valid on the client | remote-build, result-writeback, build-tool-integration, same-path-build | native-protocol (D24, D25), tool-integration (T4), same-path |
| R17 | Cargo, Go, Make, CMake, Maven, Gradle, npm, Bun, .NET and Python projects build without changes (then Meson, Zig, SwiftPM, sbt and Mix), and one variable (`ACOLA_HOST` with acola's shims on PATH) switches between local and remote builds, as `CC=distcc` does | build-tool-integration | tool-integration |
| R18 | Large trees build: the Linux kernel, FreeBSD's userland and kernel (natively, or cross-built from Linux) | build-tool-integration | tool-integration |
| R19 | Build environments set up easily, without root, as the agent's user: OS packages in a unified environment, toolchains, cross-compilation for the supported tools, with examples that work as written | build-environments | build-environments |
| R20 | Linters, type checkers and security scanners (golangci-lint, govulncheck, clippy, tsc, ESLint, Trivy, Semgrep and others) offload as transparently as builds, with examples | build-tool-integration | tool-integration (T9) |
| R21 | Any way into a host: a custom ssh command, a connect command (`virtctl ssh`, `kubectl exec`), and direct sessions through forwarded ports | tree-transport | native-protocol (D26) |
| R22 | Unit tests run on the build host as builds do (Cargo, Go, Maven, Gradle, npm, Bun, Python, .NET, CTest, SwiftPM, Make), with output, exit code and reports as the same command gives directly on the host (local paths in reports), for the host's own arch by default; tests that need the client run locally, are skipped or fail, with a message | build-tool-integration | tool-integration (T11) |
| R23 | Wire compatibility both ways, a hard requirement: an older client works with a newer agent, and a newer client with an older agent, for every pair of releases within the support window (12 months, and at least the two previous protocol versions); the same holds between every acola component in every mode | tree-transport, operating-modes | native-protocol (D5), project-requirements P8, each mode's change |
| R24 | A repository's commit, private ones included, builds without a local clone: the build host fetches it, and the credential for it never rests there | git-source | git-source |
| R25 | (Work in progress, not decided) A running build survives a lost connection and a sleeping client machine while its `acola` still runs, with the same results | session-resume | reconnect, persistent-mode (daemon) |

Where the rest is:

- Hardware profiles and where gates run: project-requirements P1 and the platform-support spec.
- Host platforms: native-protocol D23 (remote platform layer), server-mode D7 (server
  backends).
- Builds as they are, environments and cross builds: project-requirements P7.
- Modes and roadmap: project-requirements P2; the order of work: `execution-plan.md`.
- Transports and access, the security model, observability: project-requirements P3–P5.
- Compatibility across releases: project-requirements P8, native-protocol D5.
- Non-goals: project-requirements P6.

## Existing projects

None of these does what acola does: run the whole build on a remote host's own toolchain,
against the local tree, without copying it, in a private namespace, from macOS, Linux or Windows, without root.
Each gives up at least one of these. The table merges the research done for this project on
2026-12-04 [v] (sources below).

| Project | What runs remotely | How the remote gets the source | Scope | Transport, auth | Gap against acola |
|---|---|---|---|---|---|
| distcc, icecream (icecc) | single compile steps | preprocessed source, per job | C, C++ | own TCP protocol, no encryption or auth; icecream adds a LAN scheduler | build tool, preprocessing and linking stay local; a Linux cross toolchain is needed on a Mac |
| sccache-dist | compile steps on cache misses | inputs and toolchain uploaded per job | Rust, C, C++ | HTTP, token or JWT auth; scheduler and build servers | build scripts, proc macros and linking stay local; one job per crate |
| Bazel or Buck remote execution (BuildBuddy, Buildbarn, EngFlow) | build actions | inputs uploaded to a content-addressed store | any language, Bazel or Buck only | gRPC (REAPI) with TLS; multi-tenant services | needs Bazel or Buck; inputs are copied |
| IncrediBuild (commercial) | build tasks in a virtualized copy of the initiator's environment | file reads routed back to the initiator, compressed and cached | mainly C++, Visual Studio | own agents | task level, not the whole build; commercial |
| outrun | the whole command, with the local binaries | FUSE on the remote forwards each operation to the local machine; chroot | any | over ssh | Linux to Linux on one architecture; root or sudo on the remote; no Mac |
| sshocker, Lima reverse-sshfs, rsshfs | nothing: a mount only | reverse sshfs, as in acola's prototype | any | ssh | the mount is visible to the whole host; no namespace, output directories or cleanup |
| mainframer, Mirakle | the whole build | rsync there, results rsynced back | any (Mirakle: Gradle) | ssh | copies the tree; the sync grows with the tree |
| Mutagen | nothing: sync only | continuous two-way sync | any | ssh or its agent | a full copy at rest on the remote |
| Remote Docker builders (Depot, Earthly, `docker context`) | container builds | the build context, uploaded | Dockerfile builds | TLS, API keys | copies the context |
| Nix remote builders | derivations | inputs copied into the remote Nix store | any, with Nix | ssh | needs Nix; copies inputs |
| VS Code Remote-SSH, DevPod, Codespaces, Coder | everything | the source lives on the remote | any | ssh, tunnels | the source must live remotely |
| Gradle remote build cache | nothing | none: earlier outputs are reused | Gradle | HTTP | a cache, not remote execution |

Analysis:

- acola's place: the whole build, any toolchain, the tree read on demand and never stored. The
  prototype already works; its cost is latency (133 ms per lookup of a new name over a 121 ms WAN link [v]
  native-protocol design.md Context), which `native-protocol` removes with whole-directory replies,
  caching and prediction.
- Closest ideas:
  - IncrediBuild routes file reads back to the initiator and caches them. That is acola's model
    at task level, and a commercial product built on it shows the approach carries real builds.
  - outrun is the closest open design (FUSE forwarding to the local machine), but it runs the
    local binaries, so it needs Linux on both ends, one architecture and root.
- Copying tools (mainframer, Mutagen) win when the tree is small and rarely changes. acola wins
  when the tree is large, the build reads part of it, or the source must not be stored remotely.
- Compile-step distributors (distcc, icecream, sccache-dist) are complementary: a build running
  under acola can use them on the build host's side. acola does not split builds
  (project-requirements P6).
- What acola takes from them:
  - icecream's scheduler (least busy node) and sccache-dist's scheduler with signed tokens: the
    coordinator and tickets of `cluster-mode`.
  - DMUCS's host server for distcc (hosts report CPUs and load, clients get a host by remaining
    capacity): `cluster-mode`'s capacity-based selection.
  - Bazel remote execution's content addressing: content ids in persistent mode's RAM store, so a
    reverted or copied file is not sent again.
  - Mutagen's long-running daemon with file watching: persistent mode's local daemon and push on
    save.
  - sshocker and Lima: the prototype's reverse-sshfs transport, now replaced.

Sources: [distcc](https://github.com/distcc/distcc),
[icecream](https://github.com/icecc/icecream), [DMUCS](https://dmucs.sourceforge.net), [sccache](https://github.com/mozilla/sccache),
[Bazel remote execution](https://bazel.build/remote/rbe), [BuildBuddy](https://www.buildbuddy.io),
[Buildbarn](https://github.com/buildbarn), [EngFlow](https://www.engflow.com),
[IncrediBuild process virtualization](https://incredibuild.atlassian.net/wiki/x/EoAjK),
[outrun](https://github.com/Overv/outrun), [sshocker](https://github.com/lima-vm/sshocker),
[Lima mounts](https://lima-vm.io/docs/config/mount/), [rsshfs](https://github.com/rom1v/rsshfs),
[mainframer](https://github.com/buildfoundation/mainframer),
[Mirakle](https://github.com/Adambl4/mirakle), [Mutagen](https://mutagen.io),
[Depot](https://depot.dev), [Earthly](https://earthly.dev),
[VS Code Remote-SSH](https://code.visualstudio.com/docs/remote/ssh), [DevPod](https://devpod.sh),
[Coder](https://coder.com).
