## ADDED Requirements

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
