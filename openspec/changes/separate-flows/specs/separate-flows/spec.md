## ADDED Requirements

### Requirement: Connections per session
Each session SHALL use connections that no other session uses at the same time.

#### Scenario: Two concurrent sessions
- **WHEN** two sessions to one build host run at the same time
- **THEN** they share no ssh connection and no TCP flow

#### Scenario: Sessions one after another
- **WHEN** a session starts within 10 minutes of another session's end on the same host
- **THEN** it reuses that session's idle connection and starts as fast as through a shared one

### Requirement: Idle connections of concurrent sessions
Connections to one build host beyond the first 6 SHALL close 1 minute after their last session.

#### Scenario: After many builds at once
- **WHEN** 9 sessions to one build host ran at the same time and ended more than a minute ago
- **THEN** at most 6 ssh connections of theirs are still open

### Requirement: Control apart from bulk
A session SHALL carry control frames and small reads on a connection that carries no bulk data
once its bulk connection is up.

#### Scenario: A read during a large copy-back
- **WHEN** a session sends result data and the build reads a small file at the same time
- **THEN** the read's frames wait behind no result data in ssh's or TCP's buffers

#### Scenario: Two bulk connections
- **WHEN** a session starts with no `lanes` setting and the build host accepts its connections
- **THEN** its bulk data uses two ssh connections besides the one for control and small reads

#### Scenario: A bulk connection that fails
- **WHEN** the second bulk connection cannot be opened
- **THEN** the build runs with the first one, with the same results

### Requirement: Large reads are bulk
The reply to a read, read-ahead included, SHALL be sent as bulk data (in bulk frames, paced, after
small reads and before pushed contents) when it is over 64 KiB and the session's data replies
outstanding with it would take more than 50 ms at the path's estimated rate.

#### Scenario: A small read during a large one
- **WHEN** one session reads a large file, another session to the same host reads small files, and
  nothing else uses the link
- **THEN** 95% of the small reads' round trips stay within the empty path's RTT plus 25 ms and two
  bulk frames

#### Scenario: Serial reads
- **WHEN** a build reads files of 64 KiB to 1 MiB one after another and nothing else uses the link
- **THEN** each read takes on average at most 10% longer than when every reply is sent whole

#### Scenario: A large read alone
- **WHEN** a build reads a large file and nothing else uses the link
- **THEN** the read gets at least 90% of the path's rate

#### Scenario: A peer without the feature
- **WHEN** the client or the agent does not offer `PACED_READS`
- **THEN** large replies are sent whole on lane 0, paced as bulk data, and the build's reads succeed
