## ADDED Requirements

### Requirement: macOS build host
The agent SHALL run builds on a macOS build host with macFUSE installed, serving the client's
tree over FUSE without copying it to the host's disk, as on a Linux build host.

#### Scenario: Build on a Mac
- **WHEN** a client runs `acola mac -- make` against a macOS build host with macFUSE enabled
- **THEN** the build runs on the host against the client's tree, its output comes back, and
  `acola` exits with the build's exit code

#### Scenario: macFUSE missing
- **WHEN** a client builds on a macOS host where neither macFUSE backend can mount
- **THEN** the session fails before the build with a message that names macFUSE and how to
  enable its kernel extension or its FSKit backend

### Requirement: Tree only for the host user
The tree's mount on a macOS build host SHALL be accessible only to the host user the agent runs
as, and SHALL be unmounted when the session ends.

#### Scenario: Another user
- **WHEN** another user of the host, root included, lists the tree's mount point during a build
- **THEN** access is denied

#### Scenario: Session end
- **WHEN** a build ends, is interrupted with Ctrl-C, or its connection drops
- **THEN** no mount of the tree is left on the host

### Requirement: Every process ends
When a build on a macOS host ends, is interrupted or loses its connection, or its agent is
killed, every process of the build that stayed in its process group or under its script SHALL
end.

#### Scenario: Killed agent
- **WHEN** the agent of a running build is killed with SIGKILL
- **THEN** the build's processes end and the tree is unmounted within 2 s

### Requirement: Linux-only features refused
On a macOS build host, the overlay mode and `same_path` SHALL be off, with the build in plain
mode at the host path and the reason on stderr; output directories SHALL come back to the client
with a notice.

#### Scenario: Overlay asked
- **WHEN** a tree with `overlay = true` builds on a macOS host
- **THEN** stderr says the overlay mode is off on this host, and the build's writes come back to
  the client as in plain mode

#### Scenario: Same path asked
- **WHEN** a tree with `same_path = true` in `.acola` builds on a macOS host
- **THEN** the build sees the tree under `~/.acola/work/<tree id>/src`, stderr says why, and
  `--stats` shows `same_path: off` with the reason
