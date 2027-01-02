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
- Slots from 6 on, past two builds' connections, stay up for 1 minute only. macOS starts an `sshd`
  per connection, at most 42 at a time (`Instances` in the system's `ssh.plist`, which cannot be
  changed), and closes further connections at once. [v] 2027-01-02, a macOS build host: 9 builds at
  once left 27 idle connections for 10 minutes; a smoke run in that time needed about 30 more, and
  with 42 open `launchd` logged `Could not create new instance of inetd service: 67: Too many
  processes` and every new login failed. The cost is a handshake per connection when as many
  builds start together again more than a minute later. With the change [v]: 9 builds at once left
  27 connections, 6 of them 70 s later, and a smoke run right after had no refused login.
- Connect commands and the `tcp` transport open a connection per flow the same way.
- Built (task 2.2): slot 0 is the master socket of before, so a master already up is reused;
  slot `n` is `<socket>-n`, with its own log and forwards file, and `<socket>[-n].lock` held
  with `flock` by the launcher (and its clones: lane 0 and the stub lanes of the session). The
  lock goes with the process, so a lock file left behind by one that is gone is free. A session
  takes the first free slot whose socket exists (its master is up), else the first free one;
  slots are used from 0 up, so the search ends at the first slot never used, at most 64.
  Commands other than a build (`--install`, `--forget`, `bench`) take no slot: they use slot 0's
  master, shared, as before. With every slot held, a build does the same.
- Rejected: one master for all sessions with priority between them. ssh has no priority between
  channels, and one TCP flow keeps one queue.

## F2. Control and small reads apart from bulk

