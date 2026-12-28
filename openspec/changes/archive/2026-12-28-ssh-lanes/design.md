# Design: Bulk lanes over ssh

## Context

- Native-protocol D4 plans lanes over ssh: streamlocal forwarding through acola's master by
  default, the stub where the build host refuses it. Lanes carry the bulk classes C4, C5 and U4;
  lane 0 keeps control and demand.
- The session runs one `Link` (`acola-link::io`) on the ssh session's stdin and stdout on each
  side. Each `Link` paces, acknowledges and compresses its own stream, so a lane is one more
  `Link`.
- Pushes are whole files in one DATA (offset 0, eof) and carry their version; the agent drops
  a push whose version is not the node's (D3, D12). The applier writes WDATA at its offset,
  accepts it before or after its CLOSE_WRITE, and places the file once it is complete (D13).
  So bulk messages may arrive on any lane in any order against lane 0, except that EXIT must not
  overtake them.
- Task 9.12 (`tests/checks/ssh-stub-lane`, OpenSSH 10.2p1): when the session's process exits,
  sshd stops passing input to the session: the process holding the descriptors gets EOF at once.
  Output still flows. While the process lives, sshd forwards no EOF from the build host: a
  closed output reaches the client only when the process exits.
- `acola --explain` does not exist yet; `--stats` is where the mechanism is named.

## Decisions

### L1. Settings

- `--lanes N` on the command line and `lanes = N` per host in `config.toml`, 1 to 8; the
  command line wins. 1 is the default: no extra lane, no socket, no forward.

### L2. Protocol

- LocalHello gets `5 => lanes: u32`, the extra lanes the client wants. The agent offers `LANES`
  in its HELLO head.
- An agent that agrees to `LANES` and is asked for lanes makes the lane socket (L3) and answers
  with `lane_token` and `3 => lane_socket`, the socket's path. An agent that does neither, or an
  older one, leaves both out, and the session runs on lane 0.
- Every extra lane's first frame is CONNECT with `LaneJoin { lane, token }`. The agent checks the
  token in constant time; a lane whose first frame is not CONNECT with the session's token, or
  that repeats a lane number, is closed. Frames before CONNECT are not handled.

### L3. The agent's lane socket

- `~/.acola/run/<id>.sock`, `<id>` 16 hex digits of random bytes. The directory is made with
  mode 0700, and the agent checks with `lstat` that it is a directory of the agent's user, not a
  symlink, with no access for group and others; otherwise it refuses lanes for the session.
  Where the path exceeds Linux's 108 bytes, `/tmp/acola-<uid>/` is used, checked the same way.
- At start, the agent removes socket files there that refuse `connect()` (ECONNREFUSED): their
  sessions are gone. A socket also refuses between `bind` and `listen`, so the agent binds its own
  as `<id>.bind` and renames it once it listens. The session removes its own at its end.
- One thread accepts until the session ends. A connection's first byte, read with `recvmsg`,
  tells the two kinds apart: 0 with two descriptors is a stub's handover (L5); anything else is
  the first byte of a CONNECT frame, put back in front of the stream.

### L4. Streamlocal forwarding

- The client runs `ssh -S <master> -O forward -L <local>:<remote> HOST` with the user's ssh
  words, `<local>` = `<master socket>.<id>`, which fits the 104-byte macOS limit when the master's
  does (17 more bytes; checked, else the stub).
- Each lane is a `connect()` to `<local>`; the client sends CONNECT and waits for the agent's
  first frame (its lane's first PING) for up to 10 s. EOF or a reset first means the channel
  failed: refused by sshd (`AllowStreamLocalForwarding`, `DisableForwarding`, `restrict` or
  `no-port-forwarding`), which the master's log names as `open failed` (read from the lines
  logged after this session's `-O forward`).
- `-O forward` failing (exit 255, the master's message) or the first lane failing makes the
  client cancel the forward and use the stub, with the reason kept for `--stats`.
- Cleanup: at the session's end `-O cancel` with the same arguments, and `<local>` removed.
  Each forward is listed in `<master socket>.forwards` as `<pid> <local> <remote>`,
  tab-separated, rewritten under `flock`; at start the client cancels and removes the entries of
  processes that are gone, since a running master keeps their forwards. The master listening on `<local>` makes a local `connect()` succeed, so
  a process check, not a connect, tells stale entries.
- Writing to a socket lane ends with `shutdown(SHUT_WR)`: another descriptor of the same socket
  (the reader's) would keep a plain close from reaching the peer.

### L5. The stub

- `acola-agent lane SOCKET` connects to the agent's socket, sends one 0 byte with its stdin and
  stdout (SCM_RIGHTS), puts `/dev/null` on its stdin, stdout and stderr, and reads the socket
  until EOF, then exits. The agent keeps the stub's connection with the lane's writer and drops
  both when the lane ends: the stub exits, and sshd closes the channel.
- The client starts each stub lane as a session of `Launcher::spawn` (the master over ssh, the
  command again for `connect`) and treats it like a streamlocal lane from CONNECT on, with the
  same 10 s wait. A stub lane that fails ends the attempt: the session runs on the lanes that
  opened, or lane 0 alone.

### L6. Routing

- A lane set per side holds the extra lanes that are up. A message of C4, C5 (client) or U4
  (agent) goes to the extra lane with the fewest bytes queued in its class; with none up, to
  lane 0. The room checks that pace pushes and uploads ask for the least-filled extra lane, so
  each lane gets up to the room the one lane had.
- An extra lane that fails during the session ends the session as lost, as lane 0 does: queued
  result data would be gone. On the agent, one that stops before it carried or held result data
  does not (the client gave up on it before its first frame); its lane number may join again.

### L7. The end

- The agent waits, as now, for the results to drain, on every lane, closes the extra lanes (each
  writer sends what it holds, then shuts its write side), then sends EXIT on lane 0. No lane
  joins after that.
- The client, on EXIT, waits for every extra lane's reader to reach its end before it closes the
  applier's queue, so no WDATA can come after EXIT is acted on; a second signal stops the wait.
  It then sends BYE on lane 0, closes its extra lanes, and removes the forward. Once EXIT has
  come no lane opens: a lane refused then is not taken for a failed mechanism, and the stub is
  not tried.

### L8. Statistics

- `--stats` gets a lanes line: `lanes: 4 over streamlocal`, `lanes: 4 over stub (streamlocal:
  REASON)`, or `lanes: 1 (stub: REASON)` when none opened; `lanes: 1 (the session ended before
  they opened)` for a build that ended first, `lanes: 1 (the agent opened no lane socket)`. The class counts sum all lanes; a
  line per extra lane gives its wire bytes per class in both directions.
