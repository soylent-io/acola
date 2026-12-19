## ADDED Requirements

### Requirement: Output directories stay on a host without kernel mounts
On a build host whose platform has no kernel mount for output directories, the agent SHALL serve
each in-tree output directory of the run from the host's disk in its own file system, and SHALL
send nothing written under it to the client.

#### Scenario: Cargo build on a macOS host
- **WHEN** a client with `pull_files = ["!target/"]` runs `acola mac -- cargo build` against a
  macOS build host
- **THEN** `target/` holds the build's outputs on the host, the client's `target/` gets none of
  them, and a second build reuses them

#### Scenario: Pulled files
- **WHEN** `pull_files` names a file in an output directory on such a host
- **THEN** that file, and only files `pull_files` names, comes back to the client after the build

### Requirement: Same view as a bind mount
The build SHALL see an output directory served by the agent as it sees one bind-mounted from the
host's disk.

#### Scenario: Client contents hidden
- **WHEN** the client's tree has files in its own `target/` and `target` is an output directory
- **THEN** the build sees only the host's `target/`

#### Scenario: Rename across the boundary
- **WHEN** the build renames a file from an output directory to elsewhere in the tree
- **THEN** the rename fails with `EXDEV`, as across a mount

#### Scenario: Symlink inside an output directory
- **WHEN** the build follows a symlink under an output directory that points out of it
- **THEN** the link is resolved by the kernel like any symlink, and no operation of the agent on
  the host's disk leaves `upper/` through it

#### Scenario: Not a directory on the client
- **WHEN** the client has a file or a symlink where an output directory is named
- **THEN** that entry stays the client's, and the build's stderr says the directory is not kept on
  this host

### Requirement: Kernel mounts where the host has them
On Linux and FreeBSD build hosts, output directories SHALL keep their bind and nullfs mounts.

#### Scenario: Linux host
- **WHEN** a client builds with output directories against a Linux build host
- **THEN** they are bind-mounted from the host's disk as before, and the agent's file system does
  not serve them
