# Design: persistent mode

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.
Numbers marked "est." are estimates to be replaced by measurements.

## Context

This change follows native-protocol (M1–M6) and change reconnect, and reuses their protocol, link
and agent.

One-shot costs per build over a WAN link, measured on a 2-CPU build host at 121 ms (native-protocol
design.md Context):

- [v] New ssh session over the kept master: median ≈ 275 ms; new connection after the 10-minute
  persist period: 1.8 s.
- [v] Round trip 121 ms; about 6 MB/s each way.
- The agent's start, namespaces and mount, and the first flight (HELLO, CACHE_DELTA, root listing):
  at least one round trip plus the agent's start [?] task 1.1.
- File contents do not outlive a session. Metadata survives in the encrypted cache (native-protocol
  D11), but every build fetches again the content it reads.

## Goals / Non-Goals

Goals: builds that start at once and warm; several terminals and trees over one connection; builds
that survive a dropped connection or a sleeping laptop; the same results as one-shot.

Non-goals: a remote terminal (stdin stays `/dev/null` and there is no pty, as in one-shot mode);
watch mode that rebuilds on save (a later change could add it on top of push on save); serving
several clients from one server (server-mode).

## What persistent mode saves

| Cost in one-shot mode | In persistent mode | Size over a WAN link (121 ms, ~6 MB/s) |
|---|---|---|
| An ssh session per build | none: RUN on the open connection | 275 ms per build, 1.8 s after 10 idle minutes [v] |
| Agent start, namespaces, mount, first flight | none | ≥ 121 ms per build [?] task 1.1 |
| Contents read by the build fetched again | kept in RAM; only changed files move | e.g. 50 MB of sources ≈ 4 s at 6 MB/s and 2:1 compression (est.) |
| Edited files fetched when the build first reads them | pushed on save, before the build starts | one round trip per stall avoided |
| Kernel caches of the mount (entries, attributes, pages) start empty | kept, invalidated per change | FUSE requests per build [?] task 1.1 |
| Tool daemons (Gradle, Kotlin, sccache) start cold | kept between builds when `keep_processes` is on | seconds per build [?] task 1.1 |
| Link estimates (RTT, rate, window) and codec rates start from defaults | kept | the first seconds of each build |
| Builds of two trees use separate ssh sessions and compete | one connection per host, one priority order | demand latency under another tree's push |
| A reverted file, or the same file in another worktree, is sent again | content ids: not sent | per file |

What it costs: memory on the build host between builds; a longer time in which tree content sits in
RAM, and so possibly in swap (project-requirements, "Swap is reported"); one more process on each
side; and tool daemons that may miss changes (D3).

## Decisions

### D1. Processes and sockets

- Local: `acola --daemon`, one per user, started by the first client that needs it (a lock file
  keeps it to one) or by a launchd or systemd user unit. Its socket is
  `$TMPDIR/acola/daemon.sock` on macOS (a per-user directory) and
  `$XDG_RUNTIME_DIR/acola/daemon.sock` on Linux, in a directory with mode 0700. The daemon checks
  the peer's uid (`getpeereid` on macOS, `SO_PEERCRED` on Linux) and serves only its own user. On
  Windows (windows-client) the socket is a named pipe that only the user's SID may open, and the
  daemon starts on demand or from a logon task.
- Client and daemon exchange versions first. An older daemon is replaced: it stops accepting,
  finishes its builds and exits, and the client starts a new one.
- Remote: the agent's persistent mode, one process per user and host. It holds that user's
  sessions and listens on `~/.acola/run/agent.sock` (directory mode 0700, peer uid checked). Not
  `$XDG_RUNTIME_DIR`: logind removes it when the user's last login session ends, which is just when
  a connection drops [?] task 1.3.
- Where logind kills a user's processes at logout (`KillUserProcesses=yes`), sessions die with the
  connection; acola then says so and falls back to one-shot. Turning on linger is the host
  administrator's choice [?] a Linux build host's setting, task 1.3.

### D2. Sessions and builds

- A session belongs to one tree, host and remote user. The tree is the working directory, as in
  one-shot mode. A build whose working directory lies inside the tree of an open session joins it,
  with its working directory set to that subdirectory.
- On the remote, a session holder owns the namespaces (on Linux; native-protocol D23 elsewhere), the FUSE mount and the
  session's state. Each build is a child of it with its own build id.
- Messages, under a new protocol version. Every frame carries a session id; RUN, SIGNAL, IO and
  EXIT are native-protocol's (D21) with a build id added:

| Frame | Class | Body |
|---|---|---|
| RUN | C0 | build id, argv, environment variables, working directory (NodeRef), last watcher event sent, flags |
| SIGNAL | C0 | build id, signal (INT, TERM, HUP) |
| ATTACH | C0 | session token: a restarted daemon joins the session over new lanes (D8) |
| END | C0 | end the session |
| REF | C2 or C4 | NodeRef, version, content id: content the host holds already |
| IO | U1 | build id, stream (stdout or stderr), bytes |
| DROP | U2 | content ids the host no longer holds |

