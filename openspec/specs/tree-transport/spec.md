# tree-transport Specification

## Purpose
How the client and the agent carry their traffic over the link. The rest of native-protocol's tree
transport joins this spec when that change is archived.

## Requirements
### Requirement: Lanes over ssh
With `--lanes N` over ssh, acola SHALL open N-1 extra lanes through its master with streamlocal
forwarding, and through the stub where the build host refuses the forward. A connect command
SHALL use the stub. Every lane SHALL present the session's lane token first, and the agent SHALL
close a lane that does not. If no extra lane opens, the build SHALL run on lane 0 alone.

#### Scenario: Forwarding allowed
- **WHEN** acola runs with `--lanes 4` over ssh against a build host that allows streamlocal
  forwarding
- **THEN** `--stats` names streamlocal as the lane mechanism, and the build's results are the
  same as with one lane

#### Scenario: Forwarding refused
- **WHEN** acola runs with `--lanes 4` over ssh against a build host with
  `AllowStreamLocalForwarding no`
- **THEN** the lanes open through the stub, the build's results are the same as with one lane,
  and `--stats` names the stub and why streamlocal did not run

#### Scenario: Wrong lane token
- **WHEN** another process connects to a session's lane socket and presents a wrong lane token
- **THEN** the agent closes that connection and the session carries no data from it

#### Scenario: Nothing left behind
- **WHEN** a session with lanes ends
- **THEN** no forward of it is left in the master and no socket file of it on either side
