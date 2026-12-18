# Design: FreeBSD build hosts

## Context

- The agent's modules (`agent`, `fuse`, `lanes`, `meter`) compile on Linux only, and so do
  `acola`'s agent subcommands; elsewhere they say "build hosts run Linux for now" [v] 2026-12-18,
  `crates/acola-remote/src/lib.rs`, `crates/acola/src/lib.rs`.
- Linux-only code (every `cfg(target_os = "linux")` outside tests) [v] 2026-12-18, by search:
  - `acola-remote/src/platform/linux.rs`: `unshare` with the namespace script (`ns.sh`), the FUSE
    mount inside it (`mount(2)`, `fuse.acola`) handed back over SCM_RIGHTS, `PR_SET_PDEATHSIG`,
    the process group read from `/proc`; portable there: `send_fds`/`recv_fds`, `exec_build`,
    the umask, `free_space`, `mounted_mode`.
  - `platform/linux/samepath.rs`: the client's path by bind mounts and `pivot_root` (same-path).
  - `overlay.rs`: the opaque xattr, `boot_id` from `/proc`, `syncfs` (an `fsync` elsewhere).
  - `fuse.rs`: FUSE_NO_OPEN (fuse-no-open N1); `agent.rs`: io_uring (compiled out).
  - `acola/src/lib.rs`: the agent subcommands, the agent binary picked by `uname -sm` (`Linux`
    only), and an agent that is the client itself only on Linux.
  - `acola-local/src/platform/`: Linux and macOS only, so `acola` does not build on FreeBSD.
- The wire's errnos are Linux's (acola-proto `ErrReply`); the agent answers the kernel with the
  client's errno unconverted (`fs.rs`, `e.errno as Errno`) [v] 2026-12-18. Right on Linux only;
  FreeBSD's numbering differs from 35 on (EAGAIN, ENOTEMPTY, ENAMETOOLONG, ELOOP, ENOTSUP, ...).
- fuser 0.19 builds for FreeBSD: its `/dev/fuse` channel, FreeBSD's ABI header, and `Session::from_fd`
  are portable; `clone_fd` is refused off Linux [v] 2026-12-18, by reading its source.
- The FreeBSD build host (FreeBSD 15.2-RELEASE, amd64, GENERIC) [v] 2026-12-18:
  - `/dev/fuse` is 0666; `fusefs` and `nullfs` are modules, loaded at boot by the administrator
    (`fusefs_load`, `nullfs_load`); a user cannot load a module, so a user mount of an unloaded
    file system fails with "Invalid fstype".
  - With `vfs.usermount=1`, a user's `nmount(2)` of `fusefs` (`fspath`, `from=/dev/fuse`,
    `fd=N`) on a directory the user owns succeeds, and returns before the daemon answers INIT.
    INIT says 7.35 with flags ASYNC_READ, POSIX_LOCKS, EXPORT_SUPPORT, BIG_WRITES,
    WRITEBACK_CACHE, NO_OPEN_SUPPORT, NO_OPENDIR_SUPPORT and SETXATTR_EXT: no READDIRPLUS,
    PARALLEL_DIROPS, ATOMIC_O_TRUNC, ASYNC_DIO, MAX_PAGES, CACHE_SYMLINKS or EXPLICIT_INVAL_DATA.
  - A user's `nmount` of `nullfs` from one of the user's directories onto another succeeds, and
    so does its `unmount(2)`.
  - `unmount(2)` of a `fusefs` mount whose INIT was never answered waits in `fu_ini` until the
    process is killed.
  - `procctl(P_PID, child, PROC_REAP_GETPIDS)` and `PROC_REAP_KILL` work on a child that made
    itself a reaper, from its parent; a grandchild that called `setsid` is listed and killed.
- One agent process serves one session (`acola agent` per ssh connection or accepted socket)
  [v] 2026-12-18, `agent::run`.

## Goals / Non-Goals

