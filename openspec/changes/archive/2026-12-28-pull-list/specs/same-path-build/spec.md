## MODIFIED Requirements

### Requirement: Output directories and overlay mode at the client's path
Output directories, and the overlay of the overlay mode, SHALL be seen at the client's path as
they are at the host path.

#### Scenario: Cargo target directory
- **WHEN** `pull_files` keeps `!target/` and a build at the client's path runs twice with no local
  change
- **THEN** the second run finds the first run's outputs up to date at
  `<client path>/target`, and the local `target` stays empty
