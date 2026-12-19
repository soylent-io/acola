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
