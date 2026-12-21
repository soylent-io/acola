# Design: pacing shared by the sessions on one link

## Context

- [v] Each lane direction has its own `Pacer` (`acola-link` `pace.rs`): minimum RTT over a 10 s
  window, delivery rate over 10 round trips, bulk window 2 × BDP, BBR-like probing, cruising at
  0.9× while the RTT exceeds the minimum (native-protocol D8; read 2026-12-21).
- [v] Every acola run to one host goes through one ssh master (`ControlMaster=auto`,
  native-protocol D4), so concurrent sessions share one TCP flow and ssh interleaves their
  channels without priority.
- [v] Three concurrent builds of a Swift package to one Linux build host over the WAN link
  (2026-12-21): one measured `rtt 2271.6 ms, rate 50 kB/s`, a data stall of 946 s and 81% of its
  wall time waiting serially on 480 reads of 2.7 MB. Alone, the same build measured a 205.7 ms
  RTT. At the same time the client's upload to both build hosts ran at 0.35–0.4 MB/s, all of it
  acola's (`nettop`), against about 6 MB/s measured on 2026-12-04.
- [?] How much of the queue each session's window adds, and how much is outside acola (the
  client's uplink, the port-forward): task 1.1.

## P1. A shared path estimate

- Each side keeps, per build host, the lowest RTT and the highest delivery rate any of its
  sessions has seen, with their times, in a small file under acola's state directory
  (`~/.config/acola` on the client, `~/.acola` on the host), updated by each session's pacer and
  read at its start.
- The base RTT is the lowest sample of the last 10 minutes across sessions, so a session that
  starts while the link is queued uses the empty path's RTT, not one with the queue in it. It
  expires after 10 minutes, as a path can change (a reroute, another network).
- [?] Whether a lower base RTT alone keeps the queue short with three sessions (task 1.2's
  simulation).

## P2. A window per link

- The bulk window of 2 × BDP is the link's. Sessions with bulk data to send register in a
  per-host table (a file with advisory locks, entries removed by their owner or when its process
  is gone) and each takes an equal share, at least 64 KiB. Control and demand frames stay outside
  the window, as now.
- The client shares the window among its sessions for the direction toward the host; agents on
  the host share theirs for the direction back. Sessions of other clients on the same host are
  not in either table; P3 covers them.
- Alternatives: one process that sends for every session (persistent-mode's daemon) would pace
  exactly, but that daemon is not built; a fair queue in ssh is not ours to change.

## P3. Delay as the signal

- Bulk data slows when the RTT exceeds the base RTT by more than a target delay, and grows
  slowly while below it, as LEDBAT does (RFC 6817): target 25 ms or one bulk frame's time at the
  path's rate, whichever is larger. This bounds the queue whatever shares the link, other
  clients and other programs included.
- Bulk data yields to other traffic by design, so on a link shared with loss-based TCP flows it
  gets less than its share. Builds wait on reads, not on bulk data, so that is the trade.
- [?] The target (task 1.2).

## P4. Lanes on a shared link

- With lanes, a session's control and reads wait only behind what is in the TCP send buffer,
  not behind its own bulk channel. Task 1.3 measures read latency with and without them under
  P1–P3; if they lower it, `lanes` defaults to 2.

## Measurement

- Task 1.1 records the queue with 1, 2 and 3 concurrent sessions over the WAN link, before any
  change, from `--stats` RTT and the chained-read wait.
