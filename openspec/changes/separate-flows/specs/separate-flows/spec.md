## ADDED Requirements

### Requirement: Connections per session
Each session SHALL use connections that no other session uses at the same time.

#### Scenario: Two concurrent sessions
- **WHEN** two sessions to one build host run at the same time
- **THEN** they share no ssh connection and no TCP flow

#### Scenario: Sessions one after another
- **WHEN** a session starts within 10 minutes of another session's end on the same host
- **THEN** it reuses that session's idle connection and starts as fast as through a shared one

### Requirement: Control apart from bulk
A session SHALL carry control frames and small reads on a connection that carries no bulk data
once its bulk connection is up.

#### Scenario: A read during a large copy-back
- **WHEN** a session sends result data and the build reads a small file at the same time
- **THEN** the read's frames wait behind no result data in ssh's or TCP's buffers

### Requirement: Large reads are bulk
The reply to a read of more than 64 KiB, read-ahead included, SHALL be sent as bulk data: in bulk
frames, paced, after small reads and before pushed contents.

#### Scenario: A small read during a large one
- **WHEN** one session reads a large file and another session to the same host reads small files
- **THEN** the small reads' round trips stay within the empty path's RTT plus the target delay and
  two bulk frames

#### Scenario: A large read alone
- **WHEN** a build reads a large file and nothing else uses the link
- **THEN** the read gets at least 95% of the path's rate

#### Scenario: A peer without the feature
- **WHEN** the client or the agent does not offer `PACED_READS`
- **THEN** large replies are sent whole on lane 0, paced as bulk data, and the build's reads succeed

### Requirement: Delay-based bulk pacing
Bulk data SHALL slow when the RTT rises a target delay above the empty path's RTT, which sessions
to one build host share.

#### Scenario: Three concurrent sessions
- **WHEN** three sessions to one build host send result data and read files at the same time
- **THEN** each session's small reads' round trips stay within the empty path's RTT plus the target
  delay and two bulk frames

#### Scenario: A session starting on a busy link
- **WHEN** a session starts while other sessions keep the link busy
- **THEN** it paces from the empty path's RTT that earlier sessions measured

### Requirement: A queue does not raise the base RTT
A session SHALL raise its base RTT only from round trips measured while it sends no bulk data.

#### Scenario: A queue that stands
- **WHEN** a session's own bulk data keeps a queue on the path for more than 10 seconds
- **THEN** its base RTT, and the limits derived from it, stay those of the empty path

#### Scenario: A longer path
- **WHEN** the path's RTT rises for good during a session
- **THEN** the session takes the new RTT as its base after a pause in its bulk data
