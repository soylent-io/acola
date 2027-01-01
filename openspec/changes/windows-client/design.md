# Design: Windows client

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Context

native-protocol keeps everything platform-specific on the local side behind one layer (its D22),
with macOS and Linux behind it. This change adds Windows behind the same layer, and handles where
Windows differs from what a Linux build expects. The build host and the protocol do not change:
the remote sees NodeRefs, UTF-8 names and POSIX attributes from every client.

**Goals:** the same build results from Windows as from a Mac; no administrator rights; no WSL.

**Non-Goals:**

- Windows build hosts.
- Windows 10 before 1809 (no `AF_UNIX`, older OpenSSH), and FAT volumes beyond working slowly.
- Line-ending conversion: files pass as bytes.

## Decisions

### W1. A native client, not WSL

- The client is a native Win32 binary (`*-pc-windows-msvc`), for x86-64 and arm64.
- Rejected: the Linux client inside WSL 2 on a tree under `/mnt/c`. WSL 2 reaches Windows volumes
  through a 9P server, so every local file access pays an extra hop. A tree inside WSL's own ext4
  needs no Windows client: the Linux client works there as on any Linux machine.

- Method: the client crates (`acola`, `acola-link`, `acola-local`, `acola-proto`, `acola-tools`,
  `cargo-acola`) build for `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`; `acola-remote`, the
  agent, stays Unix only. `cargo xwin clippy --all-targets` on a Linux build host checks both
  targets, tests included [v] task 1.1.
- Crates: `windows-sys` for the system calls. Not `gix`: acola's own index parser, which the agent
  had, reads the modes (W4). Not `notify` yet: nothing takes live events before persistent-mode
  (W6). `aws-lc-rs` uses its prebuilt assembly, so no NASM is needed.
- The platform layer's Windows side is two files: `winfs.rs` holds the rules (names, ids, times,
  modes, listings, retries) as pure functions, tested on every platform; `windows.rs` only makes
  the system calls.

### W2. Identity, versions and opens

- NodeRef: 62 bits of `FileIdInfo`'s id, as the protocol has (native-protocol D3). An NTFS id loses
  the top two bits of its 16-bit reuse count; a ReFS id, 128 bits, is hashed with BLAKE3 rather
  than mapped, so the same file has the same NodeRef in every session [?] task 1.2. Birth time: CreationTime. Version: ChangeTime, which
  changes with content or attributes, in 100 ns units. Hard links: `NumberOfLinks`.
- Opens are relative to the parent's handle (`NtCreateFile` with a root directory handle) with
  `FILE_OPEN_REPARSE_POINT`, so no symlink or junction is followed, and `MAX_PATH` never applies.
  `OBJ_DONT_REPARSE` opens a path below the root in one call and refuses a reparse point anywhere
  in it [v] task 2.1.
- Handles are opened with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`, so acola never
  stops an editor from saving or renaming. An open file still blocks a rename of every directory
  above it, so uploads wait in temporary files in the tree's root, not beside their targets, and a
  directory is renamed with none of acola's own files open below it.

### W3. Listings

- `GetFileInformationByHandleEx` with `FileIdExtdDirectoryInfo` returns names, file ids, times,
  sizes and attributes in bulk, like `getattrlistbulk` on macOS; `FileIdBothDirectoryInfo` where
  the volume does not support it [?] task 1.2.
- NTFS updates a directory's copy of a file's size and times only when the file is closed, and only
  under the name it was opened by: a listing can be stale for a file held open or hard-linked. How
  often that shows as "changed here" [?] task 1.2. A listing has no link count; it reports 1.

### W4. Attributes for a Linux build

- Modes: directories 0755, files 0644, minus the write bits for read-only files.
- Executable: a file is 0755 when git's index records it as 100755 (read again when `.git/index` changes,
  looked at most every 500 ms; worktrees and submodules included; a split index is not read, with a
  warning), or when its path matches the `exec` patterns of acola's configuration
  (`exec` in `.acola`, default: none). Scripts such as `gradlew` are executable in git, so the common case needs no
  configuration.
- Symlinks pass as symlinks, with `\` turned into `/`. Windows has separate links to files and to
  directories: one acola makes is to a directory when its target is one at that time. Junctions, mount points and other reparse
  points show as empty, read-only directories, as mount points do on the other clients.
- Owner and group: the build's user, as from every client. Hidden and system attributes are
  ignored.
- Results: the executable bit of an output cannot be stored on Windows and is dropped; git's index
  keeps a tracked file's mode. Times are rounded to 100 ns.

### W5. Names

- Windows names are UTF-16 and travel as UTF-8. A name that is not valid UTF-16 (an unpaired
  surrogate) is left out of its listing, with a warning naming its directory.
- Directories are case-insensitive unless their case-sensitive flag is set; the layer reports it per
  directory, and lookups follow it, as on a case-insensitive Mac.
- A result Windows cannot hold is an apply error, and acola exits 70 with the list
  (native-protocol D13): characters `<>:"\|?*` and control characters, a trailing dot or space,
  reserved names (CON, PRN, AUX, NUL, COM1–COM9, LPT1–LPT9, with or without an extension), case
  collisions, and symlinks when the user may not create them (no Developer Mode).
