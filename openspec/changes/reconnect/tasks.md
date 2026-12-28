# Tasks

**Status: work in progress, not decided**; the open questions are in proposal.md. No task starts before the
plan is accepted.

Step S27. Unit tests and the link simulator run on any Unix. Checks on hosts use a general build
host of each system, never one reserved for benchmarks. "Smoke suite" is `tests/smoke/smoke.sh`
on a Linux build host, 0 failed.

## 1. Facts

- [ ] 1.1 On a Linux, a FreeBSD and a macOS build host, over ssh: a process started by a session without a terminal outlives the loss of the connection (client's ssh killed; packets dropped), when it sees EOF in both cases, and logind's `KillUserProcesses`; on Linux, that a FUSE request has no time limit by default; on FreeBSD, that `timeout=600` in `nmount` is taken; verify each is recorded with [v] in design.md Context, E4 and E5

## 2. A bulk connection can be lost

- [ ] 2.1 Lane state apart from its connection in `acola-link` (E1): unacknowledged bytes kept up to the cap, resume from a byte count, pacing started anew, counts out of range refused; verify with unit tests on a fake clock, with simulator tests that cut both paths at every byte position of a short exchange and at random points of a long compressed one (all messages once and in order, the cap held), and with `bench-link` over a LAN link: rate and CPU per GB within 3% of before
- [ ] 2.2 Lanes on threads: a new connection replaces the old one, threads blocked on the old one drop what they read, an older attempt is refused; verify with tests over pipes and a fake transport, a replacement during a blocked write and during a frame being handled included
- [ ] 2.3 Protocol (E11): `RESUME`, LANE_END, RESUMED, CONNECT's fields, `docs/protocol.md`; verify with the property, compatibility and fuzz tests of `acola-proto`, and a session test with each side lacking `RESUME`: a lost lane ends the session as before
- [ ] 2.4 Loss detection and the dial schedule (E6) as pure functions of a clock and events; verify with unit tests: 15 s of silence, none while the reader is blocked by a full queue, the schedule's times, a protocol error never redialled
- [ ] 2.5 Bulk lanes redialled through the existing `Dial`, then through lane 0's connection, and routing around a lane that is away; verify with in-process session tests with a fake dial (a lane lost during uploads, during pushes, between LANE_END and EXIT, twice in a row, both lanes at once), then the smoke suite with a new check that kills one bulk ssh during a copy-back

## 3. The control connection can be lost

- [ ] 3.1 The agent waits (E4, E5): lane socket in every session, waiting from the acknowledged HELLO on, stderr after the loss, answer timeouts that stand still, a waiting time of 2 minutes; verify with agent tests with a fake clock, transport and process launcher: a build that ends during the outage, one that outlives it, the waiting time over, a loss before HELLO is acknowledged
- [ ] 3.2 Bounded memory (E8): FUSE requests held back at 64 MiB of queued journal operations; verify with a file-system test that fills the bound while the lane is away, and one that writes 1 GB of output through a fake process
- [ ] 3.3 FreeBSD and macOS (E5): `timeout=600` on FreeBSD, and the session ended once a request has waited 540 s; verify with a unit test on a fake clock for the rule on every platform, and on a FreeBSD build host with a read that waits 5 minutes and succeeds
- [ ] 3.4 The client redials lane 0 (E3, E6): own master asked to exit, the shared slot, a connect command, "session gone" from the stub's exit code, an agent that exited; verify with launcher tests using fake ssh commands and in-process session tests that drop lane 0 during the listing walk, reads, output, copy-back, after EXIT and after BYE (E9)
- [ ] 3.5 Signals, messages and `reconnect_minutes` with 0 as off (E10); `docs/usage.md` and `docs/DESIGN.md`; verify with session tests for one and two Ctrl-C, SIGTERM and SIGHUP during an outage, and settings tests
- [ ] 3.6 `--git` builds; verify with session tests that drop lane 0 during the fetch, while a credential is asked for and between COMMIT and RUN
- [ ] 3.7 The smoke suite: "a dropped connection stops the remote build" runs with `reconnect_minutes = 0`, and new checks kill all ssh processes of a plain, an overlay and a `--git` build and expect the results, the output and the exit code of an undisturbed run; native-protocol's remote-build requirement "The build ends with the client" and D13, D21, and ssh-lanes L6 and L7, name this change; verify with the smoke suite

## 4. An hour, sleep, and clients that are gone

- [ ] 4.1 Wake-up from sleep (E6); verify with unit tests on fake wall and monotonic clocks (sleep, a clock set by hand, a short stall), and once by hand on a Mac client that sleeps for 7 minutes during a build
- [ ] 4.2 Session files and ending dead sessions (E7); verify with tests: a file whose lock is free is named and one whose lock is held is not, another host's file is not, an unreadable file is skipped, the named agent ends and frees the tree's lock before the new one takes it, an agent that does not answer delays nothing but its own tree
- [ ] 4.3 The waiting time of 60 minutes, sent in HELLO and bounded by the agent; `docs/usage.md`; verify with settings and agent tests, and with a smoke check that kills acola with SIGKILL and starts the same build again: it starts within 10 s and settles the first one's results
- [ ] 4.4 `--stats` and the waits without outages (E10); verify with a unit test of the wait log around an outage and one of the statistics line

## 5. Gate

- [ ] 5.1 The smoke suite against a Linux, a FreeBSD and a macOS build host, and the `project-requirements` compatibility check with the previous release on either side; verify 0 failed
- [ ] 5.2 Over a slow Wi-Fi link that no benchmark uses, builds of a corpus project with outages of 10 s, 2 minutes and 20 minutes made with a packet filter on the build host or the client, 3 runs each, and one build of an hour without any; verify every tree, output and exit code equals an undisturbed run's, record the time from the link's return to the reconnect and the number of reconnects without an outage in design.md; waits for the user's confirmation

## 6. Later environments (no step waits for these)

- [ ] 6.1 A container host reached with a connect command, and an Apple Silicon Mac client that sleeps with its lid closed: 3.7's checks; record in design.md
