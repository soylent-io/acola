## ADDED Requirements

### Requirement: Building a commit without a local clone
`acola --git REPO@REV HOST -- CMD` SHALL run the command on the build host in a checkout of that
commit, which the build host fetches itself. No source file SHALL cross the client's link, and the
client SHALL need no clone.

#### Scenario: A commit hash
- **WHEN** the user runs `acola --git OWNER/REPO@HASH HOST -- make` in an empty directory
- **THEN** the build sees the files of that commit, its exit code is acola's, and its results are
  on the client

#### Scenario: A branch
- **WHEN** REV is a branch or a tag
- **THEN** acola resolves it at the server and prints the commit hash it builds

#### Scenario: A short hash
- **WHEN** REV is an abbreviated hash that names no branch or tag
- **THEN** acola stops before the build and says that a full hash is needed

#### Scenario: An older agent
- **WHEN** the agent does not support git sources
- **THEN** acola stops before the build and names the command that updates the agent

### Requirement: Efficient fetches
The build host SHALL keep a cache per repository, SHALL fetch a commit without its history, SHALL
NOT contact the server for a commit hash it holds, and SHALL let the server send only what a new
commit adds to those it holds.

#### Scenario: The same commit again
- **WHEN** a commit hash is built a second time
- **THEN** nothing is fetched

#### Scenario: A later commit
- **WHEN** a commit that changes few files of a cached one is built
- **THEN** the fetch is a fraction of the first one's size

### Requirement: Clean source, incremental outputs
Every tracked file SHALL have the commit's content when the build starts, whatever earlier builds
wrote. Files equal in both commits SHALL keep their modification times, and untracked outputs of
earlier builds into the same directory SHALL stay.

#### Scenario: An earlier build changed a tracked file
- **WHEN** a build rewrites a tracked file and the commit is built again
- **THEN** the second build starts with the commit's version of the file

#### Scenario: The next commit
- **WHEN** a commit that changes one source file is built after its parent
- **THEN** an incremental build tool rebuilds only what depends on that file

### Requirement: Results directory
Results SHALL come back to the directory `--out` names, by default one named after the repository in
the current directory. acola SHALL refuse a non-empty directory it did not make for the same
repository. The commit's `.acola` and `--pull` patterns SHALL select what comes back.

#### Scenario: Someone else's directory
- **WHEN** the results directory holds files and was not made for this repository
- **THEN** acola stops before the build and changes nothing in it

#### Scenario: A repository without configuration
- **WHEN** the commit has no `.acola` and the user gives `--pull '!target/' --pull 'target/release/app'`
- **THEN** of the build's files in `target/`, only `target/release/app` comes back

#### Scenario: A result edited locally
- **WHEN** the user changed a result on the client and the next build writes it again
- **THEN** the user's file stays, and the build's file is placed beside it

### Requirement: Private repositories
When a server refuses an anonymous fetch, the client SHALL supply the credential for that server
from the user's settings or git credentials, over the session's encrypted connection. acola SHALL
send no credential that no server asked for, and none for another server.

#### Scenario: A private repository
- **WHEN** the user has a credential for the server and builds a commit of a private repository
- **THEN** the build host fetches it with that credential and the build runs

#### Scenario: A public repository
- **WHEN** the repository can be read without a credential
- **THEN** no credential leaves the client

#### Scenario: No access
- **WHEN** the client has no credential for the server, or the server rejects it
- **THEN** acola stops before the build, names the server and says how to set a credential

### Requirement: Credentials do not stay on the host
A credential SHALL NOT be written to the build host's disk, appear in process arguments or
environments, in acola's output or traces, or be available to the build. The agent SHALL drop it
before the build starts.

#### Scenario: A marker token
- **WHEN** a private repository is fetched with a token holding a unique marker, and the build
  searches its environment, the checkout, the cache and the host account's files
- **THEN** the marker is found nowhere

### Requirement: Isolated git
The build host's `git` SHALL ignore the host account's git settings and credentials, SHALL run no
hooks, and SHALL use only HTTPS. A commit that needs Git LFS SHALL be refused where the host
cannot fetch its files.

#### Scenario: A submodule with another protocol
- **WHEN** a submodule's URL is not HTTPS
- **THEN** acola stops before the build and names the submodule

### Requirement: Fetched source at rest
Caches and checkouts SHALL be readable only by the host account, and SHALL be removed after 30 days
without use. `acola --forget` SHALL remove a tree's checkout at once, and its repository's cache
when no other tree uses it.

#### Scenario: Forget
- **WHEN** the user runs `acola --forget HOST` in the only results directory of a repository
- **THEN** neither the checkout nor the cache is left on the build host
