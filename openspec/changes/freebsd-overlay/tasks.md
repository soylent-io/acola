# Tasks

Needs freebsd-host (S19) and overlay-mode. Unit tests run on a Linux build host and natively on a
FreeBSD build host (`unionfs` loaded); the smoke suite runs from the client against both.

## 1. Agent

- [ ] 1.1 The upper layer on FreeBSD (design.md G2): `list` by `getdirentries`, whiteouts in `meta`, `remove` by `undelete`, `remove_all` through `list`, `UF_OPAQUE`; verify with an acola-remote test on a FreeBSD build host against a real `unionfs` upper directory
- [ ] 1.2 Whiteouts in host outputs (G3): `Disk::clear_whiteouts`, called after a session in the mode and at the start after an interrupted one; verify with overlay unit tests on the fake disk
- [ ] 1.3 Mount order and stale mounts (G4): newest first at one path; mounts cleared before the session's start; verify with the mount-order unit test on fake mount lists
- [ ] 1.4 Renamed directories (G5): the record of directories the kernel opened, the guard in copy-back and in a reconcile, the stderr line; verify with overlay unit tests (a whiteout over a client directory, listed and not, live and in a reconcile, guard off) and an fs test of the record
- [ ] 1.5 The mount (G1): `freebsd.sh` mounts `unionfs` after its checks, with the refusal lines; verify with the smoke suite (task 2.1) and a tree with the upper directory on a file system without whiteouts or with `unionfs` unloaded, by hand

## 2. Gates

- [ ] 2.1 Smoke suite: overlay-mode checks (results and a removal come back, host outputs stay, `--stats` says `overlay: on`, a renamed directory stays, a plain build after the mode removes a directory the overlay build emptied); run against a Linux and a FreeBSD build host
- [ ] 2.2 Stress run on a FreeBSD build host in the mode: a large build (acola itself with Cargo), hard links, mmap, the FUSE session ending under the union; record in design.md
- [ ] 2.3 Docs: `docs/usage.md`'s overlay mode on FreeBSD (requirements, the rename caveat), freebsd-host design.md H6's pointer; the build host's `unionfs_load`