- Goals: the agent on FreeBSD amd64 with the smoke suite passing; every process of a build ended
  with it; output directories on the host's disk; the agent installed and cross-built like the
  Linux one; a clear line for each mode FreeBSD refuses.
- Non-Goals: a FreeBSD client (the local layer only builds and passes its tests there); FreeBSD
  arm64 (same code, no host to check it on); overlay mode and same-path on FreeBSD (H6, H7);
  FUSE fast paths (no io_uring, no cloned queues, no passthrough on FreeBSD).

## Decisions

### H1. Platform layer shape

- `platform/mod.rs` keeps what both systems share: `Launch`, the profile, `send_fds`/`recv_fds`,
  `exec_build`, the umask, `free_space`, `mounted_mode`, `KILL_AFTER`, and a new
  `end_build(script, work)` the agent calls once the build has ended, or the session failed (H4). `linux.rs` keeps
  `unshare`, the mount helper and `/proc`; `freebsd.rs` is new. The agent calls only the layer.
- Also in the layer: `OWNER`, the owner the FUSE file system reports (uid 0 in Linux's user
  namespace, the agent's own uid and gid on FreeBSD), `boot_id` (Linux `/proc`, FreeBSD
  `kern.boot_id`, random per boot, or `kern.boottime` on a release without it; a clock step
  moves the boot time), and `PRIVATE_MOUNTS` (H5).
- Alternative: a trait with an implementation per system. Rejected: one system per binary, so
  `cfg` modules with one set of free functions are simpler and cost nothing at run time.

### H2. FUSE mount on FreeBSD

- The agent opens `/dev/fuse` and calls `nmount(2)` itself (`fstype=fusefs`, `fspath`,
  `from=/dev/fuse`, `fd`, `subtype=acola`, `MNT_NOSUID`), before it starts the build's script,
  then serves the descriptor as on Linux. No helper: there is no namespace to mount in.
- `max_read` is not set: the kernel's default is used, and the agent's INIT asks for 1 MiB writes
  as on Linux; what the kernel does not grant goes to `fuse_skipped` in `--stats`.
- FUSE_NO_OPEN stays Linux-only (fuse-no-open N1 verified its kernel behaviour there), though
  FreeBSD offers it. Queues: one channel read by `fuse_queues` threads; `clone_fd` is Linux-only.
- The mount point is `~/.acola/work/<tree id>/src`, owned by the user, visible to the user's
  other processes (no `allow_other`, so to no other user).

### H3. Ending every process

- The agent makes itself a reaper at the build's start (`PROC_REAP_ACQUIRE`; EBUSY, already one, is
  fine). The build's script is its child; every descendant, also one that left the script's
  process group or session, carries the script's pid as its reaper subtree, including orphans the
  agent inherits.
- A signal from the client goes to every process of that subtree but the script itself
  (`PROC_REAP_GETPIDS`, filtered by subtree), as on Linux it skips `unshare`; the script waits
  for the build and exits with its status.
- `kill_build` kills the whole subtree (`PROC_REAP_KILL` with `REAPER_KILL_SUBTREE`), the script
  with it. `end_build` does the same once the script has exited, so a daemon the build left
  ends as with Linux's `--kill-child`, before the agent waits for the build's output pipes.
- The script dies with the agent (`PROC_PDEATHSIG_CTL` SIGKILL). If the agent itself is killed,
  the build's other processes move to the agent's reaper and live on, but its mount is dead and
  every file call in the tree fails (ENOTCONN); one that stays off the tree lives on (a
  `sleep 602` did, 5 s and more after the kill); the next session clears the mounts (H4)
  [v] 2026-12-18, task 3.3.
- After the kill the agent waits for the subtree's processes (2 s at most): their orphans are its
  children as their reaper, and a zombie left at its exit stayed unreaped under init
  [v] 2026-12-18, a dropped connection in the smoke suite.

### H4. Mounts are global: unmount and clear

