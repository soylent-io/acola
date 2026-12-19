# Design: overlay mode on macOS build hosts, as a union in acola's file system

## Context

- overlay-mode V1–V13 run the mode on overlayfs (Linux) and freebsd-overlay on unionfs: the kernel
  merges acola's FUSE mount, read-only, with `upper/`; the agent reads `upper/` behind `Disk` at
  the build's end (`overlay.rs`).
- macOS gives an unprivileged user no union, bind or nullfs mount (macos-host M4); fuse-outputs
  serves output directories from `upper/` in the agent's file system instead.
- `mknod` needs root on macOS, so a whiteout cannot be a character device. Extended attributes in
  the `user.` namespace work on files and directories of a user on APFS, and stay with a file
  through `rename` and `link` [v] 2026-12-19, a macOS 26 build host, `xattr -w` as the build
  user; reading them needs read permission on the file [v] same probe: a mode-0 file refused it.

## Goals / Non-Goals

- Goals: the overlay mode on macOS hosts with the same results, kept outputs and reconcile as on
  Linux; nothing staged or sent during such a build.
- Non-goals: streaming results during the build (they come back at its end, as where inotify is
  missing, V3); `redirect_dir`, `metacopy` and `index` semantics; the union on Linux or FreeBSD.

## Decisions

### U1. Where the union runs

- The platform layer says whether the kernel mounts the union (`overlayfs`, `unionfs`) or the
  agent serves it (macOS). Where the agent serves it, `macos.sh` reports `overlay` for a build that
  asked for the mode and the agent did not refuse it, and the FUSE session gets the union.
- The union is a module beside `Fs` with a FUSE adapter of its own: `Fs` is its lower layer and is
  never written; `upper/` is its upper layer, opened beneath its root with the client's platform
  layer as fuse-outputs O3 does, so no symlink in it leads out.
- [Not chosen: union inside `Fs`] `Fs` would need a second write path; the adapter keeps `Fs`
  unchanged for plain builds.

### U2. The upper layer on macOS

- The same layout as overlayfs's: entries at their tree paths; a whiteout is an empty regular
  file with the extended attribute `user.overlay.whiteout`; an opaque directory has
  `user.overlay.opaque` = `y`. `overlay.rs`'s disk reads and writes these on macOS, so start,
  copy-back, reconcile and tidy are unchanged.
- A whiteout is written only where the lower layer has the name, as overlayfs does; no whiteout
  stays in an opaque directory.
- The build cannot set or read these attributes: the union answers no extended attribute calls.

### U3. Nodes

- Union inode numbers are its own; the root is FUSE's root. A node is a name in its parent and
  the `Fs` node of the same path while the lower layer has one. A copy-up keeps the node, so the
  kernel's inode and cached attributes stay valid.
- LOOKUP: a whiteout in the parent's upper directory hides the name; an upper entry is served
  from the host's disk; otherwise, unless the parent's upper directory is opaque, the lower layer
  answers through `Fs`. A directory in both layers is merged.
- The union holds the `Fs` lookups it made and gives them back when the kernel forgets the node.
- No invalidations reach the kernel in the mode, as on Linux (`forward_invals`): `Fs`'s nodes
  are not the union's.
- The adapter answers each request on one of a pool of worker threads, since a request that
  reaches the lower layer waits for the client as `Fs`'s deferred replies do. READDIRPLUS is not
  asked for: listings take no lookups.

### U4. Copy-up

- Before a change to an entry that exists only in the lower layer (OPEN for writing, SETATTR,
  LINK, RENAME, CREATE or MKDIR in it), its directories are made in the upper layer with the lower
  ones' modes, then the entry: a file read whole through `Fs` into a temporary name and renamed,
  with the lower mode and mtime; a symlink with its target; a directory empty.
- A copy-up blocks the request that needed it until the content has arrived, as a read of the
  file does. One copy-up runs at a time: two of one file would each rename their copy over the
  other's.
- A hard link of the lower layer is broken by a copy-up, as on Linux without `index`.

### U5. Removal and rename

- UNLINK and RMDIR remove the upper entry and leave a whiteout where the lower layer has the name;
  RMDIR of a merged directory needs both layers empty but for whiteouts.
- MKDIR over a whiteout makes an opaque directory.
- RENAME of a directory with lower entries fails with `EXDEV` (overlay-mode Context; tools copy
  instead). Other renames copy up the source, leave a whiteout at its old name where the lower
  layer has it, and replace the target in the upper layer. `RENAME_EXCHANGE` is refused.

### U6. Listing

- OPENDIR lists the upper directory without whiteouts, then, unless it is opaque, the lower
  directory's names that the upper one neither holds nor hides.

### U7. End of the build

- Results come back at the build's end through overlay-mode V3's copy-back, with bases from `Fs`
  (V4). Kept outputs (V2) are opaque upper directories and file globs, served by the union from
  the host's disk.

## Risks / Trade-offs

- [Every request crosses the agent, reads from the lower layer too] → as in plain mode; writes
  stay on the host's disk. Task 2.3 [v] (2026-12-19): git v2.56.1, `make -j16 NO_GETTEXT=1`
  (git's own Makefile, outputs in the tree), from a 4-vCPU Linux client VM to a 16-vCPU macOS
  26.7 build host VM on the same performance host (pod network, LAN), agent 02698d6 with the
  open files limit raised (d450353); three rounds, modes alternating, each a clean build after
  `git clean -fdx` and then a no-op build; all exit 0:

  | Mode | Clean | No-op |
  |---|---|---|
  | plain | 24.6, 25.9, 25.2 s | 5.9, 6.1, 5.6 s |
  | overlay | 31.8, 29.6, 29.4 s | 9.3, 8.6, 8.4 s |

  The mode costs +20% on a clean build and +50% on a no-op one. Clean: 270k requests against
  238k, 19.2 s summed in replies against 6.8 s; lookups 6.9 s against 1.8 s (each walks the
  upper layer and may wait for the client on a worker), setattr 1.9 s against 0.1 s (copy-ups),
  getattr 2.9 s against 0.4 s. No-op: 275 setattrs take 2.1 s, each copying up a file the
  previous build's copy-back left on the client. 1456 results copied back per clean build.
  Without the raised limit both modes ran out of descriptors in the agent (an ssh session on
  macOS starts at 256). Task 2.3 asked for real hardware; this is the VM the user named.
- [A large file copied up blocks its request] → as the read of it would.
- [16 workers wait on the client] → reads, writes and fsyncs of upper files are answered on the
  FUSE thread; only requests that may reach the lower layer go to the workers. Callback-style
  `Union`, a cache of each node's upper state and directory, READDIRPLUS with lookups, and
  dropping forgotten nodes are later work, if task 2.3 shows the cost.
- [Copy-ups of one node] → wait for each other; copy-ups of different nodes run at once.
