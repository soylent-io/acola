# Tasks

Step S24. Unit tests and the link simulator on any Unix; the smoke suite on a Linux build host;
measurements over a WAN link between the client VM and the builder VM.

## 1. Measurements

- [x] 1.1 The queue today (design.md Context): 1, 2 and 3 concurrent sessions over a WAN link, each with result data and reads, counters `--stats` RTT, data stall and serial wait per session; also the bytes in the ends' buffers (`ss -tmi` on the build host, `netstat` on the client) during the run; record in design.md
- [x] 1.2 In the link simulator, 3 sessions over one 6 MB/s, 121 ms path with a shared bottleneck buffer: demand round trips with one flow per session as now, with F2's separate control flow, with F3's target delay and with F4's shared base RTT; choose the target; record in design.md
- [ ] 1.3 Start time over ssh with a cold slot, a warm slot and two connections opened in parallel (Start time); record in design.md

- [ ] 1.4 In the simulator, task 1.1's load, before group 2 (F3–F5): on a 0.37 MB/s, 135 ms path and on 6 MB/s, 121 ms, 1–2 sessions read a large file with read-ahead while another does small serial reads, for 60 s; as now, first reproducing the real link's waits, then with F2–F5; also with a competing unpaced flow, and a path whose RTT rises for good; small reads' p50, p95 and max and the large read's rate; settle the 16 KiB floor, the 64 KiB limit and the probe; record in design.md, and change F3–F5 if a small read's p95 exceeds base RTT + target + 2 bulk frames or a lone large read loses more than 5% of the rate

## 2. Implementation

- [ ] 2.1 Own connections (F1): slots with lock files, an idle slot reused, a held slot never shared, stale locks; verify with acola-link unit tests on the slot choice and an acola test with two concurrent sessions over two masters
- [ ] 2.2 Control apart from bulk (F2): a bulk lane always, opened in parallel, bulk on lane 0 until it is up; verify with an in-process session test (no bulk data byte on lane 0 once the bulk lane is up) and ssh-lanes' fallback tests updated
- [ ] 2.3 Large read replies as bulk (F5): the class, cut frames, the `PACED_READS` feature, the agent's chunks built from parts, replies on the bulk lane, the client's room over both classes; verify with unit tests: a chunk in parts and out of order across replies, a small read overtaking a large reply, an older reply arriving after INVAL and after a newer one, a whole READ restarted at a new version, a peer without the feature
- [ ] 2.4 Delay pacing (F3): the bulk rate falls above the target and grows below it, from the larger of the two lanes' delays, PINGs while bulk is in flight, the 16 KiB floor; verify with simulator tests (small reads' round trips within base RTT + target + 2 bulk frames with 3 sessions, with result data and with large reads, on both of 1.4's paths, and with a competing unpaced flow)
- [ ] 2.5 The base RTT (F4): never raised by a standing queue, the probe, the per-host file read at start, updated, expiry; verify with simulator tests (a queue standing for 60 s leaves the base; a longer path is accepted after a probe) and unit tests over a fake clock and file system
- [ ] 2.6 `--stats`: connections and slots, the base RTT's source, the new class; `docs/protocol.md` and native-protocol D7–D9 updated; the smoke suite on a Linux build host: 0 failed

## 3. Gate

- [ ] 3.1 1.1 again with the change, on the VMs and on a slow link no other build uses: with 3 concurrent sessions, and with one session reading a large file, each session's small reads within base RTT + 100 ms at p95 and its serial wait within 1.5× of the session alone; a large read alone at least 95% of today's rate; a single session's start time within 0.1 s of today's with a warm slot; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A macOS and a FreeBSD build host, and a LAN link: the smoke suite and 3.1's bounds; blocks nothing
