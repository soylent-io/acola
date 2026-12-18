# Tasks

Needs native-protocol S5. Unit tests run on a Linux build host and natively on a FreeBSD build
host; the smoke suite runs from the client against a FreeBSD build host (amd64, `fusefs` and
`nullfs` loaded, `vfs.usermount=1`, Rust through rustup in the user's home).

## 1. Shared groundwork

- [x] 1.1 Errnos (design.md H9): `acola_proto::errno` with `to_wire` and `from_wire`, the agent's conversion of ErrReply; verify with acola-proto unit tests (identity on Linux; on FreeBSD each table pair both ways, EAGAIN, ENOTEMPTY, an unknown errno to EIO) and an acola-remote test that an ErrReply's ENOTEMPTY reaches FUSE as the host's
- [x] 1.2 Platform layer split (H1): the code both systems share moved from `platform/linux.rs` to `platform/mod.rs`, `end_build`, `OWNER`, `boot_id` and `PRIVATE_MOUNTS`, the agent modules and `acola`'s agent subcommands built on Linux and FreeBSD; verify with the workspace's tests on a Linux build host, unchanged
- [x] 1.3 Host detection (H10): `uname -sm` to system and architecture, agent names and candidates per system, the release cache's name, the client as its own agent only for its own system; verify with acola unit tests (`FreeBSD amd64`, `Linux arm64`, `FreeBSD arm64` and `Darwin x86_64` refused, candidates for `freebsd-x86_64`, the cache's file name)
- [x] 1.4 Cross build (H10): `scripts/build.sh HOST freebsd-x86_64` with cargo-zigbuild; verify by building on a Linux build host and running `acola agent --version` on a FreeBSD build host; if zig cannot link it, a native build there, and record which in design.md

## 2. FreeBSD platform layer

- [x] 2.1 Local layer (`acola-local/src/platform/freebsd.rs`): stat with birth time, opens that follow no link (one component at a time), `renameat`, modes, the volume id from `f_fsid`, the portable listing, `to_wire` errnos; verify with acola-local's unit tests on a FreeBSD build host
- [x] 2.2 FUSE mount and launch (H2, H3, H5): `nmount` of `fusefs` by the agent, the reaper, PDEATHSIG, the FreeBSD script with output directories by nullfs (H8) and the overlay refusal (H6), `signal_build`, `kill_build`, `end_build`, the exclusive tree lock; verify with acola-remote unit tests on a FreeBSD build host (the subtree filter from fake `pidinfo` entries; a reaper subtree with a `daemon` grandchild killed; mounts below a path ordered deepest first from fake `statfs` entries), and the smoke suite (task 3.1)
- [x] 2.3 Mount cleanup (H4): unmount below `src` at the end and at the start; verify with an acola-remote unit test on fake mount lists (order, `MNT_FORCE` after a failed plain unmount, nothing outside `src`), and on a FreeBSD build host `mount` showing nothing below `~/.acola/work` after the smoke suite
- [x] 2.4 same-path (H7): the FreeBSD helper's `off:` outcome and stderr line; verify with an acola-remote unit test of the outcome file and line, explicit and not (native-protocol task 11.5's FreeBSD half)
- [x] 2.5 Owner and boot id (H1): `OWNER` from `geteuid`/`getegid`, `boot_id` from `kern.boot_id`; verify with acola-remote unit tests on a FreeBSD build host (the owner is the test's uid; the boot id is stable across calls and not empty)

## 3. Gates

- [x] 3.1 The smoke suite from the client against a FreeBSD build host: every check passes or is skipped with a FreeBSD reason; record the run in design.md
- [x] 3.2 Refusals end to end: a tree with `overlay = true` and one with `same_path = true` build on a FreeBSD build host with the lines of the spec and `overlay_refused` 1 in `--stats`; verify by the recorded output
- [x] 3.3 Process and mount ends (H3, H4): a build that leaves `daemon sleep 600` leaves no `sleep 600`; a build whose agent is killed with SIGKILL: how long its processes live, and the next build of the tree starts with its mounts cleared; record both in design.md
- [x] 3.4 Docs: `docs/usage.md`'s build host requirements for FreeBSD (modules, sysctl, what is refused) and native-protocol design.md D23's FreeBSD column as built; verify by reading against design.md

## 4. Later environments

- [ ] 4.1 A FreeBSD arm64 build host: the agent cross-built for `aarch64-unknown-freebsd`; verify the smoke suite there
- [ ] 4.2 Native-protocol task 5.9's comparison from a client to a FreeBSD build host over a WAN link, and FreeBSD's `src` buildkernel through acola on it; record in design.md
- [ ] 4.3 Overlay mode on FreeBSD through `unionfs` (design.md H6): an upper-layer reader for `DT_WHT` whiteouts and `UF_OPAQUE` directories behind `Disk`, whiteout-aware cleanup, the mode refused where the upper directory is not on UFS, `unionfs` loaded at boot; verify with overlay-mode's unit tests on fakes of both layouts, the smoke suite's overlay checks against a FreeBSD build host, and a stress run (a large build, hard links, mmap, the FUSE session ending under the mount)
