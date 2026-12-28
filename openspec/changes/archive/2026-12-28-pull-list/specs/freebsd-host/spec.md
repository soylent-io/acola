## MODIFIED Requirements

### Requirement: Output directories on the host's disk
Output directories named in `.acola` SHALL stay on a FreeBSD build host's disk, as on Linux.

#### Scenario: Cargo target
- **WHEN** a Cargo tree with `pull_files = ["!target/"]` is built on a FreeBSD host
- **THEN** the local `target/` holds only what `pull_files` names, and the second build compiles
  nothing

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
