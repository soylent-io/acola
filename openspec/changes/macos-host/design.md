# Design: macOS build hosts

## Context

- native-protocol D23 keeps the remote code to POSIX and FUSE, with Linux-only parts behind the
  remote platform layer (`acola-remote/src/platform/`). On Linux the agent runs `unshare` with the
  namespace script (`ns.sh`): a user, mount and PID namespace, `/etc/passwd` with the host home,
  the FUSE mount made inside and its descriptor sent back, output directories bind-mounted from
  the upper directory, the overlay (change overlay-mode) and the client's path (change same-path).
- macOS has none of these namespaces, no bind mounts and no overlayfs. It has FUSE only through
  third-party software.
- Change freebsd-host (S19) added FreeBSD first, with the parts both need: errno on the wire,
  host detection by `uname -sm`, the agent modules' gates, the FUSE owner, `end_build` and
  `PRIVATE_MOUNTS`. macOS builds on them.

## Decisions

### M1. FUSE backend: macFUSE, mounted through its helper

- macFUSE 5 (open-source user space, closed-source kernel extension; MacPorts, Homebrew or its
  package) has two backends: the kernel extension (VFS), and FSKit (macOS 15.4+), which needs no
  kernel extension but must be enabled in System Settings once [v] (macFUSE wiki "FUSE Backends",
  2026-12-18). The kernel backend needs the extension allowed in System Settings and a reboot, on
  Apple Silicon also reduced security.
- The agent links no libfuse: `fuser` is built with `macos-no-mount` and serves a descriptor
  through `Session::from_fd`, as on Linux. To get it, the agent runs macFUSE's helper
  `/Library/Filesystems/macfuse.fs/Contents/Resources/mount_macfuse -o OPTS SRC` the way macFUSE's
  libfuse does (`lib/mount_darwin.c`): one end of a socket pair inherited at the fd number in
  `_FUSE_COMMFD`, `_FUSE_COMMVERS=2`, `_FUSE_CALL_BY_LIB=1`, `_FUSE_DAEMON_PATH` the agent's path;
  the helper sends the device descriptor (SCM_RIGHTS), then a 32-bit status once the mount is
  done [v] libfuse's side (source, 2026-12-18); the helper's side with the kernel backend: the
  descriptor, then the status, and the mount is up once it comes [v] (M7).
- Backend: the kernel extension only. The helper ignores `backend=fskit` and mounts with the
  kernel extension; macFUSE's libfuse mounts FSKit through `MFMount.framework` instead [v] (M7).
  Mounting through that framework without libfuse is task 4.1. A failed mount ends the session
  with one message naming macFUSE and how to allow its kernel extension.
