# Design: separate flows for sessions and for control and data

## Context

- [v] acola runs ssh with `ControlMaster=auto` and one `ControlPath` per ssh command and host
  (`acola-link` `ssh.rs`; native-protocol D4): every session to that host is a channel of one
  master, one TCP flow, and the second run starts in about 275 ms instead of 1.8 s [v D4].
- [v] Inside a session everything goes on lane 0 unless `lanes` > 1; extra lanes are streamlocal
  forwards through the same master, or stub sessions through it (change ssh-lanes). ssh
  interleaves channels without priority, each with a 2 MiB window.
- [v] Each lane direction has its own `Pacer`: minimum RTT over 10 s, delivery rate over 10
  rounds, bulk window 2 × BDP, BBR-like probing, 0.9× while the RTT exceeds the minimum (`pace.rs`,
  native-protocol D8). Control and demand frames go outside the window, but behind any bulk bytes
  already in ssh's or TCP's buffers.
- [v] Three concurrent builds of a Swift package to one Linux build host over the WAN link
  (2026-12-21): one measured `rtt 2271.6 ms, rate 50 kB/s`, a data stall of 946 s and 81% of its
  wall time waiting serially on 480 reads of 2.7 MB. Alone, the same build measured 205.7 ms. The
  client's upload to both build hosts ran at 0.35–0.4 MB/s then, all of it acola's (`nettop`),
  against about 6 MB/s measured on 2026-12-04.
- [?] How much of the queue is in ssh's and TCP's buffers at the ends, and how much at the
  bottleneck between them (task 1.1).

## F1. Connections of a session's own

- A session opens its own ssh connections; none is a channel of a connection another session
  uses. With ssh: one master per connection slot (`ControlPath` per slot), held by one session
  through an exclusive lock on the slot's lock file, released at the session's end.
- An idle slot stays up for `ControlPersist` (10 minutes) and the next session takes it, so builds
  run one after another keep the fast start. Concurrent sessions open further slots.
- Connect commands and the `tcp` transport open a connection per flow the same way.
- Rejected: one master for all sessions with priority between them. ssh has no priority between
  channels, and one TCP flow keeps one queue.

## F2. Control apart from bulk

- Every session has at least two connections: lane 0 for control and demand (C0–C2, U0–U3: control,
  reads, listings, the results' journal) and a bulk lane for pushed contents and result data (C3–C5,
  U4). `lanes` counts bulk lanes, at least 1; the bulk lanes are connections of the session's own
  (F1), not forwards through lane 0's master.
- Both connections open in parallel at the start; the build starts on lane 0, and bulk data waits
  for its lane, or goes on lane 0 while the bulk lane is not up yet (a short build).
- A read then waits only behind control frames, a few hundred bytes, in its own connection's
  buffers. The two flows still meet at the path's bottleneck; F3 keeps that queue short.

## F3. Delay-based bulk pacing

- Bulk lanes slow when the RTT exceeds the base RTT (F4) by more than a target delay, and grow
  slowly below it, as LEDBAT (RFC 6817): target 25 ms or one bulk frame's time at the path's rate,
  whichever is larger [?] (task 1.2). The RTT is lane 0's, which carries no bulk data, so it
  measures the path's queue rather than the bulk lane's own.
- Sessions converge to shares without a table between them, as LEDBAT flows do; F4 removes their
  late-comer error.
- Bulk data yields to loss-based TCP flows on the same link. Builds wait on reads, not on bulk
  data, so that is the trade.

## F4. A shared base RTT

- Each side keeps, per build host, the lowest RTT any session measured in the last 10 minutes, in
  a small file under its state directory (`~/.config/acola` on the client, `~/.acola` on the
  host). A session that starts while the link is queued uses it rather than its own first samples,
  which include the queue. Past 10 minutes it expires: a path can change.

## Start time

- [?] Opening two connections in parallel over ssh with a cold slot: about 1.8 s (task 1.3); with a
  warm idle slot for lane 0 and a cold one for bulk, lane 0's start stays about 275 ms and the
  bulk lane comes up during the build.
