## ADDED Requirements

### Requirement: Shared pacing
Sessions on one link to a build host SHALL pace their bulk data together, so that the queue
ahead of control and read frames stays within a target delay over the empty path's RTT whatever
the number of sessions.

#### Scenario: Three concurrent sessions
- **WHEN** three sessions to one build host send result data and read files at the same time
- **THEN** each session's read round trips stay within the empty path's RTT plus the target
  delay and two bulk frames

#### Scenario: A session starting on a busy link
- **WHEN** a session starts while other sessions keep the link busy
- **THEN** it paces from the empty path's RTT that earlier sessions measured, not from an RTT
  that includes their queue

#### Scenario: A session ending
- **WHEN** one of several sessions ends or its process dies
- **THEN** the others take its share of the link's window
