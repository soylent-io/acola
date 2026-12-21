# Proposal: pacing shared by the sessions on one link

## Why

Each session paces its bulk data on its own (native-protocol D8): at most 2 × BDP in flight,
from its own minimum RTT and delivery rate. Several sessions to one build host share one ssh
connection, one TCP flow and one bottleneck, and nothing paces them together. Each keeps its own
window in flight, so the queue grows with the number of sessions. A session that starts while
others keep a queue never sees the empty path: its minimum RTT includes their queue, so its BDP
and window are too large and add to it. Three concurrent builds of a Swift package measured a
2.27 s RTT and 50 kB/s for one of them, which spent 81% of its time waiting on reads of 2.7 MB of
sources.

## What Changes

- Sessions to one build host share their path estimate: the lowest RTT and the delivery rate
  seen by any of them, kept per host so a session that starts on a busy link knows the empty
  path's RTT.
- The bulk window is the host's, not the session's: 2 × BDP for all sessions on the link
  together, split among the sessions that have bulk data. The client paces the direction toward
  the host, the agents on the host pace the direction back, each side among its own sessions.
- A queue above a target delay over the base RTT lowers the bulk rate (LEDBAT-like), so control
  and reads wait milliseconds behind bulk data, not seconds.
- Lanes (change ssh-lanes) are measured on a shared link and turned on by default if they lower
  read latency there.

## Capabilities

### New Capabilities

- `shared-link-pacing`: sessions on one link pace their bulk data together.

### Modified Capabilities

None.

## Impact

- Code: `acola-link` (`pace.rs`: a shared estimate and window), the client and the agent (per-host
  state, a session registry), `--stats` (the shared window, sessions on the link).
- No protocol change: the estimate and the window are shared on each side, not sent.
- Steps: S24 (openspec/reference/project/execution-plan.md). Group 1 decides the design's open
  choices.
