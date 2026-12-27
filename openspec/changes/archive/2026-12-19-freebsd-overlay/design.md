# Design: overlay mode on FreeBSD build hosts

## Context

- freebsd-host H6 refuses the mode and lists what it needs; overlay-mode V1–V13 is the mode as
  built on Linux, with the upper layer read behind `Disk` (`overlay.rs`).
- `unionfs` as a user, an upper directory on UFS over a lower directory [v] 2026-12-18, the
  FreeBSD build host (FreeBSD 15.2, `vfs.usermount=1`, `unionfs` loaded by root), probes:
  - `mount -t unionfs UPPER LOWER` mounts it; unmounting leaves the lower directory as it was.
  - A write copies the file up whole, with its mode; new files land in the upper directory.
  - A removed file or directory leaves a whiteout entry: `DT_WHT` in `getdirentries(2)`, shown by
    `ls -W`, invisible to `readdir(3)` and `lstat(2)` (ENOENT). `unlink(2)` does not remove it;
    `undelete(2)` (`rm -W`) does.
  - Removals leave whiteouts also for names that exist only in the upper directory, and in
    opaque directories; `whiteout=whenneeded` changes nothing. A rename leaves none for the old
    name of an upper-only entry.
  - `rmdir(2)` through the union works on a directory that holds whiteouts, and removes them; on
    the upper directory itself it fails with ENOTEMPTY, and so does `rm -rf`.
  - A directory made again over a removed one gets `UF_OPAQUE` (`ls -o`: `opaque`). An upper
    directory given `UF_OPAQUE` by `chflags opaque` before the mount hides the lower one.
  - Renaming a directory of the lower layer returns 0, and the directory at its new name is
    empty: its lower entries stay behind its old name, which gets a whiteout. A directory that
    exists only in the upper directory keeps its entries. Linux's overlayfs fails the first with
    EXDEV (overlay-mode Context).
  - A write to one name of a lower hard link leaves the other name's content as it was, as on
    Linux without `index`.
  - A tmpfs upper directory has whiteouts too; ZFS has none (H6). On tmpfs a directory made
    again over a removed one is not opaque: `rm -r d && mkdir d` through the union shows d's old
    files again [v] 2026-12-19, 15.2's stock `unionfs.ko`; on UFS it is opaque.
- The man page's BUGS still says the file system "may destroy data"; the rename above is the
  case found.
- `rmdir` through the union of a directory that exists only in the lower layer panics the kernel
  [v] 2026-12-18, the FreeBSD build host (15.2-RELEASE), inside an acola build in the mode:
  `rmdir g2` of an empty client directory gave `panic: newdirrem: inum 37319055 should be
  37559815` (`newdirrem` ← `softdep_setup_remove` ← `ufs_dirremove` ← `ufs_rmdir` ←
  `unionfs_rmdir` ← `kern_frmdirat`). The host rebooted into single-user mode; `fsck -y` cleared
  directories written at the time.
  - Cause, from the 15.2 source: `unionfs_lookup` makes the upper shadow directory of a
    lower-only directory during the lookup itself, also for `DELETE` (`unionfs_mkshadowdir`,
    with a `TODO: ... return ERELOOKUP here?`). Its `VOP_MKDIR` relooks up and enters the name
    in the upper directory, so the offset UFS kept from the `DELETE` lookup no longer points at
    the entry `ufs_rmdir` removes; soft updates catch the mismatch, without them the wrong entry
    would go. FreeBSD main has the same code (2026-12-18).
  - `rm -r` does not trigger it: its walk looks the directory up first, which makes the shadow
    outside a `DELETE` lookup.
  - Fixed by redoing the lookup after making the shadow directory (`ERELOOKUP`), sent to
    FreeBSD; with the fix built as a module, the reproducer, FreeBSD's unionfs tests and stress2's
    unionfs scripts pass [v] 2026-12-18, the FreeBSD build host. No release has it yet.
  - A tmpfs upper directory does not panic (tmpfs finds the entry again by name), but is not
    correct either (above).
