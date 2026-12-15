# Tasks

Needs native-protocol's M1 (`openspec/reference/project/execution-plan.md`, step S17); group 4
also needs persistent-mode. Tests run on a Windows 11 machine from the user against a Linux build host over a WAN link.

## 1. Groundwork and checks

- [ ] 1.1 Windows builds of acola's workspace (`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`), cross-built or built on the Windows machine, with `windows-sys`, `notify` and `gix`; verify that `acola --version` runs on Windows 11; record the method and the crates in design.md
- [ ] 1.2 On NTFS and on a ReFS Dev Drive, as a standard user: read the USN journal with `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`; check file-id stability across renames and ReFS's 128-bit ids; check `FileIdExtdDirectoryInfo`; record in design.md W2, W3 and W6
- [ ] 1.3 Windows' OpenSSH: version, whether `ControlMaster` works, its crypto library; send 64 MiB of random data to a Linux build host with each cipher and record the CPU per GB in native-protocol design.md D20; record in W7

## 2. Platform layer for Windows

- [ ] 2.1 Identity, listings and opens (design.md W2, W3) behind native-protocol's platform layer (D22); verify the "Junction out of the tree" scenario, and that a listing matches one made with `dir /a` for a tree of 10,000 files
- [ ] 2.2 Attributes (W4) and names (W5): modes, the executable bit from git's index and `exec` patterns, symlinks, UTF-16 names; verify the "Wrapper script from git" scenario and that a name with an unpaired surrogate is left out with a warning
- [ ] 2.3 Applier (W5): name checks, POSIX-semantics rename, retry on FAT; verify the "Reserved name" scenario, a case collision, and replacing an output an editor holds open
- [ ] 2.4 Journal and watcher (W6): USN token, CACHE_DELTA, `notify` live events, VALIDATE on gaps and on volumes without a journal; verify the "Warm start on Windows" and "Volume without a journal" scenarios
- [ ] 2.5 Console (W8): Ctrl-C, Ctrl-Break and console close, UTF-8 output to a console, bytes unchanged to pipes, the autocrlf warning; verify the "Ctrl-C on Windows" and "UTF-8 output" scenarios
- [ ] 2.6 same-path for a Windows client (change same-path P2, P9): a Windows path (`C:\...`) turns `same_path` off with a notice and the build runs at the host path; verify with a unit test of the client's path and the notice in a build; record whether a mapping is wanted

## 3. Gate

- [ ] 3.1 From Windows 11 to a Linux build host over a WAN link, on every corpus project (native-protocol task 1.5): the native-protocol smoke suite passes, project-requirements task 1.1's comparison with a run from a Mac shows the same local tree and exit code, and a second unchanged run sends no directory requests for directories the first run used (counter: directory requests); record wall times with and without a Dev Drive in design.md

## 4. Persistent mode on Windows

- [ ] 4.1 The daemon on a named pipe (W9) with the USN barrier (W6); verify that another user cannot open the pipe, and persistent-mode task 2.4's check (a file saved 1 ms before `acola CMD` is read in 1000 of 1000 runs) on Windows
- [ ] 4.2 `docs/usage.md`: a Windows section (installing, ssh, Dev Drive, `exec` patterns, persistent mode); verify by following it on a fresh Windows account
