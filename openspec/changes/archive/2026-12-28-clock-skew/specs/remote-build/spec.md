## ADDED Requirements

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