- IO travels in a demand class (native-protocol D21), so output never waits behind bulk data.
- Several builds can run in one session at once. They share the tree view, as two processes share
  a local tree.

### D3. Builds see every change made before they started

- The daemon watches each open tree through the local platform layer (native-protocol D22):
  FSEvents on macOS (file-level events), inotify on Linux, ReadDirectoryChangesW on Windows, with a
  check of the subtree when a watcher runs out of watches or its buffer overflows.
- When a build starts, the daemon flushes the watcher (`FSEventStreamFlushSync` on macOS; inotify
  drained to empty on Linux; the USN journal read to its end on Windows, windows-client W6),
  sends the INVALs that results, then RUN with the last event's position. The remote applies every INVAL up to that position, including the kernel's caches
  (notify inval inode and entry), before it starts the command. INVALs and RUN travel in order on
  lane 0, so the barrier costs no round trip.
- A gap in the watcher's history (daemon restart, `MustScanSubDirs`, a watcher overflow) falls
  back to native-protocol's validation (CACHE_DELTA, or VALIDATE without a journal) for that
  subtree before RUN.
- Tool daemons that watch files, such as Gradle's file-system watching or Bazel's `--watchfs`,
  see changes made inside the mount. The kernel may raise no inotify events for changes the FUSE
  server announces [?] task 1.2. A tool that misses them could build stale outputs, so kept
  processes are off by default (D4), and task 1.2 decides per tool.

### D4. What stays between builds

- The mount and the kernel's caches, kept valid by D3.
- Metadata in RAM, also written to the encrypted cache as in one-shot mode (native-protocol D11),
  so a session that ends leaves a warm cache.
- Contents in one RAM store per remote agent, keyed by BLAKE3 content id, shared by the user's
  sessions on that host: a second worktree of a repository finds most of its content there. The
  daemon knows which ids the host holds (DROP keeps that view right) and sends REF instead of the
  bytes. It hashes a file only when it reads it to send it.