- Without a mount namespace the mounts outlive the build. `end_build` and the start of `launch`
  unmount every mount at or below the tree's `src` (symlinks resolved, as the kernel records
  mounts), deepest first (from `getmntinfo`): the
  output directories' nullfs mounts, then the FUSE mount; `MNT_FORCE` where a plain unmount
  fails. At the end the FUSE session ends with the unmount (the kernel's DESTROY), so the agent's
  FUSE thread can be joined; on Linux the namespace's end does the same.
- `acola --forget` and the expiry of old trees clear them too, once they hold the tree's lock.
- At the start, a mount left by an agent that died is dead (its descriptor closed), so its unmount
  does not wait for INIT (H2's `fu_ini` wait needs a live, silent daemon, which an agent never
  is past its start) [v] 2026-12-18, task 3.3: after the agent's SIGKILL the next build cleared
  the FUSE and nullfs mounts and ran in 0.8 s; nothing was mounted after it.

### H5. One build of a tree at a time

- On Linux, builds of one tree in plain mode share the tree's lock and each mounts `src` in its
  own namespace (overlay-mode V8). On FreeBSD they would stack mounts on one path, and the first
  to end would unmount the other's tree. So the agent keeps the lock exclusive there
  (`PRIVATE_MOUNTS` false): a second build of the tree waits for the first, as an overlay build
  does on Linux.
- Alternative (D23 before this change): the second session mounts at `src.2` with a warning.
  Rejected: absolute paths in its outputs differ (Cargo's fingerprints, depfiles), so its
  incremental build starts over, and every later build alternates between two trees.

### H6. Overlay mode: refused

- In this change a FreeBSD host refuses the mode: the script says on stderr "the overlay mode is
  off on this host: FreeBSD hosts have no overlay file system acola can use", and the build runs
  in plain mode, as on a Linux kernel that refuses the mount (overlay-mode V1: `overlay_refused`
  in `--stats`, PLAIN to the client).
- `unionfs` can carry the mode, so the refusal is temporary (task 4.3). Probed 2026-12-18 on the
  FreeBSD build host, inside a build: a user mount (`vfs.usermount=1`, `unionfs` loaded by root)
  of an upper directory on the host's UFS disk over a directory of the FUSE tree works.
  - Reads come from the FUSE layer below.
  - Writes copy the file up whole; new files land in the upper directory.
  - A deleted or renamed lower file leaves a whiteout entry (`DT_WHT`, `ls -W`). A directory made
    again over a deleted one is marked opaque by the `UF_OPAQUE` flag.
  - Unmounting leaves the lower layer, the client's tree, as it was.
- What overlay mode on FreeBSD needs:
  - an upper-layer reader of its own behind the same `Disk` (V3–V7), with whiteouts as
    `DT_WHT` entries and opacity as `UF_OPAQUE`. overlayfs uses 0:0 character devices and an
    xattr.
  - cleanup that removes whiteouts (`rm -W`, `unlink` with whiteouts), since a plain removal
    of the upper directory fails on them.
  - an upper directory on UFS (ZFS has no whiteouts), checked at the start, with the mode
    refused where it is not.
  - `unionfs` loaded at boot.
  - the mount over `src`, global as all mounts here, removed by H4.
  - a stress run, given `unionfs`'s history: a large build, hard links, mmap, and a FUSE session
    that dies under the mount.

### H7. The client's path (same-path): refused

- Without a mount namespace the client's path would be a global mount (same-path P9), and
  making its top directory needs root. The agent's `--same-path` helper reports
  `off: FreeBSD hosts have no private mount namespace` (or the request's own reason), says it on
  stderr when the setting was explicit, and the build runs at the host path. The client already
  handles this outcome (same-path P8). Native-protocol task 11.5's FreeBSD half is this
  change's task 2.4.

### H8. Output directories by nullfs

- As on Linux: in plain mode each output directory of `.acola` is made in the upper directory on
  the host's disk and mounted over the tree's directory, with `mount -t nullfs` from the script.
  A user mount needs the mount point owned by the user, so the FUSE file system reports the
  agent's uid and gid (H1's `OWNER`).
- An output directory a symlink leads out of the tree is not mounted (stderr says so): the kernel
  would record the mount at the link's target, outside `src`, where H4's unmount never looks. H4
  compares against `src` with symlinks resolved, as mounts are recorded.
- Alternative (D23 before this change): serve output directories from the host's disk inside
  acola's file system. Rejected for now: every write to them would cross FUSE, which is what
  output directories avoid; nullfs gives the kernel's speed, and the measured user mount works.

### H9. Errnos

- `acola_proto::errno::{to_wire, from_wire}`: identity on Linux; on FreeBSD and macOS one table of
  (host, Linux) pairs from `libc`'s constants, numbers up to 34 equal but for EDEADLK and EAGAIN,
  unknown ones EIO. The agent converts the client's ErrReply with `from_wire`; acola-local's
  `linux_errno` uses `to_wire` on every system, in place of macOS's own table.

### H10. Agent binaries and install

- The client reads `uname -sm` as `(system, arch)`: `Linux x86_64|amd64`, `Linux aarch64|arm64`,
  `FreeBSD amd64`. The agent is `acola-<system>-<arch>` beside the client, `<system>-<arch>/acola`
  in `dist/`, or the release's (cached as `~/.acola/agents/<version>/acola-<system>-<arch>`);
  the client is its own agent only for its own system and arch. `--install`'s self-test stays.
- Cross build: `scripts/build.sh HOST freebsd-x86_64` runs `cargo zigbuild --target
  x86_64-unknown-freebsd` on the Linux build host (zig ships FreeBSD's libc stubs)
  [v] 2026-12-18, task 1.4: an ELF for FreeBSD 14.0's ABI; `--install` ran it.
  A native build on a FreeBSD host (`cargo build`) is the fallback and how its tests run.
- Release: a `freebsd-x86_64` job builds with cargo-zigbuild on a Linux runner and uploads
  `acola-freebsd-x86_64` like the Linux agents.

## Risks / Trade-offs

- Builds of one tree wait for each other on FreeBSD (H5) → the same as overlay builds on Linux;
  `--stats` and the waiting line say so.
- Mounts are visible to the user's other processes during a build → only to that user (no
  `allow_other`), as D23 planned.
- An agent killed with SIGKILL leaves the build's processes until they fail on the dead mount,
  and one that stays off the tree until it ends (H3) → the next session clears the mounts.
- FreeBSD's FUSE lacks READDIRPLUS and parallel directory operations → more LOOKUPs; no
  performance gate in this change (a later environments task).

## Migration Plan

- Hosts: load `fusefs` and `nullfs` at boot and set `vfs.usermount=1` (docs/usage.md). No
  package. Then `acola --install HOST`.
- Older clients refuse a FreeBSD host as before ("no agent for a FreeBSD amd64 host").

## Runs

- Smoke suite (task 3.1), 2026-12-18, a macOS client against a FreeBSD 15.2 amd64 build host: 0
  failed, 3 skipped in 35 s. Skipped: "mount invisible outside the namespace" (FreeBSD hosts
  have no private mount namespace, H5) and the java checks (no mvn on the host). Ctrl-C ended the
  build in 2 ms. The C trees build with GNU make (`gmake` where the host has it).
- Refusals (task 3.2), same day: `overlay = true` printed "acola: the overlay mode is off on this
  host: FreeBSD hosts have no overlay file system acola can use" and `--stats` "overlay: off,
  refused by the host" (`overlay_refused` 1); `same_path = true` printed "acola: same_path is
  off: FreeBSD hosts have no private mount namespace; the build sees the tree at …/src" and
  `--stats` "same_path: off: FreeBSD hosts have no private mount namespace". Both builds
  succeeded.
- Process ends (task 3.3), same day: a build running `daemon sleep 600` left no `sleep 600`.

## Open Questions

- [?] Whether WRITEBACK_CACHE, which FreeBSD offers, is worth asking for (Linux does not ask);
  not in this change.
