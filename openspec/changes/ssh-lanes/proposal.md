# Proposal: Bulk lanes over ssh

## Why

OpenSSH's 2 MiB channel window caps one ssh channel at about 17 MB/s at 121 ms RTT
(native-protocol D4). Native-protocol task 9.3 asks for `--lanes N`, which spreads the bulk
classes over more channels. Nothing of lanes runs in a session yet: no `--lanes`, no lane mode in
the agent, and the session sends everything on lane 0. Task 9.12 found that the planned stub
must stay alive while its lane runs.

## What Changes

- `--lanes N` and `lanes` per host in `~/.config/acola/config.toml`; 1, lanes off, stays the
  default.
- Over ssh, lanes default to streamlocal forwarding through acola's master to a Unix socket of
  the agent's; where the build host refuses it, each lane is an ssh session running
  `acola-agent lane SOCKET`, which hands its stdin and stdout to the agent and stays until the lane
  ends. Over a connect command, lanes use the stub.
- Every lane presents the session's lane token in CONNECT; the agent closes one that does not.
- Pushed contents (C4, C5) and result data (U4) go to the extra lanes; lane 0 keeps everything
  else.
- `--stats` names the lane mechanism and the reason for a fallback, and counts bytes per lane.
- Lanes over `tcp` follow with native-protocol task 8.2.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `tree-transport` (native-protocol): bulk lanes over ssh and a connect command.

## Impact

- Code: `acola-proto` (HELLO fields), `acola-link` (lane set, ssh forwards), `acola-remote`
  (lane socket, stub), `acola` (session, options, stats).
- Protocol: LocalHello's `lanes`, RemoteHello's `lane_socket`; `lane_token` also over ssh; the
  agent offers `LANES`.
- Docs: native-protocol design.md D4; README's options.
- Steps: S9 (openspec/reference/project/execution-plan.md); the `tcp` part waits for S8.
