# Proposal: overlayfs mode for Linux build hosts

## Why

Every write of the build goes through acola's FUSE file system into staging (native-protocol
D13), and output directories are bind mounts that only cover whole directories. In-tree builds
(autotools, plain make, the Linux kernel) keep objects next to their sources, so their objects
cross the link back to the client and are read back on the next build. overlayfs keeps writes
in the kernel at disk speed and lets the host keep single files, but leaves changes to its
layers while mounted undefined, which is why native-protocol D23 kept it out and task 9.5 was
to measure it. A mode that uses it has to stay consistent across interrupts and power loss on
the client, the build host or both: results must never replace good local files with torn
ones, and a local edit must never stay hidden behind the host's copy.

## What Changes

- A mode, on by default on Linux build hosts and turned off by `overlay = false` in `.acola`
  (opt-in with `overlay = true` elsewhere): where the build host's kernel allows an
  unprivileged overlay in the agent's user namespace (`userxattr`, Linux 5.11+), the build sees
  an overlay with acola's FUSE mount, read-only, as its lower layer and the upper layer on the
  host's disk under `~/.acola/work/<tree id>/`. Elsewhere today's FUSE and staging, with a
  notice.
- `outputs` in `.acola` generalizes `output_dirs` (kept as an alias): directories and file
  globs (`["target", "**/*.o", "**/.deps"]`) that stay on the host. In the overlay mode they
  need no bind mounts; matching files stay in the upper layer for incremental builds.
- Everything else the build writes, deletions included (whiteouts, opaque directories), comes
  back to the client and is then removed from the upper layer, so the local tree is the lower
  layer's truth again. Streamed during the build from inotify on the upper layer, else at the
  end.
- Two-phase copy-back with a fsynced journal of base versions: the client applies and
  confirms, the host removes on confirm, every step repeatable. The next build reconciles what
  an interrupt left before it mounts: copy back, keep the local edit and set the build's file
  aside, or just remove.
- Blackouts: a session marker with the host's boot id tells a host power loss from an
  interrupt; that session's pending copy-back is dropped, never sent, and reported. The client
  applies by temp file, fsync and rename, and removes leftover temp files at start.
- FUSE invalidations of the lower layer are held while the overlay is mounted, but for a file
  whose content the kernel asks for after an edit.
- One host state for both modes: host outputs live at their tree paths in one upper directory,
  bind-mounted in plain mode and the overlay's `upperdir` in the mode, so a tree can switch
  modes from one build to the next without conversion; recovery runs before either mode mounts.
- Native-protocol task 9.5 becomes this change's measurement.

## Capabilities

### New Capabilities

- `overlay-build`: the overlay mode, host outputs by pattern, copy-back and its recovery after
  interrupts and power loss.

### Modified Capabilities

None. `remote-build`'s output directories, `remote-tree-view`'s local edits and its rule on
content at rest change only in the overlay mode; the new capability says how.

## Impact

- Code: `acola-tools` (`.acola`: `overlay`, `outputs`), `acola-remote` (mount stack,
  upper-layer watcher, journal, reconcile), `acola-local` (durable apply, temp-file journal,
  reconcile checks), `acola` (reporting, the cleanup offer).
- Protocol: messages for the pending list and its verdicts before the build, and a durable
  flag on APPLIED; negotiated (D5), the mode off with an older peer.
- Docs: native-protocol design.md D13, D23, D24; `docs/usage.md`.
- Steps: S9 (openspec/reference/project/execution-plan.md), task 9.5.
