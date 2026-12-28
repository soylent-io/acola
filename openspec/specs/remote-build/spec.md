# remote-build Specification

## Purpose
How a build runs on the build host through the file system the agent serves, and what acola reports
of it. The rest of native-protocol's remote build joins this spec when that change is archived.

## Requirements
### Requirement: FUSE request statistics
With `--stats`, acola SHALL print the FUSE requests that reached the agent per opcode, the time
from each request to its reply summed per opcode, the number of `/dev/fuse` readers and the
build's wall time.

#### Scenario: Requests after a build
- **WHEN** `acola --stats HOST -- make` finishes
- **THEN** the FUSE line gives the requests and the time to reply of each opcode that occurred,
  largest time first, with the wall time

### Requirement: FUSE queues
A host's `fuse_queues` setting SHALL set how many threads of the agent read `/dev/fuse`, each
on its own cloned descriptor where the build host's system has them, at most one per online CPU
of the build host; 0 SHALL mean one per online CPU. A build SHALL give the same results with any
number of queues.

#### Scenario: Two queues
- **WHEN** a host's entry sets `fuse_queues = 2` and the smoke suite runs against it
- **THEN** every check gives the same result as with `fuse_queues = 1`, and `--stats` gives 2
  queues

#### Scenario: A value out of range
- **WHEN** a host's entry sets `fuse_queues = 1000`
- **THEN** acola refuses to start, naming the key, before connecting

### Requirement: FUSE over io_uring
An agent built with the `acola_fuse_uring` cfg SHALL serve FUSE requests over io_uring wherever the build host's kernel offers it, with one ring per `/dev/fuse` reader, and over `/dev/fuse`
where it does not. A build SHALL give the same results either way.

#### Scenario: Rings offered
- **WHEN** the build host's kernel offers FUSE over io_uring
- **THEN** the build's FUSE requests go through rings, and `--stats` gives their number

#### Scenario: Rings not offered
- **WHEN** the build host's kernel does not offer FUSE over io_uring
- **THEN** the build runs over `/dev/fuse` with the same results, and `--stats` gives no rings

### Requirement: Clock skew reported
The client SHALL warn on stderr, once per session, when the build host's clock is more than one
second ahead of or behind its own, beyond the error of the measurement, and SHALL give the
offset in `--stats` whenever the agent reports its clock.

#### Scenario: A build host clock seconds ahead
- **WHEN** a build runs against a build host whose clock is 5 s ahead of the client's
- **THEN** stderr says the build host's clock is about 5 s ahead, and the build runs

#### Scenario: Clocks in step
- **WHEN** a build runs against a build host whose clock is synced with the client's
- **THEN** no warning is printed, and `--stats` gives an offset below one second

### Requirement: Opens kept in the kernel
Where the build host's kernel can open files on the mount without asking the file system
(`NO_OPEN_SUPPORT`), the agent SHALL let it, and SHALL give the same
results as with opens it answers: writes, truncations, appends, listings and files read or
written after their last name went.

#### Scenario: No opens reach the agent
- **WHEN** a build runs against a Linux build host whose kernel offers `NO_OPEN_SUPPORT`
- **THEN** the FUSE line of `--stats` counts at most one open

#### Scenario: An existing file rewritten
- **WHEN** the build truncates and rewrites a file it did not create
- **THEN** the file has the new content, and none of its old content crossed the link

#### Scenario: A file read after its last name went
- **WHEN** the build opens a file, unlinks it and goes on reading and writing it through its
  descriptor
- **THEN** it reads what it wrote, and the file does not appear on the client
