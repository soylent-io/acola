## ADDED Requirements

### Requirement: Union requests do not wait for each other
A request to the agent's union that waits for the client's tree SHALL NOT delay a request that
needs only the build host's disk, however many such requests are waiting.

#### Scenario: Many lookups waiting for listings
- **WHEN** 100 lookups in directories whose listings the agent has not fetched wait for the client
- **THEN** a read of a file in the upper layer is answered without waiting for any of them
