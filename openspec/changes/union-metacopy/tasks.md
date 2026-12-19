# Tasks

Step S22, after union-async. Unit tests on any Unix; the smoke suite from a client to a macOS
build host and to a Linux build host.

## 1. Union

- [ ] 1.1 Metadata copies (design.md C1): a mode or times change of a lower-only file makes a stub with the xattr, the lower size as a hole and the new attributes; verify with union unit tests over the fake lower layer (no lower read for chmod or utimes, getattr gives the new attributes, a read-only open reads the lower content) and, on a macOS build host, the stub's allocated size
- [ ] 1.2 Completing a copy (C2): writes, truncation to a non-zero size, rename and link complete the stub with its attributes; `O_TRUNC` and truncation to 0 read nothing; verify with union unit tests (lower reads counted, mode and mtime kept, the xattr gone, a stub at its lower path after each step)
- [ ] 1.3 Copy-back (C3): stubs come back as SETATTR, `same_as_upper` compares the mode, a stub over a changed client file is a conflict; verify with overlay unit tests (a stub sends attrs and no put, a mode-only change on a plain upper file is sent, a stub conflict keeps the client file) and replay tests for `attrs`

## 2. Checks

- [ ] 2.1 The smoke suite from a client to a macOS build host in the overlay mode, with a check that `chmod +x` on a client script comes back: 0 failed, no overlay skip
- [ ] 2.2 The same smoke check against a Linux build host on overlayfs: the mode change comes back; and whether a mount with `metacopy=on,userxattr` is refused there (design.md Context)
- [ ] 2.3 macos-overlay task 2.3's comparison again on a macOS build host: corpus project git, counters the wall time of a no-op build and the setattr reply time in `--stats`; waits for the user's confirmation; record in design.md

## 3. Later environments

- [ ] 3.1 A FreeBSD build host: the smoke check of 2.2 on unionfs, and `unionfs_setattr`'s copy-up read in the host's source (design.md Context); blocks nothing
