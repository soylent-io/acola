# Design: a build survives a lost connection

**Status: work in progress, not decided**; the open questions are in proposal.md.

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.
"Read" means read in the source on 2026-12-27.

## Context

- See proposal.md for the motivation. Lanes, ACKs and pacing are native-protocol D4 to D8, the lane
  socket and the stub are change ssh-lanes, connections per session are separate-flows F1 and F2.
- Outages seen on one slow Wi-Fi link in three days: single drops of seconds, a laptop asleep for 7
  minutes, and one outage of 37 minutes.
- [v] Read, what already helps:
  - Every lane counts the bytes it received, and its ACK says how many the peer has handled: the
    count moves after the frames were given to the session (`io.rs` `read_loop`, `lane.rs`).
  - The agent has a socket in a private directory, a 256-bit token, and `acola-agent lane SOCKET`,
    which hands an ssh session's stdin and stdout to a running agent (`acola-remote` `lanes.rs`).
  - The build ends only because `wait_build` asks whether the lane has stopped. Every other wait
    of the agent and of the client asks the same question.
- [v] Read, what stands in the way:
  - A lane is one connection: EOF or an error on it stops the lane for good, and EOF is also how
    a lane ends normally. A lost bulk lane ends the session (ssh-lanes L6).
  - Bodies are compressed with one zstd stream per lane and direction, so a frame cannot be
    decoded without all frames before it.
  - The agent writes warnings to ssh's stderr with `eprintln!`, which panics on a closed pipe.
- [v] Kernels limit how long a FUSE request may wait. FreeBSD: `timeout=`, 60 s by default and 600 s
  at most, then the caller gets ETIMEDOUT (`fuse.h`, `fuse_ipc.c`, `fuse_vfsops.c` on main,
  2026-12-27); acola does not set it (read). macOS: `daemon_timeout`, after which macFUSE ejects the
  volume (its wiki, 2026-12-27); acola sets 600 s (read). Linux: no limit by default [?] task 1.1.

## Goals / Non-Goals

**Goals:**
- Drops of seconds to an hour, with `acola` still running, cost the outage and nothing else.
- One mechanism for every lane and message, below the session, so that later messages need no
  thought about reconnecting.

**Non-Goals:**
- A client that was killed or rebooted taking its build up again. That needs state on disk on both
  sides; persistent-mode's daemon has the same problem and keeps it.
- Surviving a restart of the build host or the death of the agent.
- Moving a session to another client or another host.
- Resuming before the client has the agent's HELLO: such a loss ends the session as now.

## Decisions

### E1. A lane outlives its connection

- A lane (counters, queues, compression streams) becomes separate from the connection that
  carries it. The writer keeps a copy of every byte it wrote until the peer's ACK covers it. After
  a loss, both sides say how many bytes they have received, each sends the rest again from its
  copy, and the lane goes on. The session above sees a pause.
- This gives "nothing lost, nothing twice" for all messages at once: journal operations, WDATA,
  IO, SIGNAL, READ and its replies, CRED, EXIT, BYE. The compression streams stay valid, as the
  peer sees the same bytes. Both processes live on, so "received" also means "handled or in
  memory".
- Memory: the copy is what is in flight, which pacing already bounds at 2 × BDP plus 64 KiB; a cap
  of 64 MiB per lane makes the writer wait for ACKs beyond it. A 6 MB/s, 121 ms path needs 1.5 MB.
- Pacing starts anew on a new connection: the RTT and rate belong to the old path. Bytes sent again
  count as in flight, so new bulk data waits for them.
- A lane "has stopped" only when it ended (E2), broke the protocol, or was given up on after the
  waiting time (E5). So the waits that ask for it need no change.
