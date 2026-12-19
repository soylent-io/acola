# Proposal: overlay mode on FreeBSD build hosts

## Why

FreeBSD build hosts refuse the overlay mode (freebsd-host H6): builds that keep objects in the
tree send them all back, and file globs as host outputs have no effect there. `unionfs` can carry
the mode: an unprivileged user can mount it over acola's FUSE mount, writes land in an upper
directory on the host's disk, and removals leave whiteouts there (freebsd-host H6's probe,
task 4.3).

## What Changes

- On a FreeBSD build host `overlay = true` mounts `unionfs` with the tree's upper directory over
  the FUSE mount at `src`. Where `unionfs` is not loaded, the upper directory is not on UFS, or
  the client's `config.toml` does not say the host's `unionfs` has the `rmdir` fix
  (`overlay = true` in the host's entry; stock releases panic), the build runs in plain mode with the reason,
  as on a Linux kernel that refuses the overlay.
- The agent reads and tidies a `unionfs` upper layer: whiteouts are directory entries of type
  `DT_WHT`, removed by `undelete(2)`; opaque directories carry the `UF_OPAQUE` flag.
- `unionfs` leaves a whiteout for every removal, also where nothing below shows through: the
  agent clears those in directory host outputs after each session in the mode.
- `unionfs` renames a directory of the lower layer without its contents. A whiteout over a
  client directory comes back as a deletion only where the build listed that directory, as every
  removal through `unionfs` does; otherwise the local directory stays, with a line on stderr.
- Mounts at the same path go newest first, so the union goes before the FUSE mount under it;
  stale mounts are cleared before the session's start touches the upper directory.
- The smoke suite gains overlay-mode checks, run against Linux and FreeBSD build hosts.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `freebsd-host`: the overlay mode runs on FreeBSD hosts through `unionfs`; only the client's
  path stays refused.

## Impact

- Code: `acola-remote` (`overlay.rs`'s disk on FreeBSD and whiteout clearing, the directory
  guard in copy-back, `fs.rs`'s record of directories the kernel opened, `platform/freebsd.rs`'s
  unmount order, `platform/freebsd.sh`'s mount), `tests/smoke/smoke.sh`.
- Host requirements: `unionfs` loaded at boot (`unionfs_load="YES"`) with the `rmdir` fix, the
  upper directory (the home directory) on UFS.
- Protocol: RUN's tag 10 `host_overlay`; `acola-link`'s host settings gain `overlay`, which
  also turns the mode off for a host.
- Docs: `docs/usage.md` (overlay mode on FreeBSD, the rename caveat), freebsd-host's spec.