- Limits: RAM per agent, min(25% of the host's RAM, 4 GiB) by default (est., task 3.6), least
  recently used content dropped first. The agent also drops content when `/proc/pressure/memory`
  shows pressure [?] PSI enabled on a Linux build host, task 1.3.
- On hosts other than Linux, namespaces are replaced as in native-protocol D23: the mount is
  visible to the user's processes, kept processes are found by the agent's reaper or process
  group, and memory pressure comes from that system's counters.
- Processes: with `keep_processes` on (per tree or host), processes a build leaves running, such
  as a Gradle daemon, stay in the session's PID namespace until the session ends. With it off, the
  default, each build runs in its own PID namespace and its leftovers die with it, as in one-shot
  mode. Ctrl-C stops the build's command in both cases. Whether the default changes is decided
  after task 1.2.

### D5. Push on save

- On a change event the daemon sends the INVAL at once (C3). After 100 ms without further events
  for that file (editors write a temporary file and rename it) it sends the content (C4) if the
  last build of the session read the file and the RAM store has room.
- Pushes go out only while no build is running or the link is idle, so they never slow a build.
- Effect: the edit-build loop no longer starts with a round trip for each edited file.

### D6. Ways to reach the build host

| Method | How | When |
|---|---|---|
| Persistent ssh connection (default) | the daemon keeps native-protocol's ssh master and a session running `acola-agent lane <socket>`, which hands its stdin/stdout to the agent (SCM_RIGHTS), as change reconnect E3 does | works wherever one-shot works, hosts that open only port 22 included |
| ssh forwarding | `ssh -N -o ExitOnForwardFailure=yes -L <local socket>:~/.acola/run/agent.sock`; the agent runs detached or as a systemd user unit | the agent should outlive acola's ssh sessions; each new connection is a new channel, no new ssh session |
| Direct socket | native-protocol D16–D19, no ssh: the persistent agent is the listener, with the keys added once (native-protocol D17) | a reconnect after a network change costs one TCP and TLS handshake |

- ssh forwarding needs `AllowStreamLocalForwarding`, on by default in OpenSSH [?] a Linux build
  host, task 1.3.
- The same methods reach a server (server-mode).

### D7. One connection per host

- All sessions to one host share one connection and its lanes. The scheduler keeps
  native-protocol's class order across sessions; within a class, sessions take turns. A big push
  for one tree never delays another tree's demand.

### D8. Reconnect

**Work in progress, not decided**: this section follows change reconnect, whose plan is not accepted
yet.

- A dropped connection is change reconnect's (E1 to E6 there): the lanes outlive it, the builds go
  on, and the daemon dials as the one-shot client does, with the same waiting time
  (`reconnect_minutes`, 60 by default) and the same bounds on memory. Lanes belong to the
  connection of a host (D7), so all its sessions pause and resume together.
- The agent waits that long also when no build runs; the idle limit (D9) may end a session
  earlier.
- The client in the terminal prints reconnect's lines (E10), which the daemon passes to it.
- A restarted daemon is this change's own. The lanes' state died with the old process, so it cannot
  resume them. The daemon keeps session tokens in a state file (mode 0600), opens new lanes and
  joins its sessions there with ATTACH:
  - an idle session goes on after the check of D3 for a gap in the watcher's history;
  - a build that was running cannot be taken over, since requests and results may be half
    done: it ends as a lost connection ends it, its results are settled by the next build
    (overlay-mode V6), and its client exits with 255.
  Rejected: repeating unanswered requests and unconfirmed results to a new daemon. Each message
  type needs a rule, for a daemon crash during a build.

### D9. Idle end and limits

- A session is idle when no build runs and no client waits on it. After the idle limit (default 30
  minutes, est.) it ends: kept processes are killed and its content leaves the RAM store unless
  another session holds the same ids. The metadata cache stays, encrypted, as in one-shot mode.
- The agent exits when it holds no session. A user agent holds at most `max_sessions` sessions
  (default 8, est.); the oldest idle session gives way to a new one.

### D10. Command forms

- `acola [OPTIONS] HOST -- CMD…` runs CMD on HOST, in every mode.
- `acola [OPTIONS] CMD…`: when the second argument is not `--` and a default host is configured
  (`host` in the tree's `.acola` or in `~/.config/acola/config.toml`), all arguments are the
  command. Without a default host, the first argument is the host, as in the prototype's
  `acola HOST CMD`. `-H HOST` overrides the default.
- acola's options end at the first argument that is not one of them, so in
  `acola cargo test -- --nocapture` the `--` belongs to cargo.
- `mode = "persistent"` per host or tree in the configuration, or `--mode` per run.
- acola's own commands are options, as the prototype's `--install` and `--id` are:
  `acola --daemon`, `acola --status`, `acola --end [DIR]`. A command named `status` never
  clashes with them.

### D11. Security

- Local socket: directory mode 0700 and the peer uid check. The daemon runs as the user and reads
  only what the user can read.
- Remote socket: the same, under `~/.acola/run/`. Over ssh, reattaching rests on the user's ssh
  authentication; direct sockets rest on the keys pinned at first contact (D6).
- Tree content stays in RAM, within D4's limit, and leaves it when its session ends (D9).
- Kept processes are the user's own build processes; they end with the session.
- The daemon's logs and metrics hold no paths, file names or command lines.

### D12. Statistics and metrics

- `--stats` adds the session, whether it was warm, the time from RUN to the command's start, the
  bytes REF saved, the pushed-on-save files the build read, and reconnects.
- With `metrics.listen` set, the daemon serves `/metrics` (project-requirements P5):
  `acola_daemon_sessions{state}`, `acola_daemon_builds_total{result}`,
  `acola_daemon_build_start_seconds` (histogram), `acola_daemon_link_bytes_total{host,direction,class}`,
  `acola_daemon_saved_bytes_total`, `acola_daemon_push_on_save_total{outcome}` (read, unused),
  `acola_daemon_reconnects_total{host}`.

## Risks / Trade-offs

- [A build reads a file saved just before it started, but the event is still on its way] → the
  flush at RUN (D3); task 2.4 runs 1000 such builds.
- [Tool daemons miss changes in the mount] → kept processes are off by default; task 1.2.
- [Memory held on a small host (a 2-CPU build host: 7 GiB)] → D4's limit, pressure-driven dropping, idle end.
- [logind removes the runtime directory or kills processes at logout] → the socket lives under
  `~/.acola/run/`; task 1.3 checks a Linux build host.
- [Version skew between client, daemon and agent] → a version check at each hop; an older daemon is
  replaced when the client starts, an older agent when it holds no session.
- [Daemon crash] → idle sessions wait on the host, and the restarted daemon joins them from its state
  file; running builds end (D8).

## Migration Plan

1. Local daemon and thin client over one-shot sessions (no remote changes): same results, one
   process to manage connections.
2. Persistent remote sessions and the barrier (D2–D4, D9).
3. Push on save and content ids (D4, D5).
4. Reattaching after a daemon restart, ssh forwarding and direct reconnects (D6, D8).
5. The gate (task 5.2); then persistent mode can become the default for configured hosts.

## Open Questions

- Default idle limit, memory limit and `max_sessions` (tasks 3.6 and 5.2).
- Should push on save also send new files that no build has read yet?
- Should the installer offer launchd and systemd user units for the daemon?
