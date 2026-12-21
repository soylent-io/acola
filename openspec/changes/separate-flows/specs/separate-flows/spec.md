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
A session SHALL carry control and demand frames on a connection that carries no bulk data once
its bulk connection is up.

#### Scenario: A read during a large copy-back
- **WHEN** a session sends result data and the build reads a file at the same time
- **THEN** the read's frames wait behind no result data in ssh's or TCP's buffers

### Requirement: Delay-based bulk pacing
Bulk data SHALL slow when the RTT rises a target delay above the empty path's RTT, which sessions
to one build host share.

#### Scenario: Three concurrent sessions
- **WHEN** three sessions to one build host send result data and read files at the same time
- **THEN** each session's read round trips stay within the empty path's RTT plus the target
  delay and two bulk frames

#### Scenario: A session starting on a busy link
- **WHEN** a session starts while other sessions keep the link busy
- **THEN** it paces from the empty path's RTT that earlier sessions measured
