# Tasks

Step S24. Unit tests and the link simulator on any Unix; the smoke suite on a Linux build host;
measurements over a WAN link between the client VM and the builder VM.

## 1. Measurements

- [ ] 1.1 The queue today (design.md Context, Measurement): 1, 2 and 3 concurrent sessions of the smoke suite's Rust workspace over a WAN link, each with result data and reads, counters `--stats` RTT, data stall and serial wait per session; record in design.md
- [ ] 1.2 In the link simulator, 3 senders over one 6 MB/s, 121 ms path with a shared buffer: demand round trips with each sender's own pacer, with P1's shared base RTT, with P2's shared window and with P3's target delay; choose the target; record in design.md
- [ ] 1.3 Read latency with `lanes` 1 and 2 under 1.1's load (P4); record in design.md and set the default

## 2. Implementation

- [ ] 2.1 Shared estimate (P1): per-host state file, read at start, updated by the pacers, expiry; verify with unit tests over a fake clock and file system (a session starting on a queued link takes the stored base RTT; an old entry is ignored)
- [ ] 2.2 Shared window (P2): per-host session table with locks, equal shares, dead entries removed; verify with unit tests (shares as sessions join and leave, a crashed session's entry removed) and the simulator (1.2's bound with 3 senders)
- [ ] 2.3 Target delay (P3): the bulk rate falls above the target and grows below it; verify with simulator tests (demand round trips within base RTT + target + 2 bulk frames with 3 senders and with a competing unpaced flow)
- [ ] 2.4 `--stats`: the base RTT's source, sessions on the link, the share; the smoke suite on a Linux build host: 0 failed

## 3. Gate

- [ ] 3.1 1.1 again with the change: with 3 concurrent sessions each session's RTT within base RTT + 100 ms at p95 and its serial wait within 1.5× of the session alone; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A macOS and a FreeBSD build host, and a LAN link: the smoke suite and 3.1's bound; blocks nothing
