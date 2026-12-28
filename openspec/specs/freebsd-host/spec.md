# freebsd-host Specification

## Purpose
What a FreeBSD build host needs and gives: the tree through fusefs without privileges, every
process of a build ended and its mounts removed, and what is off there (overlay mode, the
client's path) and why.

## Requirements

### Requirement: Builds on a FreeBSD build host
acola SHALL run a build on a FreeBSD build host with `fusefs` and `nullfs` loaded and
`vfs.usermount=1`, with the tree mounted through FUSE without privileges and without copying
it to the host's disk.

#### Scenario: Smoke suite
- **WHEN** the smoke suite runs against a FreeBSD build host
- **THEN** every check passes or is skipped with a reason that names FreeBSD

#### Scenario: Missing kernel support
- **WHEN** `fusefs` is not loaded or `vfs.usermount` is 0 on the host
- **THEN** the build fails before it starts, with an error that names the mount and the cause

### Requirement: Every process of a build ends with it
On a FreeBSD build host every process the build started SHALL end when the build ends, when the
client interrupts it, and when the connection drops, also a process that left the build's
process group or session.

#### Scenario: Daemon left by the build
- **WHEN** the build command starts `daemon sleep 600` (a new session) and exits
- **THEN** no `sleep 600` runs on the host once acola has exited

#### Scenario: Ctrl-C
- **WHEN** the user presses Ctrl-C during a build on a FreeBSD host
- **THEN** the build's processes get SIGINT, and every one still running a second later is killed

### Requirement: Mounts end with the build
The tree's mounts on a FreeBSD build host SHALL be gone once the build has ended, and a mount
left by an agent that was killed SHALL be removed by the next session of the tree.

#### Scenario: After a build
- **WHEN** a build on a FreeBSD host has ended
- **THEN** `mount` on the host lists nothing below `~/.acola/work`

### Requirement: One build of a tree at a time on FreeBSD
Two sessions of one tree on one FreeBSD build host SHALL NOT build at once: the second SHALL wait
until the first has ended.

#### Scenario: Two builds
- **WHEN** a second build of a tree starts while the first runs on the same FreeBSD host
- **THEN** it starts once the first has ended, and both succeed

### Requirement: Output directories on the host's disk
Output directories named in `.acola` SHALL stay on a FreeBSD build host's disk, as on Linux.

#### Scenario: Cargo target
- **WHEN** a Cargo tree with `pull_files = ["!target/"]` is built on a FreeBSD host
- **THEN** the local `target/` holds only what `pull_files` names, and the second build compiles
  nothing

### Requirement: Refused modes on FreeBSD
On a FreeBSD build host the client's path SHALL be off, and the overlay mode SHALL be off where
`unionfs` is not loaded, the tree's upper directory is not on UFS, or the host's entry in the
client's `config.toml` lacks `overlay = true`: the build SHALL run in plain mode at the
host path, `--stats` SHALL give the reason, and stderr SHALL give it when the setting was
explicit.

#### Scenario: Overlay asked for
- **WHEN** `.acola` has `overlay = true` and the build runs on a FreeBSD host without `unionfs`
  loaded
- **THEN** stderr says the overlay mode is off on this host because `unionfs` is not loaded,
  `overlay_refused` is 1 in `--stats`, and the build succeeds

#### Scenario: Upper directory on ZFS
- **WHEN** `.acola` has `overlay = true` and the tree's upper directory on the FreeBSD host is on
  ZFS
- **THEN** stderr says the overlay mode is off on this host because unionfs needs the upper
  directory on UFS, and the build succeeds in plain mode

#### Scenario: Host entry without overlay
- **WHEN** `.acola` has `overlay = true` and the FreeBSD host's entry in `config.toml` lacks
  `overlay = true`
- **THEN** stderr says the overlay mode is off on this host and how to turn it on,
  `overlay_refused` is 1 in `--stats`, and the build succeeds in plain mode

#### Scenario: same_path explicit
- **WHEN** `.acola` has `same_path = true` and the build runs on a FreeBSD host
- **THEN** stderr says same_path is off because FreeBSD hosts have no private mount namespace,
  and the build runs at the host path

### Requirement: Errnos keep their meaning
An error the client returns for a file operation SHALL reach the build on any build host as the
same error in the host's numbering.

#### Scenario: Directory not empty
- **WHEN** the build removes a non-empty directory whose listing came from the client, and the
  client answers ENOTEMPTY
- **THEN** the build's `rmdir` fails with ENOTEMPTY on Linux and on FreeBSD

### Requirement: FreeBSD agent install
`acola --install HOST` and the automatic install SHALL install the FreeBSD agent on a host whose
`uname -sm` is `FreeBSD amd64`, from `acola-freebsd-x86_64` beside the client, from
`dist/freebsd-x86_64/`, or from the release.

#### Scenario: Install from a Mac
- **WHEN** `acola --install HOST` runs on a Mac client with `dist/freebsd-x86_64/acola` built and
  HOST is a FreeBSD amd64 host
- **THEN** that binary is installed, passes its self-test on the host, and builds run there

### Requirement: Overlay mode on FreeBSD
On a FreeBSD build host with `unionfs` loaded, the upper directory on UFS and
`overlay = true` in the host's entry of the client's `config.toml`, `overlay = true` SHALL
run the build in the overlay mode, with the results, removals and host outputs of the mode on
Linux.

#### Scenario: Results and removals
- **WHEN** a build in the mode on a FreeBSD host writes a file and removes a local one
- **THEN** after the build the file is in the local tree, the removed one is gone from it, and
  `--stats` says `overlay: on`

#### Scenario: A removed directory the build did not list
- **WHEN** a build in the mode on a FreeBSD host with the `rmdir` fix runs `rmdir` on an empty
  directory of the client's tree
- **THEN** the build succeeds, the directory is gone from the local tree, and the host keeps
  running

#### Scenario: Host outputs
- **WHEN** a build in the mode with `pull_files = ["!obj/"]` compiles into `obj/` and removes files
  there
- **THEN** the local `obj/` stays empty, and a later plain build can remove the directories the
  overlay build emptied

### Requirement: Directories renamed under unionfs
On a FreeBSD build host a build's removal of a directory the client has SHALL come back only
where the build listed that directory in the session; otherwise the local directory SHALL stay,
with a line on stderr that names it. What the build put in the place of a directory that
stays, or in a session that was not interrupted in the place of a file in one, SHALL go beside it
as `<name>.acola-build-<hex>`.

#### Scenario: Renamed directory
- **WHEN** a build in the mode on a FreeBSD host renames a directory of the client's tree without
  listing it
- **THEN** the local directory stays with its files, and stderr names it

#### Scenario: File in place of a renamed directory
- **WHEN** a build in the mode on a FreeBSD host renames a directory of the client's tree without
  listing it, and writes a file under its old name
- **THEN** the local directory stays with its files, the build's file is beside it, and stderr
  names the directory

#### Scenario: File in a renamed directory made again
- **WHEN** a build in the mode on a FreeBSD host renames a directory of the client's tree without
  listing it, makes it again, and writes a file in it that the local directory has too
- **THEN** the local file stays, the build's file is beside it, and stderr names the file

#### Scenario: Removed directory
- **WHEN** a build in the mode on a FreeBSD host runs `rm -r` on a directory of the client's tree
- **THEN** the directory is gone from the local tree