- Rejected: numbering messages and replaying them (persistent-mode D8's first version). It needs a
  compression reset, a buffer per message kind and rules for which messages may be repeated.
- Rejected: opening a fresh session and repeating what is unanswered. Journal operations are not
  repeatable (a RENAME applied twice fails), and every message type would need its own rule.
- Rejected: a transport that roams by itself (QUIC, mosh's UDP, Eternal Terminal, `autossh`). They
  need an open port or an installed server, or restart ssh without its state.

### E2. The end of a lane is said

- With EOF now meaning "lost", a lane's last frame is LANE_END (both directions, optional, C0 and
  U0). ssh-lanes L7 waits for LANE_END on each bulk lane where it waited for EOF.
- LANE_END on lane 0 without BYE before it means that the client gives up (a second Ctrl-C, a local
  error): the agent ends the session at once, as it does today at EOF.
- The side that sent LANE_END keeps the lane resumable until it is acknowledged.

### E3. Attaching

- Every session of peers with `RESUME` opens the lane socket, whatever its number of lanes. A lane
  is attached by a new ssh session (or connect command) running `acola-agent lane SOCKET`; bulk
  lanes may use streamlocal forwarding as at their start.
- The first frame is CONNECT with the lane number (0 allowed when resuming) and the token, plus
  a tagged field: bytes received, and an attempt number that rises with each try. The agent answers
  RESUMED with its own count. Both frames are outside the lane's byte stream. A count outside
  what was sent and not acknowledged is a protocol error and ends the session.
- The newest attempt wins: the agent drops the lane's old connection, which may look alive for a
  quarter of an hour on a host that has not noticed the loss. A late older attempt is refused.
  Threads still blocked on the old connection find that they are out of date and drop what they
  read.
- Who may attach: whoever logs in to the same account (the socket's directory has mode 0700) and
  has the token, which travels only inside the connection. This is the rule bulk lanes have now.
- The client asks its own slot's master to exit before it dials again, since a master with a dead
  TCP connection still accepts sessions. A session on the shared slot 0 (all slots taken) dials
  with `ControlPath=none` instead.
- The stub exits with a code of its own when the socket does not exist or refuses: the session is
  gone, and the client stops. Any other failure is tried again.
- When lane 0's ssh ends with a status other than 255, the agent has exited, not the connection:
  the client ends as today without a try.

### E4. What keeps running on the build host

- The agent itself; nothing is detached at the start and no second process is added. When sshd is
  gone the agent loses its pipes and nothing else: sshd sends no signal to a session without a
  terminal [?] task 1.1 (today's agent lives long enough to kill the build and record its state).
  It ignores SIGHUP, and points its stderr to `/dev/null` at the first loss; later warnings go to
  the client as IO.
- A host that kills what a login leaves behind (systemd's `KillUserProcesses=yes`) ends the
  session: the client is told that it is gone and exits 255, as today. deleted-trees C6 has the
  same limit. persistent-mode's answers (linger, a user unit) stay there.
- The agent starts to wait once the client has acknowledged its HELLO: before that the client could
  not find the socket.
- Rejected: always starting a detached agent and attaching to it. It costs a process and a
  handover in every session, for the few that lose their connection.
- Rejected: `tmux`, `systemd-run --scope` or `nohup` around the agent: not on every host.

### E5. How long each side waits

- 60 minutes, `reconnect_minutes` in the host's entry of `config.toml`, sent in HELLO (tagged), at
  most 1440. It covers the 37-minute outage; persistent-mode's 10 minutes would not. The cost is
  small, as the build goes on doing useful work and then sleeps, and E7 frees the tree early.
- The agent counts from the moment it loses lane 0: EOF, or an error. It does not count
  silence: a client stopped with Ctrl-Z is silent, and its build waits for it today. A
  half-open connection turns into EOF when the host's TCP gives up, about 15 minutes on Linux
  [?] task 1.1, as the agent's pings always leave something unacknowledged. So a build of a vanished client
  lives for 75 minutes or so at most.
- When the time is over, the lane stops, and what follows is today's lost connection: the
  build is killed, the overlay's state is noted for the next build (overlay-mode V6), the lock goes.
- The client counts the time its machine was awake, so a laptop that sleeps longer still asks once;
  the host's answer decides.
- Timeouts for the peer's answers (`Replay`'s 600 s, `Shared::wait`'s 60 s and 600 s) stand still
  while lane 0 is away.
- FreeBSD and macOS: a waiting request may not reach the kernel's 600 s. The agent mounts with 600 s
  on FreeBSD too, and ends the session once a request has waited 540 s with lane 0 away. A
  build that needs nothing from the client keeps the full time. This is safer than an ETIMEDOUT
  which a build tool may take for a missing file.
- Rejected: distinguishing a killed client from a lost network by how the pipes close. It depends
  on the ssh version and the connect command.

### E6. Noticing the loss and dialling

- Each lane's sender pings after 2 s without an RTT sample (as now), so a live connection always
  brings something. The client takes a connection as lost at EOF, at an error, or after 15 s
  blocked in a read that brings nothing. Time in which the reader does not read, because the
  build's output or the applier's queue is full, does not count. A wrong guess costs a login.
- Wake-up: when the wall clock moved over 5 s more than the monotonic clock between two ticks (1 s),
  the machine slept, and the limit is 5 s for the next read. The same code works on macOS and
  Linux [?] task 4.1.
- Tries start at once, then after 1, 2, 4, 8, 15 and then every 30 s, and again at once after a
  wake-up. A login takes one of the 4 turns that bulk logins share (separate-flows F2), and one
  that has started is left to finish, as breaking logins off makes sshd refuse the next ones.
- Lane 0's ssh may ask for a password or a touch as at the start, with `ConnectTimeout=10`. Bulk
  lanes never ask, and dial once lane 0 is back. A bulk lane whose own connection does not come
  back goes over a channel of lane 0's.
- While one bulk lane is away, new bulk data goes to the lanes that are up; what the lane holds
  waits for it. Lane 0 going away stops nothing on the bulk lanes, which are usually lost with it.
- Rejected: `ServerAliveInterval` for acola's masters. The user's configuration may set its own,
  connect commands have none, and it says nothing about a blocked sshd.
- Rejected: watching network changes with each system's API. It saves seconds.

### E7. Sessions whose client is gone

- While a session can be resumed, the client has a file for it in `sessions/` in its data
  directory (directory 0700, file 0600): host, socket path, token. The process holds an exclusive
  `flock` on it and removes it at a clean end. A free lock means that the process is gone, also
  after a reboot, and no process id has to be compared.
- A new session puts the socket and token of each such file for its host in HELLO (a tagged field,
  at most 64). Its agent, before it takes the tree's lock, connects to each socket with a CONNECT
  that says "end", and the old agent ends as if its waiting time were over. The files go once the
  new agent's HELLO shows `RESUME`.
- The tree's lock is never broken. The new session waits for it as now, and it is free within
  about 2 s. An agent that does not react keeps it, and the user sees today's line about another
  build of the tree.
- Only this client's own dead processes are named, so another terminal, or another client on the
  account, is not affected.
- Rejected: a new session of a tree always taking the old one over. It would end a build whose
  client is only reconnecting.

### E8. What the build can do meanwhile

- Everything the host can answer: cached listings and content, output directories, the overlay's
  upper layer, staged files. A request that needs the client is queued on lane 0 and waits.
- Content is as fresh as during any build: a file not read yet is read at its version at the
  reconnect; content the agent holds is served as it would be without an outage; the client's checks
  for files changed here (native-protocol D13) go on, as it is the same process. No rescan at the
  reconnect: the outage only lengthens the time in which edits can meet the build.
- Output: the pipes are read while less than 1 MiB waits (as now), then the build blocks.
- Results: file data stays on the host's disk as now. Journal operations of a plain build wait in
  memory without a bound today; with 64 MiB of them queued, the agent stops taking FUSE requests
  until they drain, outside the file system's lock. The overlay mode journals nothing during the
  build.
- A build that ends during the outage goes on to its copy-back, which waits for the client.
- `--git`: fetch and checkout need no client; a wait for the credential stands still.

### E9. The end of the session

- The client reconnects for results and EXIT like for anything else. Once it has sent BYE it has
  everything: if the connection drops then, it tries for at most 10 s and exits with the build's
  status. Without BYE the overlay's results stay on the host, and the next build finds them equal
  to the local files (overlay-mode V6).

### E10. What the user sees

- On standard error, for lane 0 only:
  - `acola: connection lost; the build goes on, reconnecting for up to 60 min (Ctrl-C twice gives up)`
  - `acola: reconnected after 2 min 5 s`
  - `acola: Ctrl-C reaches the build when the connection is back; again gives up`
  - `acola: connection lost: the session on the host is gone` before exit 255.
- SIGNAL is an ordinary message, so a first Ctrl-C is delivered on the reconnect. SIGTERM and SIGHUP
  end acola at once during an outage, as whoever sends them does not wait.
- Exit codes do not change: the build's status when resumed, else 255.
- `--stats`: `reconnects: 2 (control 1), 2 min 5 s without a connection`. The agent leaves outages
  out of the logged waits, so the push hints do not count them.

### E11. Protocol

| New | Where | Content |
|---|---|---|
| `RESUME` | capability bit | both offer it, the client unless `reconnect_minutes = 0` |
| LANE_END | both directions, optional | empty |
| RESUMED | agent to client, optional | bytes received |
| CONNECT, tagged | client to agent | bytes received and attempt; or "end this session" |
| HELLO, tagged | client to agent | waiting time in minutes; ended sessions (socket, token) |

- Without `RESUME` on either side nothing changes: EOF stops the lane, and silence is not timed.
- An agent replaced by `acola --install` during a session: the new stub talks to the old agent
  process. Its command line and CONNECT fall under native-protocol D5's compatibility rules.
- deleted-trees adds a message (DELETED_TREES) and fields in the same release window: the second of
  the two to land takes the next free codes and tags.

### E12. What stays in persistent-mode

- The daemon, sessions that outlive builds, ssh forwarding and direct sockets as ways to
  reconnect, one connection per host, and reattaching after a daemon restart. The last one cannot
  use E1, whose state dies with the process; persistent-mode D8 says how it differs.
- Its ATTACH message, replay buffer, `--attach` command and 10-minute linger go; it uses E1 to E6
  with the same waiting time.

## Steps

Each is useful alone; group numbers are those of tasks.md.

1. Group 2, a bulk connection can be lost. It brings E1, E2, E3 and E6's detection while the agent
   is still tied to lane 0.
2. Group 3, lane 0 can be lost. The waiting time is 2 minutes until group 4 is in, so that a
   killed client cannot hold a tree for long. This covers the most common case.
3. Group 4, an hour, sleep and clients that are gone.

## Risks / Trade-offs

- [A build with timeouts of its own, such as tests, fails when a read waits for minutes] → its exit
  code is passed on; before, it was killed anyway.
- [A build left by a killed acola uses the host for up to about 75 minutes] → E7 ends it at the
  client's next session there; `reconnect_minutes` lowers it.
- [An agent holds its content store, up to 4 GiB, while it waits] → the waiting time.
- [A host name that leads to several machines: the reconnect reaches another one] → no socket there,
  so the client exits 255 as today. Nothing is lost that was not lost before.
- [15 s of silence on a link that only stalls] → a login that was not needed, no lost work. Task
  5.2 counts them on a slow link.
- [Copying bytes until they are acknowledged costs time on a fast link] → the batch is kept, not
  copied; task 2.1 measures it.
- [A change in the lanes' threads touches every session] → group 2 lands alone, with the simulator's
  cuts at every byte position of a short exchange.

## Migration Plan

- Client and agent update in any order (E11). Steps may ship in separate releases, or in one.
- Rollback: `reconnect_minutes = 0`, or an older peer. A leftover `sessions/` directory is harmless.
