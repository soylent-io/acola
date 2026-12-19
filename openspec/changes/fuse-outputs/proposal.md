# Proposal: output directories served by acola's file system

## Why

On a macOS build host the output directories of `.acola` (`target/`, `build/`) come back to the
client like any other write (macos-host M4): macOS gives an unprivileged user no bind, nullfs or
union mount to put a host directory over part of the tree. Every object file and binary then
crosses the link, and the next build reads them back through it. Target-heavy builds (Rust, C++)
are slower than on a Linux or FreeBSD host by the size of their outputs, both ways.

## What Changes

- On hosts without a kernel mount for output directories (macOS now), the agent's FUSE file system
  serves each in-tree output directory from the host's disk itself: names under it resolve in
  `~/.acola/work/<tree id>/upper/<dir>`, where Linux and FreeBSD keep them today, and reads,
  writes and metadata changes there go to the host's file system. Nothing under them is staged,
  journaled or sent to the client.
- The rest of the tree is served as before. The build sees the same tree as with a bind mount: the
  client's own contents of an output directory are hidden, and a rename or hard link across its
  boundary fails with `EXDEV`.
- Linux and FreeBSD keep their bind and nullfs mounts (freebsd-host H8): there the kernel serves
  output directories without crossing FUSE. The platform layer says which a host uses.
- `pull_files`, `--forget`, `drop-outputs`, expiry and the kept-output checks are unchanged: they
  already work on `upper/`.
- The notice "output directories come back to the client" goes; the smoke suite's checks of kept
  output directories run on macOS hosts.

## Capabilities

### New Capabilities

- `fuse-output-dirs`: output directories served from the host's disk by the agent's file system
  where the host has no kernel mount for them.

### Modified Capabilities

None in `openspec/specs/`. macos-host M4's substitute and its task 4.2 are replaced by this change;
native-protocol D23's macOS row "Output directories" changes.

## Impact

- Code: `acola-remote` (`fs.rs`, `fuse.rs`, a module for host-backed nodes, the platform layer's
  constant, `platform/macos.sh`), `tests/smoke/smoke.sh`.
- Protocol: none.
- Docs: native-protocol design.md D23; macos-host design.md M4, proposal and task 4.2;
  `docs/usage.md` (macOS section).
- Steps: S21 (openspec/reference/project/execution-plan.md). Needs S20 (macos-host).
