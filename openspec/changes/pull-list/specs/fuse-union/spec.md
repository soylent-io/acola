## MODIFIED Requirements

### Requirement: Overlay mode on hosts without a union mount
On a build host whose platform has no union mount for an unprivileged user, a build with
`overlay = true` SHALL run in the overlay mode, with the agent's file system serving the union of
the client's tree and the tree's upper directory on the host's disk.

#### Scenario: Objects stay on a macOS host
- **WHEN** a client with `overlay = true` and `pull_files = ["!**/*.o"]` builds a C project against a
  macOS build host
- **THEN** `--stats` says `overlay: on`, the object files stay on the host, and the other results
  come back to the client after the build

#### Scenario: Interrupted build
- **WHEN** such a build is killed mid-write and the next build of the tree starts
- **THEN** the next build reconciles the upper directory as on a Linux host, and no local edit is
  lost
