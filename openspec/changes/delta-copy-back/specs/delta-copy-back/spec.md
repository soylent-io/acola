## ADDED Requirements

### Requirement: Delta copy-back
The copy-back SHALL send an output of at least 1 MiB that replaces a client file of at least
1 MiB as a delta against that file, when both sides offer it and the link is slower than the
delta can be computed. The delta SHALL add no round trip to the copy-back.

#### Scenario: A large output with an inserted block
- **WHEN** the build rewrites a 2 MiB file the client has, inserting 4 KiB in its middle
- **THEN** the copy-back sends the inserted bytes and at most a few blocks around them, and the
  client's file ends with the build's content

#### Scenario: A small output
- **WHEN** the build rewrites a file smaller than 1 MiB
- **THEN** the copy-back sends it whole

#### Scenario: An older peer
- **WHEN** either side does not offer the delta
- **THEN** the copy-back sends outputs whole

### Requirement: Delta verification
The client SHALL check a file built from a delta against the output's hash, and SHALL get the
whole file when the check fails or its base changed after it sent the signature.

#### Scenario: The base changed locally
- **WHEN** the client's file changes after the client sent its signature
- **THEN** the client asks for the whole file, and the copy-back places the build's content

#### Scenario: A mismatch
- **WHEN** the file built from the delta does not match the output's hash
- **THEN** the client asks for the whole file, and no file with the wrong content is placed
