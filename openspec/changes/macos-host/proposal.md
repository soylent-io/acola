# Proposal: macOS build hosts

## Why

Build hosts run Linux only (native-protocol D23, Linux column). A Mac is often the only build host
there is for macOS and iOS targets: Xcode, the Apple SDKs and code signing run nowhere else, and a
Mac mini in a rack serves several laptops. D23 planned a macOS column and native-protocol task 11.3
was to fill it. Without user and mount namespaces, the Linux mount stack (`unshare`, the namespace
script's mounts, overlayfs, same-path binds) does not exist on macOS, so each part needs a
substitute or a clear refusal.

## What Changes

- The agent runs on macOS (Intel and Apple Silicon) and serves the tree with macFUSE, which the
  host's administrator installs once. The agent mounts by running macFUSE's mount helper and
  receiving the FUSE descriptor from it, as the Linux agent receives it from its namespace, so it
  links no libfuse. It tries the kernel backend first, then the FSKit backend (macOS 15.4+, no
  kernel extension); with neither available the session fails with a message that says how to
  install macFUSE.
- The tree is mounted at `~/.acola/work/<tree id>/src` for the host user only (no
  `allow_other`), and unmounted when the session ends; a mount left by a killed agent is removed at
  the next session.
- Ending every process: the build runs in a process group of its own; the agent ends the group
  and every descendant it can find, and a guard in the build's script ends the build when the agent
  dies, in place of the PID namespace and `PR_SET_PDEATHSIG`.
- Refused, with a message and the build in plain mode at the host path: the overlay mode (no
  overlayfs) and `same_path` (no private mount namespace; same-path P9).
- Output directories of `.acola` come back to the client like other writes, with a notice: macOS
  has no bind or nullfs mounts for an unprivileged user to keep them on the host's disk. Serving
  them from the host's disk in acola's file system is a later task.
- No Linux fast paths: no FUSE over io_uring, no `FUSE_NO_OPEN`, no passthrough.
- The client reaches a macOS host over ssh (Remote Login) or a connect command, as a Linux host;
  socket mode (native-protocol S8) adds a launchd agent when it lands. `acola --install` picks the
  agent by `uname -sm` (`Darwin x86_64`, `Darwin arm64`); a Mac client of the same architecture is
  its own agent.

## Capabilities

### New Capabilities

- `macos-build-host`: the agent on a macOS host: mounting with macFUSE, isolation per user,
  ending every process, and the refused Linux features.

### Modified Capabilities

None in `openspec/specs/`. native-protocol D23's macOS column and task 11.3's macOS half are
this change's; same-path P9 applies unchanged.

## Impact

- Code: `acola-remote` (`platform/macos.rs` and its build script; the agent modules built on
  macOS), `acola` (the `agent` subcommands on macOS; agent selection by `uname -sm`), workspace
  `Cargo.toml` (`fuser` with `macos-no-mount` on macOS).
- Protocol: none.
- Docs: native-protocol design.md D23 (macOS column) and task 11.3; `docs/usage.md`; README.
- Steps: S20 (openspec/reference/project/execution-plan.md). Needs native-protocol S5 only.
  Builds on change freebsd-host (S19): errno on the wire, host detection by `uname -sm`, the
  agent modules' gates, the FUSE owner and the platform layer's shape.