- Applying: content to a temporary name, then `FileRenameInfoEx` with POSIX semantics, so a file
  another process holds open is still replaced. Where the volume refuses (FAT), a plain replace is
  used; what another process blocks is retried for up to 2 s, then it is an apply error.
- RENAME_EXCHANGE is three renames through a temporary name; an empty directory is replaced by
  removing it first. Neither is atomic on Windows.

### W6. Change journal and watching

Not built: the token and `CACHE_DELTA` need native-protocol's metadata cache (its group 6), and live
events need persistent-mode. Until then a session on Windows lists directories like the others.

- Journal: the USN journal, read with `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` (Windows 10 1709 and
  later), which needs no administrator rights [?] task 1.2, on NTFS and ReFS. Token: (volume
  serial number and journal id, USN). A new journal id or a wrapped journal is a gap: VALIDATE.
- Volumes without a journal (FAT, exFAT, network shares) work through VALIDATE only.
- Live watching: the `notify` crate (ReadDirectoryChangesW). A buffer overflow turns into a
  VALIDATE of the subtree.
- Barrier in persistent mode (persistent-mode D3): at RUN the daemon reads the USN journal up to its
  current end, which orders every change made before the command started. ReadDirectoryChangesW
  has no such point. Without a journal, the daemon runs VALIDATE over the open session's directories.

### W7. ssh on Windows

- Without a master, each lane starts an ssh of its own, on every platform's code path for lanes, and
  acola passes no `Control*` options.
- acola uses Windows' OpenSSH client (`System32\OpenSSH\ssh.exe`; 9.5p2 with LibreSSL 3.8.2 on
  Windows 11 25H2 [v] task 1.3), or the `ssh` the user's
  configuration names.
- Windows' OpenSSH has no connection multiplexing (`ControlMaster`) [?] task 1.3. Each one-shot run
  then opens a new connection (1.8 s to a 2-CPU build host at 121 ms, against ≈ 275 ms over a master [v]
  native-protocol design.md Context), and lanes over ssh are separate connections. Persistent mode
  and direct sockets (native-protocol D17) avoid this, and acola suggests them once on Windows.
- Ciphers: Windows' OpenSSH is its own row in native-protocol's cipher table (D20) [?] task 1.3.

### W8. Console, signals and output

- Ctrl-C and Ctrl-Break (`SetConsoleCtrlHandler`) send SIGNAL INT; closing the console sends HUP.
  ssh runs in a process group of its own, which Ctrl-C does not reach; Ctrl-Break and a close may
  still end it, and the build with it [?] task 2.5.
  Windows ends the process some seconds after a close, which is all the time the session has to end.
- Output to a console is decoded as UTF-8 and written with `WriteConsoleW`, invalid sequences
  replaced, so the build's output shows correctly whatever the console's code page. To a pipe or a
  file it is written unchanged.
- No line-ending conversion. A tree checked out with `core.autocrlf=true` gives Linux tools CRLF
  files; acola warns once per tree when git's configuration says so.

### W9. Files and the daemon

- Configuration and keys in `%APPDATA%\acola`, the private key with an ACL for the user only;
  caches and traces in `%LOCALAPPDATA%\acola`.
- The persistent-mode daemon listens on `\\.\pipe\acola-<user SID>`, created with
  `FILE_FLAG_FIRST_PIPE_INSTANCE` and a DACL for the user's SID only, so no other user can open it
  or squat on its name. It starts on demand or from a Task Scheduler logon task.

## Risks / Trade-offs

- [Antivirus scanning every output as it is applied] → apply time shows in `--stats`; a Dev Drive
  (ReFS, scanned asynchronously) is recommended for build trees [?] task 3.1.
- [No ssh multiplexing makes one-shot starts slow] → persistent mode or direct sockets (W7).
- [The executable bit comes from git or configuration] → a file outside git that must be executable
  needs an `exec` pattern; the error a build gets ("permission denied") names the file.
- [CRLF checkouts] → a warning only (W8); converting bytes would change content hashes and
  break the same-results requirement.

## Migration Plan

- After native-protocol's M1 (`openspec/reference/project/execution-plan.md`, step S17), the
  one-shot client: tasks 1–3. Persistent mode on Windows after persistent-mode: task 4.

## Open Questions

- Which Windows machine (x86-64, and arm64 if available) can the user provide for tests?
- Should acola offer to install the logon task for the daemon?
