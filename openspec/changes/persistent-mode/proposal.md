# Proposal: persistent mode

## Why

A one-shot build pays its setup every time: an ssh session (≈ 275 ms over the kept master, 1.8 s
without it [v] native-protocol design.md Context), the agent's start, the mount and the first
flight. It also starts cold: file contents never outlive a session (native-protocol, "No file
content at rest on the build host"), so every build fetches again what the last one read, and tool
daemons such as Gradle's die with the session. Keeping both ends alive between builds removes
these costs.

## What Changes

- `acola --daemon`: one local daemon per user. It holds the connections and the sessions;
  `acola CMD` and `acola HOST -- CMD` become thin clients of it. Without a daemon, acola runs
  one-shot as before.
- Persistent remote sessions, one per tree, host and user: the mount, the metadata, file contents
  in RAM and the processes builds leave behind (tool daemons) stay between builds, until an idle
  limit.
- Builds within a session get ids, so several terminals can build in one tree at once.
- The daemon watches the tree and pushes changes on save. A barrier at each build's start makes
  sure the build sees every change made before it started.
- A dropped connection is replaced by change reconnect's mechanism (a plan not decided yet), here also between builds and
  after a restart of the daemon.
- Ways to reach the build host: a persistent ssh connection (the default), ssh forwarding of the
  remote agent's Unix socket, or native-protocol's direct sockets.
- One connection per host carries all sessions to that host, in one priority order.
- Content ids: content the host already holds is not sent again (reverts, other worktrees).
- `acola --status` and `acola --end`. `--stats` names the session and whether it was warm, and
  the daemon serves Prometheus metrics when configured.

## Capabilities

### New Capabilities

- `local-daemon`: the daemon, the thin client, command forms, watching and push on save, status.
- `persistent-session`: long-lived remote sessions, builds within them, reattaching and limits.

### Modified Capabilities

None yet. That a lost connection does not end the session is change reconnect's (session-resume),
in every mode.

## Impact

- Code: the daemon and the thin client in the `acola` binary; a persistent mode in the remote
  agent. Protocol: session ids, build ids on native-protocol's RUN, SIGNAL, IO and EXIT, and the
  ATTACH, END, REF and DROP messages, under a new protocol version. Reconnecting uses change
  reconnect's messages.
- Build host: memory held between builds, within limits; a control socket under `~/.acola/run/`.
  Still no root.
- Local machine: one background process per user, a socket in the user's temporary directory, and
  a file watcher per open tree.
