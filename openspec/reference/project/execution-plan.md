# acola — execution plan

The order of work across all changes. It is not a spec: what is built is in `openspec/specs/`, the
work in progress is its change in `openspec/changes/`, and progress is that change's `tasks.md`.

OpenSpec (1.14.3) has no plan that spans changes. A change's `tasks.md` orders the work inside that
change only, and `references:` in `config.yaml` names other OpenSpec repositories (stores) whose
specs are read, not documents. So the order lives here, in `openspec/reference/`, outside the changes.

## Rules

- A step starts when everything in its "Needs" column is done. No step needs a later one; single
  tasks or task groups may, and they alone wait for that step (S12's task 4.4 for S14; S11's task
  3.4 and group 4 for S12's tasks 4.1 and 2.2).
- Two kinds of check. The smoke suite (`tests/smoke/smoke.sh`: a small Rust workspace and the
  prototype's checks, under 2 minutes on a Linux build host) runs after every task that changes behaviour,
  and a step's check column is functional. Performance gates run the corpus (native-protocol D27),
  which takes from tens of minutes to hours; they run only when the user confirms, usually once a
  step's functions are done.
- A step ends when its check passes; steps that need it may start then. Its milestone is done
  when its performance gate has passed too. A failed check stops the steps that need it, not the
  others; a failed performance gate opens work in its step before the milestone is done.
- ssh comes first: when two steps could run, the one on the ssh path goes first.
- Gates run in the environment at hand: now an older Intel Mac client against a Linux build host
  over a WAN link and ssh, where acola must be faster than `sshfs/acola`; `openspec/config.yaml`
  maps these kinds to what is available. Each change has a "Later environments" group (modern
  machines, other systems and architectures, a fleet) that repeats its gates when those exist; it blocks no step (see "Later environments" below).
- Nothing is installed on a build host without asking the user. "From the user" lists what a step
  waits for; a step waiting on it never holds up the ssh path.
- A change's proposal names its steps here. A commit that changes a step changes its row too.
- No status column: progress is the change's `tasks.md`. Rows name their change; once a change is
  archived, its row names the archive.
- A change is archived when its last task is done, so the main specs state only what is built.
  native-protocol spans M1–M6 and is archived after its task 10.3. Open later-environment tasks
  of an archived change move to `open-tasks.md` next to this file. To get a milestone into the main
  specs sooner, split its requirements into a change of its own when the milestone starts.

## Milestones

| Milestone | What it brings | Steps | Done when |
|---|---|---|---|
| M1 | Native acola over ssh, demand only: wire format, link, local tree server, remote file system, command and output | S1–S5 | smoke suite passes natively; corpus faster than `sshfs/` (5.9, on confirmation) |
| M2 | Metadata cache and kept outputs: warm and incremental builds | S6 | 6.7 |
| M3 | Trace-driven push | S7 (7.1–7.3) | 7.3 |
| M4 | Changed-file, structure and reference predictors, metadata breadth, pattern push, push hints | S7 (7.4–7.14) | 7.5 |
| M5 | Sockets without ssh, trusted mode, LAN profile, forwarded ports | S8 | 8.1–8.6, 8.8 and 8.10–8.12 |
| M6 | Scale-out where measured, overlayfs and `LD_PRELOAD` decisions, QUIC decision | S9 | 9.1–9.11 |
| Native default | acola replaces the prototype; native-protocol archived | S10 | 10.3 |
| Tools | presets, shims, checks and scans, unit tests, kernel and FreeBSD builds | S11 | tool-integration 3.5, 4.2, 4.3, 4.5 |
| Environments | images, packages, toolchains, cross targets | S12 | build-environments 4.6 |
| Persistent mode | local daemon, long-lived remote sessions | S13 | persistent-mode 5.2 |
| Server mode | several isolated clients of one user on a host | S14 | server-mode 5.1–5.3 |
| Cluster mode | coordinator and fleet | S15 | cluster-mode 4.2 |
| Container hosts | Docker, Podman and Kubernetes builders started on demand | S16 | container-hosts 4.2 |
| Windows client | acola from Windows 11 | S17 | windows-client 3.1, 4.1 |

## Steps

| # | Step | Change, tasks | Needs | Check (functional) | Performance gate (on confirmation) | From the user |
|---|---|---|---|---|---|---|
| S0 | Prototype | `sshfs/` | — | its 14 smoke checks pass on a 2-CPU build host [v] | — | — |
| S1 | Groundwork: workspace and Linux build, FUSE checks, Nagle, FSEvents and `notify`, corpus, cipher costs, smoke suite | native-protocol 1.1–1.7 | — | the [?] facts of D3, D4, D10, D11, D14 and D20 checked; the smoke suite passes with `sshfs/acola` (1.7) | corpus chosen and its baseline table recorded (1.5) | approval of the corpus (1.5) |
| S2 | Wire format | native-protocol 2.1–2.7 | S1's task 1.1; 2.7 a later release | property tests; 10 minutes of fuzzing without a crash; compatibility tests both ways | — | — |
| S3 | Link: scheduler, compression, pacing, ssh launcher | native-protocol 3.1–3.6 | S2 | unit tests and the link simulator; 3.5's `bench-link` over a WAN link (minutes) | — | — |
| S4 | Local tree server, local platform layer, tree identity | native-protocol 4.1–4.5 | S2 | tests on case-insensitive APFS, on a case-sensitive volume and on a Linux build host; tree identity in tests (its scenarios end to end: 5.7) | — | — |
| S5 | Remote file system behind the remote platform layer (Linux); command, output and signals (M1) | native-protocol 5.1–5.9 | S3, S4 | the smoke suite with native acola (5.7) | 5.9: faster than `sshfs/` on every corpus project | — |
| S6 | Metadata cache and kept outputs (M2) | native-protocol 6.1–6.8 (6.8: change pull-files; its group 4 after overlay-mode) | S5; 6.8 only S5 | the smoke suite, run twice (the second warm) | 6.7 | — |
| S7 | Predictive push (M3, M4) | native-protocol 7.1–7.14 (7.8: archive 2026-12-06-metadata-breadth; 7.9: archive 2026-12-06-file-push; 7.10, 7.11: the rest of 7.9's gate; 7.12: archive 2026-12-28-push-hints; 7.13: archive 2026-12-08-push-uncapped; 7.14: archive 2026-12-14-store-size) | S6; 7.8 only S5; 7.9–7.13 only 7.8 | the smoke suite with push on; 7.1, 7.2, 7.4, 7.6, 7.7's tests | 7.3 (M3) and 7.5 | — |
| S8 | Sockets without ssh, trusted mode, LAN profile (M5) | native-protocol 8.1–8.12 | S5 | 8.1–8.6 and 8.8 over an ssh-forwarded port to a Linux build host; 8.10 and 8.12 over a LAN link to a build host with an open port and to a KubeVirt VM; the smoke suite over `tcp` | 8.11 (LAN) | — |
| S9 | Scale-out where gates call for it, overlayfs check, `LD_PRELOAD` fast path, QUIC decision (M6) | native-protocol 9.1–9.11 (9.1, 9.6, 9.9: archive 2026-12-28-fuse-dispatch; 9.2's io_uring: archive 2026-12-28-fuse-uring; 9.8's open and release: archive 2026-12-28-fuse-no-open; 9.3 over ssh: archive 2026-12-28-ssh-lanes; 9.5: change overlay-mode, whose groups 1–5 come first) | S5; 9.3 and 9.4 also S8; 9.7, 9.8, 9.10 and 9.11 also 9.6 | the smoke suite with each fast path on | 9.1–9.11's measurements on a 2-CPU and a many-core Linux build host, 9.10 and 9.11 on one with root | — |
| S10 | Integration: native by default, the future of `sshfs/` | native-protocol 10.1–10.3 | S7 | the smoke suite with native acola as the default | 10.3, then native-protocol is archived | — |
| S11 | Tool integration: presets, shims, `cargo acola` and crates.io, persistent output directories, output stores, checks and scans, unit tests, kernel and FreeBSD builds | tool-integration 1.1–4.5 | S5; 3.4 also S12's task 4.1; group 4 also S7 and S12's task 2.2 | every example builds through acola and its shim, and every test example runs its tests (3.5) | 3.5's timing of the corpus's checks; 4.2 and 4.3 for large trees | a Linux kernel and a FreeBSD src checkout on a case-sensitive local volume |
| S12 | Build environments: images, packages, toolchains, cross targets | build-environments 1.1–4.6 | S5; 4.4 also S14 | every cross example builds through acola (4.6) | — | — |
| S13 | Persistent mode | persistent-mode 1.1–5.2 | S7, S27; 4.3 also S8 | the smoke suite through the daemon | 5.2 | the JVM build tool and project (1.1) |
| S14 | Server mode: several isolated clients of one user (Linux backend) | server-mode 1.1–5.3 | S13; 3.2 also S8 | 5.1 (isolation), the smoke suite through the server | 5.2 and 5.3 (load) | lingering and cgroup delegation on the Linux build host, if task 1.1 finds them missing |
| S15 | Cluster mode | cluster-mode 1.1–4.2 | S14 | the smoke suite through the coordinator, on two servers on one Linux build host | 4.2 | — |
| S16 | Container hosts: Docker, Podman and Kubernetes builders on demand | container-hosts 1.1–4.2 | S5; 4.1 also S12's E1 | the smoke suite through each launcher (4.2) | — | a cluster and namespace for group 3, and whether its pods can get `/dev/fuse` |
| S17 | Windows client | windows-client 1.1–4.2 | S5; 4.1 also S13 | the smoke suite from Windows 11 | 3.1's corpus comparison, and 4.1 for persistent mode | a Windows 11 machine; until then the step waits, and blocks nothing |
| S18 | Build at the client's path (`same_path`, on by default on Linux hosts) | same-path 1.1–5.3 (archive 2026-12-15-same-path) | S5 | the smoke suite with the default (4.1); a SwiftPM package's resource bundles load in `swift test --skip-build` on a Mac client after a cross build (4.2) | — | — |
| S19 | FreeBSD build hosts | freebsd-host 1.1–3.4 (archive 2026-12-18-freebsd-host; native-protocol 11.3's and 11.5's FreeBSD half) | S5 | the smoke suite against a FreeBSD build host (3.1) | — | — |
| S20 | macOS build hosts: macFUSE, process groups and descendants, Linux-only features refused | macos-host 1.1–4.3 | S5, S19 | the smoke suite from a Mac client to a macOS build host (3.1) | — | macFUSE installed and its kernel extension allowed on the macOS build host |
| S21 | Output directories served by acola's file system on hosts without kernel mounts (macOS) | fuse-outputs 1.1–4.1 | S20 | the smoke suite from a Mac client to a macOS build host with kept-output checks (2.1) | 2.2's comparison on real hardware | a macOS build host on real hardware for 2.2 |
| S22 | Overlay mode on macOS build hosts as a union in acola's file system | macos-overlay 1.1–4.1, union-async 1.1–1.4, union-metacopy 1.1–3.1 | S21 | the smoke suite from a Mac client to a macOS build host with the overlay checks (2.1) | 2.3's comparison on real hardware | a macOS build host on real hardware for 2.3 |
| S23 | Delta copy-back: large outputs that replace a client file come back as an rsync delta | delta-copy-back 1.1–4.1 | S6 | the smoke suite with a delta check (2.4) | 3.1 (copy-back over a WAN link) | the decision after 1.1's measurement whether groups 2 and 3 are built |
| S24 | Separate flows: connections of each session's own, control apart from bulk data, large reads as bulk and paced | separate-flows 1.1–4.1 | S3; 2.3 also ssh-lanes | the smoke suite (2.4) | 3.1 (3 concurrent sessions and a large read over a WAN link) | — |
| S25 | Git source: a repository's commit built without a local clone, private repositories included | git-source 1.1–4.2 | S6 | the smoke suite with a public commit (2.9) | 3.1 (against a local clone over a WAN link) | — |
| S26 | Git index: git in a build finds unchanged files unchanged without reading them | git-index 1.1–5.1 (archive 2026-12-28-git-index) | S5 | the smoke suite with a `git status` check (4.1) | 4.2 (no-op builds over a WAN link) | the decision after 1.1's prototype if it misses its target |
| S27 | (Work in progress, not decided) A build survives a lost connection: the same client resumes it, without a daemon | reconnect 1.1–5.2 | S5; S24's groups 1 and 2 | the smoke suite with connections killed during builds (3.7, 4.3) | 5.2 (outages over a slow link) | — |
| S28 | (Work in progress, not decided) Host state of deleted source trees removed by itself | deleted-trees 1.1–3.3 | S5; 2.2 also overlay-mode's session marker | the smoke suite with a deleted-tree check (3.1) | — | — |
| X | Checks across modes, and the README | project-requirements 1.1–2.1 | at the gates below | below | 1.4 (older profile) | — |

Critical path: S1 → S2 → S3 → S5 → S6 → S7 (and S24 → S27) → S13 → S14 → S15. S4 runs beside S3.

## Running side by side

- After S1's task 1.1: tasks 1.2–1.7 are independent of each other; 1.4 and 1.6 need no build.
- After S2: S3 and S4.
- After S5: S6 and S7 are the ssh path and go first. S8 and S9's measurements (9.1, 9.2) need
  only S5, so they run beside S6 and S7 when there is room, or when the ssh path waits.
- S10's task 10.1 (`acola --install`) can be done any time after S5.
- S18 (same path) needs only S5 and runs beside the others when there is room; it touches the
  namespace script that overlay-mode (S9's 9.5) also changes, so the second of the two to land
  orders the script (same-path design.md P5).
- S11 (tools) and S12 (environments) need only S5 and run beside S6 and S7, after the ssh path's
  current step; S12's targets (4.1) come before S11's task 3.4, and its image provider (2.2)
  before S11's group 4.
- S17 (Windows) needs only S5. It runs beside S6 and S7 when there is room, and never ahead of
  the ssh path; its group 4 waits for S13.

## Later environments

Each change's last task group repeats its gates where we cannot run them now. They block no step;
a task here starts when its environment exists, which the user provides.

| Environment | Tasks |
|---|---|
| Apple Silicon Mac, modern Intel machine | native-protocol 11.1, 11.2; persistent-mode 6.1; reconnect 6.1; tool-integration 5.2, 5.3 |
| FreeBSD and macOS build hosts | native-protocol 11.3 (FreeBSD: change freebsd-host, S19; macOS: change macos-host, S20); freebsd-host 4.1, 4.2; macos-host 4.1–4.3; deleted-trees 4.1; persistent-mode 6.2; server-mode 6.1, 6.2; tool-integration 5.1; build-environments 5.2 |
| Linux arm64 client and build host | native-protocol 11.4; tool-integration 5.3; build-environments 5.1 |
| x86-64 Linux build host with qemu-user for arm64, registered by its administrator | tool-integration 5.3 |
| A fleet of three hosts | cluster-mode 5.1 |
| Windows 11 machine | windows-client (step S17) |
| All of the above, pair by pair | project-requirements 1.5 |

## Checks along the way

| Check | Runs at |
|---|---|
| project-requirements 1.4: older profile against `sshfs/acola` (corpus, on confirmation) | S5's performance gate, again at S7, S8 and S13 |
| project-requirements 1.1: same results in every mode and transport | S5 (the ssh baseline), S8, S13, S14, S15, S17 |
| project-requirements 1.2: no tree content at rest | S5, S6, S13, S14 |
| project-requirements 1.3: metrics | S13 (daemon), S14 (server), S15 (coordinator) |
| project-requirements 1.5: platform matrix | after S5 once its hosts exist, again at S10 and S17 |
| project-requirements 2.1: top-level README | S10, then updated with each mode |

## How a step runs

1. Read the step's tasks, the design decisions they name and the specs they verify. Check the
   [?] facts the step depends on first.
2. Implement in task order. `openspec instructions apply --change <change>` gives the agent the
   change's context. A task is ticked only when its verification has passed.
3. Record measurements in the change's `design.md` as [v], with how and when.
4. Run the step's check and the checks that fall on it. Ask the user before a performance gate
   or any corpus run; run it when confirmed, and record its table in `design.md`.
5. Run `openspec validate <change> --strict` before each commit that touches the change.
6. When a change's last task is done, `openspec archive <change>`, and name the archive in the
   step's row.
