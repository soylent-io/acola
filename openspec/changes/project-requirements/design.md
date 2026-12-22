# Design: project requirements

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Context

acola runs a build on a remote Unix host with FUSE (Linux first) against a source tree on the local machine. The tree is
not copied to the host's disk: the build sees it through a filesystem served over the connection,
and its outputs come back into the local tree. The prototype (`sshfs/`) does this with
`sftp-server` and `sshfs`; `native-protocol` replaces both with a Rust implementation and its own
protocol.

Users: developers whose machine is slower than a build host, and teams that share build hosts.

## Requirements overview, existing projects, execution plan

These span every change, so they live in `openspec/reference/project/`, outside this change:

- `requirements.md`: the project requirements R1–R23 with the specs that state them, and the
  comparison of acola with existing projects and products, with what acola takes from them.
- `execution-plan.md`: the order of work across all changes, with gates.

## Decisions

### P1. Hardware profiles

- Modern: Apple Silicon Macs and modern Intel machines. Their numbers set the class defaults
  when such machines are available.
- Older: machines like a 2020 Intel MacBook (Core i5-1038NG7: AES-NI, VAES,
  AVX-512 [v] `sysctl machdep.cpu`, 2026-12-04) whose ssh uses LibreSSL 3.3.6. They are supported:
  every feature works, and on the corpus acola is never slower there than `sshfs/acola`.
- An older machine is where remote builds help most, so it cannot be an afterthought.
- Gates run in the environment at hand: now an older Intel Mac client against a Linux build host
  over a WAN link and ssh. Each other environment (modern machines, other clients and hosts, a
  LAN host, a many-core host)
  repeats them in a later-environment task, which blocks no milestone (execution plan).
- Client operating systems: macOS, Linux and Windows. Build hosts: Unix with FUSE, Linux first,
  then FreeBSD and macOS (native-protocol D23). The local side
  keeps what is platform-specific behind one layer (native-protocol D22); Windows' own parts are
  change windows-client.
- Defaults that depend on the machine (cipher order, codec, thread counts) come from measurements
  of each class or from the running session, never from one machine (native-protocol D6, D20).

### P2. Operating modes and roadmap

| Mode | Local side | Remote side | Connection | Change |
|---|---|---|---|---|
| One-shot (default) | `acola` per build | an agent per session | ssh, or a direct socket to acola's listener, per build | native-protocol |
| Persistent | a daemon; `acola CMD` talks to it | a long-lived session per tree and host | persistent ssh connection, ssh port forwarding, or a direct socket | persistent-mode |
| Server | client or daemon | `acola-server`, serving several clients of one user | ssh bridge, ssh port forwarding, or direct TLS | server-mode |
| Cluster | client or daemon; `acola-coordinator` picks the server | servers of a fleet, registered by key | as for a server | cluster-mode |

Order: native-protocol (M1–M6), persistent-mode, server-mode, cluster-mode, step by step
in `openspec/reference/project/execution-plan.md`. Each mode reuses the protocol and the session
code of the one before; the coordinator is never on the data path. Beside the modes, after
native-protocol's M1: tool-integration (unmodified builds of popular tools, a one-variable switch,
kernel and FreeBSD builds), build-environments (environments, OS packages and cross toolchains
without root) and windows-client.

### P7. Builds as they are

- Most projects of the common tools (Cargo, Go, Make, CMake, Maven, Gradle, npm, Bun) build with no
  change: `acola HOST -- CMD`, or their usual command with `ACOLA_HOST` set and acola's shims on
  PATH (tool-integration T1, T2).
- The tools come from the host or from a declared build environment, installed without root as
  the agent's user (build-environments E1–E4); cross builds for every supported tool are part of
  it, with examples (E5, E8).
- Large trees are in scope: the Linux kernel, FreeBSD's userland and kernel (tool-integration T6).

### P8. Compatibility across releases

- A hard requirement (R23): acola's components are installed at different times, so every
  protocol between them works both ways across releases: an older client with a newer agent, and
  a newer client with an older agent; in later modes also the daemon, a server and the
  coordinator with clients and with each other.
- Support window: a release accepts the protocol versions of every release from the 12 months
  before it, and at least the two versions before its own. Unbounded support is impossible; a
  version outside the window ends with an error naming both releases and the side to update.
