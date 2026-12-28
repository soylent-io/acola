## ADDED Requirements

### Requirement: Sessions outlive builds
A persistent session SHALL keep its mount, the tree's metadata and the file contents it holds
between builds, for one tree, host and remote user, until it has been idle for the idle limit
(default 30 minutes) or is ended.

#### Scenario: Second build
- **WHEN** a second build starts in the tree within the idle limit
- **THEN** it opens no ssh session, mounts nothing, and requests no content of files unchanged
  since the first build read them

### Requirement: Fast start
In a warm session, a build SHALL start without any round trip beyond the one that carries its
start.

#### Scenario: Trivial command
- **WHEN** `acola true` runs in a warm session on the build host
- **THEN** it finishes within one round trip plus 100 ms

### Requirement: Builds see every earlier change
Each build SHALL see every change made to the tree before the build was started. The build host
SHALL apply those changes, including to the kernel's caches, before the command starts. When the
daemon cannot tell what changed, the session SHALL check the tree as one-shot mode does.

#### Scenario: Save just before the build
- **WHEN** a file is saved and `acola CMD` starts 1 ms later, 1000 times
- **THEN** every build reads the saved content

#### Scenario: Edits while the daemon was down
- **WHEN** the daemon is stopped, files are edited, and a build starts with a new daemon
- **THEN** the build sees every edit

### Requirement: Builds within a session
Several builds SHALL run in one session at once, each with its own build id, output streams,
signals and exit code. They SHALL share the tree view as processes share a local tree.

#### Scenario: Two terminals
- **WHEN** two terminals run different commands in the same tree at the same time
- **THEN** each terminal shows only its own command's output, and each acola exits with its own
  command's code

### Requirement: Processes left by a build
Processes a build leaves running SHALL be killed when the build ends, unless `keep_processes` is
on for the tree or host. Then they SHALL keep running until the session ends.

#### Scenario: Kept build daemon
- **WHEN** a Gradle build ends in a session with `keep_processes` on
- **THEN** the Gradle daemon still runs, and the next build in the session uses it

#### Scenario: Default
- **WHEN** a build that started a background `sleep 600` ends in a session with the default
  settings
- **THEN** within 2 seconds the `sleep` no longer runs, and the session stays open

### Requirement: Content sent once
Content the build host holds for any session of the same user SHALL NOT be sent again, including
after a file returns to earlier content and for identical files in another tree.

#### Scenario: Branch switch and back
- **WHEN** a build runs, the tree switches to another branch and back, and the build runs again
- **THEN** the second build sends no content bytes for files back at the content the host holds

#### Scenario: Second worktree
- **WHEN** a build runs in a second worktree of a repository whose first worktree has an open
  session on the same host
- **THEN** the build sends content only for files that differ between the worktrees

### Requirement: Bounded memory
Content held between builds SHALL stay in RAM, within a limit per remote agent (by default the
smaller of 25% of the host's RAM and 4 GiB), with the least recently used content dropped first,
and SHALL be dropped when the host is short of memory and when its sessions end.

#### Scenario: Over the limit
- **WHEN** the builds of a session read more content than the limit
- **THEN** the agent's RAM store stays within the limit, and the builds' outputs are the same as
  without a limit

### Requirement: Reconnect
When the daemon's connection drops, its sessions SHALL be resumed as session-resume states for a
one-shot session, whether or not a build runs in them, with the same waiting time. After it, the
sessions SHALL end, and the clients of their builds SHALL exit with 255.

#### Scenario: Connection lost in persistent mode
- **WHEN** the local ssh process is killed while builds run in two sessions on one host
- **THEN** the daemon reconnects, both builds finish, and the trees and exit codes are the same as
  without the drop

#### Scenario: Drop between builds
- **WHEN** the connection drops and comes back while no build runs
- **THEN** the next build starts in the same warm session

#### Scenario: Client away too long
- **WHEN** the daemon stays away longer than the waiting time
- **THEN** no process of its sessions runs on the build host, and a client waiting for a build exits
  with 255

### Requirement: Daemon restart
A restarted daemon SHALL join the sessions the earlier one left on build hosts, check their trees
for changes made meanwhile, and use them for the next builds. A build that ran when the earlier
daemon stopped unexpectedly SHALL end as with a lost connection.

#### Scenario: Daemon restarted
- **WHEN** the daemon is killed while a session is idle, and a build starts with a new daemon
- **THEN** the build runs in the same warm session and sees every edit made meanwhile

### Requirement: Ways to reach the build host
The daemon SHALL reach the build host over a persistent ssh connection by default, over ssh
forwarding of the remote agent's Unix socket when configured, and over direct connections under
native-protocol's transport rules.

#### Scenario: ssh forwarding
- **WHEN** the build host is configured for ssh forwarding and the agent runs there detached
- **THEN** builds run through a forwarded Unix socket and open no ssh session of their own

#### Scenario: Direct reconnect
- **WHEN** a session uses a direct connection and the local machine changes networks
- **THEN** the daemon reconnects over the direct connection without opening an ssh session