- Shadow directories get the mode of `copymode=traditional` (0777 less the umask), not the lower
  directory's; copy-back sets a client directory's mode from its upper directory (`replay.rs`).
- `rmdir(2)` through the union reads the lower directory to check that each entry has a whiteout
  (`unionfs_check_rmdir`); a rename does not read it. Through acola's FUSE mount that read is an
  OPENDIR the agent serves. [?] task 1.4 checks it end to end.
- Mounts are global on FreeBSD (freebsd-host H4): the agent unmounts everything below `src`
  deepest first; `getfsstat(2)` lists mounts oldest first.

## Goals / Non-Goals

- Goals: overlay-mode's guarantees (V1–V13) on a FreeBSD build host where `unionfs` is loaded,
  has the `rmdir` fix, and the upper directory is on UFS; no client directory lost to a rename
  the kernel mishandles, as far as the agent can tell.
- Non-goals: the mode on hosts without the fix; ZFS or tmpfs upper directories; a rename that works (the build sees the renamed directory
  empty); streaming (V3), still undone on Linux too.

## Decisions

### G1. The mount

- The script mounts `unionfs` over the FUSE mount at `src`, with the tree's upper directory, after
  two checks; each failing one leaves the build in plain mode with the reason on stderr and
  `overlay_refused` in `--stats`, as overlay-mode V1's fallback:
  - `unionfs` is loaded (`kldstat -q -m unionfs`): a user cannot load it, and the mount's own
    error would not say so;
  - the upper directory's file system is UFS (`df -T`): on ZFS removals through the union fail,
    on tmpfs a directory made again shows its old files (Context).
- Before both, the agent refuses the mode, as the script would, unless the host's entry in the
  client's `config.toml` has `overlay = true` (G7).
- Default options: `copymode=traditional` keeps modes on copy-up (Context); `whiteout` changes
  nothing.
- The union is global, like the FUSE mount under it: the agent's mount cleanup removes it (G4).

### G2. The upper layer on FreeBSD

`RealDisk` on FreeBSD:
- `list` reads entries with `getdirentries(2)`, whiteouts included and marked by their `DT_WHT`
  `d_type`; the walks take a whiteout from there, so a directory is read once however many
  whiteouts it holds.
- `meta` of a name `lstat` does not find is a whiteout when its directory lists the name as
  `DT_WHT`; opacity is `UF_OPAQUE` in `st_flags`, set and cleared with `lchflags(2)`.
- `remove` of a whiteout calls `undelete(2)`; `remove_all` walks `list`, so it removes whiteouts
  before their directory.
- The rest is as on Linux: `boot_id` from `kern.boot_id`, `sync` an `fsync` (freebsd-host).

### G3. Whiteouts in host outputs

- After a session in the mode, with the union unmounted, and at the next start after an
  interrupted one, the agent removes every whiteout below each directory host output. The
  directories are opaque, so a whiteout there hides nothing; left, they would pile up with every
  build's removed temporary files, and in plain mode, where nullfs shows the directory, they
  would keep `rmdir` from removing it.
- `Disk::clear_whiteouts` does it; it does nothing on Linux, where overlayfs leaves no whiteout
  in an opaque directory.

### G4. Mount order and stale mounts

- At one path, the newest mount goes first: the union before the FUSE mount under it. Sorting
  stays deepest first.
- A session clears the tree's stale mounts before its start reads and writes the upper
  directory, not only at `launch`: the start must not change an upper layer a killed agent's
  union still shows.

### G5. Renamed directories

- On a FreeBSD host, copy-back applies a whiteout over a directory the client has only where the
  kernel opened that directory through the FUSE mount in this session (an OPENDIR the agent
  served), as every `rmdir` through the union does. Otherwise the build renamed the directory, or
  removed it in a way acola cannot see: the local directory stays, the whiteout goes, and stderr
  says `acola: DIR: the build renamed or removed this directory without listing it; unionfs
  cannot rename a directory, so it stays here`. It counts as a conflict in `--stats`.