- Every session has three connections by default: lane 0 for control and small demand (C0–C2, U0–U3:
  control, listings, small reads, the results' journal) and two bulk lanes for large read
  replies (F5), pushed contents and result data (C4, C5, U4). `lanes` counts bulk lanes, at least
  1, 2 by default; each is a connection of the session's own (F1), not a forward through another
  lane's master.
- The bulk lanes come up once the agent has answered on lane 0, at most 4 logins to a host at once
  over all sessions of the client. The build starts on lane 0, and bulk data goes on it, paced the
  same, while no bulk lane is up yet (a short build) or the other side takes no lanes.
- [v] Rejected: opening them all at the start (built first in task 2.3, with one bulk lane). sshd's
  `MaxStartups` (10:30:100 by default) drops some logins from ten unfinished ones on, and a build
  whose lane 0 is dropped fails: the smoke suite, whose steps leave seven sessions' slots, failed 7
  or 8 checks in 4 of 6 runs with cold slots and two bulk lanes (2026-12-25; the host logged the
  drops).
- Built (tasks 2.3, 2.5): the client takes a slot per bulk lane at the session's start and brings
  the masters up (`ssh … true`) after the agent's HELLO; the lanes open one after another as in
  change ssh-lanes, through a forward on their master or the stub over it. `lanes` (setting and `--lanes`) now counts bulk lanes, at most
  `LANES_MAX` − 1. With fewer slots free, the lanes share the masters there are; with none, the
  session runs on lane 0 alone. A later lane that fails leaves the ones before it. A bulk slot's ssh runs
  with `BatchMode=yes` and `ConnectTimeout=10` (after the user's words, which win): it never asks
  on the terminal while lane 0's ssh may; a host that needs a password runs on lane 0 alone. The
  lanes wait at most 15 s in all for the bulk masters (a key's touch nobody gives), then
  they fall back as when it fails. A session that ends first waits for none.
- [v] A login once started is left to finish, holding its slot and turn, also when its session
  ends. Stopping it (built first) made sshd refuse the client's next logins for 16–18 s
  (`PerSourcePenalties`, on by default since OpenSSH 9.8), lane 0's too: 2 of 6 cold smoke runs
  failed that way (2026-12-25). With both rules, 8 of 8 cold runs passed and the host's log had no
  refused login.
- A small read then waits only behind control frames and other small replies in its own
  connection's buffers. The two flows still meet at the path's bottleneck; pacing (F3) keeps that
  queue short.
- Why two bulk connections (task 2.5, 2026-12-25; simulator with CUBIC connections, tail drop and
  random loss, test `bulk_lanes_and_loss`, one run per case). A lost packet slows one TCP
  connection, not the other. A large read alone, MB/s:

  | Path | 26.12.6 | 1 | 2 | 3 |
  |---|---|---|---|---|
  | 0.37 MB/s, no loss | 0.37 | 0.35 | 0.37 | 0.37 |
  | 0.37 MB/s, 1% loss | 0.14 | 0.14 | 0.29 | 0.37 |
  | 6 MB/s, no loss | 5.99 | 6.00 | 5.97 | 5.98 |
  | 6 MB/s, 0.1% loss | 0.70 | 0.75 | 1.53 | 2.23 |
  | 6 MB/s, 1% loss | 0.15 | 0.15 | 0.32 | 0.46 |

  Each lane paces alone, so more lanes build a longer queue. Small reads' p95 at 0.37 MB/s without
  loss is 163, 183 and 307 ms with 1, 2 and 3 lanes beside one large read, and 183, 307 and 309 ms
  beside two (26.12.6: 1445 and 2840 ms). So two, not three; beside two large reads on the slow
  path this misses F5's bound (204 ms), which one lane meets.
- Rejected: two bulk connections without pacing. The same small reads take 307 ms instead of 183,
  838 instead of 183 ms with a queue four times as deep, and 163 instead of 133 ms at 6 MB/s; a
  large read is no faster. Also rejected: pacing only while small reads are active. It gives back
  the 1–4% serial 256 KiB and 1 MiB reads lose on the slow path, but a large read loses 5–8% at
  6 MB/s when small reads come and go, and serial 1 MiB reads there take 619 instead of 295 ms
  where the path's queue is short: whole bursts overflow it.
- [?] The simulated loss is random; Wi-Fi loses packets in bursts. One READ's reply stays on one
  lane (F5), while the simulator spreads its chunks, so a lone serial read of 1 MiB gains less from
  the second lane than simulated. 3.1 measures a real link.

## F3. Bulk pacing stays as it is, with two corrections to its estimates

- Bulk lanes use native-protocol D8's pacer. In the simulator (task 1.4) it meets the bound
  for small reads once large replies go through it (F5).
- Task 1.5 adds two corrections, without which a reply paced after idle is slower than sent whole:
  - Trains: the frames sent from idle form a train; its rate is the bytes acknowledged over the
    time between its first and its later ACKs, for at most one round trip, once 64 KiB are
    acknowledged over at least 20 ms (four ACK delays: ACKs bunched on the way back cannot make a
    train look fast, and a LAN, whose round trip is shorter, has none). It is a delivery-rate sample, kept whether or not the sender was app-limited;
    F5's budget uses the larger estimate of the session's lanes. A whole reply's train measures
    the bottleneck; a paced one its pacing rate, which start-up's gain of 2 doubles per reply.
  - Frame time: a round trip longer than the minimum by up to one bulk frame's real time (8 KiB is
    22 ms at 0.37 MB/s, beyond D5's 4 ms) is no queue while the lane has at most a BDP in flight.
    Before, every RTT sample on the slow path read as a queue and pacing ran at 0.9×. Counting the
    frame time also with more than a BDP in flight lets 2 large reads raise small reads' p95 at
    0.37 MB/s from 183 to 228–337 ms (task 1.5).
- Rejected: LEDBAT-like pacing to a 25 ms delay target. With it a large read got 27% of a 0.37 MB/s
  path after the path's round trip grew by half (79% without), 3% of a 6 MB/s one (80%), and under
  half the rate where the rate varies (96–99%); beside a TCP flow at 0.37 MB/s, 20% against 65%. It shortened small
  reads' waits only with 4 large reads or a varying rate.
- [?] The simulator has no ACK compression, and D8 records a real path where the pacer's estimate
  overshoots and a queue of one bandwidth-delay product stands. 3.1 measures a real link; if small
  reads miss its bound there, this decision is taken again.

## F4. The minimum RTT stays that of the last 10 s

- Rejected: a base RTT shared between sessions and never raised by a queue. Its reason was the
  4.3 s minimum of task 1.1, but there the queue came from replies that were not paced. With F5 the
  queue does not stand: a known base shortens small reads' p95 by at most 33 ms (4 large reads at
  6 MB/s, 166 to 133 ms) and lengthens it with 2 large reads at 0.37 MB/s (183 to 294 ms). After
  the path's round trip grows by half, it leaves a large read 27% of the 6 MB/s path.

## F5. Large read replies are bulk

- [v] Now every reply to a READ is C2: it skips the pacing rate, and a client sends it as whole
  DATA messages of up to 256 KiB, never cut (native-protocol D7). One is 0.7 s at 0.37 MB/s.
- A reply to a READ goes in a class of its own between C2 and C3 (before pushes, after small reads,
  on F2's lane, paced (F3), and cut into bulk frames of 8–256 KiB by the path's rate) unless it is
  at most 64 KiB, or the data replies outstanding with it take at most 50 ms at the path's
  estimated rate (task 1.5). Outstanding: bytes in flight and queued as replies, on both lanes.
  The rate is the larger of the lanes' delivery-rate estimates (F3); before any estimate, 6 MB/s on a WAN and
  1 GB/s on a LAN (D6's priors). The whole READ goes one way, never split between the classes.
- The size decides, not whether a process waits: the agent reads ahead in chunks of 256 KiB, up to
  32 at once, so read-ahead is always large except for a file's tail. Rejected: a read-ahead flag
  in READ, with the chunk a process waits for left in C2. That chunk alone is 0.7 s of queue on the
  slow link for every other session.
- All frames of one reply use one lane and keep their order (D7's rule for one READ). Replies on
  the bulk lane may arrive before or after INVAL and other replies on lane 0; DATA carries its
  version. [v] An older reply arriving late does not take a file back to its old version: the agent
  takes a reply's version only when it is newer (versions are ctimes), and its store keeps a
  chunk's newer version over an older reply or push, whose readers ask again. A lower version
  that answers a request sent after the higher one was learned is taken: the local clock went
  back (task 2.1, 2026-12-25, `acola-remote` test
  `an_older_reply_after_a_newer_one_keeps_the_newer_version`). The agent has no handler for INVAL
  yet: it learns a newer version only from replies and listings, so the test has a newer reply
  come first.
- Protocol: agents now take only pushes on an extra lane, and count one DATA per chunk in a reply,
  dropping one that starts inside a chunk. So cutting and the bulk lane for replies need a HELLO
  feature `PACED_READS`; the agent then builds a chunk from its parts, and wakes its readers when
  the chunk is whole. Without the feature large replies stay whole and on lane 0, but paced.
- Built (task 2.1): the class is `C2L`, a bulk class between C2 and C3; `PACED_READS` is HELLO bit
  1 << 6. The client decides once per READ, at its first piece, and keeps the decision and the
  lane across a whole READ's restarts. A part that does not follow the parts before it, or is of
  another version, drops the chunk's parts; the reply then completes without that chunk, whose
  readers ask again. The agent takes READ replies on an extra lane, as it offers the feature.
- The client's room for whole READs (4 MiB of queued replies, native-protocol D9) counts both
  classes, on every lane.
- This is what fixes the measured load: alone, on today's shared master, it takes small reads from
  1423 to 161 ms (task 1.4). So it is built first; F1 and F2 add the remaining gain, with several
  large reads or a varying rate, at the cost of a slower first start.
- A lone large read keeps 94% of a 0.37 MB/s path and all of a 6 MB/s one.
- A lower limit than 64 KiB is worse: at 16 KiB a 64 KiB read takes 270 instead of 131 ms at 6 MB/s
  (task 1.4, without F3's corrections).
- [v] With all replies above 64 KiB bulk, replies just above the limit got slower: serial 256 KiB
  reads took 248 instead of 164 ms at 6 MB/s and 1106 instead of 839 ms at 0.37 MB/s (task 1.5).
  The budget alone did not help: the pacer's estimate came only from app-limited samples, about a
  reply's size over the round trip (0.82 MB/s on the 6 MB/s path), so every reply was over budget,
  and bulk replies were paced at that rate. Two pacer changes (F3) and the budget fix it.
- Cost of the budget: whole replies of a serial reader queue up to 50 ms ahead of other sessions'
  small reads. At 6 MB/s a serial 256 KiB reader raises another session's small reads to 164 ms
  (RTT + 43 ms; 121 ms with every large reply bulk). A 25 ms budget keeps them at 121 ms but leaves
  serial 256 KiB reads at 212 ms instead of 164 (mean). Reads with read-ahead are not affected:
  their outstanding data is always over budget.

## Implementation checks

- [v] Tasks 2.1–2.4, 2026-12-25: the workspace's tests, clippy and fmt pass on the general Linux
  build host; the smoke suite from the development Mac to it: 0 failed, 0 skipped, after 2.1 and
  again after 2.4. `--stats` has a `connections:` line (lane 0's slot and the bulk lanes').
  One smoke run left 14 slots' masters up for `ControlPersist`, one per connection of its
  concurrent sessions.
- [v] An `acola` test sends a 96 MiB READ once two bulk lanes are up: every DATA byte comes on
  them, in C2L, none on lane 0 (`session` test `a_large_reply_goes_on_a_bulk_lane`). The
  fallback tests of change ssh-lanes run with the new meaning of `lanes`.
- [?] Two concurrent sessions over two masters are checked at the launcher (`ssh` test
  `two_concurrent_launchers_use_two_masters`), not by an `acola` test over real ssh; 3.1 runs them
  on the VMs.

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
  2.3 s over a warm one on this link.
- [v] Task 1.3, 2026-12-25, the client VM to the builder VM over the WAN link (netem 50 ms and
  48 Mbit/s each way), medians (ranges) of 5 rounds, all runs passing: `acola HOST -- true` takes
  2.175 s (2.149–2.196) with a cold slot and 0.460 s (0.460–0.461) with a warm one on 26.12.6;
  2.206 s (2.175–2.216) and 0.490 s (0.484–0.492) on this change at c093c2e, which brings the
  bulk connection up beside lane 0. A plain `ssh HOST true` on a new connection takes 1.904 s
  (1.900–2.116), two opened in parallel 1.928 s (1.913–1.931). So the second connection costs about
  30 ms at the start; `true` ends before the bulk connection is up, so this is the cost of
  starting it, not the time until it is usable.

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
  F3 paced only bulk classes. F5 was added for it (2026-12-22).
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
- The target chosen here, 25 ms, was dropped after task 1.4 (F3).
- [v] Simulator, task 1.4, 2026-12-22 (`sim` `large_reads_variants`, release build): one session reads
  a large file with read-ahead (256 KiB chunks, up to 32 ahead), another reads 4 KiB files one after
  another; 15–75 s counted. Buffers are set so that today's waits come near the measured ones: 128 KiB
  in all on the slow path (1423 ms, measured 852 ms p50 and 2050 ms p95), 768 KiB on the fast one
  (170 ms, measured 230–370 ms). Small reads' p50 / p95 in ms, and the large reads' total rate in MB/s:

| Load, 0.37 MB/s and 135 ms | Now | F5 on the shared master | F1 + F2 + F5 |
|---|---|---|---|
| small reads alone | 142 / 142 | 142 / 142 | 142 / 142 |
| a large read alone | 0.371 | 0.345 | 0.350 |
| 1 large | 1423 / 1423, 0.37 | 161 / 163, 0.34 | 161 / 163, 0.34 |
| 2 large | 2840 / 2840, 0.37 | 161 / 183, 0.34 | 161 / 183, 0.34 |
| 4 large | 5675 / 5675, 0.37 | 405 / 671, 0.36 | 316 / 350, 0.36 |
| both in one session | 11343 / 12340, 0.35 | 146 / 162, 0.19 | 161 / 163, 0.34 |
| 1 large and a TCP flow | 1462 / 1462, 0.36 | 259 / 297, 0.22 | 261 / 303, 0.24 |
| 1 large, RTT grows by half | 1423 / 1423, 0.37 | 218 / 231, 0.26 | 220 / 230, 0.29 |
| 1 large, rate 0.5–1.5× every 0.5 s | 1406 / 1613, 0.37 | 357 / 646, 0.36 | 274 / 521, 0.36 |

| Load, 6 MB/s and 121 ms | Now | F5 on the shared master | F1 + F2 + F5 |
|---|---|---|---|
| small reads alone | 121 / 121 | 121 / 121 | 121 / 121 |
| a large read alone | 6.00 | 6.00 | 6.00 |
| 1 large | 170 / 170, 5.97 | 126 / 131, 5.95 | 126 / 130, 5.95 |
| 2 large | 257 / 257, 5.99 | 128 / 133, 5.94 | 128 / 133, 5.95 |
| 4 large | 432 / 432, 5.99 | 132 / 235, 5.96 | 138 / 166, 5.96 |
| both in one session | 1393 / 1394, 6.00 | 130 / 134, 5.96 | 126 / 130, 5.95 |
| 1 large and a TCP flow | 171 / 171, 5.96 | 138 / 153, 2.65 | 138 / 155, 2.62 |
| 1 large, RTT grows by half | 257 / 257, 5.98 | 183 / 185, 4.74 | 183 / 185, 4.79 |
| 1 large, rate 0.5–1.5× every 0.5 s | 188 / 346, 5.98 | 194 / 348, 5.96 | 150 / 210, 5.95 |

  - The bound (RTT + 25 ms + 2 bulk frames: 204 ms slow, 154 ms fast) holds with 1 and 2 large reads
    and nothing else on the path; with 4 it is missed on both, as each session keeps up to 64 KiB
    in flight. The lone large read loses 6% on the slow path, not the 5% allowed. A pacer that
    counts a slow path's real frame time and has a 16 KiB floor gets that 5% back but makes small
    reads wait about 20 ms longer (p50 183 ms), so it was not taken.
  - [v] In commit 8c584bc: the prototypes of F3 and F4 as first planned, and their variants.
- [v] Simulator, task 1.5, 2026-12-25 (`sim` `serial_reads_rules` and `large_reads_variants`, release
  build, 1.4's paths): one session reads files of one size one after another; mean / p95 per read in
  ms, F1 + F2 + F5 (Lanes); "64 KiB rule" is every reply above 64 KiB bulk, without F3's
  corrections; "chosen" is the 50 ms budget per READ with them:

| Serial reads | 0.37 MB/s now | 64 KiB rule | chosen | 6 MB/s now | 64 KiB rule | chosen |
|---|---|---|---|---|---|---|
| 64 KiB | 308 / 308 | 308 / 308 | 308 / 308 | 131 / 131 | 131 / 131 | 131 / 131 |
| 128 KiB | 485 / 485 | 533 / 649 | 497 / 531 | 142 / 142 | 281 / 350 | 142 / 142 |
| 256 KiB | 839 / 839 | 934 / 1122 | 866 / 961 | 164 / 164 | 249 / 251 | 164 / 164 |
| 512 KiB | 1548 / 1548 | 1679 / 2077 | 1614 / 1846 | 208 / 208 | 256 / 261 | 208 / 209 |
| 1 MiB | 2965 / 2965 | 3269 / 4206 | 3202 / 3946 | 295 / 295 | 295 / 296 | 295 / 295 |

  - Means within 10% everywhere (+8% for 1 MiB at 0.37 MB/s, the worst); p50 within 0.4%. The p95
    stays up to 33% over on the slow path: a read that starts in a drain phase.
  - Tried and dropped: the budget with the pacer as it was (no change: every reply over budget);
    a 25 ms budget (serial 256 KiB at 6 MB/s: 212 / 274); the budget per 256 KiB chunk instead of
    per READ (512 KiB at 6 MB/s 253–307 ms, as the chunks after the first went paced on a lane
    that had not learned the rate); trains without frame time (128 KiB at 0.37 MB/s 553 ms, +14%);
    frame time always (2 large reads at 0.37 MB/s: small reads' p95 337 ms) or up to a BDP and a
    frame in flight (228 ms).
  - 1.4's loads with the chosen rule, small reads p50 / p95 and the large reads' rate, Lanes: at
    0.37 MB/s 1 large 161 / 162, 0.338; 2 large 161 / 183; 4 large 327 / 353; a large read alone
    0.349 (Paced 0.352, was 0.345); at 6 MB/s 1 large 126 / 130; 2 large 128 / 133; 4 large
    153 / 167 (was 138 / 166). With the path's RTT grown by half the large read keeps 0.276 MB/s
    (was 0.29) and 4.78 MB/s; the rest as in 1.4. The bound holds where it held.
  - Task 1.2's load is unchanged: demand p50 / p95 127 / 131 ms in both variants.
- [v] Task 3.1 on the VMs, 2026-12-25 (task 1.1's link and loads; 3 rounds, build order rotated, all
  150 sessions passed). Medians; "during" counts the small reads issued while the bulk ran.
  b0c94fe paces large reads on the shared master, e716857 adds the session's own connections with one
  bulk lane, a30542e has two:

| Load | Figure | 26.12.6 | b0c94fe | e716857 | a30542e |
|---|---|---|---|---|---|
| small reads alone | p95, ms | 101 | 101 | 101 | 101 |
| a large read alone | MB/s | 5.60 | 5.57 | 5.53 | 5.21 |
| a large read, 1 reader | p95 during, ms | 356–367 | 109 | 109 | 124 (121–184) |
| the same | large read, MB/s | 5.61 | 5.50 | 5.36 | 5.34 |
| a large read, 2 readers | p95 during, ms | 356 | 109 | 110 | 121 (117–166) |
| 150 MB result, 2 readers | p95 during, ms | 111 | 111 | 110 | 115 |
| the same | copy-back, s | 27.8 | 27.8 | 27.6 | 28.5 |

  - Every bound holds for the three commits; 26.12.6 misses the small reads' p95 (201 ms) beside a
    large read. Serial wait is at most 1.02× of the session alone.
  - On this link pacing large reads (F5) gives the whole gain; own connections add none, and two bulk
    lanes cost 7% of a lone large read and 11–15 ms at p95. The link has no random loss, the case the
    second lane is for.
  - A session that gets no warm slot starts about 1.7 s later (2.1 against 0.4 s) with own
    connections. The host's sshd refused none of 372 logins.
- [v] Task 3.1 on a real link, 2026-12-25 (a Mac client on Wi-Fi to the general Linux build host, ssh
  through a port-forward, 127 ms, no other build; 8 rounds, order rotated, fresh random files): one
  session reads a 40 MB file, alone or beside a second session's serial 4 KiB reads. 26.12.6's client
  and a30542e's with `--lanes 1` and 2, all against a30542e's agent. Medians (range over rounds):

| Figure | 26.12.6 | 1 bulk lane | 2 bulk lanes |
|---|---|---|---|
| a large read alone, MB/s | 4.7 (3.4–11.4) | 5.7 (4.4–7.7) | 6.6 (2.6–8.5) |
| a large read beside small reads, MB/s | 3.8 (2.9–8.3) | 6.6 (5.1–7.9) | 7.3 (6.1–9.1) |
| small reads during it, p50 ms | 311 | 128 | 128 |
| small reads during it, p95 ms | 383 (279–542) | 135 (130–143) | 147 (134–268) |

  - Small reads meet the bound (227 ms) in every round with one bulk lane and in 6 of 8 with two;
    26.12.6 misses it in all.
  - Two bulk lanes were faster than one in 11 of 16 paired runs, 11–16% at the median: less than the
    spread between rounds, so not conclusive.
  - 3 concurrent sessions on a slow path (0.5–5 MB/s), 2026-12-27, 26.12.7 (table in
    `tests/bench/BENCHMARKS.md`). The bound is each round's idle wait (p50 of one session alone,
    111–134 ms) + 100 ms at p95, and 1.5× of its serial wait.
    - Three sessions of small reads (4 rounds) and a large read beside two (3 rounds): met in every
      session, at most 171 ms beside the bulk.
    - A 40 MB result beside two: missed in 3 of 4 rounds. The reads issued during the copy-back had
      a p95 of 301–443 ms against 211–213 ms; the fourth round had 178 and 190 ms against 225 ms.
      Over the whole session p95 was above the bound in 2 of 8 sessions (220 and 223 ms). Only 37 to
      140 reads per session fell within the copy-back. 26.12.6 was not measured with this load.
    - The serial wait was within the bound everywhere, at most 1.18×.
    - 5 rounds were planned; the link was down for hours, and 4 of the 20 runs were given up after 5
      attempts each. No run ended with "content never arrived".
    - Decided by the maintainer, 2026-12-27: the miss beside a 40 MB result is accepted as a known
      limit and F3 stays. It lasts only as long as the copy-back, the serial wait keeps its bound,
      and the p95 rests on few reads.
