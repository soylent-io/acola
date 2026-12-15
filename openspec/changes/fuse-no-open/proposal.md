# Proposal: FUSE without OPEN and RELEASE

## Why

Task 9.6 found that open and release of files already present are nearly all the FUSE
requests left on the C, C++ and kernel builds (native-protocol D28), and fuse-dispatch task 1.7
put the gain of removing them at up to ~2.6% on Linux `defconfig` and ~4.6% on `allmodconfig`:
task 9.8's whole gain, without a preload library. The kernel stops sending OPEN and RELEASE
(and OPENDIR and RELEASEDIR) once the server answers them with ENOSYS (`NO_OPEN_SUPPORT`,
D10). fuse-dispatch F4 kept them because writes, appends and unlinked open files were tracked
by handle.

## What Changes

- Where the kernel offers `NO_OPEN_SUPPORT`, the agent answers OPEN and OPENDIR with ENOSYS and
  asks for no `ATOMIC_O_TRUNC`, so an `O_TRUNC` open truncates with SETATTR.
- Writes without a handle are tracked by inode: the first copies the file up, as an open for
  writing does now; a file written without a handle is journaled 100 ms after its last write.
- An append at a size the kernel holds stale goes to the end of the staged file, and the
  kernel's attributes and pages of the file are invalidated after the reply.
- A file without names keeps its staged content until the kernel forgets it: the agent counts
  the kernel's lookups of each node.
- A listing without a handle is a snapshot named by its READDIRPLUS offsets.
- Elsewhere (macFUSE, FreeBSD's `fusefs`) the agent keeps today's handles.
- A measurement on the corpus over a LAN link against the build without the change.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `remote-build` (native-protocol): the kernel opens files without asking the agent where it can.

## Impact

- Code: `acola-remote` (`fs.rs`, `fuse.rs`, `agent.rs`).
- Protocol: none.
- Docs: native-protocol design.md D10, D13, D28.
- Steps: S9 (openspec/reference/project/execution-plan.md), after change fuse-uring.
