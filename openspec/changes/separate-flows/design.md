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

## F2. Control and small reads apart from bulk

- Every session has at least two connections: lane 0 for control and small demand (C0–C2, U0–U3:
  control, listings, small reads, the results' journal) and a bulk lane for large read replies
  (F5), pushed contents and result data (C4, C5, U4). `lanes` counts bulk lanes, at least 1; the
  bulk lanes are connections of the session's own (F1), not forwards through lane 0's master.
- Both connections open in parallel at the start; the build starts on lane 0, and bulk data waits
  for its lane, or goes on lane 0, paced the same, while the bulk lane is not up yet (a short
  build) or the other side takes no lanes.
- A small read then waits only behind control frames and other small replies in its own
  connection's buffers. The two flows still meet at the path's bottleneck; F3 keeps that queue
  short.

## F3. Delay-based bulk pacing

- Bulk data, large read replies included, slows when the queueing delay exceeds a target and grows
  slowly below it, as LEDBAT (RFC 6817). Target: 25 ms or one bulk frame's time at the path's
  rate, whichever is larger (task 1.2).
- The queueing delay is the larger of lane 0's RTT and the bulk lane's own, each over the base RTT
  (F4). Lane 0's shows the queue at the shared bottleneck, whoever built it; the bulk lane's own
  also shows bytes in its own ssh and TCP buffers, where task 1.1 found up to 2 MB. While bulk data
  is in flight lane 0 sends a PING per base RTT if it has no other sample (now one per 2 s).
- The bulk window's floor falls from 64 KiB to two smallest bulk frames, 16 KiB. At the 0.37 MB/s
  of task 1.1's slow link 64 KiB is 177 ms of queue, more than the path's whole bandwidth-delay
  product (50 KB), so the target could never be met; 16 KiB is 44 ms.
- Sessions converge to shares without a table between them, as LEDBAT flows do; F4 removes their
  late-comer error.
- Bulk data yields to loss-based TCP flows on the same link. That now includes large reads a build
  waits for: with a competing download they fall towards the floor, 16 KiB per round trip.
  [?] Whether that needs a higher floor for large reads (task 1.4).

## F4. A base RTT that a queue cannot raise

- Now the minimum RTT is that of the last 10 s, so a queue that stands longer becomes the minimum
  and every limit derived from it (the window of bulk and of demand) grows with the queue. F3 on
  such a base would accept any queue after 10 s.
- The base RTT falls with any lower sample. It rises only by a probe: when the delay has stayed
  above the target for 10 s although bulk data was cut to its floor, the session sends no bulk data
  for two round trips and takes the lowest RTT of the second as its new base. What is left then is
  not the session's own queue: a longer path, or traffic it cannot slow.
- Each side keeps, per build host, the lowest RTT any session measured in the last 10 minutes, in
  a small file under its state directory (`~/.config/acola` on the client, `~/.acola` on the
  host). A session that starts while the link is queued uses it rather than its own first samples,
  which include the queue. A base raised by a probe stays the session's own and is not written to
  the file; the old one expires there after 10 minutes.
- Demand's limit (window + 64 KiB) uses the same base, so it no longer grows with a queue either.
- Rejected: only a longer window than 10 s. It delays the same growth.

## F5. Large read replies are bulk

- [v] Now every reply to a READ is C2: it skips the pacing rate, and a client sends it as whole
  DATA messages of up to 256 KiB, never cut (native-protocol D7). One is 0.7 s at 0.37 MB/s.
- A reply to a READ of more than 64 KiB goes in a class of its own between C2 and C3: before pushes,
  after small reads, bulk for F2's lane and F3's pacing, and cut into bulk frames (8–256 KiB by the
  path's rate). A reply of up to 64 KiB stays C2.
- The size decides, not whether a process waits: the agent reads ahead in chunks of 256 KiB, up to
  32 at once, so read-ahead is always large except for a file's tail. Rejected: a read-ahead flag
  in READ, with the chunk a process waits for left in C2. That chunk alone is 0.7 s of queue on the
  slow link for every other session.
- All frames of one reply use one lane and keep their order (D7's rule for one READ). Replies on
  the bulk lane may arrive before or after INVAL and other replies on lane 0; DATA carries its
  version. [?] That an older reply arriving late does not take a file back to its old version: the
  agent now takes the version of any reply that differs (task 2.3's test).
- Protocol: agents now take only pushes on an extra lane, and count one DATA per chunk in a reply,
  dropping one that starts inside a chunk. So cutting and the bulk lane for replies need a HELLO
  feature `PACED_READS`; the agent then builds a chunk from its parts, and wakes its readers when
  the chunk is whole. Without the feature large replies stay whole and on lane 0, but paced.
- The client's room for whole READs (4 MiB of queued replies, native-protocol D9) counts both
  classes.
- A lone build's large read keeps the path's full rate: the target allows a full
  bandwidth-delay product in flight. [?] (task 1.4)

## What this does not fix

- A build that reads many small files one after another waits a round trip for each. A Swift
  package's build on the slow link, with no other build known to run, reported 447 misses, 3.3 MB
  and 81 s of serial wait in a 212 s run (`--stats`, 2026-12-22). Separate flows cannot shorten a
  round trip; the files must be sent before they are asked for, which is another change.

## Start time

- [v] Task 1.3, 2026-12-21, the development Mac to the general Linux build host over hotel Wi-Fi
  and a port-forward, medians of 5: `acola HOST -- true` takes 3.06 s with a cold slot and 0.73 s
  with a warm one; a plain `ssh HOST true` on a new connection 1.72 s, two opened in parallel
  1.77 s. Opening the bulk connection beside lane 0 adds no start time; a cold slot costs about
  2.3 s over a warm one on this link. [?] The same between the client VM and the builder VM
  (task 1.3 stays open for it).

## Measurement

- Task 1.1 records the queue with 1, 2 and 3 concurrent sessions over the WAN link, before any
  change, from `--stats` RTT and the chained-read wait.
- [v] Task 1.1, first load, 2026-12-21 (client VM to builder VM over the isolated link, netem
  50 ms and 48 Mbit/s each way, 26.12.6, one shared master; 3 rounds): each session did 2000
  serial 4 KiB reads and wrote a 150 MB result. With the overlay mode the result is copied back
  only after the command ends, so reads and bulk never overlapped: every session's RTT stayed at
  100–104 ms and its serial wait at 202 s (2000 × one round trip) with 1, 2 or 3 sessions; wall
  time grew only by the copy-backs (+26 s, +50 s, +75 s at ~5.8 MB/s). The build host's sshd
  buffers reached about 1 MB of Send-Q and 208 ms rtt only in that tail. 
- [v] Task 1.1, second load, 2026-12-21 (same link and release; waits per read from `--trace-out`,
  measured on the build host; 3 rounds):
  - Bulk toward the host (one session reads a 150 MB file while one or two others do 2000 serial
    4 KiB reads): the client's ssh socket holds up to 2 MB (Send-Q) and its TCP rtt reaches
    360 ms. The reads issued during the 27 s of bulk wait 230–370 ms (p95 356–368 ms) against
    101 ms idle; each demand session loses 17–19 s. The bulk session's own `--stats` rtt is
    407–413 ms; the demand sessions' stays at 106 ms, as they send nothing bulk.
  - Results toward the client (one session's 150 MB copy-back during the others' reads): sshd
    holds up to 620 KB and rtt reaches 110 ms; reads wait 104–107 ms (p95 108–111, max 255).
  - So the queue sits in the sending ssh socket, behind one channel's 2 MiB window, and the
    pacer does not keep it down in the direction toward the host. A second channel on the same
    connection (F2 alone) would queue in the same socket; what bounds the wait is the bulk
    sender's in-flight data (F3), or a separate TCP connection for control.
- [v] The same loads on a real slow link, 2026-12-22 (a Mac client on hotel Wi-Fi to the general
  Linux build host, ssh through a port-forward; 26.12.6; 600 reads and 20 MB of bulk per session;
  3 rounds). Waits are of the reads issued during the bulk. Other builds of the same client, each
  copying back 370–520 MB, shared the link in all runs but the reads alone of rounds 1 and 2 and
  the first round of one large read; only those three are clean:

| Load | Wait p50 per round (ms) | Wait p95 (ms) | Max (ms) | Reading session's wall (s) |
|---|---|---|---|---|
| reads alone (whole run) | 135, 135, 190 | 151, 144, 532 | 1388 | 85, 85, 151 |
| one session reads a 20 MB file | 852, 1389, 2260 | 2050, 2523, 3652 | 4712 | 131, 188, 226 |
| the same, two reading sessions | 661–734, 1921–2090, 2582–2594 | 1642–4308 | 4838 | 159, 215, 328 |
| one session's 20 MB result copied back | 200, 136, 232 | 347–640 | 996 | 100, 92, 110 |
| the same, two reading sessions | 199–293 | 483–778 | 956 | 98, 114, 110 |

  - The clean run is enough to show the fault: one large read at 0.37 MB/s makes the other
    session's reads wait 852 ms (p95 2050) against 135 ms, about 0.3 MB queued ahead of them.
    [?] How the wait scales with the link's rate, and the copy-back rows: to redo on a quiet link.
  - The large read's own minimum RTT over 10 s was 4.3 s in the clean run, on a 135 ms path.
- [v] Why the pacer allows it (`class.rs`, `lane.rs`, `pace.rs`): file data a build reads is C2, a
  demand class, whatever its size and also when it is read ahead. All 20 MB went as C2. Demand
  frames skip the pacing rate and wait only for the window, 2 × rate × minimum RTT + 64 KiB. The
  minimum RTT is forgotten after 10 s, so a queue that stands longer becomes the "minimum" and
  the window grows with it. [?] That this growth, and not the first 10 s, makes most of the queue.
- F2 and F3 as first planned did not cover this load: F2 kept all of C2 on lane 0 with control, and
  F3 paced only bulk classes. F4's rule for raising the base and F5 were added for it (2026-12-22).
  The simulator below missed it, as its bulk is U4 result data; task 1.4 adds the load.
- [v] Simulator, task 1.2, 2026-12-21 (`acola-link` `sim` `shared_bottleneck_variants`, release
  build): 3 sessions start 5 s apart on one 6 MB/s, 121 ms path with a 1,000-segment bottleneck
  queue and 2 MiB of send buffers per connection; each uploads incompressible result data and
  sends a GETATTR every 100 ms; 15–45 s counted. F3's prototype: above the target the delay
  window is cut once per round trip by up to half; below it, it grows by up to one bulk frame
  per round trip.

| Variant | Demand RTT p50 / p95 / max (ms) | Upload MB/s per session | Total MB/s |
|---|---|---|---|
| one lane per session (now) | 127 / 131 / 133 | 3.82, 0.99, 1.17 | 5.98 |
| control apart (F2) | 128 / 133 / 136 | 3.31, 1.41, 1.27 | 5.99 |
| F2 + base RTT (F4) | 126 / 130 / 133 | 3.60, 1.65, 0.74 | 5.98 |
| F2 + F4 + target 10 ms | 123 / 127 / 129 | 2.50, 2.24, 0.76 | 5.50 |
| F2 + F4 + target 25 ms | 126 / 130 / 134 | 3.12, 2.40, 0.47 | 5.98 |
| F2 + F4 + target 50 ms | 126 / 130 / 132 | 3.53, 1.67, 0.78 | 5.98 |

- On a path whose only traffic is acola's own paced sessions, today's per-session pacing keeps
  the queue within about 12 ms with 3 sessions; F2, F3 and F4 change it by a few ms. The 2.27 s
  RTT of 2026-12-21 came from a queue outside this model: a slow shared client uplink (hotel
  Wi-Fi, 0.35–0.4 MB/s up) with its own buffer, or traffic acola does not pace. Task 1.1
  measures the real path. Shares are unfair in every variant: the first session keeps up to 5×
  the last one's rate.
- Target: 25 ms. It costs no throughput here and bounds the queue when something else builds
  it; 10 ms trims 3–4 ms off p95 at 8% of the rate.
