# Proposal: Windows client

## Why

acola's clients are macOS and Linux. Developers on Windows have the same problem, a local machine
slower than a build host, and often a tree that must stay on Windows for their editor and tools.
WSL is no answer for a tree on a Windows volume: WSL 2 reaches it through a 9P file server, so
every file access from the Linux client would pay a second file-system hop before the network one.

## What Changes

- A native Windows client and local daemon: Windows 10 (1809 or later) and Windows 11, x86-64 and
  arm64, trees on NTFS and ReFS (Dev Drive), with Windows' own OpenSSH client. Build hosts stay
  Linux.
- The Windows part of native-protocol's local platform layer (D22): file ids, bulk listings, opens
  that follow no reparse point, the USN change journal, and live watching through the `notify`
  crate.
- Mapping Windows files to what a Linux build expects: the executable bit from git's index or
  configured patterns, symlinks, junctions shown as empty directories, UTF-16 names.
- Results Windows cannot hold (reserved names, characters, case collisions) are reported, as case
  collisions are on a Mac.
- Console: Ctrl-C reaches the build; UTF-8 output shows correctly in a console.
- Persistent mode on Windows: a named pipe for the daemon and the USN journal as its barrier.

## Capabilities

### New Capabilities

- `windows-client`: what holds for the client on Windows: platforms, tree boundaries, file
  attributes, names, change detection and the console.

### Modified Capabilities

None: the capabilities this builds on are not archived yet. platform-support (project-requirements)
lists Windows among the client platforms.

## Impact

- Code: the Windows part of `acola-local`'s platform layer, the applier's name checks, console
  handling in `acola`, and the Windows daemon socket. `exec` is a new key of
  `.acola`. Crates: `windows-sys`; `notify` with live watching.
- Builds: `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc` binaries.
- Hosts: a Windows 11 machine from the user for the tests; build hosts are unchanged.
- Order: after native-protocol's M1 (`openspec/reference/project/execution-plan.md`, step S17);
  the persistent-mode part after persistent-mode.