- A reconcile (V6) has no record of the dead session's listings: the local directory stays there
  too.
- What the build put at such a directory's path (`mv d x; echo > d`), or below one that stays in
  place of anything the client has there (`mv d x; mkdir d; echo > d/f`), does not replace it:
  the client's stays, the build's file, or whole directory, goes beside it as
  `<name>.acola-build-<12 hex>` (overlay-mode V6), stderr says so, and it counts as a conflict. After a listing it replaces the directory, as a whiteout removes it.
  (2026-12-27: until then a live copy-back put it over the directory, with all that held.)
- Gap: after an interrupt, without listings, a client file below a directory made again takes the
  build's version: there a rename looks like `rm -r d; mkdir d`, which clean builds do.
- Linux keeps applying every such whiteout: overlayfs refuses the rename (EXDEV).
- Gap: a build that lists a directory and then renames it loses the directory's local content
  at copy-back, as an `rm -r` would. The docs say so.
- Alternative: refuse the mode on FreeBSD (rejected by the maintainer: builds rarely rename
  directories of the source tree, and the guard covers the common case).

### G6. Host requirements

- `unionfs_load="YES"` in `/boot/loader.conf`, as `fusefs` and `nullfs`; the upper directory under
  the home directory on UFS; a `unionfs` with the `rmdir` fix (G7).

### G7. The overlay mode per host

- `overlay` in a host's entry of the client's `config.toml`: `false` turns the mode off for the
  host, on any system (the client does not ask for it); `true` on a FreeBSD host says its
  `unionfs` has the `rmdir` fix (Context), and the client sends it in RUN (tag 10,
  `host_overlay`). Without it a FreeBSD agent
  launches the build in plain mode, with the line naming the setting on stderr and
  `overlay_refused` in `--stats`: the path of the script's own refusals (G1).
- The agent cannot tell a fixed module from a stock one: the setting is the administrator's word.
- Alternatives: a tmpfs upper directory (rejected: no panic, but a directory made again shows its
  old files); the mode on stock hosts (rejected: an unprivileged build panics the host).

## Risks / Trade-offs

- [`overlay = true` set on a FreeBSD host without the fix] → a build's `rmdir` of a lower-only directory
  can panic it; the docs say what the setting asserts.
- [`unionfs` bugs] → the mode stays opt-in; task 2.2's stress run covers a large build, hard
  links, mmap and the FUSE session ending under the union.
- [A rename after a listing removes a local directory] → G5's gap, documented.
- [Host outputs of a clean session are not synced to disk] → `sync` is an `fsync` of the upper
  directory on FreeBSD (no `syncfs`), as in plain mode there: a power loss soon after a clean
  end can tear host outputs without a warning.

## Verification

- Unit tests with the fake disk: whiteouts cleared from host outputs and kept elsewhere until
  they come back; G5's verdicts with and without a listing, live and in a reconcile; the mount
  order at one path.
- On a FreeBSD build host: `RealDisk` against a real `unionfs` upper layer (whiteouts listed,
  found, removed, cleared; opacity set and cleared); the smoke suite's overlay checks; the stress
  run.
- Stress run (task 2.2), FreeBSD 15.2 with the fixed module, acola's own tree in the mode with
  `target` as a host output: a cold `cargo build --workspace --all-targets` and
  `cargo test --workspace` pass; a C program writes a lower file through a shared mapping and
  reads one through a private one; hard links (`ln`, a link in a new directory) and a symlink to
  a lower file come back with their link count. Ctrl-C and a killed client mid-build leave no
  union, FUSE mount or build process on the host; the next build reconciles the interrupted
  session (nothing lost) and passes.
- By hand (tasks 1.5, 1.6): with `unionfs` unloaded, with the upper directory on tmpfs, and
  without `overlay = true` in the host's entry, the build runs plain with the matching refusal.
