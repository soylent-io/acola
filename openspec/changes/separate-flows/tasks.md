# Tasks

Step S24. Unit tests and the link simulator on any Unix; the smoke suite on a Linux build host;
measurements over a WAN link between the client VM and the builder VM.

## 1. Measurements

- [ ] 1.1 The queue today (design.md Context): 1, 2 and 3 concurrent sessions over a WAN link, each with result data and reads, counters `--stats` RTT, data stall and serial wait per session; also the bytes in the ends' buffers (`ss -tmi` on the build host, `netstat` on the client) during the run; record in design.md
- [x] 1.2 In the link simulator, 3 sessions over one 6 MB/s, 121 ms path with a shared bottleneck buffer: demand round trips with one flow per session as now, with F2's separate control flow, with F3's target delay and with F4's shared base RTT; choose the target; record in design.md
- [ ] 1.3 Start time over ssh with a cold slot, a warm slot and two connections opened in parallel (Start time); record in design.md

## 2. Implementation

- [ ] 2.1 Own connections (F1): slots with lock files, an idle slot reused, a held slot never shared, stale locks; verify with acola-link unit tests on the slot choice and an acola test with two concurrent sessions over two masters
- [ ] 2.2 Control apart from bulk (F2): a bulk lane always, opened in parallel, bulk on lane 0 until it is up; verify with an in-process session test (no C3–C5 or U4 byte on lane 0 once the bulk lane is up) and ssh-lanes' fallback tests updated
- [ ] 2.3 Delay pacing (F3): the bulk rate falls above the target and grows below it, from lane 0's RTT; verify with simulator tests (demand round trips within base RTT + target + 2 bulk frames with 3 sessions and with a competing unpaced flow)
- [ ] 2.4 Shared base RTT (F4): per-host file, read at start, updated, expiry; verify with unit tests over a fake clock and file system
- [ ] 2.5 `--stats`: connections and slots, the base RTT's source; the smoke suite on a Linux build host: 0 failed

## 3. Gate

- [ ] 3.1 1.1 again with the change: with 3 concurrent sessions each session's RTT within base RTT + 100 ms at p95 and its serial wait within 1.5× of the session alone; a single session's start time within 0.1 s of today's with a warm slot; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A macOS and a FreeBSD build host, and a LAN link: the smoke suite and 3.1's bounds; blocks nothing
