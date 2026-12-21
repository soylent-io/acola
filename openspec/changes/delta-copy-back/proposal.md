# Proposal: delta copy-back

## Why

The copy-back sends every changed output whole, even when the client already has an older
version that differs in a few places. An incremental Swift build that relinks a 146 MB test
binary sends all of it back: over a slow or shared link that takes minutes while the build took
two. Linkers and archivers rewrite large files that keep most of their content from one build to
the next, so most of those bytes are already on the client.

## What Changes

- An output of at least `HASH_MIN` (1 MiB) that replaces a file the client has comes back as a
  delta against that file, rsync's algorithm: the client answers the output's hash with the
  signature of its file, the agent finds the blocks the client has at any offset with a rolling
  checksum, and sends only references to them and the bytes between.
- No extra round trip: the signature rides on the answer to the hash the agent already waits
  for. Below `HASH_MIN`, and where the link is faster than the delta can be computed, files come
  back whole as now.
- The client builds the new file from its file and the bytes received, checks it against the
  output's hash, and asks for the whole file when it does not match.
- Negotiated in HELLO; an older peer gets whole files.

## Capabilities

### New Capabilities

- `delta-copy-back`: outputs that replace a client file come back as a delta against it.

### Modified Capabilities

None.

## Impact

- Code: `acola-proto` (HELLO feature, signature in APPLIED's `hashed` answer, DELTA frames),
  `acola-local` (signature, reconstruction in `apply.rs`), `acola-remote` (delta computation in
  the upload path, `fs.rs`), `--stats` counters.
- Protocol: a feature flag; no change for peers that do not offer it.
- Steps: S23 (openspec/reference/project/execution-plan.md). Task 1.1 decides whether the rest is
  built.
