# Proposal: overlay mode on macOS build hosts, as a union in acola's file system

## Why

`overlay = true` keeps a build's objects on the host and writes at disk speed, with a copy-back
that survives interrupts (overlay-mode). macOS has no overlayfs or unionfs for an unprivileged
user, so the mode is refused there and the build runs plain: every write is staged and sent back,
and file globs of `outputs` (`"**/*.o"`) have no effect.

## What Changes

- On a macOS build host the agent's FUSE file system is the union itself: the client's tree, as
  `Fs` serves it, is the lower layer, and `~/.acola/work/<tree id>/upper/` on the host's disk is
  the upper layer, in the layout the mode already reads (overlay-mode V3).
- Writes go to the upper layer: a file of the client is copied up whole before its first change;
  removals leave whiteouts; a directory made over a removed one is opaque. Nothing is staged or
  sent during the build.
- The mode's start, copy-back, journal, reconcile, kept outputs and `pull_files` run unchanged on
  that upper layer; whiteouts and opacity are extended attributes there.
- macOS hosts report the mode as mounted; Linux and FreeBSD keep their kernel unions.

## Capabilities

### New Capabilities

- `fuse-union`: the overlay mode's union served by the agent's file system where the host has no
  union mount for a user.

### Modified Capabilities

None in `openspec/specs/`. overlay-mode's non-goal "the mode on FreeBSD or macOS hosts" narrows;
macos-host M4 and native-protocol D23's macOS row change.

## Impact

- Code: `acola-remote` (a union module beside `Fs`, the FUSE adapter, `overlay.rs`'s disk on
  macOS, the platform layer, `platform/macos.sh`), `tests/smoke/smoke.sh`.
- Protocol: none.
- Docs: overlay-mode design.md Non-goals; macos-host design.md M4; native-protocol design.md D23;
  `docs/usage.md` (macOS section).
- Steps: S22 (openspec/reference/project/execution-plan.md). Needs S21 (fuse-outputs).