- How: native-protocol D5. Peers negotiate the lower version and the common capabilities, fixed
  fields never change, new fields are tagged and skipped when unknown, and what a peer cannot
  skip is sent only once agreed. Each mode's change adds its messages under these rules.

### P3. Transports and access

- ssh first: the user's own ssh configuration (keys, agent, ProxyJump, Keychain) applies, and
  hosts that accept only ssh work in every mode.
- Ways in, by mode: ssh stdio; a persistent ssh connection with reattach; ssh forwarding of a
  server's Unix socket; direct TCP with TLS; plain TCP in trusted mode; QUIC if measurements call
  for it (native-protocol task 9.4).
- Direct sockets use no ssh at all: the build host runs acola's listener (the agent, or a
  server), and both ends check keys added once, "gen key, add by key" (native-protocol D17).
- ssh stays the default everywhere; the others are per-host options.
- The command, the build's stdout and stderr, and Ctrl-C travel in the protocol on every transport
  (native-protocol D21), so a socket needs no second channel.

### P4. Security model

- At rest: tree content lives on build hosts only in RAM, in output directories and in staged
  outputs. The metadata cache and the kept outputs (native-protocol D25) are encrypted with a key
  only the client holds; content the host did not write is never kept. RAM can reach disk
  through swap, so hosts should have encrypted swap, swap in RAM (zram) or none. The agent reads
  `/proc/swaps` and `/sys/block/*/dm/uuid` (a `CRYPT-` prefix means dm-crypt), and acola warns
  once per host about other swap ([?] the swap of the Linux build hosts at hand, task 1.2). Output directories can be encrypted at rest
  with a key from the client, or kept in tmpfs (tool-integration T10).
- The host's root: trusted. Root can read a running build's memory, files and keys, whatever the
  store. Builds that must be hidden from the host's operator need a confidential VM (AMD SEV-SNP,
  Intel TDX) as the build host, with remote attestation checked by the client before the tree is
  served: a later option, not planned in any change yet.
- Authentication: ssh with the user's keys; for direct sockets, servers and cluster components,
  Ed25519 keys made on each machine and added to the other side by public key;
  coordinator-signed tickets in cluster mode.
- Isolation: on Linux, namespaces per session; on other hosts, the build's own uid and a mount
  that only that uid can enter. On a server, namespaces per session keep its clients apart (server-mode D2, D7).
- Least privilege: no root in any mode on the build host; a server runs under the user's own
  account.
- Trusted (unencrypted) mode only by explicit choice, per run or per host.

### P5. Observability

- Client: `--stats` (native-protocol D15).
- Long-running components: Prometheus text format over HTTP, on localhost by default, with
  `/healthz` and `/readyz` on servers and the coordinator. The local daemon serves metrics when
  configured.
- No paths, file names, command lines or environment values in metrics; client labels can be
  turned off; the number of series does not grow with files, builds or sessions.

### P6. Non-goals

- Windows build hosts, and build hosts without FUSE. Windows is a client platform (change
  windows-client).
- Splitting one build across machines: compile-step distributors can run inside a remote build.
- Tree content on build-host disks beyond output directories and staging; caches shared across clients.
  Exception (2026-12-22): a commit the build host fetches itself (change git-source), which never
  was on the client.
- Compiler wrappers or build-tool plugins.

## Risks / Trade-offs

- [Four modes are a lot of code] → each mode is its own change after native-protocol and reuses
  its session code; one-shot stays the default.
- [Older machines held back by their crypto library] → per-class defaults (native-protocol D20);
  on a LAN, direct sockets use acola's own crypto (aws-lc-rs).
- [A server holds several clients' trees] → namespaces per session, caches encrypted with client
  keys, no sharing across clients, short-lived tickets. Several users use separate servers under
  their own accounts.
- [Ubuntu 24.04 restricts unprivileged user namespaces through AppArmor by default
  (`kernel.apparmor_restrict_unprivileged_userns`) [?] task 1.5] → an administrator adds an
  AppArmor profile that allows `userns` for the agent; acola's error names the sysctl and the
  profile. Ubuntu 22.04 does not have the restriction [?] task 1.5.

## Open Questions

- Do the Linux build hosts at hand swap, and is their swap encrypted? (task 1.2)
