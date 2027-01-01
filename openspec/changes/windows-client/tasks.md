# Tasks

Needs native-protocol's M1 (`openspec/reference/project/execution-plan.md`, step S17); group 4
also needs persistent-mode. Tests run on a Windows 11 machine from the user against a Linux build host over a WAN link.

A task is ticked when its check has run on Windows. What is built and tested without one: see each
task's "Built" line. `crates/acola-local/src/windows_tests.rs` holds the tests for Windows, run by
`cargo test -p acola-local` there.

## 1. Groundwork and checks

- [x] 1.1 Windows builds of acola's workspace (`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`), cross-built or built on the Windows machine, with `windows-sys` (no `notify` or `gix`: design.md W1); verify that `acola --version` runs on Windows 11; record the method and the crates in design.md
  - `.github/workflows/windows.yml` builds and tests both on Windows: arm64 on Windows 11, x86-64 on Windows Server 2025.
- [ ] 1.2 On NTFS and on a ReFS Dev Drive, as a standard user: read the USN journal with `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`; check file-id stability across renames and ReFS's 128-bit ids; check `FileIdExtdDirectoryInfo`; record in design.md W2, W3 and W6
  - Done in CI, as an administrator: ids keep across renames on NTFS and ReFS. Left: the journal, a standard user, which listing class each volume answers.
- [ ] 1.3 Windows' OpenSSH: version, whether `ControlMaster` works, its crypto library; send 64 MiB of random data to a Linux build host with each cipher and record the CPU per GB in native-protocol design.md D20; record in W7
  - Done: the version (W7). Left: the rest, which needs a build host.
- [ ] 1.4 Release downloads: `acola.exe` for both architectures, the C runtime linked in, as .zip files with the agents beside it (`release.yml`, `scripts/package.sh`); verify that an unpacked .zip runs and installs its agent from a Windows 11 without the Visual C++ runtime
  - Built. Left: a run of the workflow, and the check.

## 2. Platform layer for Windows

- [x] 2.1 Identity, listings and opens (design.md W2, W3) behind native-protocol's platform layer (D22); verify the "Junction out of the tree" scenario, and that a listing matches one made with `dir /a` for a tree of 10,000 files
  - `windows_tests.rs` passes on NTFS, ReFS and FAT32 (no junctions there).
- [ ] 2.2 Attributes (W4) and names (W5): modes, the executable bit from git's index and `exec` patterns, symlinks, UTF-16 names; verify the "Wrapper script from git" scenario and that a name with an unpaired surrogate is left out with a warning
  - Built; `windows_tests.rs` passes on NTFS, ReFS and FAT32. Left: `gradlew` in a build.
- [ ] 2.3 Applier (W5): name checks, POSIX-semantics rename, retry on FAT; verify the "Reserved name" scenario, a case collision, and replacing an output an editor holds open
  - Built; `windows_tests.rs` passes on NTFS, ReFS and FAT32. Left: exit 70 in a build.
- [ ] 2.4 Journal and watcher (W6): USN token, CACHE_DELTA, `notify` live events, VALIDATE on gaps and on volumes without a journal; verify the "Warm start on Windows" and "Volume without a journal" scenarios
  - Blocked: the token and CACHE_DELTA on native-protocol's metadata cache (its group 6), live events
    on persistent-mode. Neither exists, so there is nothing to plug into.
- [ ] 2.5 Console (W8): Ctrl-C, Ctrl-Break and console close, UTF-8 output to a console, bytes unchanged to pipes, the autocrlf warning; verify the "Ctrl-C on Windows" and "UTF-8 output" scenarios
  - Built, with the decoder and the warning unit-tested. Left: both scenarios.
- [ ] 2.6 same-path for a Windows client (change same-path P2, P9): a Windows path (`C:\...`) turns `same_path` off with a notice and the build runs at the host path; verify with a unit test of the client's path and the notice in a build; record whether a mapping is wanted
  - Built: the notice shows when `same_path = true` is set, otherwise `--stats` says why; the path
    is unit-tested. Left: the notice in a build.

## 3. Gate

- [ ] 3.1 From Windows 11 to a Linux build host over a WAN link, on every corpus project (native-protocol task 1.5): the native-protocol smoke suite passes, project-requirements task 1.1's comparison with a run from a Mac shows the same local tree and exit code, and a second unchanged run sends no directory requests for directories the first run used (counter: directory requests); record wall times with and without a Dev Drive in design.md

## 4. Persistent mode on Windows

- [ ] 4.1 The daemon on a named pipe (W9) with the USN barrier (W6); verify that another user cannot open the pipe, and persistent-mode task 2.4's check (a file saved 1 ms before `acola CMD` is read in 1000 of 1000 runs) on Windows
- [ ] 4.2 `docs/usage.md`: a Windows section (installing, ssh, Dev Drive, `exec` patterns, persistent mode); verify by following it on a fresh Windows account
