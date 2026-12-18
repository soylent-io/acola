# Proposal: FreeBSD build hosts

## Why

Build hosts run Linux only: the agent's modules compile only there, the client installs only a
Linux agent (`uname -sm` other than Linux is refused), and the remote platform layer (native-protocol
D23) has only its Linux column. D23 planned a FreeBSD column (`fusefs` with `vfs.usermount`, a
reaper in place of the PID namespace) and native-protocol task 11.3 waits for it, with 11.5 for
same-path there. A FreeBSD build host is also the natural place for FreeBSD's own builds
(tool-integration's FreeBSD presets build `src` today on a Linux host, cross).

## What Changes

- The agent runs on FreeBSD (amd64): FUSE through `fusefs`, mounted by the agent without
  privileges (`vfs.usermount=1`), served by the same file system code as on Linux.
- Every process of a build ends with it: the agent is a reaper (`procctl(PROC_REAP_ACQUIRE)`), the
  build is one subtree of it, signalled and killed through `PROC_REAP_GETPIDS` and
  `PROC_REAP_KILL`.
- The mounts are global on FreeBSD, so the agent unmounts them when the build ends and clears
  stale ones at the next start, and builds of one tree on one host run one at a time.
- Output directories: nullfs mounts from the host's disk, as Linux's bind mounts.
- Overlay mode and the client's path (same-path) are refused on FreeBSD hosts: the build runs in
  plain mode at the host path, with the reason on stderr where the setting was explicit and in
  `--stats`.
- Errnos from the client (Linux numbering on the wire) are converted to the host's before they
  reach FUSE: a fix for every non-Linux agent.
- The client picks the agent by the host's system and architecture: `acola --install` and the
  automatic install accept `FreeBSD amd64`, and find `acola-freebsd-x86_64` beside the client,
  in `dist/freebsd-x86_64/`, or in the release.
- `scripts/build.sh` cross-builds the FreeBSD agent on a Linux build host with cargo-zigbuild;
  the release adds it.

## Capabilities

### New Capabilities

- `freebsd-host`: what a FreeBSD build host gives a build, how its processes end, what it
  refuses, and how its agent is installed.

### Modified Capabilities

None. same-path's and overlay-mode's fallbacks already cover a host that refuses them.

## Impact

- Code: `acola-remote` (`platform/freebsd.rs` and its script, platform code shared by both
  systems moved out of `linux.rs`, FUSE attribute owner, errno conversion, the tree lock kept
  exclusive where mounts are global), `acola-proto` (`errno`), `acola-local` (`platform/freebsd.rs`,
  so the binary builds there; a FreeBSD client is not a goal), `acola` (host detection, agent
  names, the agent subcommands on FreeBSD), `scripts/build.sh`, `.github/workflows/release.yml`.
- Host requirements: `fusefs` and `nullfs` loaded, `vfs.usermount=1`; no package.
- Docs: `docs/usage.md` (FreeBSD hosts), native-protocol design.md D23's FreeBSD column, tasks 11.3
  and 11.5 (their FreeBSD half moves here).
- Steps: S19 (openspec/reference/project/execution-plan.md).
