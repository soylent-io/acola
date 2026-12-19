# fuse-union Specification

## Purpose
The overlay mode on a build host without an unprivileged union mount (macOS): acola's own file
system serves the tree as a union of the client's tree and an upper directory on the host's disk,
with the semantics of overlayfs and unionfs, and kernel unions stay in use where a host has them.

## Requirements

### Requirement: Overlay mode on hosts without a union mount
On a build host whose platform has no union mount for an unprivileged user, a build with
`overlay = true` SHALL run in the overlay mode, with the agent's file system serving the union of
the client's tree and the tree's upper directory on the host's disk.

#### Scenario: Objects stay on a macOS host
- **WHEN** a client with `overlay = true` and `outputs = ["**/*.o"]` builds a C project against a
  macOS build host
- **THEN** `--stats` says `overlay: on`, the object files stay on the host, and the other results
  come back to the client after the build

#### Scenario: Interrupted build
- **WHEN** such a build is killed mid-write and the next build of the tree starts
- **THEN** the next build reconciles the upper directory as on a Linux host, and no local edit is
  lost

### Requirement: Union semantics
The agent's union SHALL behave as overlayfs without `redirect_dir`, `metacopy` and `index`.

#### Scenario: Changing a client file
- **WHEN** the build writes, truncates, renames or changes the mode of a file it read from the
  client
- **THEN** the file is copied whole to the upper directory first, and the client's file is not
  changed during the build

#### Scenario: Removing a client file
- **WHEN** the build removes a file that exists on the client
- **THEN** the build no longer sees it, and the copy-back removes it on the client

#### Scenario: Renaming a client directory
- **WHEN** the build renames a directory that has entries from the client
- **THEN** the rename fails with `EXDEV`

### Requirement: Kernel unions where the host has them
On Linux and FreeBSD build hosts, the overlay mode SHALL keep its overlayfs and unionfs mounts.

#### Scenario: Linux host
- **WHEN** a client builds with `overlay = true` against a Linux build host
- **THEN** the build runs on overlayfs as before
