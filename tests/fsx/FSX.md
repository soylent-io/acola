# File-system issues by severity for builds

From the correctness run of 2026-12-05 (acola 8f64023); details, repros and counts are in
[fs-correctness-2026-12-05.md](fs-correctness-2026-12-05.md) (§ = its issue number). Issues
fixed since are listed under "Fixed", with the commit. The suites were re-run on main 3bcc827
(Mac client sha256 b70fa15d…, agent 3c48bd8c…; the report's "Re-run on main"): every fix holds,
and nothing new was found. Release v26.12.0-rc0 is later and contains every fix listed here. Issues from the benchmark builds of the same day are included (no §).

The suites run as a harness: `run.sh ACOLA HOST TOOLS` (pjdfstest against a baseline run in
the same kind of user namespace, fsx, fsstress and the write-back scenario), with the tools from
`build-tools.sh`, each suite in the plain mode and then in the overlay mode; it fails on a
regression, with L1 and L2 expected (`pjdfstest-known.txt`) and O1 in the overlay mode (no hard
links compared, and no paths of `writeback-overlay-known.txt` against a local run). CI
runs it with the smoke suite from a runner to itself on x86_64 and aarch64
(`.github/workflows/fsx.yml`).

Severity is judged by what a build does: regular files, directories, symlinks and hard links.
Device nodes are out of scope. Within each section the more serious issue comes first.

## Open

| # | Issue | Effect on builds | Minimal repro (build command) | Kind | Where | § |
|---|---|---|---|---|---|---|
| L1 | No fallocate in any mode (EOPNOTSUPP) | glibc `posix_fallocate` and Go's linker fall back to writing; direct `fallocate(2)` callers fail; large outputs are slower | `fallocate -l 1M f` | gap, undocumented | no `fallocate` in `acola-remote/src/fuse.rs` | 8 |
| L2 | mkfifo and Unix-socket bind in the tree return EPERM | Test suites or tools that put a FIFO or socket in the source tree fail; most use /tmp | `mkfifo p` gives `Operation not permitted` | gap, undocumented | `acola-remote/src/fuse.rs` `mknod` | 5 |

## Documented, by design, or not applicable

| # | Issue | Status | § |
|---|---|---|---|
| O1 | Overlay mode: a hard link that was there before the build splits when the build changes one of its names, and the others keep the old content; links the build made may come back as separate files | by design of overlayfs without `index`; documented in `docs/usage.md`; `overlay = false` keeps links whole | — |
| M4 | Gradle could not read its own cache `executionHistory.bin` in the second warm JUnit 5 WAN run (8f64023) | not acola: a stale `executionHistory.bin` left in the tree by a failed warm-up, which the benchmark script did not clean; `bench` now cleans before the warm-up, and JUnit 5 WAN on 3bcc827 passes | — |
| L3 | Paths over the Mac's 1,024-byte PATH_MAX and symlink targets of 1 KiB or more are not applied | by design: exit 70 with the list | 10 |
| L4 | Device nodes (block, char) | out of scope; they need CAP_MKNOD and fail in the baseline too | 5 |
| L5 | pjdfstest's uid-switching and chown tests (5,289) | N/A: acola's namespace maps uid 0 only | — |
| L6 | Directory mtimes on the client are the apply time (explicit `touch` on dirs and symlinks does come back) | expected | — |

## Fixed

In a70f836, confirmed by the re-run on main 3bcc827, unless a row names another commit; the old
numbers are those of this file's first version (38b3655), or of the list above for later fixes.

| Was | Issue | Fix | § |
|---|---|---|---|
| new | A file on disk rewritten by the build and placed as a new file, then changed again under the id the build host knows it by, failed with ESTALE ("Stale NFS file handle", exit 70). Maven WAN warm: `dependencies.lst`, 5 test-repo jars and zips, `.mvn/.gitkeep`; JUnit 5 WAN: Gradle's `.gradle/noVersion/buildLogic.lock`, 8 times | The applier finds such a file by its old id; repro from the Mac to the build host: a lock file kept and rewritten 8 times, 0.2 s apart, from the second session on. Not C1's cause | — |
| C1 | A rewrite of a multiply-linked file landed on another name of the inode (the last one linked), not on the name written; removing that name lost the new content, exit 0. Also the 0-byte `git` and its 144 links in the WAN benchmark's git build (`rm -f git-X && ln git git-X` after `git` was written) | A rewritten file with other hard links is written in place once all its content is there, so every name gets it (design.md D13) | 1 |
| — | A rewrite of a hard-linked file that existed before the build split its links (documented D13 deviation) | The same change: every name, seen by the build or not, gets the content | 11 |
| M1 | Build-side st_nlink was the number of names the agent had seen, at least 1 | The client's count, changed by the build's links, unlinks and subdirectories; 0 for an open file without names | 3 |
| M2 | Results that couldn't be applied were listed as `?48bcea` or `unknown object 8000…` | A file gone from disk is named by its last known name; an operation on a file removed before its content arrived is not a failure | 2 |
| M3 | Names over 255 bytes were accepted on the build host, then failed to apply (exit 70) | ENAMETOOLONG on lookup, create, mkdir, symlink, link, unlink and rename | 4 |
| L2 | ctime was unchanged by rename, link and unlink | They set the object's ctime | 7 |
| L4 | Set-id bits on the Mac, in a directory whose group isn't the user's: setgid dropped for a new file, chmod failed whole for an existing one | Setgid is dropped in both cases, as Linux does | 9 |
| L5 | atime was reported as the mtime; utimensat's atime was dropped | An atime the build sets is kept and reported | 6 |
| L7 | Files came back with the build host's umask (002 there, 0664) instead of the client's (022 on the Mac, 0644) | In f7897d3: the build runs under the client's umask, sent in RUN. From the Mac to the build host (umask 002): a new file and directory are 0644 and 0755 under umask 022, 0664 and 0775 under 002, 0600 and 0700 under 077; the Mac write-back scenario differs in modes only for the set-id file of L4 | — |
| — | Plain mode, from v26.12.2 to v26.12.8: `open(O_TRUNC)` or `ftruncate` with no write after it left the mtime as it was (`: > stamp`); pjdfstest open/00.t 43. CI ran only the overlay mode since 2026-12-19 | The agent sets the mtime at every truncation that brings no time, also of an empty file | — |
| M5 | Intermittent: an output of 1 MiB or more written at the build's end (the write-back scenario's `dd … seek=3000000 conv=notrunc` on a pre-existing file) failed with `not applied: …: content never arrived`, exit 70; 3 of 8 write-back runs on main 284f881 | In 559c563: the agent sent EXIT while the file was being hashed, between its CLOSE_WRITE and its WDATA; it now waits for it. The write-back scenario passes 10 of 10 runs, and the full harness passes | — |

## What passed

- fsx: 14 of 14 on both clients, in both runs (buffered, mmap, O_DIRECT, 8 concurrent, about 5.8M ops), and
  the client's files match the build's byte for byte.
- Write-back scenario: everything on the re-run (the first run failed only for rewritten hard
  links). That covers the 21-link binary, rewritten hard links, rename over existing names, a
  name recreated 10 times, chmod, mtimes before the birth time and in the future, symlinks,
  empty directories, directory renames and type changes.
- fsstress: on the re-run, no entry differs from the build's view (Linux), and on the Mac only
  the long symlinks of L3 are missing.
- pjdfstest: identical per-test results from the Linux and Mac clients.
