# Spec Delta

## Purpose

What a running build does when the connection between the client and the build host drops: what
goes on, what waits, how the same client resumes the session, and when either side stops waiting.

## ADDED Requirements

### Requirement: A build survives a lost connection
When a session's connection drops while `acola` keeps running, the build SHALL go on, and `acola`
SHALL reconnect by itself and resume the session. The local tree, the build's output and the exit
code SHALL be the same as without the drop.

#### Scenario: ssh killed during a build
- **WHEN** the local ssh processes of a session are killed during a build
- **THEN** acola reconnects, the build finishes, and the tree, the output and the exit code are
  those of a run without the drop

#### Scenario: Laptop asleep
- **WHEN** the client machine sleeps for 7 minutes during a build
- **THEN** the build finishes after it wakes, with the same results

#### Scenario: Build that ends during the outage
- **WHEN** the build's command exits while there is no connection
- **THEN** its remaining output and results arrive after the reconnect, and acola exits with its
  code

### Requirement: Nothing lost, nothing applied twice
Every request, reply, piece of output, result and signal under way when a connection drops SHALL
take effect exactly once, in the order it has without the drop.

#### Scenario: Drop during copy-back
- **WHEN** the connection drops several times while results are coming back
- **THEN** every result is in the local tree with the build's content, and acola reports none as
  changed locally

#### Scenario: Drop while the build prints
- **WHEN** the connection drops while the build writes numbered lines to its standard output
- **THEN** acola's standard output has every line once, in order

### Requirement: Reads wait during an outage
A file operation of the build that needs the client during an outage SHALL wait and then get the
client's answer. It SHALL NOT fail because of the outage, and SHALL NOT be answered with content
the build host knows to be out of date.

#### Scenario: Uncached file
- **WHEN** the build opens a file the build host does not hold during an outage
- **THEN** the read returns the file's content after the reconnect

#### Scenario: Source edited during the outage
- **WHEN** a file the build has not read yet is edited locally during the outage, and the build
  reads it
- **THEN** the build gets the edited content

#### Scenario: Output edited during the outage
- **WHEN** a file is edited locally during the outage and the build has written the same file
- **THEN** the local edit stays, and the build's file is reported as for an edit during any build

### Requirement: Host that cannot let a read wait
Where the build host's kernel limits how long a file operation may wait, the session SHALL end as
for a lost connection before that limit is reached. The build SHALL NOT see the operation fail
and go on.

#### Scenario: Long outage on a FreeBSD or macOS build host
- **WHEN** a read of the build has waited 9 minutes for a client that is away
- **THEN** the build is killed, and acola exits with 255 when it reaches the host

### Requirement: Connections are replaced one by one
A session with several connections SHALL replace each one that drops while the others go on.

#### Scenario: One bulk connection lost
- **WHEN** one bulk connection drops during a copy-back and the control connection stays up
- **THEN** the build goes on, and all results arrive

### Requirement: Dead connections are noticed
`acola` SHALL take a connection that brings nothing for 15 seconds as lost, or for 5 seconds after
the client machine woke up, and SHALL start to reconnect at once. A connection `acola` itself does
not read from, because its output is blocked, SHALL NOT count as silent.

#### Scenario: Network gone without a reset
- **WHEN** packets between the client and the build host are dropped without an error to ssh
- **THEN** acola says within 20 seconds that the connection is lost

#### Scenario: Paused terminal
- **WHEN** the user pauses acola's output for 5 minutes
- **THEN** acola does not reconnect

### Requirement: Waiting time
The build host SHALL keep a session without a connection for the configured time, by default 60
minutes, and SHALL then end it as a lost connection. `acola` SHALL try to reconnect for the same
time while its machine is awake, and SHALL stop at once when the build host answers that the
session is gone.

#### Scenario: Client away too long
- **WHEN** the client stays away longer than the waiting time
- **THEN** no process of the session runs on the build host, and the tree's lock there is free

#### Scenario: Session gone
- **WHEN** the build host restarted during the outage
- **THEN** acola exits with 255 on its first contact and says that the session is gone