- Options: `fsname=acola`, `volname=acola`, `noappledouble` and `noapplexattr` (Finder and
  Spotlight files are not the build's), `nobrowse` (not shown in Finder), `daemon_timeout` long
  enough for a WAN read (D10's timeouts) [?] task 4.3, `iosize` 1 MiB as Linux's `max_read`.
- Considered:
  - Apple's FSKit directly: a file system as a signed app extension, written against FSKit's
    Swift/Objective-C API, not FUSE; a second file-system implementation and an app bundle to
    install. Rejected; macFUSE's FSKit backend gives the same no-kext path through FUSE.
  - FUSE-T: NFS loopback with a FUSE front, closed source, attribute caching by timeout instead of
    invalidations (D23's alternatives). Rejected.
  - Linking macFUSE's libfuse (`fuser` default on macOS): a build-time dependency on macFUSE's
    headers and pkg-config on every machine that builds the agent, including Linux cross builds
    of release binaries. Rejected.

### M2. Isolation and mount path

- No mount namespace: the mount is at `~/.acola/work/<tree id>/src` for every process of the host
  user. macFUSE refuses every other user, root included, without `allow_other` [v] (macFUSE wiki
  "Mount Options", 2026-12-18), which acola never passes.
- The build runs as the host user; the file system's files are owned by the agent's uid and gid
  (`platform::owner`), not by uid 0 of a user namespace. `/etc/passwd` needs no change.
- The agent unmounts (`unmount(2)` with `MNT_FORCE`) in `end_build`, after the build's processes
  are gone. At the start, and when a tree is removed, `clear_mounts` removes a mount left on `src`
  by a killed agent: a dead macFUSE mount fails every call, and `unmount` with `MNT_FORCE` removes
  it [v] (M7).
- Mounts are global to the host user (`PRIVATE_MOUNTS` false), so builds of one tree take turns,
  as on FreeBSD (freebsd-host H5).

### M3. Ending every process

- Linux ends a build with its PID namespace and `PR_SET_PDEATHSIG`. macOS has neither (and no
  `procctl` reaper as FreeBSD).
- The build's script runs in a process group of its own, as `unshare` does. A signal goes to every
  member of the group but its leader (the script), as on Linux; members come from
  `proc_listpids(PROC_PGRP_ONLY)`.
- Killing the build kills the group, then every descendant of the script found through
  `proc_listchildpids`, recursively, first stopping each (SIGSTOP) so none forks meanwhile.
  Descendants that left the group (`setsid`, a daemonizing build server) and were reparented to
  launchd before this walk escape; that is a documented limit of macOS hosts.
- The agent's death: a guard in the script blocks on a pipe whose write end only the agent holds
  (fd 4); at its end of file it unmounts the tree and kills the group. `end_build` closes the
  write end too. It ignores the build's signals, and the script
  ends it when the build ends.

### M4. Linux features per feature

| Feature | macOS | How it shows |
|---|---|---|
| User namespace, uid 0 in it | none: the host user | — |
| Mount namespace (tree seen by the build only) | substitute: the host user only (M2) | — |
| PID namespace, `PR_SET_PDEATHSIG` | substitute: process group, descendants, guard (M3) | — |
| `/etc/passwd` with the host home | not needed | — |
| Output directories as bind mounts | substitute: they come back to the client like other writes | stderr, once per session with output directories |
| Overlay mode (`overlay = true`) | refused: plain mode | stderr: "the overlay mode is off on this host: macOS has no overlayfs"; `PLAIN` as for any refused overlay |
| `same_path` | refused: the host path (same-path P9) | `--stats` `same_path: off: macOS hosts have no private mount namespace`; stderr when explicit |
| FUSE over io_uring, `FUSE_NO_OPEN`, passthrough | none (Linux kernel FUSE only) | — |
| FUSE invalidations | kernel extension: yes [?] task 4.1 (acola sends one only for a stale append); FSKit backend, when supported (task 4.1): none (wiki: "The FUSE notification API is not supported, yet"), so timeouts 0 there | — |
| Boot id (overlay-mode blackouts) | `kern.bootsessionuuid` | — |
| `syncfs` | `fsync` of the directory (already the non-Linux path) | — |

- Output directories: FreeBSD mounts them with nullfs, which macOS lacks for unprivileged users.
  Serving them from the host's disk through acola's file system (D23) keeps them on the host; it
  is a change of its own. Until then correctness comes first: the build still works, it only sends
  more back.

### M5. Reaching the host

- ssh: the Mac's Remote Login (a System Settings switch, no sshd configuration), the agent in
  `~/.acola/bin/acola-agent`, as on Linux. A connect command (`--connect`) works unchanged.
- Socket mode (native-protocol S8) is not built yet; when it is, D23's row has macOS run the
  listener as a launchd agent.
- Agent selection: `uname -sm` `Darwin x86_64` and `Darwin arm64` map to `acola-macos-<arch>`
  beside the client, `dist/macos-<arch>/acola`, or the release; a macOS client of the host's
  architecture sends itself.

### M6. Platform layer shape

- `platform/macos.rs` implements what `platform/freebsd.rs` exports to `agent.rs`: `launch`,
  `signal_build`, `kill_build`, `end_build`, `clear_mounts`, `owner`, `boot_id`,
  `PRIVATE_MOUNTS` and `samepath`; the shared helpers stay in `platform/mod.rs`.
- The build's script (`macos.sh`) does what `ns.sh` does after the mounts: the notices, `PLAIN`'s
  mode line, the guard, then the build. It starts once the agent says the mount is up, since
  macFUSE's mount completes only after the agent answers INIT.

### M7. Checked on the development Mac

- [v] (2026-12-18, macOS 26.7, Intel, macFUSE 5.5.0 from MacPorts): `mount_macfuse` is setuid
  root. With neither backend enabled it exits 1 with "the file system is not available" before
  sending a descriptor, for the kernel backend and with `backend=fskit`; the agent reports both and
  the session fails before the build, as the spec's "macFUSE missing" says.
- [v] (same): the port installs macFUSE under `/opt/local` with a symlink in `/Library/Filesystems`.
  Its FSKit modules register only once `macfuse.app` has run; turning them on in System Settings
  failed, and `load_macfuse` exited 1. Whether macFUSE's own package avoids both [?] task 4.1.
- [v] (2026-12-18, same Mac, the kernel extension allowed and the Mac restarted): the extension
  loads at the first mount. The helper sends the descriptor, then the status; the tree is mounted
  `macfuse, nodev, nosuid, synchronous, nobrowse`, for the host user only. Client edits between
  runs reach the next build; appends in a build work.
- [v] (same): `kill -9` of the agent: the guard ends the build and unmounts within 3 s. With the
  guard killed too, the mount stays and fails every call; the next session removes it and builds.
- [v] (2026-12-18, same): `mount_macfuse -o backend=fskit` mounts with the kernel extension, as
  without the option. macFUSE's libfuse mounts FSKit itself through `MFMount.framework`; a
  libfuse3 test file system with `-o backend=fskit` failed with "File system extension not
  found" while the module was not enabled, even after macOS's prompt was allowed.
- [v] (same): the smoke suite over ssh to the Mac itself: 0 failed; skipped: output directories
  kept on the host, the mount namespace, Go and Java (not installed). Output directories named in
  `.acola` were missing on the host, which broke a Makefile that writes into them: the script now
  makes them, as Linux and FreeBSD do.
- [v] (2026-12-19, a macOS 26.7 VM on emulated x86_64 hardware, macFUSE 5.5.0 kernel extension):
  the smoke suite from a Mac client over ssh: 0 failed, the same 8 skipped. The extension loaded
  only after it was allowed in System Settings and the VM restarted; before that the mount timed
  out and the session ended with the install message.

## Risks / Trade-offs

- [A build server that daemonizes escapes M3] → documented; Linux hosts keep the PID namespace.
- [The tree visible to all the host user's processes] → the same user only; a dedicated build
  user on shared Macs.
- [macFUSE's kernel extension needs a reboot and, on Apple Silicon, reduced security] → the FSKit
  backend needs neither, once acola mounts through it (task 4.1); until then the kernel extension
  is required.
- [Output directories come back] → correct but slower for target-heavy builds until the shared
  change serves them from the host's disk.
