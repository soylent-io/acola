# Proposal: FUSE dispatch

## Why

native-protocol D28 keeps requests in the kernel and lists alternatives without a user-space hop
(seccomp interception, `LD_PRELOAD`, fanotify pre-content, a kernel module). Whether any of them
is worth a prototype depends on how many FUSE requests still reach the agent and how much of a
build's time they take (task 9.6), and whether one `/dev/fuse` reader limits a parallel build
(tasks 9.1, 9.9). The agent counts neither today: `--stats` has link and store counters, no FUSE
requests, and the agent reads `/dev/fuse` on one thread.

## What Changes

- The agent counts FUSE requests per opcode and the time from each request to its reply, and
  sends them in EXIT; `--stats` prints them with the build's wall time.
- `fuse_queues` in a host's entry of `~/.config/acola/config.toml` sets how many threads read
  `/dev/fuse`, each on its own cloned descriptor (Linux); the client sends it in its HELLO.
  Default 1 until task 9.9's measurement sets it.
- The agent answers FLUSH with ENOSYS, so the kernel stops sending it: task 9.6 found open,
  flush and release of present files to be nearly all requests on C, C++ and kernel builds.
- Measurements on the corpus over a LAN link: requests per opcode, cold and warm (9.6);
  dispatch rate with one and more queues on a 2-CPU and a many-core build host (9.1, 9.9).
  Their results go to native-protocol design.md D28 and D10, and decide which of tasks 9.2,
  9.5, 9.7, 9.8, 9.10 and 9.11 get a prototype.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `remote-build` (native-protocol): `--stats` gives FUSE requests per opcode; `fuse_queues`
  is a host setting.

## Impact

- Code: `acola-proto` (HELLO tag 4, stats names), `acola-link` (host settings),
  `acola-remote` (FUSE adapter, agent), `acola` (wiring, `--stats`).
- Protocol: LocalHello gains tagged field 4, `fuse_queues`, safe to ignore: an older agent reads
  with one thread. New stats names in EXIT, which an older client ignores.
- Docs: `docs/usage.md`, `docs/protocol.md` (generated); native-protocol design.md D10, D28.
- native-protocol tasks 9.1, 9.6 and 9.9 are this change's tasks. Steps: S9
  (openspec/reference/project/execution-plan.md).
