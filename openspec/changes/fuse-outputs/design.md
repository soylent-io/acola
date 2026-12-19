# Design: output directories served by acola's file system

## Context

- Output directories (`.acola` `output_dirs`/`outputs`, presets' directories; tool-integration
  T3, T9) stay on the build host: their contents never travel with the build. Linux bind-mounts
  `upper/<dir>` over `src/<dir>` in the build's namespace (`platform/ns.sh`), FreeBSD mounts it
  with nullfs (freebsd-host H8). The build's kernel resolves paths under them on the host's disk;
  the FUSE file system sees only the directory itself [v] (code, 2026-12-19).
- macOS has neither, and no user mounts (macos-host M4): `platform/macos.sh` only creates each
  directory on the client and prints that output directories come back [v] (same).
- `upper/<dir>` in `~/.acola/work/<tree id>/` is the one host state for output directories in
  both modes (overlay-mode V12, native-protocol D24); `pull_files` reads from it after the build
  (pull-files P3, P6), `check_kept` and `drop-outputs` reconcile and remove it [v] (same).
- `Fs` (`fs.rs`) knows no host-backed subtree: every node is the client's or a build write that is
  staged, journaled and uploaded (native-protocol D13) [v] (same).
- freebsd-host H8 considered serving output directories from the host's disk inside acola's file
  system and rejected it there: every operation would cross FUSE, while nullfs runs at the kernel's
  speed. On a host without such a mount the comparison is with sending outputs to the client.

## Goals / Non-Goals

- Goals: output directories stay on a macOS build host's disk; the build sees what it sees under a
  bind mount; one host state for every platform.
- Non-Goals: replacing bind mounts or nullfs where they exist; file globs of the overlay mode
  (overlay-mode V2), which need the overlay; out-of-tree output directories (T9), which have no
  tree path; streaming `pull_files` from FUSE writes (a later change: the agent sees every write
  and could replace inotify, pull-files P4).

## Decisions

### O1. Where the platform serves output directories

- The platform layer exports whether the kernel keeps output directories: Linux and FreeBSD yes
  (bind mount, nullfs), macOS no. With no, the agent gives `Fs` the output directories to serve
  itself, and the build's script mounts nothing for them.
- Considered: FUSE everywhere, for one code path. Rejected for now: H8's speed argument holds on
  Linux and FreeBSD. The code is portable and its tests run on every Unix (O7), so a host that
  loses its kernel mount (a container without `CAP_SYS_ADMIN` in its namespace, change
  container-hosts) can switch by the same constant.

### O2. Which directories

- The in-tree directories the client resolved for the run (`Run.outputs`, preset directories and
  globs of the last component included; tool-integration T9), the list the agent already keeps
  for `Keep` and `pull_files`. The Linux and FreeBSD scripts read `.acola` on the host instead
  (`agent --output-dirs`, `Plan::without_presets`), which leaves presets' directories out [?]
  task 1.1 (whether that difference is intended, and which list the scripts should use).
- Nested directories never reach the host: the plan drops a directory inside another [v] (code,
  `plan.rs`, 2026-12-19).

### O3. Host nodes in `Fs`

- A node is either the client's (as today) or a host node: an object under `upper/<dir>`, named by
  its path relative to the tree. The output directory's own node is a host node; a lookup of a
  name in its parent finds it before asking the client.
- Operations on host nodes run on the host's file system, through descriptors opened beneath
  `upper/<dir>` one component at a time with `O_NOFOLLOW`, so no symlink inside leads out of it
  (macOS has no `openat2`/`RESOLVE_BENEATH`): lookup and getattr (`fstatat`), readdir, readlink,
  open, read and write (`pread`/`pwrite` on the open file), create, mkdir, symlink,
  unlink, rmdir, rename and link within one output directory, setattr (`fchmod`, `ftruncate`,
  `futimens`), fsync, statfs (the host's). Nothing is staged, journaled, uploaded or counted as a
  client write; the session's per-file limits for staging do not apply.
- Attributes are the host's own, with inode numbers from `Fs`'s counter (one per host path, kept
  for the session) so they never collide with client nodes.
- A rename or link between a host node and a client node fails with `EXDEV`, as across a bind
  mount; `mv` and cargo copy instead [v] (POSIX `rename`/`link`; cargo's `fs::rename` fallback [?]
  task 2.1).
- Kernel caching: host nodes change only through this mount while the session runs (builds of a
  tree take turns on such hosts, macos-host M4; `--forget` refuses a tree in use), so they keep
  the usual entry and attribute timeouts (native-protocol D10).
- FUSE requests on host nodes never wait for the link: they are answered on the FUSE thread that
  received them [?] task 1.2 (how `fuse.rs`'s dispatch, change fuse-dispatch, runs local work).

### O4. The output directory's entry

- As today on every host, a directory missing on the client is created there before the build
  (`mkdir` through `Fs`, journaled), so the client sees where outputs live; then its node is
  served from `upper/<dir>`, created if missing.
- The client's own contents of the directory are hidden from the build, as under a bind mount.
- A client entry that is not a directory at that path (a symlink, a file) stays the client's, with
  FreeBSD's notice that the directory is not kept on this host (freebsd-host H8).

### O5. After the build

- `pull_files` (pull-files P3-P7), `check_kept` and `drop-outputs` read `upper/` and need no change.
  The descriptors of host nodes close with the session; nothing to unmount.

### O6. What the build's script does on macOS

- `macos.sh` no longer creates output directories or prints that they come back; the agent does
  O4 before it starts the script.

### O7. Testing

- Host nodes are plain file-system calls, so their unit tests run on every Unix against temporary
  directories with the fake client of `tests.rs`: an assertion that no message reaches the client
  for any operation under an output directory, `EXDEV` across the boundary, a symlink inside that
  points out of the directory, and a client entry that is not a directory.
- On a macOS build host: the smoke suite, whose kept-output checks now run there (O1).

## Risks / Trade-offs

- [Every operation under an output directory crosses FUSE] → slower than a bind mount, faster than
  sending outputs to the client and reading them back; task 2.2 measures it.
- [A second code path for writes in `Fs`] → kept to one module and its tests; client writes are
  unchanged.
- [Directories that differ between the client's list and the scripts' list (O2)] → task 1.1
  settles it before host nodes depend on it.
