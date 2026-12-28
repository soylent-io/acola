# Proposal: a build survives a lost connection

**Status: work in progress, not decided.** The maintainer has not accepted this plan, and nothing of
it is built. Open questions:

- the default waiting time: 60 minutes, as written here, or 10;
- whether a running build may end when persistent-mode's daemon crashes (persistent-mode design.md
  D8).

## Why

A lost connection kills the build, and acola exits with 255. A long build or test run then starts
again from the beginning, for a Wi-Fi drop of seconds or a laptop that slept for a few minutes.
persistent-mode plans to reconnect, but on top of a local daemon and a persistent agent that do not
exist yet. Neither is needed while the `acola` that started the build is still running.

## What Changes

- **BREAKING** The build goes on when the connection drops. The agent keeps the session, and the
  same `acola` process connects again and carries on where it stopped: no output, result or
  request is lost or applied twice. Until now the build was killed.
- What the build host has goes on being used meanwhile; a read that needs the client waits, and
  does not fail.
- Any connection of the session can be lost and is replaced by itself. Losing a bulk connection
  no longer ends the session.
- acola finds a dead connection within 15 s, and within 5 s of the machine's wake-up, instead of
  waiting for ssh to notice.
- The build host waits an hour by default (`reconnect_minutes` in the host's entry of
  `config.toml`; 0 turns reconnecting off), then ends the session as a lost connection does today.
- A session whose `acola` was killed ends when the same client next builds on that host, so the
  tree's next build does not wait out the hour.
- A line when the connection drops and one when it is back; `--stats` counts reconnects and the
  time without a connection.
- persistent-mode loses its reconnect protocol and uses this one. It keeps the daemon, the
  persistent agent, the ways to reach a host and reattaching after a daemon restart.

## Capabilities

### New Capabilities

- `session-resume`: what a running session does when its connections drop: what goes on, what
  waits, how it resumes, how long each side waits, and who may resume it.

### Modified Capabilities

None yet. Once native-protocol is archived, remote-build's "The build ends with the client"
becomes a modified requirement: its "Connection lost" scenario holds only with reconnecting off or
a peer without it. Until then this change's spec states the new behaviour. persistent-mode's
"Reconnect" is edited in this commit.

## Impact

- Code: `acola-link` (lanes that outlive their connection, the reconnect schedule, the
  simulator), `acola-proto` (a capability, two messages, tagged fields), `acola-remote` (the lane
  socket for every session, the wait), `acola` (redialling, session files, messages, `--stats`).
- Protocol: capability `RESUME`. With a peer that lacks it a lost connection ends the build, as now.
- Build host: an agent and its build can outlive the ssh session that started them, for the
  waiting time at most. Nothing to install, no root.
- Tests: the smoke check "a dropped connection stops the remote build" changes its meaning.
- Steps: S27 (openspec/reference/project/execution-plan.md); persistent-mode's S13 needs it.
