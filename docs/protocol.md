# acola wire protocol

Generated from the message table in `crates/acola-proto/src/messages.rs`; do not edit.
`cargo test -p acola-proto` fails when this file is stale, and
`ACOLA_BLESS=1 cargo test -p acola-proto` rewrites it (and fails once, to say so). The reasons behind the format are in
`openspec/changes/native-protocol/design.md` (D5 framing and compatibility, D7 priority classes).

## Frames

Each lane and direction is a stream of frames:

```text
len varint | type u8 | flags u8 | body
```

- `len` counts the type, flags and body bytes, so it is at least 2. A `len` above
  16777216 bytes (16 MiB) is an error as soon as it is read.
- `type` is the message code from the tables below; codes are per direction. An unknown code
  is an error, so a new code is sent only when the peer has agreed to it (see Compatibility).
- `flags` bits: `0x01` the body is a flush of the lane's zstd stream, `0x02` the body is
  compressed with the fast codec (D6). At most one of them; other bits are reserved and must be
  zero until the peer has agreed to a new one. Messages are decoded from uncompressed bodies
  only: the link decompresses first, and a decompressed body above 16777216 bytes is an error
  too.
- `body` is the message's fixed fields, in table order, with no tags or padding, then its
  tagged fields, if any, to the end of the body.

## Field encodings

- Unsigned integers are LEB128 varints (at most 10 bytes); a value too large for its field is an
  error.
- Signed integers are zigzag-encoded, then LEB128.
- `bool` is one byte, 0 or 1. Enums are one byte; values not listed are errors.
- Tokens, keys, nonces and hashes are fixed byte arrays with no length.
- Bytes and names are a varint length, then the bytes. Names are raw file-name bytes, not
  UTF-8. Decoders borrow them from the receive buffer.
- An optional value is one byte 0 (absent), or 1 followed by the value.
- A list is a varint count, then each element. A count above the bytes left is an error.
- A tagged field is `tag varint | len varint | value`. Tags start at 1 and rise strictly within a
  body. A known field's value is encoded as its type says and fills `len` exactly; a field whose
  tag the decoder does not know is skipped.
- NodeRef is a varint: the local file id, or a remote id with the top bit set (D3).
- Times are nanoseconds since the Unix epoch. Errno values are Linux's numbers.

Malformed input gives an error, never a panic; the decoder is fuzzed (`tests/fuzz/`).

## Compatibility

A release works with every peer release within the support window, older or newer, in both
directions: an older client with a newer agent, and a newer client with an older agent (D5). The
format changes only in these ways:

- Fixed fields never change: not in messages, not in records, not in `HelloHead`. A message's
  layout is fixed by its code.
- A message gains fields only as tagged fields, for data that is optional or rarely sent, whose
  few bytes do not matter when it is. An older peer skips them, so a field that is unsafe to
  ignore is sent only under a capability both HELLOs offered. HELLO's tagged fields go out
  before anything is agreed, so they must be safe to ignore. A newer peer reads a tagged field
  that is absent as its old default.
- Data that most messages of a hot path would carry, or a changed layout or meaning, is a new
  message with its own code and fixed fields, named with a version suffix (`DIR_V2`). It is sent
  only to a peer that decodes it; to other peers the newer side keeps sending the old message,
  which retires only once no release in the support window needs it.
- Both HELLOs list the message codes their sender decodes (`decodes`, tag 2); a peer that sends
  no list decodes protocol 1's codes. Each message is required or optional (the tables'
  Required column). At HELLO each side checks that the peer's list holds every required message
  it sends, and ends the session naming the missing ones and the peer's release otherwise. A
  message some release in the support window lacks is optional (a test checks it). A side
  never sends a code the peer's list lacks (before the peer's HELLO, protocol 1's): an optional
  message, or a `_V2`, goes only to a peer that lists it.
- Records inside other records or lists never change; a message carries new data about them in
  a tagged field, such as a list parallel to theirs.
- A new frame flag or enum value is sent only under a capability both HELLOs offered, or a
  protocol version both speak.
- A peer ignores capability bits it does not know. Once the 64 bits run out, tag 1 of both
  HELLOs carries the next ones.
- The agent's command line (`acola-agent session [--read-only]`) is part of the same contract
  and never changes; new session options go in the client's HELLO.

## Versions and capabilities

Both HELLOs start with `HelloHead` (`version`, `min_version`, `release`, `capabilities`), whose layout never changes, so `HelloHead::peek` reads it alone. Two peers are compatible when each one's `version` is at least the other's `min_version`; the session then speaks the lower `version` and uses the capabilities both offered, so the newer side speaks the older side's protocol. Otherwise the session ends before the command starts, with an error naming both releases and versions and the side to update.

