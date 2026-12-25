# Proposal: separate flows for sessions and for control and data

## Why

Every acola run to one build host goes through one ssh master, so concurrent builds share one
TCP flow, and inside a build control, reads and bulk data share one ssh channel (lanes are off by
default and, when on, ride the same master). A frame for a read waits behind whatever bulk data
of any build sits ahead of it in ssh's channel windows and the TCP buffers. Each session also
paces its bulk data on its own (native-protocol D8), so with several sessions the queue grows
with their number, and a session that starts on a busy link measures a minimum RTT with their
queue in it and paces too fast. Three concurrent builds of a Swift package measured a 2.27 s RTT
and 50 kB/s for one of them, which spent 81% of its time waiting on reads of 2.7 MB of sources.

Large files a build reads are the worst case, since they are not paced at all: on a slow link one
session reading a 20 MB file raised another session's reads from 135 ms to 852 ms (design.md
Measurement).

## What Changes

- Each session has connections of its own: no TCP flow or ssh connection is shared by two
  sessions. An idle connection is kept for reuse by the next session, which then holds it alone.
- Each session has two flows: control and small demand (lane 0: control, small reads, listings,
  results' journal) on one connection, bulk (large reads, pushed contents, result data) on others:
  two by default, so one lost packet does not slow all of it.
  A small read never waits behind bulk data in ssh's or TCP's buffers, even in a single build.
- Replies to reads of more than 64 KiB, read-ahead included, are bulk (cut into small frames, paced,
  after small reads and before pushes) unless the session's outstanding data replies with them take
  at most 50 ms at the path's rate. The pacer learns that rate also from bursts sent after idle.
- **BREAKING** for the start time: a session's first start on a host opens its own connections,
  about 1.8 s over ssh against 0.3 s through a shared master now; a reused idle connection keeps
  the fast start for builds run one after another.

## Capabilities

### New Capabilities

- `separate-flows`: own connections per session, control apart from bulk, large reads as bulk.

### Modified Capabilities

None. Change ssh-lanes' extra lanes become connections of the session's own rather than channels
of the shared master; its tasks are done, so the change records the new mechanism in its design.

## Impact

- Code: `acola-link` (`ssh.rs`: per-session connections and the idle pool; `sched.rs`: cutting
  replies), `acola-proto` (the class), the client's session start, the agent's lanes (a bulk lane
  always) and its assembly of chunks, `--stats` (connections).
- Protocol: a HELLO feature `PACED_READS`: replies in parts of a chunk, and on a bulk lane. Without
  it on either side, large replies stay whole and on lane 0, paced. Lanes and their CONNECT exist
  (change ssh-lanes).
- Steps: S24 (openspec/reference/project/execution-plan.md). Group 1 measures before the change.
