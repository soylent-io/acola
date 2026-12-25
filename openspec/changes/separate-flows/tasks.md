# Tasks

Step S24. Unit tests and the link simulator on any Unix; the smoke suite on a Linux build host;
measurements over a WAN link between the client VM and the builder VM.

## 1. Measurements

- [x] 1.1 The queue today (design.md Context): 1, 2 and 3 concurrent sessions over a WAN link, each with result data and reads, counters `--stats` RTT, data stall and serial wait per session; also the bytes in the ends' buffers (`ss -tmi` on the build host, `netstat` on the client) during the run; record in design.md
- [x] 1.2 In the link simulator, 3 sessions over one 6 MB/s, 121 ms path with a shared bottleneck buffer: demand round trips with one flow per session as now, with F2's separate control flow, with F3's target delay and with F4's shared base RTT; choose the target; record in design.md
- [x] 1.3 Start time over ssh with a cold slot, a warm slot and two connections opened in parallel (Start time); record in design.md

- [x] 1.4 In the simulator, task 1.1's load: on a 0.37 MB/s, 135 ms path and on 6 MB/s, 121 ms, sessions read a large file with read-ahead while another does small serial reads, for 60 s, as now and with the design's parts; also with a competing TCP flow, a path whose RTT rises for good and one whose rate varies; record in design.md, and change F3–F5 where they miss (delay pacing and the shared base RTT dropped)
- [x] 1.5 In the simulator, before 2.1: serial reads of 64 KiB to 1 MiB at 6 MB/s and 0.37 MB/s; find the rule for which replies are bulk (F5) that keeps them within 10% of today's time and 1.4's small reads within their bound; record in design.md

## 2. Implementation

- [x] 2.1 Large read replies as bulk (F5), on lane 0 or a bulk lane: the class, cut frames, the `PACED_READS` feature, the agent's chunks built from parts, the client's room over both classes; verify with unit tests: a chunk in parts and out of order across replies, a small read overtaking a large reply, an older reply arriving after INVAL and after a newer one, a whole READ restarted at a new version, a peer without the feature; and with a simulator test of 1.4's load (small reads within RTT + 25 ms + 2 bulk frames with 1 and 2 large reads)
- [x] 2.2 Own connections (F1): slots with lock files, an idle slot reused, a held slot never shared, stale locks; verify with acola-link unit tests on the slot choice and an acola test with two concurrent sessions over two masters
- [x] 2.3 Control apart from bulk (F2): a bulk lane always, opened in parallel, large replies on it, bulk on lane 0 until it is up; verify with an in-process session test (no bulk data byte on lane 0 once the bulk lane is up) and ssh-lanes' fallback tests updated
- [x] 2.4 `--stats`: connections and slots, the new class; `docs/protocol.md` and native-protocol D7 and D9 updated; the smoke suite on a Linux build host: 0 failed
- [x] 2.5 Two bulk lanes by default, a connection each (F2): simulate 1–3 connections, with and without pacing, on clean and lossy paths; verify with unit tests of the lanes spread over connections (a later connection that fails, the stub, more lanes than connections) and the smoke suite: 0 failed

## 3. Gate

- [ ] 3.1 1.1 again with the change, on the VMs and on a slow link no other build uses: with 3 concurrent sessions, and with one session reading a large file, each session's small reads within the idle RTT + 100 ms at p95 and its serial wait within 1.5× of the session alone; a large read alone at least 90% of today's rate; after 2.1 alone and again after 2.3, to show what F1 and F2 add; if the bound is missed, F3 is decided again; a single session's start time within 0.1 s of today's with a warm slot; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A macOS and a FreeBSD build host, and a LAN link: the smoke suite and 3.1's bounds; blocks nothing