Support window: a release accepts the protocol versions of every release from the 12 months before it, and at least the two versions before its own; its `min_version` rises only past both.

This build: protocol 1, accepting peers from 1.

| Capability bit | Name | Meaning |
|---|---|---|
| `0x1` | ZSTD | zstd stream per lane and direction (D6) |
| `0x2` | FAST_CODEC | the fast codec (D6) |
| `0x4` | LANES | bulk lanes (D4) |
| `0x8` | METADATA_CACHE | remote metadata cache (D11) |
| `0x10` | KEPT_OUTPUTS | kept outputs (D25) |
| `0x20` | OVERLAY | the overlay mode, and PLAIN when the build runs without it (overlay-mode V1, V5) |
| `0x40` | PACED_READS | a READ's reply in C2L may come in parts of a chunk and on an extra lane (separate-flows F5) |
| `0x80` | GIT | builds of a repository's commit: GIT, CRED_NEEDED, CRED, COMMIT (git-source G6) |
| `0x100` | DELTA | delta copy-back: SIGNATURE, DELTA, DELTA_END (delta-copy-back D3) |

| CPU bit | Name | Meaning |
|---|---|---|
| `0x1` | AES | AES instructions: AES-NI, ARMv8 AES (D20) |

## Priority classes

Strictly ordered within a direction. The control classes C0 and U0 are first in, first out; within the others: shortest remaining first, then oldest, round-robin across files (D7). Bulk classes are paced by the bulk window and may use extra lanes.

| Class | Bulk | Messages | Purpose |
|---|---|---|---|
| C0 |  | HELLO, ACK, PING, PONG, BYE, CONNECT, AUTH, RUN, SIGNAL, CACHE_DELTA, INVAL, APPLIED, DELTA_END, GIT, CRED | control: drives the other side's pacing and correctness; tiny |
| C1 |  | DIR, ENTRY, ATTR, VALID, ERR | demand metadata: a process is blocked; metadata unblocks further lookups |
| C2 |  | DATA | demand data: a process is blocked |
| C2L | yes |  | demand data too large to send whole: DATA answering a READ, paced, cut into bulk frames with PACED_READS (separate-flows F5) |
| C3 | yes | DIR, PLAN | predicted metadata: cheapest bytes, highest hit value |
| C4 | yes | DATA, SIGNATURE | predicted data within the horizon (D12) |
| C5 | yes | DELETED_TREES | speculative: pushes below the confidence threshold, only into idle bandwidth; the predictor demotes C4 pushes here |
| U0 |  | HELLO, ACK, PING, PONG, BYE, AUTH, EXIT, PLAIN, CRED_NEEDED, COMMIT | control |
| U1 |  | IO, GETDIR, LOOKUP, GETATTR, READ, PROMOTE, VALIDATE | demand: a process is blocked, or the user watches its output (D21) |
| U2 |  | TOUCH, HAVE, DECLINE | hints: steer pushes; worthless when late, harmless when lost |
| U3 | yes | CREATE, MKDIR, SYMLINK, LINK, UNLINK, RMDIR, RENAME, SETATTR, CLOSE_WRITE | journal: ordered, small |
| U4 | yes | WDATA, DELTA | result data: drains when demand is idle, and at the end |

## Messages, local → remote

| Code | Message | Class | Body | Required |
|---|---|---|---|---|
| `0x01` | HELLO | C0 | `LocalHello` | yes |
| `0x02` | ACK | C0 | `Ack` | yes |
| `0x03` | PING | C0 | `Ping` | yes |
| `0x04` | PONG | C0 | `Pong` | yes |
| `0x05` | BYE | C0 | `Bye` | yes |
| `0x06` | CONNECT | C0 | `Connect` | yes |
| `0x07` | AUTH | C0 | `LocalAuth` | yes |
| `0x08` | RUN | C0 | `Run` | yes |
| `0x09` | SIGNAL | C0 | `Signal` | yes |
| `0x0a` | CACHE_DELTA | C0 | `CacheDelta` | yes |
| `0x0b` | INVAL | C0 | `Inval` | yes |
| `0x0c` | APPLIED | C0 | `Applied` | yes |
| `0x10` | DIR | C1 or C3 | `Dir` | yes |
| `0x11` | ENTRY | C1 | `EntryReply` | yes |
| `0x12` | ATTR | C1 | `AttrReply` | yes |
| `0x13` | VALID | C1 | `Valid` | yes |
| `0x14` | ERR | C1 | `ErrReply` | yes |
| `0x18` | DATA | C2 or C4 | `Data` | yes |
| `0x20` | PLAN | C3 | `Plan` | yes |
| `0x28` | DELETED_TREES | C5 | `DeletedTrees` | no |
| `0x38` | SIGNATURE | C4 | `Signature` | no |
| `0x39` | DELTA_END | C0 | `DeltaEnd` | no |
| `0x50` | GIT | C0 | `GitSource` | no |
| `0x51` | CRED | C0 | `Cred` | no |

