# Tasks

Needs native-protocol task 9.12's finding (design.md Context). Unit tests on each side; the smoke
suite and a refusal check against a Linux build host; rate runs from a client to a Linux build
host over a LAN link and a WAN link.

## 1. Lanes over ssh

- [x] 1.1 Settings and protocol (design.md L1, L2): `--lanes`, `lanes` per host, LocalHello's `lanes`, RemoteHello's `lane_socket` and `lane_token`, `LANES` offered; verify with settings and wire-compatibility tests (an older peer ignores the new fields)
- [x] 1.2 Lane socket and stub (L3, L5): the agent's socket directory checks, stale socket removal, the accept thread telling stubs from CONNECT, `acola-agent lane`; verify with acola-remote unit tests: a lane with a wrong token or none is closed, a stub's descriptors carry a lane, a refused directory turns lanes off, stale sockets go and live ones stay
- [x] 1.3 Forwarding and fallback (L4, L5): `-O forward`, the 10 s first-frame wait, the stub after a refused forward or a failed first lane, lane 0 alone after a failed stub, `-O cancel`, the forwards file and its stale entries; verify with acola-link unit tests on the decision and the forwards file, and an acola test that a lane closed before its first frame falls back
- [x] 1.4 Routing and the end (L6, L7): the lane sets, room checks, EXIT after the extra lanes close, the client waiting for their ends; verify with an in-process session test over socket pairs with 3 extra lanes: the results equal one lane's, C4 and U4 bytes only on lanes 1–3
- [x] 1.5 Statistics (L8); verify with a stats line test
- [x] 1.6 Functional checks against a Linux build host: the smoke suite with `--lanes 4`; a user-level sshd with `AllowStreamLocalForwarding no` on a high port, where `--lanes 4` runs on the stub with the same results; after each, no forward in the master and no socket file on either side. Result: the smoke suite passes with `--lanes 4` (all lanes over streamlocal on longer builds; short builds end before the lanes open and say so); with forwarding refused, `--lanes 4` runs on the stub (`lanes: 4 over stub (streamlocal: closed before the agent answered (… open failed …))`), a 30 MB result equal to one lane's; a connect command runs on the stub; no forward, socket file or stub left after each
- [x] 1.7 Rate: one lane against `--lanes 4` over a LAN link and over a WAN link, a large upload and a large push (counter: wall time, MB/s on the bulk lanes); record in native-protocol design.md D4 and close native-protocol task 9.3's ssh part. Result (D4): the LAN upload gains nothing (5.0 s against 4.9 s for 1 GiB); the WAN upload was too unsteady to compare; a cold push of 400 files of 250 KB over the WAN takes 22–23 s with 4 lanes against 30 s with one
