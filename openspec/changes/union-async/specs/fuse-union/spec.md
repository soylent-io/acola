## ADDED Requirements

### Requirement: Union requests do not wait for each other
A request to the agent's union that waits for the client's tree SHALL NOT delay a request that
needs only the build host's disk, however many such requests are waiting.

#### Scenario: Many lookups waiting for listings
- **WHEN** 100 lookups in directories whose listings the agent has not fetched wait for the client
- **THEN** a read of a file in the upper layer is answered without waiting for any of them

### Requirement: Union nodes go when forgotten
The agent's union SHALL drop a node, and give back its lookup of the client's tree, once the
kernel has forgotten it and no node below it and no open listing that names it remains.

#### Scenario: A tree looked up and forgotten
- **WHEN** the kernel looks up `a/b/f`, lists `a`, then forgets every lookup and closes the listing
- **THEN** the union keeps only its root, and every lookup of the client's tree is given back
