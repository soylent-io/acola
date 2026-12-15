## ADDED Requirements

### Requirement: FUSE over io_uring
A host's `fuse_uring` setting SHALL make the agent serve FUSE requests over io_uring where the
build host's kernel offers it, with one ring per `/dev/fuse` reader, and over `/dev/fuse`
where it does not. A build SHALL give the same results either way.

#### Scenario: Rings offered
- **WHEN** a host's entry sets `fuse_uring = true` and the build host's kernel offers FUSE over
  io_uring
- **THEN** the build's FUSE requests go through rings, and `--stats` gives their number

#### Scenario: Rings not offered
- **WHEN** a host's entry sets `fuse_uring = true` and the build host's kernel does not offer
  FUSE over io_uring
- **THEN** the build runs over `/dev/fuse` with the same results, and `--stats` gives no rings
