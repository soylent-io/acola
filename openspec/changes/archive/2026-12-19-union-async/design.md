# Design: union without waiting threads

## A1. Requests as futures

- `Union`'s methods that may need the lower layer are `async`. `Lower` answers through `Fs`'s
  callbacks (`Done`), which a one-shot future turns into a value.
- `Fs` runs a callback with its state locked, so a callback never calls `Fs`: it stores the
  answer and wakes the request's task; the task runs on again on an executor thread.
- A request's future is polled first on the FUSE thread that read it: one that needs only the
  host's disk is answered there, with no thread hop. One that waits goes on, once woken, on one
  of a few executor threads. They do host-side work only (syscalls on the upper layer), never wait
  for the client, so a few suffice.
- Reads, writes and fsyncs of upper files stay synchronous on the FUSE thread.

## A2. Copy-ups

- A copy-up of a node waits for another copy-up of the same node as a future: the claim's
  waiters are wakers, woken when the claim is dropped.

## A3. Nodes go

- The union's inode numbers are its own, one per name it has given out. A node goes when the
  kernel has forgotten it and nothing holds it: a child node or an open listing that names it.
  Its lookup of the lower layer goes back with it. A node a listing named stays while the
  listing is open, so a stat in the meantime gives the number the listing gave.

## Risks

- [A task polled on an executor thread while woken again] → a task's future sits behind a
  mutex; a wake during a poll queues it once more, and the next poll finds it done or pending.
- [Host-side syscalls on few threads] → as before on the FUSE thread; the executor's threads
  can be raised if a measurement shows them busy. A copy-up moves to an executor thread before
  it copies, so a file copied from staged content does not hold up the FUSE thread.
- [Cost per request] → two allocations for the task and one per lower answer, a mutex per
  answer and one around the executor's queue. A lock-free task state and an MPMC queue are
  later work, if a measurement shows the executor busy.
- [READDIRPLUS] → not asked for: macFUSE speaks protocol 7.19 and does not offer it (7.21).

## Measurement (task 1.3)

A client and a macOS build host one 0.2 ms round trip apart; git, `make -j16`, three runs each,
build wall time in seconds; every build exits 0. Before: macos-overlay's worker pool (task 2.3).

| Mode | Clean, before | Clean, after | No-op, before | No-op, after |
|---|---|---|---|---|
| plain | 24.6, 25.9, 25.2 | 24.0, 23.6, 23.3 | 5.9, 6.1, 5.6 | 6.2, 6.1, 6.6 |
| overlay | 31.8, 29.6, 29.4 | 27.1, 26.7, 26.8 | 9.3, 8.6, 8.4 | 8.0, 9.3, 9.1 |

- Clean overlay builds lose about a third of their extra time over plain ones (+20% to +14%):
  lookups take 4.0 s of reply time against 6.9 s, setattrs 1.6 s against 1.9 s.
- No-op builds stay as they were: 275 setattrs copy files up (1.3 to 2.2 s), which waits for
  data, not threads.