### Requirement: Results of a session that was not resumed
A session that ends without being resumed SHALL leave its results as a lost connection leaves
them: files already applied are whole, and in the overlay mode the tree's next build settles the
rest.

#### Scenario: Overlay build not resumed
- **WHEN** an overlay build finishes during an outage that outlasts the waiting time, and the tree
  builds again
- **THEN** the first build's results are in the local tree before the second build starts

### Requirement: Sessions of a client that is gone
When a client starts a session on a build host, sessions there whose own `acola` process no longer
runs on that client SHALL end first. A session whose `acola` still runs SHALL NOT be ended.

#### Scenario: acola killed
- **WHEN** acola is killed with SIGKILL during a build, and the same build starts again
- **THEN** the first build's processes are gone before the second build's command starts, and the
  second build does not wait for the waiting time

#### Scenario: Client rebooted
- **WHEN** the client machine restarts during a build, and any tree builds on that host again
- **THEN** the interrupted session ends

#### Scenario: Second terminal during an outage
- **WHEN** a build's acola is reconnecting, and another terminal starts a build of the same tree
- **THEN** the first build is not ended, and the second treats it as any running build of the tree

### Requirement: Signals during an outage
A first Ctrl-C during an outage SHALL reach the build after the reconnect, and acola SHALL say so.
A second Ctrl-C, a SIGTERM or a SIGHUP SHALL end acola at once with 255.

#### Scenario: One Ctrl-C
- **WHEN** the user presses Ctrl-C once during an outage and the connection comes back
- **THEN** the build's processes receive SIGINT, and acola exits as after a Ctrl-C with a
  connection

#### Scenario: Two Ctrl-C
- **WHEN** the user presses Ctrl-C twice during an outage
- **THEN** acola exits with 255 at once, and the client's next session on that host ends the build

### Requirement: Only the session's client may resume it
A session SHALL be resumed only over a new login to the same account on the build host, with the
session's secret token. The token SHALL NOT appear on a command line, in a log or in statistics.

#### Scenario: Wrong token
- **WHEN** a process of the same account connects to the session's socket with another token
- **THEN** the agent closes the connection, and the session is not affected

### Requirement: Bounded memory during an outage
What a session keeps in memory to resume SHALL be bounded on both sides. A build that produces
more SHALL wait for the connection.

#### Scenario: Chatty build
- **WHEN** a build writes 1 GB to its standard output during an outage
- **THEN** the agent's memory grows by less than 200 MB, the build waits, and all output arrives
  after the reconnect

### Requirement: The user sees the outage
acola SHALL write one line to standard error when the build loses its control connection and one
when it is back. `--stats` SHALL give the number of reconnects and the time without a connection,
and its waiting times and push hints SHALL leave that time out.

#### Scenario: Drop of two minutes
- **WHEN** the connection is lost for two minutes during a build with `--stats`
- **THEN** standard error has a line for the loss and a line for the return, and the statistics
  give one reconnect and about two minutes without a connection

### Requirement: Reconnecting can be turned off
`reconnect_minutes` in a host's entry of the client's `config.toml` SHALL set the waiting time, and
0 SHALL turn reconnecting off. It SHALL NOT be read from the tree's `.acola` or the environment.

#### Scenario: Turned off
- **WHEN** the host's entry has `reconnect_minutes = 0` and the connection drops
- **THEN** within 2 seconds no process of the session runs on the build host, and acola exits with
  255

### Requirement: Every kind of build
Plain, overlay, read-only and `--git` builds SHALL be resumable, on Linux, FreeBSD and macOS build
hosts, over ssh and over a connect command.

#### Scenario: Commit fetched during an outage
- **WHEN** the connection drops while the build host fetches the commit of a `--git` build
- **THEN** the fetch goes on, and the build starts after the reconnect

### Requirement: Peers without the feature
Between releases of which only one can resume, a lost connection SHALL end the build as before,
and the session SHALL otherwise work.

#### Scenario: Older agent
- **WHEN** a client with the feature builds through an agent without it and the connection drops
- **THEN** the build is killed, and acola exits with 255 without trying to reconnect
