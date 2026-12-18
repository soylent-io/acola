## MODIFIED Requirements

### Requirement: Refused modes on FreeBSD
On a FreeBSD build host the client's path SHALL be off, and the overlay mode SHALL be off where
`unionfs` is not loaded or the tree's upper directory is on a file system without whiteouts: the
build SHALL run in plain mode at the host path, `--stats` SHALL give the reason, and stderr SHALL
give it when the setting was explicit.

#### Scenario: Overlay asked for
- **WHEN** `.acola` has `overlay = true` and the build runs on a FreeBSD host without `unionfs`
  loaded
- **THEN** stderr says the overlay mode is off on this host because `unionfs` is not loaded,
  `overlay_refused` is 1 in `--stats`, and the build succeeds

#### Scenario: Upper directory on ZFS
- **WHEN** `.acola` has `overlay = true` and the tree's upper directory on the FreeBSD host is on
  ZFS
- **THEN** stderr says the overlay mode is off on this host because ZFS has no whiteouts, and the
  build succeeds in plain mode

#### Scenario: same_path explicit
- **WHEN** `.acola` has `same_path = true` and the build runs on a FreeBSD host
- **THEN** stderr says same_path is off because FreeBSD hosts have no private mount namespace,
  and the build runs at the host path

## ADDED Requirements

### Requirement: Overlay mode on FreeBSD
On a FreeBSD build host with `unionfs` loaded and the upper directory on UFS or tmpfs,
`overlay = true` SHALL run the build in the overlay mode, with the results, removals and host
outputs of the mode on Linux.

#### Scenario: Results and removals
- **WHEN** a build in the mode on a FreeBSD host writes a file and removes a local one
- **THEN** after the build the file is in the local tree, the removed one is gone from it, and
  `--stats` says `overlay: on`

#### Scenario: Host outputs
- **WHEN** a build in the mode with `outputs = ["obj"]` compiles into `obj/` and removes files
  there
- **THEN** the local `obj/` stays empty, and a later plain build can remove the directories the
  overlay build emptied

### Requirement: Directories renamed under unionfs
On a FreeBSD build host a build's removal of a directory the client has SHALL come back only
where the build listed that directory in the session; otherwise the local directory SHALL stay,
with a line on stderr that names it.

#### Scenario: Renamed directory
- **WHEN** a build in the mode on a FreeBSD host renames a directory of the client's tree without
  listing it
- **THEN** the local directory stays with its files, and stderr names it

#### Scenario: Removed directory
- **WHEN** a build in the mode on a FreeBSD host runs `rm -r` on a directory of the client's tree
- **THEN** the directory is gone from the local tree