### 0x01 HELLO

Class C0, body `LocalHello`.

| Field | Encoding | Notes |
|---|---|---|
| `head` | [`HelloHead`](#hellohead) | Never moves (D5). |
| `session_token` | [u8; 32] | Identifies the session to its lanes (D4). |
| `tree_id` | [u8; 16] | Tree id (D24). |
| `cache_key` | [u8; 32] | Per-tree key of the metadata cache and kept outputs (D11, D25); AES-128-GCM uses its first 16 bytes. |
| `root` | NodeRef |  |
| `root_attr` | [`Attr`](#attr) |  |
| `journal` | option of [`JournalToken`](#journaltoken) | Local journal position now; none where there is no persistent journal. |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 2 | `decodes` | [u8; 32] | Remote → local message codes the client decodes (`hello::Codes`); absent: protocol 1's. Tag 1 is kept for capabilities past 64 bits. |
| 3 | `store_size` | u64 | The content store's size in bytes, from the host's `store_size` setting, which the agent bounds; absent: the agent's default. |
| 4 | `fuse_queues` | u32 | Readers of `/dev/fuse`, from the host's `fuse_queues` setting; 0: one per online CPU; absent: the agent's default (fuse-dispatch F2). |
| 5 | `lanes` | u32 | Extra lanes the client wants (D4); absent: none. |

### 0x02 ACK

Bytes received on a lane, every 16 KiB or 5 ms (D8).

Class C0, body `Ack`.

| Field | Encoding | Notes |
|---|---|---|
| `lane` | u32 |  |
| `received` | u64 | Bytes received on this lane since it opened. |
| `decompress_rate` | u64 | The receiver's decompression rate in bytes per second, 0 if unknown (D6). |

### 0x03 PING

Class C0, body `Ping`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `time` | i64 zigzag | Sender's wall clock. |

### 0x04 PONG

Class C0, body `Pong`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `echo` | i64 zigzag | PING's `time`. |
| `time` | i64 zigzag | Responder's wall clock; gives the clock offset (D13). |

### 0x05 BYE

End of the session.

Class C0, body `Bye`.

Empty body.

### 0x06 CONNECT

First frame on a direct socket (D17).

Class C0, body `Connect`.

| Field | Encoding | Notes |
|---|---|---|
| `lane` | option of [`LaneJoin`](#lanejoin) | None starts a new session. |
| `plain` | option of [`PlainKey`](#plainkey) | `tcp-plain` only. |

### 0x07 AUTH

`tcp-plain` only: the client's signature over both nonces and both keys (D17).

Class C0, body `LocalAuth`.

| Field | Encoding | Notes |
|---|---|---|
| `signature` | [u8; 64] |  |

### 0x08 RUN

The command (D21).

Class C0, body `Run`.

| Field | Encoding | Notes |
|---|---|---|
| `argv` | list of bytes |  |
| `cwd` | NodeRef | Working directory. |
| `env` | list of [`EnvVar`](#envvar) |  |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 1 | `umask` | u32 | The client's umask, which the build runs under; absent: the agent's own. |
| 2 | `log_waits` | bool | Log the build's waits on the link and send them in EXIT (push hints); absent: none. |
| 3 | `overlay` | bool | The client asks for the overlay mode: neither `.acola` nor the host's entry in `config.toml` sets `overlay = false`, and the session is not read-only (overlay-mode V1). Absent: a client before the mode, which sends no outputs either. |
| 4 | `outputs` | list of bytes | In-tree output directories of `.acola`, resolved, relative to the tree root (overlay-mode V2); absent: none. |
| 5 | `output_globs` | list of bytes | File globs of `.acola`'s `!` entries of `pull_files` outside output directories (overlay-mode V2, pull-list L2); absent: none. |
| 6 | `pull_files` | list of [`PullFile`](#pullfile) | `.acola`'s pull rules, in order (changes pull-files, pull-list): files of what stays on the host that come back after the build; absent: none. |
| 8 | `same_path` | bytes | The client's canonical tree root path, for the build to see the tree at (change same-path); absent: the host path. |
| 9 | `same_path_explicit` | bool | `same_path` was set in `.acola` or `config.toml`, not taken by default. |
| 10 | `host_overlay` | bool | `overlay = true` in the host's entry of `config.toml`: the overlay mode may run where the agent needs the host's word for it (change freebsd-overlay G7); absent: not given. |
| 11 | `overlay_explicit` | bool | `overlay = true` set in `.acola`, not taken by default (overlay-mode V1); absent: not set. |
| 12 | `git_index` | bool | `git_index` in `.acola`: git indexes are matched with the mount (change git-index GI6); absent: they are. |

### 0x09 SIGNAL

Class C0, body `Signal`.

| Field | Encoding | Notes |
|---|---|---|
| `signal` | [`SigNum`](#signum) |  |

### 0x0a CACHE_DELTA

Invalidations since the token the remote confirmed (D11).

Class C0, body `CacheDelta`.

| Field | Encoding | Notes |
|---|---|---|
| `base` | [`JournalToken`](#journaltoken) |  |
| `new` | [`JournalToken`](#journaltoken) |  |
| `items` | list of [`DeltaItem`](#deltaitem) |  |
| `last` | bool | The delta is complete. |

### 0x0b INVAL

Class C0, body `Inval`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`Invalidation`](#invalidation) |  |

### 0x0c APPLIED

Class C0, body `Applied`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 | Journal operations up to this sequence number are applied. |
| `errors` | list of [`ApplyError`](#applyerror) |  |
| `outputs` | list of [`AppliedOutput`](#appliedoutput) |  |
| `hashed` | list of [`HashAnswer`](#hashanswer) | Answers to CLOSE_WRITEs with a hash, each once. |

### 0x10 DIR

A directory listing, or one page of it (D1). C1 when it answers a GETDIR, C3 when pushed.

Class C1 or C3, body `Dir`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | option of u64 | The GETDIR this answers; none for a push. |
| `dir` | NodeRef |  |
| `version` | u64 |  |
| `page` | u32 | Page number, from 0. |
| `last` | bool |  |
| `entries` | list of [`Entry`](#entry) |  |

### 0x11 ENTRY

Answer to LOOKUP.

Class C1, body `EntryReply`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `dir` | NodeRef |  |
| `name` | bytes |  |
| `found` | option of [`NodeAttr`](#nodeattr) | None: the name is absent. |

### 0x12 ATTR

Answer to GETATTR.

Class C1, body `AttrReply`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `node` | NodeRef |  |
| `attr` | [`Attr`](#attr) |  |

### 0x13 VALID

Answer to VALIDATE.

Class C1, body `Valid`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `changed` | list of NodeRef |  |

### 0x14 ERR

Class C1, body `ErrReply`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `errno` | u32 | Linux errno. |

### 0x18 DATA

C2 when it answers a READ, C4 when pushed (the predictor may demote it to C5).

Class C2 or C4, body `Data`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | option of u64 | The READ this answers; none for a push. |
| `node` | NodeRef |  |
| `version` | u64 |  |
| `offset` | u64 |  |
| `eof` | bool | The bytes end at the end of the file. |
| `raw` | bool | The content does not compress (known format or failed probe, D6): the link sends it raw. |
| `bytes` | bytes | Content, last so it can be sent from the file's buffer. |

### 0x20 PLAN

Class C3, body `Plan`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`PlanItem`](#planitem) |  |

### 0x28 DELETED_TREES

Trees of the client whose folder is deleted: the agent removes the state it holds of them (change deleted-trees C1, C4).

Class C5, body `DeletedTrees`.

| Field | Encoding | Notes |
|---|---|---|
| `ids` | list of [u8; 16] | Tree ids, at most `DELETED_TREES_MAX` in a message. |

### 0x38 SIGNATURE

The answer to a CLOSE_WRITE that asked for a delta, when the content replaces a client file (delta-copy-back D3): the file's block sums.

Class C4, body `Signature`.

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 |  |
| `size` | u64 | The client file's size. |
| `block` | u32 | Block size; the last block may be shorter. |
| `sums` | bytes | Per block: the rolling sum (4 bytes, little-endian), then 16 bytes of BLAKE3. |

### 0x39 DELTA_END

The client is done with a delta: placed, dropped, or `refetch` (the result did not match its hash, or the client file changed): the agent then sends the whole file.

Class C0, body `DeltaEnd`.

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 |  |
| `refetch` | bool |  |

### 0x50 GIT

A build of a repository's commit, which the agent fetches itself (change git-source G1, G6). Sent after HELLO, before RUN. Codes 0x50 and up: change git-source.

Class C0, body `GitSource`.

| Field | Encoding | Notes |
|---|---|---|
| `url` | bytes | An `https://` URL without a user or password. |
| `rev` | bytes | A full commit hash, a branch or a tag. |

### 0x51 CRED

The answer to CRED_NEEDED (G7).

Class C0, body `Cred`.

| Field | Encoding | Notes |
|---|---|---|
| `server` | bytes | CRED_NEEDED's server. |
| `login` | option of [`Login`](#login) | None: the client has no credential for it. |

## Messages, remote → local

| Code | Message | Class | Body | Required |
|---|---|---|---|---|
| `0x01` | HELLO | U0 | `RemoteHello` | yes |
| `0x02` | ACK | U0 | `Ack` | yes |
| `0x03` | PING | U0 | `Ping` | yes |
| `0x04` | PONG | U0 | `Pong` | yes |
| `0x05` | BYE | U0 | `Bye` | yes |
| `0x07` | AUTH | U0 | `RemoteAuth` | yes |
| `0x08` | EXIT | U0 | `Exit` | yes |
| `0x09` | PLAIN | U0 | `Plain` | no |
| `0x10` | IO | U1 | `Io` | yes |
| `0x11` | GETDIR | U1 | `GetDir` | yes |
| `0x12` | LOOKUP | U1 | `Lookup` | yes |
| `0x13` | GETATTR | U1 | `GetAttr` | yes |
| `0x14` | READ | U1 | `Read` | yes |
| `0x15` | PROMOTE | U1 | `PlanRefs` | yes |
| `0x16` | VALIDATE | U1 | `Validate` | yes |
| `0x20` | TOUCH | U2 | `Touch` | yes |
| `0x21` | HAVE | U2 | `PlanRefs` | yes |
| `0x22` | DECLINE | U2 | `PlanRefs` | yes |
| `0x30` | CREATE | U3 | `NewNode` | yes |
| `0x31` | MKDIR | U3 | `NewNode` | yes |
| `0x32` | SYMLINK | U3 | `NewSymlink` | yes |
| `0x33` | LINK | U3 | `NewLink` | yes |
| `0x34` | UNLINK | U3 | `Remove` | yes |
| `0x35` | RMDIR | U3 | `Remove` | yes |
| `0x36` | RENAME | U3 | `Rename` | yes |
| `0x37` | SETATTR | U3 | `SetAttr` | yes |
| `0x38` | CLOSE_WRITE | U3 | `CloseWrite` | yes |
| `0x40` | WDATA | U4 | `WData` | yes |
| `0x48` | DELTA | U4 | `Delta` | no |
| `0x50` | CRED_NEEDED | U0 | `CredNeeded` | no |
| `0x51` | COMMIT | U0 | `Commit` | no |

### 0x01 HELLO

Class U0, body `RemoteHello`.

| Field | Encoding | Notes |
|---|---|---|
| `head` | [`HelloHead`](#hellohead) | Never moves (D5). |
| `system` | bytes | `uname -s` (D23). |
| `arch` | bytes | `uname -m`. |
| `cpu` | u32 | CPU crypto features (`cpu` bits, D20). |
| `cache` | option of [`JournalToken`](#journaltoken) | Token of the metadata cache; none when there is no cache (D11). |
| `staging_free` | u64 | Free bytes in staging. |
| `lane_token` | option of [u8; 32] | The token further lanes present in CONNECT (D4, D17): on a direct socket, and over ssh when the client asked for lanes and the agent opened a lane socket. |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 2 | `decodes` | [u8; 32] | Local → remote message codes the agent decodes (`hello::Codes`); absent: protocol 1's. Tag 1 is kept for capabilities past 64 bits. |
| 3 | `lane_socket` | bytes | Over ssh: the path of the agent's lane socket (D4); absent: no extra lanes. |
| 4 | `time` | i64 zigzag | The agent's wall clock when it answered (`wire_time`), for the client's clock skew check (change clock-skew K1); absent: not sent. |

### 0x02 ACK

Bytes received on a lane, every 16 KiB or 5 ms (D8).

Class U0, body `Ack`.

| Field | Encoding | Notes |
|---|---|---|
| `lane` | u32 |  |
| `received` | u64 | Bytes received on this lane since it opened. |
| `decompress_rate` | u64 | The receiver's decompression rate in bytes per second, 0 if unknown (D6). |

### 0x03 PING

Class U0, body `Ping`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `time` | i64 zigzag | Sender's wall clock. |

### 0x04 PONG

Class U0, body `Pong`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `echo` | i64 zigzag | PING's `time`. |
| `time` | i64 zigzag | Responder's wall clock; gives the clock offset (D13). |

### 0x05 BYE

End of the session.

Class U0, body `Bye`.

Empty body.

### 0x07 AUTH

`tcp-plain` only: the listener's nonce and signature (D17).

Class U0, body `RemoteAuth`.

| Field | Encoding | Notes |
|---|---|---|
| `nonce` | [u8; 32] |  |
| `signature` | [u8; 64] |  |

### 0x08 EXIT

The build's end; sent after the last IO frame (D21).

Class U0, body `Exit`.

| Field | Encoding | Notes |
|---|---|---|
| `code` | option of i32 zigzag | Exit code, if the build exited. |
| `signal` | option of u32 | Signal number, if a signal ended it. |
| `stats` | list of [`Stat`](#stat) |  |
| `cache` | option of [`JournalToken`](#journaltoken) | The new cache token, once the cache is committed (D11). |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 1 | `waits` | list of [`Wait`](#wait) | The build's waits on the link, in start order, for push hints. |

### 0x09 PLAIN

The build runs without the overlay (overlay-mode V1, V5): results after journal operation `after` need not be synced before they are confirmed.

Class U0, body `Plain`.

| Field | Encoding | Notes |
|---|---|---|
| `after` | u64 |  |

### 0x10 IO

Build output, at most 16 KiB per frame (D21).

Class U1, body `Io`.

| Field | Encoding | Notes |
|---|---|---|
| `stream` | [`Stream`](#stream) |  |
| `bytes` | bytes |  |

### 0x11 GETDIR

Class U1, body `GetDir`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `dir` | NodeRef |  |
| `cached` | option of u64 | Version of the listing the remote already has. |
| `wanted` | option of bytes | The name being looked up: its page goes first. |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 1 | `afresh` | bool | The build has seen nothing of the directory yet: what this shows replaces what earlier listings did as the files the build saw. Absent: false. |

### 0x12 LOOKUP

Class U1, body `Lookup`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `dir` | NodeRef |  |
| `name` | bytes |  |

### 0x13 GETATTR

Class U1, body `GetAttr`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `node` | NodeRef |  |

### 0x14 READ

Class U1, body `Read`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `node` | NodeRef |  |
| `version` | u64 |  |
| `offset` | u64 |  |
| `length` | u64 |  |
| `whole` | bool | Send the whole file. |

### 0x15 PROMOTE

Items of earlier PLANs. Announced items needed now: the local side sends them at demand priority (D9).

Class U1, body `PlanRefs`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`PlanKey`](#plankey) |  |

### 0x16 VALIDATE

Class U1, body `Validate`.

| Field | Encoding | Notes |
|---|---|---|
| `req` | u64 |  |
| `items` | list of [`NodeVersion`](#nodeversion) |  |

### 0x20 TOUCH

Class U2, body `Touch`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`TouchItem`](#touchitem) |  |

### 0x21 HAVE

Items of earlier PLANs. Announced items the remote already holds.

Class U2, body `PlanRefs`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`PlanKey`](#plankey) |  |

### 0x22 DECLINE

Items of earlier PLANs. Announced items the remote does not want.

Class U2, body `PlanRefs`.

| Field | Encoding | Notes |
|---|---|---|
| `items` | list of [`PlanKey`](#plankey) |  |

### 0x30 CREATE

CREATE and MKDIR.

Class U3, body `NewNode`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 | Journal sequence number. |
| `parent` | NodeRef |  |
| `name` | bytes |  |
| `object` | NodeRef | Remote id of the new object. |
| `mode` | u32 |  |

### 0x31 MKDIR

CREATE and MKDIR.

Class U3, body `NewNode`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 | Journal sequence number. |
| `parent` | NodeRef |  |
| `name` | bytes |  |
| `object` | NodeRef | Remote id of the new object. |
| `mode` | u32 |  |

### 0x32 SYMLINK

Class U3, body `NewSymlink`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `parent` | NodeRef |  |
| `name` | bytes |  |
| `object` | NodeRef |  |
| `target` | bytes |  |

### 0x33 LINK

Class U3, body `NewLink`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `parent` | NodeRef |  |
| `name` | bytes |  |
| `object` | NodeRef | The existing object. |

### 0x34 UNLINK

UNLINK and RMDIR.

Class U3, body `Remove`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `parent` | NodeRef |  |
| `name` | bytes |  |

### 0x35 RMDIR

UNLINK and RMDIR.

Class U3, body `Remove`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `parent` | NodeRef |  |
| `name` | bytes |  |

### 0x36 RENAME

Class U3, body `Rename`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `parent` | NodeRef |  |
| `name` | bytes |  |
| `new_parent` | NodeRef |  |
| `new_name` | bytes |  |
| `flags` | u32 | `renameat2` flags (Linux values). |

### 0x37 SETATTR

Class U3, body `SetAttr`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `object` | NodeRef |  |
| `mode` | option of u32 |  |
| `size` | option of u64 |  |
| `atime` | option of i64 zigzag |  |
| `mtime` | option of i64 zigzag |  |

### 0x38 CLOSE_WRITE

Class U3, body `CloseWrite`.

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `object` | NodeRef |  |
| `content` | u64 | Staged content, named by WDATA. |
| `size` | u64 |  |
| `hash` | option of [u8; 32] | BLAKE3 of the content, for files of 1 MiB or more (D13). |

Tagged fields:

| Tag | Field | Encoding | Notes |
|---|---|---|---|
| 1 | `delta` | bool | The agent takes a delta (delta-copy-back D3): a client file this content replaces is answered with SIGNATURE instead of `have = false`. |

### 0x40 WDATA

Class U4, body `WData`.

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 |  |
| `offset` | u64 |  |
| `bytes` | bytes |  |

### 0x48 DELTA

Content as a delta against the client's file (delta-copy-back D3): each piece is literal bytes, then `blocks` blocks of the signature from `block` on.

Class U4, body `Delta`.

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 |  |
| `offset` | u64 | Where the first piece starts in the content. |
| `pieces` | list of [`DeltaPiece`](#deltapiece) |  |

### 0x50 CRED_NEEDED

The server refused an anonymous fetch: the agent asks for a credential, once (G7). Codes 0x50 and up: change git-source.

Class U0, body `CredNeeded`.

| Field | Encoding | Notes |
|---|---|---|
| `server` | bytes | `HOST` or `HOST:PORT` of the URL. |

### 0x51 COMMIT

The commit GIT resolved to, checked out, or why not (G6). RUN may follow it.

Class U0, body `Commit`.

| Field | Encoding | Notes |
|---|---|---|
| `hash` | bytes | The full commit hash, in hex; empty with an error. |
| `config` | option of bytes | The commit's `.acola`; none when it has none. |
| `error` | option of bytes | Why the build cannot run; none when it can. |
| `fetched` | option of u64 | Bytes fetched; none when the commit was in the cache (G9). |
| `fetch_ms` | u64 | Milliseconds the fetch and the checkout took. |
| `checkout_ms` | u64 |  |
| `rewritten` | u64 | Files the checkout wrote. |

## Records

Records appear inside messages, encoded field by field.

### Attr

Attributes of an object. Its version (D3) is `ctime`.

| Field | Encoding | Notes |
|---|---|---|
| `kind` | [`Kind`](#kind) |  |
| `mode` | u32 | Permission bits (`st_mode & 0o7777`). |
| `size` | u64 |  |
| `mtime` | i64 zigzag |  |
| `ctime` | i64 zigzag |  |
| `nlink` | u32 |  |
| `birth` | option of i64 zigzag | Birth time, where the file system has one. |
| `target` | bytes | Symlink target; empty for other kinds. |

### Entry

One entry of a directory listing.

| Field | Encoding | Notes |
|---|---|---|
| `name` | bytes |  |
| `node` | NodeRef |  |
| `attr` | [`Attr`](#attr) |  |

### NodeAttr

An object and its attributes.

| Field | Encoding | Notes |
|---|---|---|
| `node` | NodeRef |  |
| `attr` | [`Attr`](#attr) |  |

### JournalToken

Position in the local change journal (D11): FSEvents event id on macOS.

| Field | Encoding | Notes |
|---|---|---|
| `volume` | [u8; 16] | Volume UUID. |
| `position` | u64 |  |

### EnvVar

An environment variable for RUN.

| Field | Encoding | Notes |
|---|---|---|
| `name` | bytes |  |
| `value` | bytes |  |

### PullFile

An entry of `.acola`'s `pull_files` for RUN (change pull-files P2).

| Field | Encoding | Notes |
|---|---|---|
| `pattern` | bytes | A glob relative to the tree root; `!` first excludes. |
| `kind` | [`PullKind`](#pullkind) |  |

### LaneJoin

A lane joining an existing session (D17).

| Field | Encoding | Notes |
|---|---|---|
| `lane` | u32 | Lane number, 1 or more. |
| `token` | [u8; 32] | The lane token the session's HELLO gave. |

### PlainKey

`tcp-plain` only: the client's Ed25519 public key and its nonce (D17).

| Field | Encoding | Notes |
|---|---|---|
| `key` | [u8; 32] |  |
| `nonce` | [u8; 32] |  |

### DeltaItem

| Field | Encoding | Notes |
|---|---|---|
| `node` | NodeRef |  |
| `scope` | [`Scope`](#scope) |  |

### Invalidation

| Field | Encoding | Notes |
|---|---|---|
| `node` | NodeRef |  |
| `scope` | [`Scope`](#scope) |  |
| `attr` | option of [`Attr`](#attr) | New attributes, when known. |

### PlanItem

An item a PLAN announces (D12).

| Field | Encoding | Notes |
|---|---|---|
| `kind` | [`ItemKind`](#itemkind) |  |
| `node` | NodeRef |  |
| `version` | u64 |  |
| `size` | u64 |  |

### PlanKey

A reference to a PLAN item.

| Field | Encoding | Notes |
|---|---|---|
| `kind` | [`ItemKind`](#itemkind) |  |
| `node` | NodeRef |  |
| `version` | u64 |  |

### NodeVersion

| Field | Encoding | Notes |
|---|---|---|
| `node` | NodeRef |  |
| `version` | u64 |  |

### ApplyError

A journal operation the local side could not apply (exit 70, D13).

| Field | Encoding | Notes |
|---|---|---|
| `seq` | u64 |  |
| `errno` | u32 |  |
| `detail` | bytes |  |

### AppliedOutput

An applied output, for kept outputs (D25).

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 | CLOSE_WRITE's content id. |
| `node` | NodeRef | Local NodeRef after the apply. |
| `version` | u64 | Local version after the apply. |

### DeltaPiece

A piece of DELTA.

| Field | Encoding | Notes |
|---|---|---|
| `literal` | bytes |  |
| `block` | u64 |  |
| `blocks` | u64 |  |

### HashAnswer

The answer to a CLOSE_WRITE that carried a hash (D13).

| Field | Encoding | Notes |
|---|---|---|
| `content` | u64 |  |
| `have` | bool | The target already holds this content: the remote sends no WDATA for it. |

### TouchItem

A first touch of an item by the build (D12).

| Field | Encoding | Notes |
|---|---|---|
| `ms` | u64 | Milliseconds since the session started. |
| `node` | NodeRef |  |
| `kind` | [`ItemKind`](#itemkind) |  |
| `procs` | u32 | Processes that touched it so far. |

### Stat

A named counter in EXIT's statistics (D15). `fuse_skipped OPTION`, value 1, names a FUSE option the agent's kernel did not grant (`FUSE_SKIPPED`).

| Field | Encoding | Notes |
|---|---|---|
| `name` | bytes |  |
| `value` | u64 |  |

### Wait

An operation of the build that waited on the link, in EXIT (D15).

| Field | Encoding | Notes |
|---|---|---|
| `node` | NodeRef | The directory of a listing wait, the file of a data wait. |
| `kind` | [`ItemKind`](#itemkind) |  |
| `start_us` | u64 | Microseconds since the agent's file system started. |
| `wait_us` | u64 |  |

### HelloHead

What a peer offers; the first field of both HELLOs. Its layout never changes, so `HelloHead::peek` reads it alone.

| Field | Encoding | Notes |
|---|---|---|
| `version` | u32 | Protocol version spoken. |
| `min_version` | u32 | Oldest peer protocol version accepted. |
| `release` | bytes | Release, e.g. `0.1.0`, for error messages. |
| `capabilities` | u64 | Capability bits offered (`hello::CAPABILITIES`). |

### Login

A user name and its secret, for one server (change git-source G7).

| Field | Encoding | Notes |
|---|---|---|
| `user` | bytes |  |
| `secret` | secret bytes |  |

## Enums

One byte each.

### Kind

File type of an object.

| Value | Name | Notes |
|---|---|---|
| 1 | File |  |
| 2 | Dir |  |
| 3 | Symlink |  |
| 4 | Fifo |  |
| 5 | Socket |  |
| 6 | CharDevice |  |
| 7 | BlockDevice |  |

### Scope

What an invalidation or cache delta item covers (D11).

| Value | Name | Notes |
|---|---|---|
| 1 | Attrs | Attributes only. |
| 2 | Data | Content and attributes. |
| 3 | Listing | The directory listing. |
| 4 | Subtree | Everything at and below the object. |

### ItemKind

What a predicted item or a touch is about (D12).

| Value | Name | Notes |
|---|---|---|
| 1 | Listing |  |
| 2 | Data |  |

### Stream

An output stream of the build (D21). 0 stays free for stdin.

| Value | Name | Notes |
|---|---|---|
| 1 | Stdout |  |
| 2 | Stderr |  |

### PullKind

Which files of a `pull_files` entry come back (change pull-files P2).

| Value | Name | Notes |
|---|---|---|
| 1 | Any |  |
| 2 | Executable | An execute bit or `.exe`, not a library. |
| 3 | Library | `.so`, `.so.N`, `.dylib`, `.dll`, `.a`, `.lib`, `.rlib`. |
| 4 | Artifact | An executable or a library. |

### SigNum

A signal for the build's process group (D21), by its POSIX number.

| Value | Name | Notes |
|---|---|---|
| 1 | Hup |  |
| 2 | Int |  |
| 15 | Term |  |
