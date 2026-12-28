# Design: A warning on clock skew

## Context

- Build tools compare mtimes from two clocks: a source's from the client (the agent serves the
  client's attributes), an output's from the build host. An offset larger than the time between
  a build and the next edit hides that edit.
- HELLO is the first message each way, so the client knows when it sent its own and when the
  agent's arrived; the agent answers HELLO when it reads the client's.

## Decisions

### K1. The agent's clock in HELLO

- RemoteHello gains tag 4, `time`: the agent's wall clock in nanoseconds since the epoch, read
  when it builds the reply. An agent that does not know the tag sends none; a client that does
  not know it skips it.

### K2. The offset

- The client keeps the wall clock when it sent HELLO (`t0`) and when the agent's arrived
  (`t1`). The offset is `time - (t0 + t1) / 2`, within `±(t1 - t0) / 2`: the agent read its
  clock between the two.
- The warning needs `|offset| - (t1 - t0) / 2 > 1 s`. One second is above what NTP-synced
  clocks drift (milliseconds) and below what hides an edit made right after a build (the
  smoke suite waits one second).

### K3. The warning

- Once per session, on stderr, before the build's output: `acola: the build host's clock is
  N s ahead of this machine's` (or `behind`), then that builds comparing mtimes can miss edits or
  rebuild too much, and to sync both clocks with NTP. The session does not know the host's
  name; the command line names it. `--stats` gives `clock: the build host's +N s (±B s)`
  whenever the agent sent its time.
- Nothing else changes: no mtime is shifted. Shifting would make the client's and the host's
  views of a file disagree, and the outputs that come back would carry the host's clock anyway.

## Risks / Trade-offs

- [A slow HELLO round trip widens the bound] → the warning only misses skew, never reports skew
  that is not there.
- [The client's own clock is wrong] → the warning still holds: what matters is the difference.
