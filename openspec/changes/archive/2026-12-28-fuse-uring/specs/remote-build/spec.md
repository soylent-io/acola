## ADDED Requirements

### Requirement: FUSE over io_uring
An agent built with the `acola_fuse_uring` cfg SHALL serve FUSE requests over io_uring wherever the build host's kernel offers it, with one ring per `/dev/fuse` reader, and over `/dev/fuse`
where it does not. A build SHALL give the same results either way.

#### Scenario: Rings offered
- **WHEN** the build host's kernel offers FUSE over io_uring
- **THEN** the build's FUSE requests go through rings, and `--stats` gives their number

#### Scenario: Rings not offered
- **WHEN** the build host's kernel does not offer FUSE over io_uring
- **THEN** the build runs over `/dev/fuse` with the same results, and `--stats` gives no rings
