## ADDED Requirements

### Requirement: Encrypted and authenticated by default
Every connection that carries tree data, results, commands or tickets SHALL be encrypted and
authenticate both ends, through ssh or TLS 1.3, unless trusted mode is set for that host or run.
No mode SHALL choose trusted mode on its own.

#### Scenario: Server over the network
- **WHEN** a client reaches a server over the network without a trusted setting
- **THEN** the connection is ssh or TLS 1.3, and both ends are checked against keys they were given
  beforehand

### Requirement: Private keys stay on their machine
Private keys SHALL be made on the machine that uses them and SHALL never be sent over any
connection. Other machines SHALL learn only public keys, added by the user or an operator.

#### Scenario: Server joins a fleet
- **WHEN** a server is added to a cluster
- **THEN** only its public key and fingerprint leave the server

### Requirement: No tree content at rest
Tree content SHALL be kept on a build host only in RAM, in the tree's output directories, and in
outputs staged for write-back, and SHALL be dropped when its session ends. Caches kept between
sessions SHALL hold no content the host did not write, and SHALL be encrypted with a key that only
the client holds. This covers trees the client serves, not a commit the host fetches (git-source).

#### Scenario: Marker in every mode
- **WHEN** a tree whose file names and contents hold a unique marker string builds in each mode,
  and its session ends
- **THEN** a search of the build host's filesystems as root finds the marker only in the tree's
  output directories

### Requirement: Swap is reported
The agent SHALL detect swap on the build host that is neither encrypted nor in RAM, and acola
SHALL then print a warning, once per host, that tree content held in RAM can reach that swap.

#### Scenario: Plain swap file
- **WHEN** the build host swaps to an unencrypted file
- **THEN** the first build on that host prints a warning naming the swap file, and later builds do
  not repeat it

### Requirement: Other users never see the tree
The tree SHALL NOT appear in the build host's mount table, and other users on the build host,
and other clients of a server, SHALL NOT be able to read the tree, the output directories or the
build's processes.

#### Scenario: Another client of a server
- **WHEN** a build of client B tries to read client A's tree through `/proc`, the output
  directories or the server's sockets
- **THEN** every attempt fails

### Requirement: Nothing shared across clients
No cache, RAM store, output directory or content id SHALL be shared across clients of a server,
so that one client's stale or damaged data never reaches another.

#### Scenario: Same file in two clients
- **WHEN** clients A and B build trees with an identical file on one server
- **THEN** the file's content is sent to the server once for each client

### Requirement: Least privilege
One-shot and persistent modes and servers SHALL run without root on the build host, under the
user's own account; a server SHALL refuse to start as root.

#### Scenario: User without sudo
- **WHEN** a user without sudo rights on the build host runs acola one-shot or persistent
- **THEN** the build runs
