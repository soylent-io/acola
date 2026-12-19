# Tasks

Needs native-protocol S5. Unit tests of the offset and the warning; a check against a build
host whose clock is set off by hand, then synced again.

## 1. Clock skew

- [x] 1.1 HELLO's time (design.md K1): RemoteHello tag 4, set by the agent; verify with the HELLO round-trip test, an older peer's HELLO without it, and `docs/protocol.md` regenerated (2026-12-19: the session tests' fake agent sends it; `remote_hello` without it settles as before)
- [x] 1.2 The offset and the warning (K2, K3): the client's times around HELLO, the bound, the stderr line once, `--stats`; verify with unit tests (ahead, behind, within the bound, no time sent) (2026-12-19: `skew_from_hello`, `clock_line_gives_the_offset`; a build against the fake agent prints no warning)
- [x] 1.3 On a build host with its clock moved 5 s ahead by hand: the warning and `--stats`; then synced again: no warning; `docs/usage.md` (2026-12-19, a FreeBSD build host: `+4.587 s (±0.211 s)` and the warning; the smoke workspace's edit 1 s after a build was not rebuilt, as in the intermittent smoke failure the host's drifting clock, 2–4 s ahead without NTP, had caused; synced: `+0.259 s (±0.199 s)`, no warning)
