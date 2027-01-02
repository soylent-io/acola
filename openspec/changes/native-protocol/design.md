# Design

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.
Numbers marked "est." are estimates to be replaced by measurements.

## Context

The client measured so far is an older Intel Mac (2020 MacBook, Core i5-1038NG7; "the Intel Mac
client" below). Performance
targets come from modern machines (Apple Silicon Macs, modern Intel machines); older machines are
supported, and acola must never be slower on them than the prototype (project-requirements P1).
Its link measurements describe the network path; its CPU numbers describe the older profile.
Build hosts and test machines (2026-12-04 [v]: `lscpu`, `/proc/meminfo`, `/etc/os-release`):

- "The many-core host": the development build host for native builds and the smoke suite. RHEL
  CoreOS 9.8, kernel 5.14; 2 × Xeon Gold 6248R (24 cores each, 96 threads), 2 NUMA nodes; ~110 ms
  from the Intel Mac client over a WAN link.
- "The builder VM": the build host for the corpus, the sshfs comparisons and the gates. A KubeVirt
  VM (OpenShift Virtualization 4.22) on a second many-core host (2 × Xeon Silver 4516Y+, 48 cores,
  96 threads, 256 GiB, RHEL CoreOS 9.8):
  - 16 cores × 2 threads = 32 vCPUs, pinned to whole host cores on one NUMA node (static CPU
    manager, `full-pcpus-only`, `single-numa-node`); the guest sees one socket and its SMT pairs;
  - 64 GiB of 1 GiB hugepages on the same NUMA node; C6 off on that node's CPUs;
  - Ubuntu 26.04.1, kernel 7.0, OpenSSH 10.2p1 with OpenSSL 3.5.5; AES-NI, VAES, AVX-512;
  - a 1 TB virtio-blk root disk (own I/O thread, one queue per vCPU) on an LVM thin pool on NVMe:
    fio 4 KiB random 223K read / 234K write IOPS at depth 4 × 32, 68 / 15 µs at depth 1,
    sequential 1.9 GB/s read and 3.3 GB/s write;
  - an SR-IOV VF (mlx5) besides the pod network.
- "The client VM": the local side for those runs, on the same host and NUMA node: 2 cores × 2
  threads = 4 vCPUs, 8 GiB, the same OS. It reaches the builder VM through VFs on one NIC port:
  ping 0.077 ms idle, 0.022 ms under load.
- "The 2-CPU host": an earlier cloud build host, kept as the WAN reference for the measurements
  below; no longer used. Ubuntu 22.04, kernel 6.8, a WAN link at 121 ms and ~6 MB/s.

Prototype `sshfs/` on the 2-CPU host (2026-12-04, timed through `sshfs/acola`):

- [v] A lookup of a name not seen yet costs 133 ms, one after another: 50 `stat` take 6.6–6.9 s.
- [v] Listing a directory caches its existing entries (50 `stat` after `ls -la`: 60 ms), but not
  missing names (50 missing names after the listing: 6.7 s).
- [v] Open plus read of a small file costs about 220 ms (50 files: 11.0 s).
- [v] SFTP reads are 32 KiB; sequential reads pipeline through kernel readahead (2 MiB in 1.7 s,
  8 MiB in 3.1 s); a cached re-read still costs about 2 round trips (open, close).
- [v] `sshfs` 3.7.1 does not exit when the client disconnects; the prototype kills the PID
  namespace when sshd goes away.

Link from the Intel Mac client to the 2-CPU host (2026-12-04):

- [v] Round trip 121 ms: median of 20 one-byte echoes through `ssh -T HOST cat` (ICMP is
  blocked).
- [v] 5.7 MB/s host → client, 6.2 MB/s client → host: 64 MiB of random data, `Compression=no`.
  Bandwidth-delay product (BDP) ≈ 0.7 MB.
- [v] 4 channels on one connection: 5.1 / 7.5 MB/s (down / up); 4 connections: 6.6 / 4.7 MB/s.
  The path is the limit, not a single stream.
- [v] New connection: 1.8 s. New session over an existing master: 262–480 ms, median ≈ 275 ms.
- [v] `ssh -G HOST`: `Compression yes`, no ControlMaster.
- [v] The host: Ubuntu 22.04, kernel 6.8.0-1053-aws, 2 vCPUs (Xeon Platinum 8259CL: AES-NI,
  PCLMULQDQ, AVX-512F, no VAES), 7 GiB RAM, OpenSSH_8.9p1 with OpenSSL 3.0.2. The
  client: macOS (Darwin 25.6), Intel Core i5-1038NG7 (AES-NI), `/usr/bin/ssh` OpenSSH_10.5p1 with
  LibreSSL 3.3.6.
- [v] TCP and UDP to a high port (47699) on the host time out from the client: only ssh gets through
  (2026-12-04; security group or host firewall [?]).
- [v] During a 64 MB transfer over ssh, the host resent 2.9% of the bytes (1.27 MB of 44 MB,
  `ss -tin`), and its congestion window was 40 segments (≈ 58 KB) when sampled. Congestion control
  is cubic; BBR is not loaded (`tcp_available_congestion_control`: reno cubic). The path drops
  packets near its ~6 MB/s limit.
- [v] ssh to the host negotiates `chacha20-poly1305@openssh.com`, first in the effective `Ciphers`
  list, and `sntrup761x25519-sha512@openssh.com` for key exchange (`ssh -v`).
- [v] CPU to send 64 MiB of random data to the host over ssh (`Compression=no`, handshake
  subtracted): the client's ssh used 0.76 s of user time with ChaCha20-Poly1305, 0.17 s
  with AES-128-GCM and 0.20 s with AES-256-GCM (system time 0.27–0.46 s in all three). The host's
  sshd used 0.75–0.77 s with each: at this rate its own overhead dominates, not the cipher.
  LibreSSL's ChaCha20 is portable C, 330 MB/s on that client (`openssl speed -elapsed`).
- [v] OpenSSL on the host, 16 KiB blocks: AES-128-GCM 4.7 GB/s, AES-256-GCM 3.4 GB/s,
  ChaCha20-Poly1305 2.0 GB/s.

On Linux hosts the prototype's namespace handling stays: user, mount and PID namespaces, the
`/etc/passwd` copy with the build user's home, bind mounts of the output directories, and the
kill on disconnect. The agent now reads the tree's `output_dirs` from `.acola` through the
mount (`acola agent --output-dirs SRC` prints the in-tree entries, one per line), and the namespace
script bind-mounts each from `~/.acola/work/<tree id>/output/`; an invalid `.acola` fails the
build. Other hosts get the same
guarantees where their kernels allow, through the remote platform layer (D23). This change
replaces the transport and the filesystem (`sftp-server` and `sshfs`).

## Goals / Non-Goals

**Goals**, in priority order; when two conflict, the earlier one wins:

1. A build process waits on the network only for what could not be predicted.
2. An unpredicted miss costs one round trip, never a chain: replies carry whole directories and
   whole small files.
3. The build starts right after the handshake; nothing is transferred in bulk first.
4. Throughput grows with build parallelism: no request blocks another, concurrent misses are
   batched and coalesced on the remote and served in parallel locally.
5. Demand traffic never queues behind predicted traffic or uploads, in either direction.
6. Every byte is sent once, compressed when that helps.
7. Results are complete on the local disk before acola reports the exit code.

**Non-Goals:**

- File content on the build host across sessions: no content cache on disk.
- Build hosts that are not Unix with FUSE. Linux is the host built and measured first; FreeBSD
  and macOS hosts come through the remote platform layer (D23).
- The Windows client: its own change, `windows-client`. This change keeps the local side portable
  for it (D22).
- Several users sharing one cache.
- Compiler wrappers or other changes to build tools.

## Decisions

### D1. Units of transfer

- Metadata moves as whole directory listings: every entry with its attributes. With a complete
  listing the remote answers lookups of missing names itself, and those dominate include-path
  and module searches. Rejected: per-name lookups (SFTP's model), one round trip per name.
- A directory over 4096 entries is sent in pages, and the page holding the requested name goes
  first. Until the last page arrives, lookups of names not yet seen go upstream (LOOKUP).
  Entries are sorted by name; pages are numbered from 0, and the highest carries the last flag.
- M1 (task 5.2) sends no LOOKUP: a lookup of a name not in the pages arrived so far waits for
  the last page. GETDIR names the wanted name, so a name that exists comes with the first page.
  LOOKUP comes back if a measurement shows that wait.
- A file up to 256 KiB moves whole on its first read. Larger files move in 256 KiB chunks, with
  a sequential readahead window that doubles up to the pacing window (D8).
- A reply carries one DATA per chunk; the piece that reaches the file's end carries eof, and a
  READ past the end gets one empty piece with eof. The agent takes a reply as complete when
  every piece of it has arrived, whatever their order, not at the piece with eof.
- Symlink targets travel with the attributes.

### D2. Start without prepopulation

On connect, both sides send at once without waiting for each other:

- local → remote: HELLO (root attributes, journal position), RUN (the command, D21), CACHE_DELTA
  (D11), the root listing, then pushes (D12);
- remote → local: HELLO (cache token, capabilities).

The agent mounts and starts the build immediately. A FUSE request that needs data not yet
arrived waits for it. Start cost ≈ session open (≈ 275 ms over an existing master [v]) + agent
start + half a round trip. Over a socket, the TCP and TLS handshakes (two round trips) take the
place of the session open (D17).

In M1 (task 5.5) the client sends HELLO, then the listings from the root down to the working
directory as pushes (DIR without a request, C3), then RUN naming the working directory's NodeRef;
the agent starts the build once those listings are in, and gives up after 60 s.

Rejected: a full-tree manifest before the start. For 100k entries that is about 1 MB compressed
(est.), so about 0.2 s of link time at 6 MB/s plus a full local walk, and ten times that for a
tree with 1M entries, all before the first compile. The same metadata still flows, but in the
background and in predicted order (D12).

### D3. Identity and versions

- A local object's NodeRef is its file id from the platform layer (D22): the inode number on
  macOS and Linux. Two names with one id are a hard link.
- APFS does not reuse inode numbers [v] (`tests/checks/fsevents/macos`, 2026-12-04: 40,000
  files created and deleted, singly and in batches, got 40,000 distinct numbers, and numbering
  continued after a remount). Birth time detects reuse where freed numbers come back (Linux).
- ext4 can give a file placed by the applier the freed inode number of the file it replaced, so
  a journal id can name an object whose current inode has the id's own number. [v] Before the
  applier recorded that mapping too, a file placed twice in one session failed its next
  operation with ESTALE on ext4 (unit test `a_rewritten_file_is_found_again_after_it_was_placed`
  with an ext4 TMPDIR, 2026-12-06); tmpfs does not reuse numbers that soon.
- macOS moves a file's birth time back when its mtime is set earlier than it, so the applier
  records the birth time again after it sets a file's times. [v] Before that fix, every output
  that got the build host's mtime after it was placed failed its next operation with ESTALE:
  git's hard links to `git`, Maven's copied jars and Gradle's lock file over the WAN with the Mac
  client. A Makefile that touched and then hard-linked its output reproduced it from the Mac to a
  scratch build VM; the unit test `an_earlier_mtime_keeps_a_placed_file_known` fails without the
  fix on APFS.
- Version = the change time (ctime) in nanoseconds; it changes with content or attributes.
- Objects the build creates get remote ids (top bit set) until the local side has applied them.
- The tree is one local filesystem; a mount point inside it shows as an empty, read-only
  directory.
- Paths never travel upstream, only NodeRefs and names within a directory. The local side
  resolves NodeRefs from its own tables and opens each name relative to its parent without
  following links (`openat` with `O_NOFOLLOW`, D22), so nothing outside the tree can be addressed.
- The node table remembers each object's names (parent NodeRef and name, up to 4 for a hard-linked
  file) as listings and lookups reveal them. A request opens the parent's path below the root in
  one call that follows no link and crosses no mount (`openat2` with `RESOLVE_BENEATH`,
  `RESOLVE_NO_SYMLINKS` and `RESOLVE_NO_XDEV` on Linux, one name at a time before 5.6;
  `O_NOFOLLOW_ANY` and a device check on macOS), then checks the object's (file id, birth time):
  a NodeRef whose object is gone or replaced gets ESTALE, a name not found any more ENOENT. Names
  `.`, `..`, empty or with `/` are refused. Mount points get ids with bit 62 set.
- [v] (`acola-local` tests, 2026-12-04, APFS on the Intel Mac client and XFS and tmpfs on the
  many-core host): `..` and paths as names are refused; symlinks to `..` and outside the tree are
  never opened as directories nor read; a directory swapped for a symlink to an outside directory
  holding the same name is not followed; a replaced file gets ESTALE; with `/` as the tree, `/dev`
  shows as an empty read-only directory.

### D4. Transport and lanes

- Lane 0 is the ssh session's stdin/stdout, as in the prototype. acola runs ssh with its own
  master socket (`ControlMaster=auto`, `ControlPersist`) and `Compression=no`, since it
  compresses itself (D6). The second run then starts in ≈ 275 ms instead of 1.8 s [v].
  The master's socket is `~/.config/acola/ssh/<hash>`, named by a hash of the ssh command and
  the host (macOS caps socket paths at 104 bytes), with `-T`, `ControlPersist=10m`
  (1 minute for what concurrent builds add, separate-flows F1), and
  `-v -E <socket>.log` so the cipher can be read from the master's log; `ssh -O check` before
  each start tells whether a master runs, and a new master logs into an emptied file. acola's
  options follow the user's own words, so an option the user gives wins (ssh keeps an option's
  first value). Measured with `acola bench-link` [v] (task 3.4, 2026-12-04, client VM to builder
  VM over netem at 100 ms): the agent's HELLO came 1.86–2.07 s after start with a new master and
  308 ms with a running one; `--connect "ssh -T HOST"` reached the agent too.
- Cipher: acola puts the cheapest cipher for the local ssh build and the build host first, within
  what the user's ssh configuration allows (D20).
- Optional bulk lanes (`--lanes N`) use the session's transport. Lanes carry only bulk classes
  (C4, C5, U4); lane 0 keeps control and demand. Every lane's first frame is CONNECT with its
  lane number and the session's 256-bit lane token, which the session gives on lane 0; the agent
  closes a lane that presents anything else, since any process of the build user, or of the
  client's user, can reach the sockets below. Over a socket, lanes are extra connections to the
  listener (D17).
- Over ssh, lanes default to streamlocal forwarding through the master, with no process per lane:
  - With `--lanes` above 1 the agent listens on `~/.acola/run/<session>.sock`, in a directory of
    mode 0700 that it makes and checks is its own and no symlink, and names the path in HELLO.
    Linux caps socket paths at 108 bytes; for a longer path it uses `/tmp/acola-<uid>/`, made and
    checked the same way.
  - The client asks the running master once:
    `ssh -S <master> -O forward -L <local>:<remote>`, with `<local>` =
    `~/.config/acola/ssh/<hash>.<session>`, next to the master's socket and under the same
    104-byte macOS limit; acola checks the whole path's length as it does the master's. Each lane is a `connect()` to `<local>`: the master opens a new
    `direct-streamlocal@openssh.com` channel and sshd connects it to the agent's socket.
  - Cleanup: at the session's end the client runs `ssh -O cancel -L <local>:<remote>` and removes
    `<local>`, and the agent removes its socket. After a crash, the agent's next start removes
    socket files of its own that refuse `connect()` (ECONNREFUSED). A master that is still
    running keeps a forward from a crashed session, and listens on `<local>` for it, so a
    connect tells nothing there: the client lists each forward with its process id in a file
    next to the master's socket, and cancels those whose process is gone (change ssh-lanes L4).
- Detection: `-O forward -L` sets up only the local listener; sshd sees the forward only when a
  lane opens its channel. So the `-O forward` exit status (255, with the master's message on
  stderr) reports only local failures, such as a path in use or too long. Refusal shows when the
  first lane opens: the channel fails (the master's `-v` log has `open failed: administratively
  prohibited`) and the lane's `connect()` is closed before the agent answers CONNECT. sshd refuses
  with `AllowStreamLocalForwarding no` or `remote`, `DisableForwarding yes`, or a key with
  `restrict` or `no-port-forwarding`, as keys with a forced command usually have. On either
  failure the client cancels the forward and opens the lanes with the stub below; the build does
  not fail, and with the stub failing too it runs on lane 0 alone.
- Fallback, the stub: each lane is another ssh session on the master, running
  `acola-agent lane <socket>`, which connects to the agent's lane socket and hands its stdin and
  stdout over with SCM_RIGHTS; the lane then presents the token in CONNECT, as a streamlocal lane
  does. The stub stays alive until the agent drops its connection at the lane's end [v] (task
  9.12, 2026-12-15, `tests/checks/ssh-stub-lane` from the Intel Mac client's OpenSSH 10.5p1
  through a master to the development host and the 2-CPU VM, both OpenSSH 10.2p1):
  - with the stub gone, output from the build host still flows, but input stops at once: the
    process holding the descriptors reads EOF as the stub exits, and the client's data is
    dropped. OpenSSH's `session.c` marks the channel's write side failed when the session's
    process exits; 8.9p1 and 9.9p1 have the same code;
  - with the stub alive, 4 MiB cross each way after the handover, the client's EOF reaches the
    build host, and the channel closes once the stub exits. A closed output reaches the client
    only then: sshd forwards no EOF from a session whose process lives (`ssh host 'exec 1>&-;
    sleep 4'` gives EOF after 4 s). So the agent ends a stub lane by dropping the stub's
    connection.
- `--stats` names the lane mechanism that ran (`streamlocal`, `stub`, `tcp`, or none) and,
  after a fallback, why; so will `acola --explain`. The design of lanes over ssh is change
  ssh-lanes.
- Rate of ssh lanes [v] (change ssh-lanes task 1.7, 2026-12-15, 3 runs each, every `--lanes 4`
  run over streamlocal): a 1 GiB upload over the LAN takes 5.0 s with one lane and 4.9 s with 4;
  200 MiB over the WAN, degraded (rtt 113–372 ms), 29–53 s against 43–53 s, too unsteady to
  compare. A cold push of 400 files of 250 KB over the WAN takes 30 s with one lane (52 s in a
  first run) and 22–23 s with 4, every file pushed; over the LAN the build (1.3 s either way)
  ends before the push, which reaches about 310 files with 4 lanes and 100 with one.
- Channels on one master share its TCP flow, its congestion window and the cipher process of ssh
  and of sshd, so ssh lanes lift only the per-channel window limit below. Separate TCP flows are
  the `tcp` transport's job (task 8.2).
- Lanes are off by default: on the 2-CPU host 4 channels or 4 connections gave no gain [v]. They help
  where one channel's window or one TCP flow caps the throughput: 1 Gbit/s at 121 ms needs about
  15 MB in flight. sshd's session window, which caps data to the build host, is 2 MiB with 32 KiB
  packets, about 17 MB/s per channel at 121 ms [v] (task 1.3, 2026-12-04, `ssh -vvv`: `rcvd
  adjust 2097152`, `rmax 32768`; the 2-CPU host's OpenSSH 8.9p1 and the many-core host's OpenSSH
  9.9). The local ssh's window, which caps data from the build host, is not measured [?].
- Small frames and Nagle: ssh and sshd send small frames without Nagle's delay on sessions
  without a tty, so acola runs no `ProxyCommand` of its own and no pty for it [v] (task 1.3,
  2026-12-04, `tests/checks/ssh-nagle` over `ssh -T` from the Intel Mac client's OpenSSH 10.5p1,
  medians of 5–7). A 64-byte frame sent 5 ms after another, while the first is unacknowledged,
  arrives 5–6 ms after it in both directions on the 2-CPU host and on the many-core host; idle round
  trips are 105–121 ms and 111–112 ms. Through a `ProxyCommand` relay without TCP_NODELAY the same
  frame sent upstream waited 170 ms, a round trip plus a delayed ACK (control, the 2-CPU host), so a
  socket acola owns, or a relay in between, needs TCP_NODELAY. TCP_NODELAY holds for the whole
  socket, so frames after bulk data are not delayed either; sent after 64 KiB or 1 MiB, a small
  frame arrived with the bulk data's tail both with and without Nagle, so that variant cannot tell
  them apart.
- Direct sockets (TCP with or without TLS) are D16–D19. They use no ssh at all.

### D5. Framing

- Each lane and direction is a stream of frames: `len varint | type u8 | flags u8 | body`.
  Bodies are encoded by code generated from one message table in `acola-proto` (a declarative
  macro): fields are varints, fixed integers and length-prefixed bytes in a fixed order; data
  bodies are zero-copy slices of the receive buffer; names in DIR entries are slices too, not
  `String`s. The same table generates the codecs, the property tests, the fuzz targets and the
  message list in `docs/protocol.md` (tasks 2.1–2.4).
- The decoder fuzz target (`fuzz`, task 2.2) [v] (2026-12-04, `cargo fuzz run decode`
  for 600 s on the many-core host, nightly Rust, one process): 68.8M inputs, coverage 2,085,
  a corpus of 4,510 inputs, no crash. It ran with `-s none`: `acola-proto` has no `unsafe`, so
  AddressSanitizer would add little, and the host's Zig linker refuses its runtime. Its stable
  harness ran 10 minutes on the Intel Mac client too: 29.1M inputs, no panic.
- Compatibility, a hard requirement (tree-transport "Compatibility both ways", project-requirements
  P8): the client and the agent are installed at different times, so a release works with every
  peer release within the support window, older or newer, in both directions (task 2.5).
  - Support window: a release accepts the protocol versions of every release from the 12 months
    before it, and at least the two versions before its own. Unbounded support is impossible, so
    `MIN_PEER_VERSION` rises only past both; a compile-time assertion beside it checks the
    second bound.
  - HELLO: both start with `HelloHead` (version, min_version, release, capabilities), which
    never changes. Peers are compatible when each version is at least the other's min_version;
    the session speaks the lower version, so the newer side speaks the older side's protocol and
    keeps the code for every version in its window. Capabilities are the AND of both offers; a
    bit a peer does not know is ignored. Outside the window the session ends at HELLO with an
    error naming both releases and the side to update (the agent with `acola --install HOST`).
    Within it nothing is installed: an agent of another release in the window is used as it is.
  - Fixed fields never change, and a message code's layout is fixed. A message gains fields only
    as tagged fields after its fixed fields: `tag varint | len varint | value`, tags rising from 1,
    for data that is optional or rarely sent, whose few bytes do not matter when it is. They cost
    nothing while absent (no bytes; one check per decode).
  - Data that most messages of a hot path would carry, or a changed layout or meaning, is a new
    message with its own code and fixed fields, named with a version suffix (`DIR_V2`); tagging
    every field, as Protocol Buffers does, would put a tag on every DIR entry (see the table
    below). Both HELLOs carry `decodes`, a 256-bit set of the message codes their sender decodes
    (tag 2); a peer that sends none, like builds from before it, decodes protocol 1's frozen set.
    A side sends a message only if the peer decodes its code, and otherwise the older message,
    which retires once no release in the window needs it.
    A decoder skips tags it does not know and reads a missing one as the old default. Tags remove
    the position ambiguity of trailing fields: with fields added under two capabilities, a peer
    that agreed only the later one could not tell where it starts. HELLO's tagged fields go out
    before anything is agreed, so they must be safe to ignore; on other messages a field that is
    unsafe to ignore is sent only under a capability.
  - Message negotiation (task 2.6): each row of the message table says `required` (every peer
    must decode it) or `optional` (a later message, or a `_V2` with its older form as fallback);
    every message today is required. At HELLO each side checks that the peer's list holds every
    required message it sends (`hello::settle`); otherwise the session ends naming the missing
    messages and the peer's release, so nothing degrades silently. There is no send-side guard:
    with every message required and checked at HELLO it could never fire, so the first optional
    message brings keeping the peer's list (`check_peer`'s result) and a `supports(code)` lookup
    at its call site. A message some release in the window lacks is optional (a test checks it).
  - Records inside other records or lists stay frozen: tagged fields run to the end of a body, so
    only message bodies have them, and they cost nothing per DIR entry. New data about list items
    goes in a tagged field of the message, such as a list parallel to theirs, or in a new message.
  - What a peer cannot skip (a message code, a frame flag, an enum value) stays an error: a code
    is sent only if the peer decodes it, a flag or enum value only under a capability or a
    version both speak. Every protocol-1 peer decodes both codec
    flags.
  - Capabilities past 64 bits: tag 1 of both HELLOs is kept for the next bits, so the space grows
    without a new head.
  - The agent's command line (`acola-agent session [--read-only]`) is a second interface between
    the two and falls under the same rule: it never changes, since an older agent refuses
    options it does not know before any HELLO; new session options go in the client's HELLO.
  - The tagged block kept protocol 1 byte for byte: no message had trailing fields, and earlier
    builds ignore bytes after the fields they know, so builds from before it interoperate with
    builds after it [v] (2026-12-05, unit tests of `acola-proto`: an older, a middle and a newer
    release of one message table exchange messages both ways; HELLOs with unknown tagged fields
    decode; and from the Intel Mac client to the development host, a client and an agent built
    before the change each ran a build with the other side built after it, reading the tree and
    writing an output back).
  - [?] Two real releases, both ways round, through the smoke suite (task 2.7).
- Alternatives considered:

| Format | For | Against |
|---|---|---|
| Protocol Buffers (`prost`) | a schema file, field-number evolution, every language, well known | a tag per field; `String` and `Vec` per name and entry on decode, so a 4,096-entry DIR page costs thousands of allocations; a `protoc` or `prost-build` step; length-delimited nesting means the header of a DATA message cannot be written before its size is known without copying. Evolution is its real strength; D5's tagged fields, message-code lists and capabilities cover acola's case |
| FlatBuffers, Cap'n Proto | zero-copy reads of whole messages; Cap'n Proto has RPC with promise pipelining | alignment and offset tables make small messages 1.5–2× larger, which counts at 6 MB/s (packed Cap'n Proto shrinks it, at a decode cost); builder-style Rust APIs; acola's lanes, priorities and pushes are its own, so their RPC layers go unused |
| serde formats (`bincode`, `postcard`, `rkyv`) | no schema to write; compact (`postcard` uses varints) | the wire format is whatever the Rust types are, so a refactor changes the protocol silently; an allocation per owned field; Rust only |
| MessagePack, CBOR | self-describing, easy to debug | field names or indices on the wire, larger and slower to decode, no schema checks |
| gRPC (HTTP/2 + protobuf) | tooling, deadlines, streaming | one HTTP/2 connection shares one TCP window and its own flow control, which D2's lanes and D4's priorities replace; a whole stack between acola and the socket |

  Verdict: the custom framing stays. What protobuf would add (a schema, checked evolution,
  readable docs) comes from the generated message table; what it costs (allocations, a tag per
  field, no zero-copy) is on the hot path. Third-party clients, if they ever matter, get
  `protocol.md` and the fuzzed reference decoder. Protobuf stays an option for the coordinator's
  API in cluster mode, which is control traffic only.
- The sender writes everything queued with one `writev` and never waits to fill a batch:
  latency comes before packet efficiency.
- Bulk frames are cut to `clamp(rate × min(4 ms, RTT / 4), 8 KiB, 256 KiB)`. On a WAN link at 6 MB/s and
  121 ms that is about 23 KiB, so a demand frame waits at most about 4 ms behind one at the sender; on 10 GbE with
  a 0.1 ms round trip, about 31 KiB (25 µs).

### D6. Compression

- Two codecs, negotiated in HELLO: zstd for slow links, and a Snappy-class fast codec for fast
  ones: LZ4 (`lz4_flex`, safe decoder), the winner of task 3.2's benchmark. No codec of our own:
  the gain is in deciding per frame, not in the codec.
- A frame is compressed only if that shortens its delivery. With ratio r, link rate B and codec
  speeds Cs (compress) and Ds (decompress): compress when 1/Cs + 1/Ds < (1 − 1/r) / B. With
  LZ4-like speeds (est. 0.7 GB/s and 3 GB/s, r ≈ 3 on source text) that means compressing on
  1 GbE and sending raw on 10 GbE.
- zstd keeps one stream per lane and direction, flushed at each frame. Its history (8 MiB window)
  picks up what source files share: licence headers, imports, boilerplate. The level (1, 3 or 6)
  comes from the same rule as the codec: the one with the shortest delivery,
  1/Cs + 1/Ds + 1/(r × B). With the starting values below that is level 6 below about 3.5 MB/s,
  3 up to about 35 MB/s, 1 up to about 90 MB/s, LZ4 up to about 250 MB/s and raw above.
- The fast codec compresses each frame on its own. LZ4's linked 64 KiB history is not used: it
  gains 15–30% of ratio at half the compression speed, and on links slow enough for that to pay
  zstd wins anyway.
- Task 3.2's benchmark [v] (`tests/checks/codecs`, 2026-12-04; C, Rust and JS/TS sources from
  public packages, 28, 115 and 37 MB, cut into 23 KiB frames, one thread, best of 3) on the
  many-core host:

| Codec | Ratio (C / Rust / JS) | Compress MB/s | Decompress MB/s |
|---|---|---|---|
| zstd −1, one stream flushed per frame | 4.5 / 6.3 / 4.5 | 270–345 | 885–1150 |
| zstd −3 | 6.0 / 6.9 / 5.1 | 210–270 | 820–1035 |
| zstd −6 | 6.7 / 8.1 / 5.8 | 86–109 | 925–1220 |
| LZ4 per frame (`lz4_flex` 0.14) | 2.4 / 3.2 / 2.4 | 430–550 | 2180–2300 |
| LZ4 with a linked 64 KiB history | 2.8 / 3.9 / 3.0 | 190–285 | 950–1085 |
| Snappy per frame (`snap` 1.1) | 2.5 / 3.35 / 2.6 | 470–590 | 1310–1515 |

  LZ4 and Snappy compress within 10% of each other at a ratio within 5%; LZ4 decompresses 1.5
  times faster, so its cost per byte (1/Cs + 1/Ds) is lower. Whole 256 KiB frames give the same
  order (zstd −3 6.35, LZ4 3.07, Snappy 3.15). On the Intel Mac client [v] (2026-12-04, load
  average 4 on 8 threads; the three sets together, 180 MB): zstd −1/−3/−6 r 5.5/6.3/7.3 at
  171/121/64 MB/s compressing and 494/572/779 MB/s decompressing; LZ4 r 2.9 at 356 and
  1525 MB/s; LZ4 linked r 3.5 at 142 and 1066 MB/s; Snappy r 3.0 at 390 and 956 MB/s. Snappy
  compresses 10% faster there but decompresses 1.6 times slower, so LZ4's cost per byte stays
  lower. The starting values in `acola-link` (`codec::Start`) are the
  many-core host's: LZ4 r 2.9, 470 and 2200 MB/s; zstd −1/−3/−6 r 5.4/6.3/7.2, 300/250/100 and
  about 1000 MB/s.
- A frame whose body does not compress is sent raw and bypasses the stream: known compressed
  formats, or a failed 4 KiB probe. The receiver feeds only compressed frames to its decoder, so
  both stream states stay in step.
- Cs, Ds and r are measured during the session: the sender times its own compression and tracks
  the ratio, and the receiver reports its decompression rate in ACK (D8). The rule follows the
  machines in use, with no fixed thresholds; task 3.2 picks the fast codec and the starting values
  from the corpus on modern clients, an older Intel Mac client and a many-core build host.
  Measured speeds count from frames of 4 KiB and more; zstd's measurement scales the starting
  values of all three levels. The ACK's one rate is the receiver's rate for the codec of the last
  compressed frame it read, and the sender books it to the codec of the last compressed frame the
  ACK covers.
- B is the pacing estimate (D8) once the path has been filled; before that, at least 1 GB/s on
  a round trip under 2 ms and 6 MB/s otherwise (D18's split). While making frames is what limits
  the sender (it stops with frames it could send), its probe phases (D8) send raw, so a rate
  measured only on compressed frames cannot keep it compressing on a link faster than the codec.
  While the rule says raw, every 64th frame goes through LZ4 so the estimates stay current.
- The simulator [v] (task 3.3's, 2026-12-04): source text pushed over 6 MB/s and 121 ms goes
  more than 10 to 1 compressed, and over 4 GB/s and 0.2 ms more than 30 to 1 raw.

### D7. Priority classes

Classes are strictly ordered. The control classes C0 and U0 are first in, first out: their
messages depend on the earlier ones. Within the others: shortest remaining first, then oldest
(aging), and round-robin across files, so one large file cannot starve the others. A job's score is its bytes
left minus twice the bytes its class sent for other files since its file last got a frame; the
lowest score goes, the oldest first on a tie. So a small file overtakes a large one being sent,
and a waiting large file gets its turn once its doubled wait outweighs the difference in size.
The agent's WDATA is cut at D5's bulk size in every class, as are data jobs (DATA pushed by
`acola bench-link`). The client's READ replies are whole DATA messages of at most a CHUNK each,
never cut; other messages are never cut either. Since change separate-flows (F5), a reply over
64 KiB whose session's outstanding data replies would take more than 50 ms at the path's rate
goes in class C2L, between C2 and C3: paced as bulk, and with `PACED_READS` cut into bulk frames
and sent on a bulk lane. A demand frame queued at any moment is the next
frame cut, so it waits behind at most the one bulk frame being written [v] (`acola-link` `sched`
tests, task 3.1, 2026-12-04).

- The DATA messages answering one READ leave in the order they were queued, as build output does
  (D21).
  - [v] Fixed 2026-12-06: the client queued each DATA message of a reply as its own job, so a
    whole file's short last piece, the one with eof, went before its 256 KiB pieces. The agent
    took the copy-up as complete at eof and dropped the pieces after it, and the zeros left in
    the staged copy went back over the local file when the build wrote it. A range READ answered
    tail first asked again for the chunks still on the way. Test: three DATA pieces of one READ
    and another request's short one leave in offset order (`acola` tests).
- Control messages leave in the order they were queued.
  - [v] Changed 2027-01-02: shortest first, a short APPLIED whose sequence passed a file went
    before the longer one that said the file was placed. The agent took a streamed file as refused:
    it left one the build had removed on the client, or set the build's last version aside. Found
    by fsstress in the overlay mode. With an older client, which still reorders them, an output that
    comes late ends a refusal, which leaves only the moment between the two.

Local → remote:

| Class | Frames | Why here |
|---|---|---|
| C0 control | RUN, SIGNAL, ACK, PING, PONG, CACHE_DELTA, INVAL, APPLIED, BYE | drives the other side's pacing and correctness; tiny |
| C1 demand metadata | DIR, ENTRY, ATTR, VALID, ERR replies | a process is blocked; metadata unblocks further lookups |
| C2 demand data | DATA replies | a process is blocked |
| C3 predicted metadata | pushed DIR, PLAN | cheapest bytes, highest hit value |
| C4 predicted data | pushed DATA within the horizon (D12) | |
| C5 speculative | pushes below the confidence threshold | only into idle bandwidth |

Remote → local:

| Class | Frames | Why here |
|---|---|---|
| U0 control | HELLO, ACK, PING, PONG, EXIT, BYE | |
| U1 demand | GETDIR, LOOKUP, GETATTR, READ, PROMOTE, VALIDATE, IO | a process is blocked, or the user watches its output (D21) |
| U2 hints | TOUCH, HAVE, DECLINE | steer pushes; worthless when late, harmless when lost |
| U3 journal | CREATE, MKDIR, SYMLINK, LINK, UNLINK, RMDIR, RENAME, SETATTR, CLOSE_WRITE | ordered, small |
| U4 result data | WDATA | drains when demand is idle, and at the end |

### D8. Pacing

- The receiver acknowledges bytes received per lane, every 16 KiB or 5 ms, at C0/U0. The sender
  keeps the minimum RTT (10 s window, from PING/PONG and ACK timing) and the delivery rate (maximum
  over the last 10 round trips).
- Bulk classes (C3–C5, U3–U4) may have at most 2 × BDP unacknowledged, at least 64 KiB. Control
  and demand may exceed that by 64 KiB. With no standing queue in ssh or TCP buffers, a demand
  frame takes about RTT/2 plus one bulk frame.
- Every 8 round trips the bulk window probes 1.25× and keeps it if the rate rises without the
  RTT rising (BBR-like). A probe lasts four bulk frames' time (D5: 16 ms on a WAN link) or one
  round trip if shorter, and is followed by as long at 0.75×, so its queue stays within one bulk
  frame; a full round trip at 1.25× would queue a quarter of a round trip, 30 ms on a WAN link.
- As implemented (`acola-link` `pace`, task 3.3): a start-up at 2× the measured rate until three
  round trips grow it by less than 25%, a drain at 0.5× down to one BDP, then cruising at 1×.
  Rate samples are BBR's: the bytes acknowledged since the frame was sent over the time since the
  ACK before it. Samples taken while the sender was idle or limited by making frames lower
  nothing. Cruising drops to 0.9× while the last RTT sample exceeds the minimum by more than a
  bulk frame's time and one ACK's spacing, so an estimate slightly above the path's rate leaves no
  standing queue. Bulk frames may go 200 µs before their paced time (a thread's wake-up). ACK
  frames do not count as in flight: the peer acknowledges them only along with other bytes, so on
  a side that mostly receives they would otherwise fill the window and hold back its requests.
- A WAN link at 6 MB/s and 121 ms: BDP ≈ 0.7 MB, so the bulk window is about 1.4 MB. Without pacing, the ssh channel
  window and TCP buffers can hold over 2 MB, about 0.35 s of queue ahead of each reply.
- The in-process link simulator [v] (`acola-link` `sim` tests, task 3.3, 2026-12-04: a 2 MiB
  send buffer, the path's rate and delay, 100 µs steps): with saturating pushes over 6 MB/s and
  121 ms, demand round trips stay within 125.8 ms, under RTT + 2 bulk frames (129 ms), and the
  pushes get 99.7% of the rate; the same with saturating result data the other way; on 1 GbE at
  1 ms, within 1.47 ms (bound 1.53 ms) at over 98%; with 1% of segments lost (each one round trip
  late, holding everything behind it) every byte still arrives in order.
- `acola bench-link HOST` [v] (task 3.5, 2026-12-04, client VM to builder VM, netem 50 ms each
  way at 48 Mbit/s with its default 1000-packet buffer; 30 s phases, a GETATTR every 100 ms, the
  first 3 s not counted): idle round trips 100.2 ms p50, 100.3 ms p95; with saturating pushes
  p50 103.0 ms, p95 105.4 ms, max 107.3 ms at 5.71 MB/s; with saturating uploads p50 103.0 ms,
  p95 111.0 ms, max 211 ms at 5.70 MB/s; ssh alone moved 5.73 MB/s each way. Every
  tree-transport verdict passes. The lane's own CPU per GB over both directions, AES-128-GCM:
  ssh 1.99 s and sshd 2.58 s, small frames and ACKs included.
- Over the real WAN path from the Intel Mac client to the many-core host (111 ms idle, ssh alone
  8.3 MB/s down and 4.0 MB/s up) the same run fails [v] (2026-12-04): p50 205 ms and p95 280 ms
  under pushes at 8.8 MB/s, p95 497 ms under uploads at 3.5 MB/s. A queue of about one BDP stands
  below the lane, the most the 2 × BDP window allows, so the rate estimate there runs above what
  the path delivers and 0.9× while queued does not drain it. Why the estimate overshoots on that
  path (ACK compression, a shared or varying bottleneck) is not known [?].
- The rate target stays just under the measured bottleneck rate. The 2-CPU host's path dropped packets
  when pushed (2.9% resent [v]), and in one TCP stream each loss stalls everything behind it for
  a round trip.

### D9. Requests in parallel builds

- On the remote, a miss enters an in-flight table keyed by object, and later waiters attach to
  it: 64 compilers opening one header cause one request. FUSE replies are deferred, so no daemon
  thread blocks on the network.
- All misses pending at one moment leave in one frame; nothing waits to form a batch.
- Locally, a pool of I/O threads (2 × cores) serves requests in parallel, and replies enter the
  scheduler as they complete.
- A listing or read is retried (3 times, then EAGAIN) while the object's version changes under
  it, so every DIR and DATA carries the version its content was read at. READ is answered at the
  file's current version, which differs from the one asked for when the file changed: the remote
  compares them. GETDIR's cached version does not save a listing yet; D11 adds that.
- READ is read and sent one CHUNK piece at a time, each piece at the version it was read at. A
  range's pieces may carry different versions: the remote stores each chunk at its own. A whole
  READ is one version: when the file gets a new version after its first piece, the reply starts
  again at offset 0 at the new version, at most 3 times, then fails with EAGAIN (D13's copy-up
  keeps the pieces from the last offset 0). A new size at the same version, a change within one
  tick of the ctime, fails with EAGAIN at once: the remote tells a restart only by its new
  version. After 4 pieces a whole READ waits while 4 MiB of DATA replies are queued ahead of
  the link (C2 and C2L, on every lane, since change separate-flows), so whole READs hold up to those 4 MiB plus about 1 MiB each, not their files. At
  most half the pool's threads wait at once, so LOOKUP and GETATTR always find a free one; a
  whole READ past that sends on without waiting, as all of them did before.
  Ranges never wait: they are as long as the remote's readahead (8 MiB at most), and a thread
  held by one would keep LOOKUP and GETATTR waiting behind it. Their replies are bounded only by
  the size the remote asks for, with no bound across requests.
  - [v] Fixed 2026-12-06: a READ was read whole into memory before its first piece left, so a
    copy-up of a large file held all of it on the client, and one of several GiB could exhaust
    its memory. Test: a whole READ of 7 pieces waits for room before each piece after the
    fourth, and one of 1 MiB or a range does not; a file rewritten after the first piece of a
    whole READ is sent again from offset 0 at its new version, one rewritten after every piece
    fails with EAGAIN, and a range cut below where it is ends with an empty piece at eof; the
    choice between sending, restarting and failing is unit-tested for its three outcomes,
    since a test cannot set a file's ctime to change its size at the same version
    (`acola-local` tests).
- For an item announced in a PLAN (D12), the remote sends PROMOTE instead of a request, and the
  local side moves the item to C1/C2: it is sent once.

### D10. Remote filesystem

- Validated entries and attributes get kernel timeouts of an hour, renewed while the session runs;
  local changes are to invalidate them with FUSE notify inval entry/inode. The kernel side works
  (task 1.2) [v]; acola sends them from task 6.3 (M2) [?], and until then a file changed locally
  during a session keeps the attributes it was listed with on the build host until its content is
  read (below). Missing names in a complete listing are answered as negative entries (node id 0)
  with the same timeout; the kernel caches them, and a plain ENOENT is not cached [v].
- Size and content are of one version. DATA at another version than the attributes known, or
  with another end, makes the agent ask for the attributes (GETATTR); reads of the file wait for
  them. If size or mtime differ, the kernel drops the file's attributes and pages. A program may
  have taken the old size just before, or the kernel old pages: if the size changed, or some of
  the old content was read, its reads fail with EIO until 1 s after the kernel dropped them, and
  acola says so. An unread file edited at the same size is read at once. A copy-up of an edited
  file, for a build that writes it, only has the kernel drop them. An edit of a file whose content
  the build host holds, or that was listed empty, stays unseen until 6.3.
  - Rejected: only correcting the kernel's size (a zero-length notify store raises it). A program
    that reads up to the size `fstat` gave, as C compilers and Node.js do, still gets a cut file.
  - [v] Fixed 2026-12-27: a file that grew after it was listed was read cut at its old size once;
    the same content then read whole, as the kernel asks for the attributes again after a read.
    Test: a grown small and large file, a shrunk one, one edited at the same size, a partly read
    one, a `chmod` (`acola-remote` tests); a Linux and a macOS build host in both modes, where
    macOS's kernel had read a shrunk file with zeros after its end.
- A session that waited for another build of the tree drops the listings it got before the wait
  and asks for all of them again at once: the user may have edited, added or removed files
  meanwhile. Contents pushed before stay, by version. These GETDIRs are marked (`afresh`), and
  the client takes what they show as what the build saw: the build may rewrite an edited file.
  A GETDIR sent later is not marked, as the build may have seen the files under other names: a
  file edited and moved during the wait into a directory not listed before is still refused.
  - [v] Fixed 2026-12-27: such a session showed the tree as it was when it started. Test: a file
    grown and one added and removed during the wait (`acola-remote` tests); a Linux and a macOS
    build host.
- `open` never goes over the network: acola answers it locally, or the kernel does not send it
  (`NO_OPEN_SUPPORT`, below). FLUSH is answered ENOSYS, so the kernel sends it once per
  session (fuse-dispatch F4); dirty pages are still written back at close. FOPEN_KEEP_CACHE
  keeps the page cache across opens; `readdir` is served from the listing and cached by the
  kernel (FOPEN_CACHE_DIR): a 1000-name listing is 41 READDIRPLUS, the `stat`s after it need no
  lookup, and a second listing sends no request, both with open replies and without them
  (`NO_OPEN_SUPPORT`, `NO_OPENDIR_SUPPORT`) [v].
- Content lives in a RAM store, by default min(25% of RAM, 4 GiB), with LRU eviction; pushed
  content nobody used is evicted first. Pushed data for an inode the kernel already knows may go
  straight into the page cache (FUSE notify store): pushed pages are read with no READ [v].
- FUSE init requests the performance options the kernel offers and runs without the rest: an
  option the kernel (or macFUSE, FreeBSD's `fusefs`, `fuser`) lacks is skipped, listed once in
  `acola --explain` and in `--stats`, and never fails the mount. The list lives in the code.
  Performance options: async reads and direct I/O, parallel dirops, READDIRPLUS always, cached
  symlinks, `MAX_PAGES` and the largest `max_write`, `max_readahead` and `max_background`.
- Both hosts offer every option here and in D13 and D28 but passthrough and FUSE over io_uring
  (the 2-CPU host: kernel 6.8, FUSE 7.39; the many-core host: 5.14, FUSE 7.37); `fuser` accepts
  all the others, and the mount and every check succeed with them on and those two skipped [v].
  Of the options outside these lists, the 2-CPU host also offers `DIRECT_IO_ALLOW_MMAP`, now
  asked for (below), and `HAS_INODE_DAX`; neither offers `HAS_RESEND`, `ALLOW_IDMAP` or
  `REQUEST_TIMEOUT` [v].
- READDIRPLUS always, not `READDIRPLUS_AUTO`: with AUTO the kernel went back to READDIR after the
  first batch when no lookups followed, and 975 of 1000 later `stat`s went upstream [v].
- Attributes: the link count is the client's, changed by the build's links, unlinks and
  subdirectories, 0 for an open file without names; links, unlinks and renames change the
  ctime; an atime the build sets is kept, else it is the mtime. A name over 255 bytes (statfs's
  `namelen`) fails with ENAMETOOLONG, since the client could not make it.
  - [v] Fixed 2026-12-05: the link count was the number of names the remote had seen, at least
    1; ctime ignored links, unlinks and renames; atime was the mtime; long names were accepted and
    failed to apply (exit 70). Test: link counts of a file with names unseen, an unlinked open
    file and nested directories; ENAMETOOLONG for each operation; ctime after link, unlink and
    rename; a set atime is kept (`acola-remote` tests).
- A directory handle lists the names as they were at its open, but READDIRPLUS looks each name
  up when the page is read: its object and attributes now, and nothing for a name gone since.
  - [v] Fixed 2026-12-05: READDIRPLUS gave the attributes of the open. Under a parallel build,
    a listing opened while `as` wrote an object carried its older, smaller size; the kernel took
    it (the reply came after the write) and cut its cached pages, so `ar` and `ld` read objects
    without their section headers ("corrupt string table index"). Through acola over the LAN, 4
    of 6 git builds failed so; after the fix 8 of 8 passed. Test: a listing opened before a
    write, an unlink and a rename gives the entries after them (`acola-remote` tests).
- `MAX_PAGES` reaches the kernel's limit of 256 pages, so 1 MiB is the largest useful `max_write`
  (`fuser` sizes `max_pages` from it): an 8 MiB O_DIRECT read comes as 1 MiB READs [v]. Both
  hosts cap `max_readahead` at 128 KiB, so buffered reads come as 128 KiB READs, 256 KiB after
  `POSIX_FADV_SEQUENTIAL`; more needs the mount's `read_ahead_kb`, which needs root [v].
- Options that change behaviour are decided where that behaviour is, each with its fallback:
  - `NO_OPEN_SUPPORT` and `NO_OPENDIR_SUPPORT` only while passthrough is off, since passthrough's
    backing file and `FOPEN_KEEP_CACHE` travel in the open reply. Without open replies the
    kernel still keeps the page cache across opens: one OPEN and one OPENDIR answered ENOSYS
    were the only ones, and the inval-inode and notify-store checks passed [v].
  - `EXPLICIT_INVAL_DATA`, not `AUTO_INVAL_DATA` (a GETATTR per open): acola is to invalidate
    the kernel's caches itself with the notify messages above, from task 6.3 (M2) [?]; until
    then the page cache of a file changed locally keeps what it held.
  - `DIRECT_IO_ALLOW_MMAP` where offered (6.6 on), for the direct-I/O append handles of D13: a
    shared `mmap` of one fails with ENODEV without it.
  - Writeback cache: D13. Passthrough, `splice` and FUSE over io_uring: D28.
- Replies can be deferred: with one dispatch thread, a lookup answered from another thread 300 ms
  later did not hold up a lookup in the same directory meanwhile (under 0.4 ms, with parallel
  dirops) [v].
- One dispatch thread at first, `fuser`'s `Config::n_threads` and cloned descriptors
  (`FUSE_DEV_IOC_CLONE`, D14) when a build saturates it (tasks 9.1, 9.9). Trivial GETATTRs
  (`fstat` with attribute timeout 0) from N client threads, all options on, as an upper bound for
  real requests [v]: the 2-CPU host 42k/s (N = 1), 71k/s (2), 171k/s (4, the thread at 87% of a core);
  the many-core host 216k/s (1), 420k/s (2), then 290k–330k/s up to N = 64 with the thread at
  100%, saturated, where 8 event loops on cloned descriptors reach 0.78M/s (N = 16–32).
- On the corpus one thread was enough (tasks 9.9, 9.1; fuse-dispatch F2) [v]: Linux `defconfig`
  at `-j32` on the many-core host, 115k requests/s with the agent at 43% of a CPU; more queues
  made it slower (117.6 s with 1, 116.7 s with 2, 120.2 s with 8, 124.0 s with 32), as their
  handlers wait on the agent's one state lock. The default stays one queue. The build host is one
  NUMA node, so placement across nodes was not measurable. The 2-CPU baseline (task 9.1, a
  2-vCPU VM, unpinned, kernel 7.0): curl's `make -j2` warm sent 149k requests in 76–81 s, about
  1.9k/s, with the agent under 1 s of CPU; 76.9, 78.3 and 81.4 s with one queue, 78.4, 76.2 and
  76.9 s with two, within the runs' spread.
- `fuser`'s unmount through `fusermount3` reported EBUSY in 1 of 10 runs on the 2-CPU host although the
  mount was gone: the connection outlived its wait [v]. The agent's cleanup treats that as done.
- The facts marked [v] in this section are from task 1.2, 2026-12-04: `tests/checks/fuse`, a
  `fuser` 0.19 file system without libfuse that requests these options, on the 2-CPU host and on
  the many-core host, inside the agent script's namespaces (`unshare --user --map-root-user
  --mount --pid`, where `fuser` mounts with mount(2)) and outside them (where it falls back to
  `fusermount3`), with these options and with `NO_OPEN_SUPPORT` and `NO_OPENDIR_SUPPORT` off; all
  checks pass in every run.
- The build's writes go to staging (D13) and are read back from there; listings show the
  session's changes over the local listing.
- `acola-remote` (tasks 5.2, 5.3): entries and attributes have a 1-hour timeout; a negative entry
  is node id 0 with that entry timeout and attribute timeout 0. `FUSE_ATOMIC_O_TRUNC` too: without
  it the kernel opened a file for rewrite without O_TRUNC and truncated it after, so the agent
  fetched the old content first (3 MB for a 140 KB `cp` onto it) [v]. With it the kernel sends
  no SETATTR after such an open, so the open itself empties the staged file [v]. Content is fetched whole up
  to 256 KiB, else in 256 KiB chunks with a readahead window from 1 to 32 chunks that doubles on
  sequential reads. Inodes are never forgotten within a session.
- [v] (`acola-remote` unit tests with a fake upstream, 2026-12-04): 50 lookups (40 missing) in a
  new directory send one GETDIR; 64 concurrent opens and reads of one file send one READ;
  sequential reads double the readahead window; a failed listing answers its waiters and is asked
  again.
- [v] (the Intel Mac client to the many-core host over the internet, about 115 ms RTT,
  2026-12-04): 50 lookups in an uncached directory send one directory request; a 10 KiB header
  read twice, one READ; a relative symlink in the tree and an absolute one resolve, a 0755 script
  runs; a marker string the build read is in no file under `~/.acola` outside output
  directories after the session.
- [v] An 8 MiB read at ≥ 80% of the link rate (task 5.3), on a scratch build VM with the client
  and the agent joined by ssh over loopback, netem on port 22 (50 ms each way, 48 Mbit/s),
  2026-12-05: the build's first read of an 8 MiB file took 1.73–1.94 s in 8 sessions, a re-read
  6 ms. A bulk ssh transfer gets 5.4 MB/s on that link (24 MiB more took 4.7 s; 8 MiB through
  `ssh HOST 'cat >/dev/null'` took 3.85 s with 1.9 s of ssh setup), so the read reaches 80–90% of
  it, and 72–81% of netem's nominal 6.0 MB/s.
- Over the internet link above it took 9.9–28.5 s, against 3.4–5.5 s for
  `ssh HOST 'cat >/dev/null'` of the same file, with RTT samples up to 1.1 s; `acola bench-link`
  misses its own rate gate on that link as well (0.37 against ssh's 0.75 MB/s).

### D11. Remote metadata cache

- Per tree, under `~/.acola/cache/<tree-id>/` on the build host: listings and attributes, never
  content. Records are encrypted with AES-128-GCM, or ChaCha20-Poly1305 on a host without AES
  instructions (D20), with a random nonce per record and a per-tree key that only the local side
  stores and sends in HELLO. The cache header names the cipher. A lost key means the cache is
  discarded.
- Token: the position in the local change journal (D22) up to which the cache is valid; on macOS
  the volume's FSEvents UUID (`FSEventsCopyUUIDForDevice`) and an event id. The local side
  remembers, per host and tree, the token the remote last confirmed.
- Start, with no extra round trip: the local side reads the journal from the confirmed token to
  now and turns each record into invalidations: the path loses its attributes and data, and its
  parent loses its listing. FSEvents history is coalesced, one record per path with the union of
  its flags, in no particular order, and a rename gives two unpaired records, so the local side
  `lstat`s each path for its current state. It sends the result as CACHE_DELTA as soon as the read
  ends; the remote checks that its token matches and applies the delta before serving any cached
  entry, and until then answers from the local side as without a cache.
- History gives no sign of a gap [v]: from an event id older than what it holds (id 1, or an id
  from before a reset), FSEvents returns the history it has with no `MustScanSubDirs` or other
  flag. Hence:
  - A changed volume UUID drops the cache: a reset of the volume's history gives a new UUID [v].
  - Coverage marker: before a token is taken (at the end of a session), the local side creates a new
    file in its data directory and flushes the stream; the token's event id comes after it. The
    start reads history for the tree's root and the marker's directory from just before the marker's
    id; a delta counts only if that read returns the marker's record. Otherwise the cache is checked
    with VALIDATE. This also covers history that fseventsd ages out while the UUID stays, assuming
    it drops the oldest history first [?] task 6.2.
  - The journal is used only for trees on the startup disk's volumes, where the data directory
    (and its marker) lives, and which are mounted and logged whenever the system runs. A volume
    mounted with `nobrowse` is not logged at all [v], and changes made then, or on another
    machine, are missing from the history afterwards with the same UUID. Trees on other volumes
    use VALIDATE.
- Measured [v] (`tests/checks/fsevents/macos` on an APFS disk image, 2026-12-04): the history of
  the tree's root with `kFSEventStreamCreateFlagFileEvents` from an event id gives that subtree's
  file-level events and then `HistoryDone`, in 0.1 s for a few events and 1.8 s for 100,000. A
  start id far back costs more: 13–14 s from ids 2 and 1000. Purging needs root, so the reset was
  made by removing the image's `.fseventsd`.
- Token mismatch (the remote cache is older, newer or gone): the remote says so in HELLO. The local
  side answers with a delta from the remote's token if it still has that token's marker and the
  history returns it (it keeps the markers of the last 3 tokens per host and tree); otherwise the
  remote drops its cache.
- After invalidation, the new listings of changed directories and the content of changed files are
  pushed first: an incremental build reads exactly those (D12, source 1).
- During the session, the live watcher (D22) turns local edits into INVAL (C0); the remote updates
  its cache and the kernel's.
- At the end, the local side creates the new token's marker, takes the token and sends it; the
  remote writes what it learned in the background, commits it with that token, and confirms in
  EXIT; only then does the local side record the token. After a crash the old token stays, and the
  next start sends a longer delta.
- Where the local side has no usable journal (Linux; a volume other than the startup disk's; a
  missing marker), cached entries start as suspect and are checked in bulk: the remote sends
  (NodeRef, version) pairs in trace order (VALIDATE, batches of 4096), the local side `lstat`s them
  and returns the changed ones. That costs one round trip per batch, pipelined.
- Size caps: 64 MiB per tree and 512 MiB in total, LRU by tree. With concurrent sessions of one
  tree the first holds the write lock and the others use the cache read-only.
- Rejected: a plain-text cache (the tree's names and sizes at rest on the build host); a RAM-only
  daemon (lost on every restart, and a daemon to manage).

### D12. Predictive push

Pushes never delay the start. They fill bandwidth the build does not use, within a horizon.

Sources, highest confidence first:

1. Files and directories changed since the last session (from CACHE_DELTA).
2. Trace replay. A trace is a previous session's first-touch sequence: paths, times relative to
   the start, and fan-in (how many processes touched each). Traces live on the local side
   (`~/Library/Caches/acola/<tree-id>/`); the last 3 are merged. Key: argv plus the working
   directory, falling back to the tree's latest trace.
3. References in content the local side is about to send:
   - C/C++ `#include`, resolved with the search order seen in the remote's misses;
   - Rust `mod`, Java/Kotlin imports, Go imports within the module, TS/JS relative imports;
   - build manifests: Cargo workspace members, Maven modules, package.json workspaces, CMake
     `add_subdirectory`.
4. Structure. On first use of a directory, its subdirectories' listings: breadth-first,
   source-like names first, `.git` internals last. On first read of a file, the small files of the
   same directory with the same extension.
5. Metadata breadth: from RUN, background threads on the local side walk the tree breadth-first
   and push every listing not yet sent, in C3 after the other C3 items, so a first build gets it
   too. It never pushes content and is not subject to the waste cap. The archived change
   `2026-12-06-metadata-breadth` holds its design, settings and gate; its requirements are in the main
   `predictive-push` spec.
6. Pattern push: the walk of source 5 also pushes the contents of files that match `push_files`
   in `.acola` (build-description files such as `**/Kconfig*`), as DATA in C4 after their
   listing, up to 256 KiB a file, as long as the agent's store keeps them. The
   archived change `2026-12-06-file-push` holds its design, settings and gate; change
   `push-uncapped` removed its cap of 64 MiB a session; change `store-size` lets pushes fill the
   whole store and makes its size a host setting. The requirements are in the main
   `predictive-push` spec.

Scheduling:

- TOUCH hints (U2) map to trace items. Trace time τ is the 80th percentile of the trace times of
  the last 64 matched touches.
- Items with trace time ≤ τ + H are pushed, H = max(3 × RTT, time to send the announced backlog).
  H grows while the link is idle and the remote content store has room.
- Within the horizon: metadata before content, higher fan-in first, smaller first.
- PLAN announces items (ids only) at least one round trip before their data. The remote answers
  HAVE (already valid in its cache or store: skipped), PROMOTE (needed now) or DECLINE (unwanted).
- Waste control: each source's precision (used after push / pushed) is tracked per session. A
  source under 50% drops to C5, and C5 stops when waste exceeds 30% of delivered bytes. Many misses
  outside the trace lower the trace's confidence, and structure takes over.

### D13. Results

- The remote completes writes locally. Data goes to a per-session staging directory on the build
  host's disk (`~/.acola/work/<id>/staging`, treated like output directories), so write and
  close never wait on the network.
- The overlay mode, on by default on Linux (change overlay-mode V1), replaces staging, the journal and uploads
  during the build: the FUSE mount is read-only under an overlay whose upper layer is on the
  host's disk, and the upper layer's entries come back after the build ends (its V3, V5, V13).
  The client applies them durably and confirms them with BYE; results a build could not send
  come back at the next build's start (V6, V7).
- The journal (U3) carries namespace operations in order, with objects as NodeRefs or remote ids.
  CLOSE_WRITE references staged content.
- Upload (U4) starts 100 ms after the last close of a file, if the link has room. An unlink, or a
  rename over the file, before the upload cancels it; a rewrite restarts it. A file of 1 MiB or more
  is announced by its BLAKE3 hash, and the local side skips the upload when the target already has
  that content.
- The upload thread tops U4 up to at least 2 MiB of WDATA, in pieces of 1 MiB (so up to about
  3 MiB), and again as soon as less than 1 MiB is left, woken by the lane's writer as it cuts
  frames; it looks for files due every 10 ms.
  - [v] Fixed 2026-12-06: the upload thread refilled U4 only every 10 ms, so a link faster than
    2 MiB per 10 ms (about 200 MB/s) drained the queue and sat idle for the rest of each tick.
    Test: the upload step says when it stopped at a full class with pieces left (`acola-remote`
    tests); a wait for a class to drain returns once the writer has cut its frames, and times
    out while nobody reads (`acola-link` tests).
- Local apply: content goes into a temporary name in the target directory, mode and mtime are set,
  then it is renamed into place, so a file is either complete or absent. Journal operations apply
  in order; an operation waits for the content it references.
- Times pass through unchanged in both directions. acola measures the clock offset with
  PING/PONG and warns above 1 s. Rejected: shifting times by the offset. The measured offset jitters
  between sessions, so source mtimes would change, and tools that compare times for equality (git's
  index) would see every file as modified.
- Exit: the build exits, the remote flushes its output (D21), the journal and uploads, then sends
  EXIT (code, statistics, cache token). The local side applies everything and sends BYE, and acola exits with
  the build's code.
  - A result that cannot be applied makes acola exit 70 with the list, even if the build succeeded
    (for example two names that differ only in case, on a case-insensitive Mac). Output that
    cannot be written does the same (D21).
  - A lost connection exits 255; files already applied are whole.
  - A build ended by signal N exits 128 + N, or 255 for a signal of 127 or more. A code in EXIT
    outside 0–255, or neither a code nor a signal, exits 255.
    - [v] Fixed 2026-12-06: the code in EXIT was truncated to 8 bits, so a code of 256 from a
      broken agent made acola exit 0. Test: codes and signals in and out of range, with and
      without failures (`acola` tests).
- With `-R`, writes fail with EROFS on the remote and nothing goes upstream. The client does not
  rely on the agent for this: a journal operation or WDATA in a read-only session is a protocol
  error that ends the session as lost (exit 255), with nothing applied.
  - [v] Fixed 2026-12-06: the client applied whatever results the agent sent in a `-R` session,
    so a faulty or modified agent could change the tree the user had asked to keep read-only;
    now refused also when the result arrives after EXIT.
    Test: CREATE, CLOSE_WRITE and WDATA in a read-only session, before EXIT and after it, end it
    with 255 and leave no file (`acola` tests).
- Applier (`acola-local`): journal operations apply in sequence order from 1. A file does not
  hold up the journal while its content arrives: the applier keeps its names, mode and times as
  later operations change them, writes WDATA to `.acola-<content id>-<random>.tmp` in the target
  directory (in the root while the CLOSE_WRITE naming it has not arrived; it moves along when the
  file is renamed to another directory, so an RMDIR of the old one succeeds), and renames it into
  place when the last byte is there: with `RENAME_NOREPLACE` (`RENAME_EXCL` on macOS) for a new
  name, over the old file when the build rewrote one. Its other names are linked then; a name the
  build renamed over a file here replaces that file (linked to a temporary name, renamed over it).
  An unlink or a rename over the file before then drops it, and later WDATA for it is ignored. A
  directory given a mode without the owner's read, write or search permission (MKDIR or SETATTR)
  keeps all three until the applier finishes, then gets its mode, deepest directory first;
  temporary files are removed before that. APPLIED's sequence is the last operation applied with no
  earlier file still waiting for content. Listings and lookups leave the temporary files out. An
  upload that fails, and a file still waiting at the end, fail with the CLOSE_WRITE (or the CREATE)
  that made them wait. A rewritten file with one name is a new object. One with other hard links on
  disk, names the journal may never have seen, is written in place once all its content is there,
  so every name gets it; read-only, it is made writable for the write. A local error part way
  through leaves it partial. It goes when its last name does.
  - [v] Fixed 2026-12-05: a rewrite of a hard-linked file took one name of the object, the one
    last linked, and renamed the content over it alone, so the name written kept the old content
    and removing the other name lost the new one, with exit 0. Pre-existing links were split.
    Test: a rewrite reaches the name written after `ln a b; … ; rm b`, and every name of a
    read-only file with three names in two directories (`acola-local` tests).
  - [v] Fixed 2026-12-05: a file on disk that the build rewrote is placed as a new file, but the
    remote keeps the old file id for it, so its next CLOSE_WRITE or SETATTR failed with ESTALE
    (exit 70): Maven's `dependencies.lst` and copied resources in a second build, and Gradle's
    `buildLogic.lock`, 8 times, over the WAN. The applier now finds the new file by the old id.
    Test: a file rewritten, placed, then rewritten and changed again (`acola-local` tests); a lock
    file rewritten 8 times from the Mac in three sessions to the development host applies.
  - [v] Fixed 2026-12-05: a result that could not be applied could be listed as `?<id>` or
    `unknown object <id>`, not by path. A file gone from disk is named by its last known name,
    and an operation on a file the build removed before its content arrived has nothing to do.
    Test: SETATTR on a file deleted outside acola names its path; a chmod through the descriptor
    of a removed file is not a failure (`acola-local` tests).
  - [v] Fixed 2026-12-06: RENAME passed flag bits this protocol does not define, from a newer
    agent, to `renameat2`, where RENAME_WHITEOUT gives EPERM and others may act; macOS refused
    them with EINVAL. The applier now refuses any undefined bit with EINVAL on both systems.
    Tests of the applier's error paths, with Linux errno values on both systems: RENAME_NOREPLACE
    onto a file here, for a file still uploading and one on disk (EEXIST); RENAME_EXCHANGE with a
    file still uploading (EOPNOTSUPP) and of two files on disk; a new file whose name was taken
    here (EEXIST, no temporary file left); SETATTR of a size on a directory (EISDIR, mode not
    applied) and of a time on a file replaced here (ESTALE); RMDIR of a directory filled here
    (ENOTEMPTY), UNLINK of a name now a directory (EISDIR; EPERM on macOS) and RMDIR of a name
    now a file (ENOTDIR) (`acola-local` tests).
  - [v] Fixed 2026-12-06: a rewrite in place that found another file at the name when it opened
    it, one saved there by the user, failed with ESTALE but set that file's mode to the mode of
    the file it replaced; for a read-only file, it first made the user's file writable by name.
    Now a read-only object is opened for reading, checked to be the object, and made writable
    through that descriptor; on any failure it gets its mode back through a descriptor of it.
    The opened file is checked once more, and a file found in its place keeps its mode. A file
    its owner cannot read is still made writable by name after a check, so a short window
    remains there. Tests: both names of a hard-linked file saved over just before it is opened,
    and just after it was made writable, writable and read-only; a file with mode 000 rewritten
    in place. Saving both names over before the rewrite arrived is a guard; it passed before
    the fix (`acola-local` tests).
  - [v] Fixed 2026-12-06: a hard link of a file still waiting for content, renamed over a file
    here (`ln a b; mv b c`), was linked with no replace, so it failed with EEXIST (exit 70) and c
    kept its old content; then `rm c` left the old c, as only the first name was known to hold
    a file on disk. The applier now keeps every such name. Test: `ln a b; mv b c` over c, also
    after `rm a`, and `ln a b; mv b c; rm c` (`acola-local` tests).
  - [v] Fixed 2026-12-06: a directory's mode applied at once, so `mkdir d; echo > d/f;
    chmod 555 d`, with f's content arriving after the chmod, failed with EACCES creating the
    upload in d (exit 70), and so did every file of a `mkdir -m 555` directory. Test: both, in a
    new directory and one here, a directory without search permission above a read-only one, a
    0000 directory with a file, a held mode replaced by a later one, and an applier that panics
    (`acola-local` tests).
  - [v] Fixed 2026-12-05: on macOS, `fchmodat` with setgid fails with EPERM where the file's
    group is not one of the user's, while `fchmod` drops the bit; both now drop it, as Linux does.
    Test: with `--keep-setid`, a new file's 2755 and an existing file's 6555 give 0755 and 4555
    under /private/tmp (`acola-local` tests).
  - Setuid and setgid are dropped from every mode the applier sets: a new file's, a chmod's, and
    a file's whose content the build replaces (placed as a new file or rewritten in place) or
    truncates, whose own bits go with its old content, as the kernel drops them on a write. They
    go before the build's content is written into a file in place, as root's writes keep them.
    A file whose content stays (a chmod without a size, or a rewrite with the same content) keeps
    the bits it already has, if the build keeps them. Setgid stays on a directory, where it only
    gives new files the directory's group. `--keep-setid` applies the build's bits; it is a
    client option only, never `.acola`, which the build can write for the next run.
    - [v] Fixed 2026-12-06: the applier set the build's setuid and setgid bits, so a build host
      could leave a program here that runs as the user's group, or keeps setuid on a file whose
      content it replaced. Test: a new file's 4755, a chmod to 6711, a replaced and a
      hard-linked 4755 file rewritten, a kept file the build made setuid, and a 4755 file
      truncated by SETATTR, with a mode or without, give 0755 or 0711; a 4644 file's chmod to
      4755 keeps the bit; `keep_setid` keeps them all; MKDIR with 6755 gives 2755
      (`acola-local` tests).
- The client applies on a thread of its own, taking journal operations and WDATA in the order
  they arrived (so operations keep their sequence), from a queue of at most 64 MiB of content
  and operations; a full queue makes the lane's reader wait, holding no lock, and the build's
  requests behind it wait too. EXIT is read after every result before it, and the client
  applies all of them before it sends BYE. If the thread panics the queue is dropped, so the
  reader does not wait forever.
  - [v] Fixed 2026-12-06: the lane's reader applied each result itself under the session's
    lock, so hashing a large output to see whether the client already had it, or rewriting a
    hard-linked file in place, held up every request of the build and its output behind it.
    Test: a READ sent after a hashed CLOSE_WRITE is answered while the applier is held on it
    (`acola` tests).
- A case collision is found when a create or rename meets EEXIST, or a rename's target exists:
  another entry of the directory with the same file id under another name. Only a volume that
  ignores case is checked (`_PC_CASE_SENSITIVE` on macOS); Linux file systems are taken to be
  case-sensitive; a case-folding directory there [?] task 10.2. Both paths are
  reported, and objects whose creation failed are skipped without further errors.
- [v] (`acola-local` tests, 2026-12-04, case-insensitive APFS and a case-sensitive APFS volume
  from a disk image on the Intel Mac client, XFS and tmpfs on the many-core host): an output
  appears only with all its content, mode and mtime; write-then-rename applies once; a file
  removed before its upload is never written; on case-insensitive APFS `Out.txt` and `out.txt`
  give one failure naming both, and a rename onto a case twin is refused, while the
  case-sensitive volume applies both; an applier dropped mid-upload leaves no file.
- Remote side (task 5.4): the build's writes go to files in the session's directory
  `~/.acola/work/<tree id>/staging/<session>/` (0700; files 0600, made with `O_EXCL`, opened with
  `O_NOFOLLOW`); the first write to a file the build did not create copies it there, one listed
  as empty too unless the open truncates it, since it may have content by now. A write through a
  handle opened with `O_APPEND` goes to the end of the staged file. The kernel appends at the
  size it has, and would cache the bytes there. The agent does not always know that size (the
  kernel drops an attribute reply that races a write), so it errs towards direct I/O: an
  `O_APPEND` open gets it once the file's size has moved (a copy-up, a newer listing, a read at
  the end of a newer version) until a truncation's reply, which the kernel always takes, gives
  the kernel the size again. Every other handle keeps the page cache. In that case only, a
  shared `mmap` of the handle fails with ENODEV where the kernel lacks `DIRECT_IO_ALLOW_MMAP`
  (before 6.6), and before 6.6 a reader that cached the file's last page can go on reading it
  stale. Only a direct I/O handle appends at the end of the staged file; every other handle
  writes at the kernel's offset. Not covered: `O_APPEND` set later with `fcntl`, `pwritev2`
  with `RWF_APPEND` on a handle without it, `pwritev2` with `RWF_NOAPPEND` on a direct I/O
  append handle, which still writes at the end, and the file offset after an append on such a
  handle, which follows the kernel's size, not the file's end. A DATA reply to a chunk READ can come after a
  copy-up of the file, as the client answers READs on several threads: it changes neither the
  size nor the version of a file staged or being copied up. At most 256 staged files stay
  open; the others reopen by name.
  A file goes when the build unlinks it, and the directory when the session ends. The session
  holds a `flock` on `<session>.lock` beside it, and a new session of the tree removes every
  directory whose lock is free, so a killed session's files go with the next one or with the
  tree's expiry (D24). A file is journaled
  100 ms after its last close: CLOSE_WRITE leaves then, not at the close, so write-then-rename
  journals CREATE, RENAME, CLOSE_WRITE and then SETATTR with the build's mtime, and sends the
  content once. The client puts the file in place with that SETATTR, not before: killed in
  between, it would leave a file that looks changed locally. A write during the file's upload goes to a copy. That copy, and a copy-up whose
  chunks are all in the content store, are made on the agent's copy thread outside the file
  system's lock; an open or truncate that needs one waits for it. A copy is complete when the
  bytes received add up to the size the piece with eof gives, and the staged file is cut to that
  size. A piece at another version than the ones before it starts the count again if it is at
  offset 0, as the client's whole READ restarts when the file changes under it (D9); at another
  offset it fails the copy with EIO, and a later open copies again.
  - [v] Fixed 2026-12-06: the agent completed a copy at the piece with eof and a chunk reply at
    eof or its last chunk, so pieces arriving after it were dropped (see D7's fix 2026-12-06):
    the staged copy kept zeros in their place, and a reader of those chunks asked for them
    again. Test: a copy-up and a four-chunk read answered tail first complete once, with every
    piece and no second READ; a copy restarted from offset 0 at a newer, shorter version keeps
    exactly its bytes, and one with pieces of two versions fails with EIO and is asked again
    (`acola-remote` tests).
  - [v] Fixed 2026-12-06: those copies ran under the file system's lock, so a large output
    rewritten during its upload held up every request of the build until it was copied. Test: a
    copy of a frozen file and a copy-up from the store are handed over with the lock released
    while reads go on; an open waiting for a copy whose file lost its last name meanwhile gets
    the copy (`acola-remote` tests).
  - [v] Fixed 2026-12-06: a write to a local file listed as empty skipped the copy-up, as did one
    the store held no chunk of: a file that got content locally during the session was replaced
    by the build's writes, and `echo x >> f` wrote `x` at offset 0, the size the kernel had
    cached, over it. Test: an empty-listed file opened for writing without `O_TRUNC` is read
    whole first and an append lands after its content, while a truncating open and a file the
    build made send no READ (`acola-remote` tests). [v] (a Linux build host, kernel 6.18,
    2026-12-06): an empty-listed file given `abcde` locally during the build, then two appends
    in the build: the build saw sizes 7 and 9 and the local file ended `abcdex\ny\n` (`x\ny\n`
    before); a 9000-byte append in one write read back whole on the build host (the appended
    bytes at offset 0 before direct I/O for an append at a stale size); a shared `mmap` of an
    `O_APPEND` handle works, of that file too; a `tee -a` appender with `cat` after each line
    read no NULs (that kernel drops cached pages on direct writes anyway).
  - [v] Fixed 2026-12-06: a read waiting for a copy-up that failed parked again on the failed
    copy and waited for the next copy-up of the file, which might never come, so the reader hung.
    It now reads the local content. Test: a read during a copy-up answered with ERR gets the
    file's content from a READ of its own (`acola-remote` tests).
  - [v] Fixed 2026-12-05: staging files were unlinked at creation, so each staged file held a
    descriptor until the session ended. After about 1,000 written files, past the agent's soft
    `RLIMIT_NOFILE` of 1024, every create failed with EMFILE: `git checkout .` of Jellyfin could
    not recreate 1,639 files, and git, Maven and JUnit 5 builds failed. Test: 320 files written
    and read back through the file system keep at most 8 open (`acola-remote` tests).
  - [v] Fixed 2026-12-21: a returned file the client could not apply kept its upload's temporary
    file and directory open until the session ended; thousands of failures ran the client out of
    descriptors. Its data is now dropped. The agent and the client also raise their soft
    `RLIMIT_NOFILE` to the hard limit, at most 65,536, on every platform. Tests: data of a file
    that cannot be applied leaves no temporary file (`acola-local`); the limit is the hard one,
    capped (`acola-remote`).
- A file changed here during the build is kept, with no change to the protocol: the client records
  each regular file's (mtime, size) when it first shows it to the agent (DIR, ENTRY, ATTR, DATA),
  and whenever the applier writes its content or changes a file that had not changed. A later
  showing only refreshes the ctime of a record with the same mtime and size: a file edited here
  keeps its first record even when the agent looks at it again, and a stat taken before the
  applier's change and stored after it changes nothing. So the build's content for a file edited
  here is refused (exit 70) even when the build read the edited version; that errs on the side of
  the user's file. A name the applier gives an object by a RENAME or LINK keeps the object's
  record, and so does a new birth time under a known file id (a reused id, or a birth moved back by
  an earlier mtime on macOS): only the applier's own object replaces a record. Before the applier
  destroys content or touches it (placing a file over a name, a rewrite in place, an UNLINK, a
  RENAME over a name, a SETATTR with a size or times), the file at the name must be the same object
  (file id and birth time, D3) with the recorded mtime and size; ctime is not compared, as the
  applier's own renames and links change it. A symlink there must be an object the agent was
  shown or the applier made. A file the agent was never shown counts as changed:
  the build reaches a file only through a listing or a lookup, while an editor that saves to a new
  file and renames it leaves one. This relies on the agent listing every directory it serves in the
  session; the M2 metadata cache (`GetDir.cached`) must revisit it. A changed file stays; the
  operation fails with ESTALE (exit 70). A refused truncation or time change also fails the object,
  so the build's later SETATTR does not put its mtime on the user's file; a refused UNLINK does
  not, as it carries no object id. Content of a CLOSE_WRITE that meets the changed file goes beside
  it as `<name>.acola-build-<content id>`, a visible name (with a random part if an earlier run
  left that name); after a refused truncation or time change the object has failed and its later
  content is skipped, with nothing set aside; after a refused UNLINK it is set aside as well. A
  refused RENAME leaves the build's file at its old name, and the detail says so. The check and the
  change are separate calls: an edit between the two is not seen.
  - [v] Fixed 2026-12-06: the applier replaced, truncated or removed a file whatever happened to
    it locally during the build, so an edit saved while the build ran was lost when the build
    wrote the same file. Test: a file edited in place and one saved by rename while their
    content was on the way, a rename over and an unlink and a truncation of edited files, an
    in-place rewrite of an edited hard-linked file, `touch f` then a rewrite, `mv a b; rm b` and
    `ln a b; rm a; rm b` of edited files, a listing older than the applier's own change, a
    set-aside name left by an earlier run, an edited file shown again (GETATTR, a listing) before
    the build's content arrived, a file edited with an earlier mtime then renamed and removed,
    and the record's rules from stats alone (`acola-local` tests).
- An output of 1 MiB or more carries its BLAKE3 in CLOSE_WRITE. The applier keeps the file it
  would replace when size and hash match (setting the mode if it differs) and answers in APPLIED's
  `hashed` list, a field added for this; the remote sends WDATA only after `have = false`. A file
  the build renamed over the name, with other hard links here, is not kept: as the build's file,
  a later rewrite in place would reach those links.
- EXIT leaves when every written file is journaled and its upload queued out. Lost: the build is
  killed; the client applies what arrived whole and reports the rest (exit 255).
- Fixed (M5 of the file-system harness): a file taken for journaling but still being hashed,
  outside the state's lock, counted as neither written nor uploading, so EXIT could leave between
  its CLOSE_WRITE and its WDATA: an output of 1 MiB or more written at the build's end then
  failed with `content never arrived` (3 of 8 runs of the write-back scenario). The agent now
  counts such files and checks every condition under one lock. Test: `acola-remote`'s
  `results_wait_for_a_file_being_hashed`; the write-back scenario passed 10 of 10 runs.
- [v] (`acola-remote` and `acola-local` unit tests, 2026-12-04): write-then-rename sends the
  content once; a file removed before its upload sends nothing; the upload waits 100 ms after the
  last close; a rewrite during the upload goes to a copy; a hashed output waits for the answer,
  and an unchanged one is kept with its inode.
- [v] (the Intel Mac client to the many-core host over the internet, 2026-12-04): an unchanged
  10 MiB output is not sent again (0 bytes, 1 skipped); killing the local ssh during a 100 MB
  upload left a 1000-byte output whole and the large one absent, acola named it and exited 255,
  and no build process was left; `Out.txt` and `out.txt` exit 70 naming both; an executable
  output arrives with its mode and the build's mtime; 1000 outputs of 10 KiB add no stall; an
  output edited locally is read in its edited form by the next run.
- [?] A temporary file left by a killed acola (not its ssh) is not removed by the next run yet.

### D14. Implementation

- The repository root is a Cargo workspace:
  - `acola-proto`: wire format, no I/O;
  - `acola-link`: lanes, scheduler, pacing, compression;
  - `acola-local`: tree server, platform layer (D22), predictor, applier;
  - `acola-remote`: FUSE, caches, staging, the remote platform layer (D23): POSIX and FUSE,
    with Linux-only features as fast paths;
  - `acola`: one binary for both roles.
- Threads and channels, no async runtime: few streams, blocking file I/O, predictable latency.
- A lane thread that panics stops its lane as an error does, with the panic as the lane's error.
  The writer closes the stream, so the other side sees the connection end: the client reports
  the connection lost, and the agent kills the build. The agent prints its own lane's error on
  stderr.
  - [v] Fixed 2026-12-06: a panic in a lane's reader thread, which runs the session's frame
    handler, or in its writer thread left the lane running without it. Neither side noticed:
    the build waited on requests nobody read, and the client on an EXIT that never came. Test:
    a frame handler that panics and a writer that panics each stop the lane with the error, and
    after the handler's panic the peer reads the end of the stream (`acola-link` tests).
- A lane's writer thread compresses without holding the lane's lock: it cuts the next body under
  the lock, encodes it, then accounts for it under the lock again. It is the only thread that
  encodes, so a zstd stream's order is the wire's. The decompression rates ACKs report reach
  its encoder through the lane state.
  - [v] Fixed 2026-12-06: the writer compressed a whole batch, up to 512 KiB of bodies, under
    the lane's lock, about 5 ms at zstd level 6. Meanwhile the session could not queue a reply,
    the reader could not pass on an ACK, and nobody waiting for room was woken. Test: poll,
    made of the steps the writer takes, writes what it wrote before the change, checked by a
    hash of its output and statistics with starting, LZ4-favoured and zstd-favoured estimates
    (`acola-link` tests); the simulator's runs with fixed codec estimates wrote the same bytes
    before and after.
- `fuser` [v] (crates.io and its changelog, 2026-12-04): 0.19.0 of 2026-11-20, maintained (last
  commit 2026-12-01), pure-Rust backends for Linux and the BSDs. It has what D10, D23 and D28 use:
  READDIRPLUS with separate entry and attribute timeouts, notify inval entry and inode, expire
  entry, store, `inc_epoch`, passthrough (`BackingId` from `ReplyOpen` and `ReplyCreate`), several
  event loops and cloned descriptors, `statx`, idmapped mounts, a request timeout, FreeBSD's
  `allow_other`, and FUSE-T fixes; macFUSE's FSKit backend (`backend=fskit`) is merged but not
  released yet. It does not have FUSE over io_uring: `add_capabilities()` refuses
  `FUSE_OVER_IO_URING`, and its issue #380 is open. A contributor's fork has the transport as a
  stack of pull requests that the project has not taken (only collaborators can open them).
- FUSE over io_uring comes to acola as a pull request to `fuser`, never as a transport of acola's
  own: acola builds on the existing fork's work where it holds up, agrees the API with `fuser`'s
  maintainer (and asks for the access a pull request needs), and depends on the branch by git
  revision only until a release has it (task 9.2). The transport's code (change fuse-uring) is
  compiled out since 2026-12-15, as crates.io refuses a crate with a git dependency: the agent
  depends on `fuser` 0.19 from crates.io, and an agent with io_uring needs the fork's `master`
  at 842615a (the line commented in the workspace `Cargo.toml`) and
  `RUSTFLAGS='--cfg acola_fuse_uring'`. The pull request and the talk with the maintainer are
  still to come.
- The 2-CPU host [v] (`/etc/os-release`, `uname`, `/boot/config-*`, 2026-12-04): Ubuntu 22.04.5 LTS,
  kernel 6.8.0-1053-aws, no `CONFIG_FUSE_IO_URING` (6.14+), io_uring enabled
  (`kernel.io_uring_disabled` 0). io_uring for FUSE is tested on a newer host (task 9.10's).
- Crates: `fuser` [v] (task 1.2, D10). To confirm: `zstd`, `aws-lc-rs` (the cache's ciphers, and
  rustls's provider in D17), `blake3`, `nix`, an embedded store for the cache (`redb` [?]),
  `inotify` (Linux), `notify` (Windows) and FSEvents bindings (D22) [?].
- Namespaces: at first the prototype's agent script launches `acola remote` in place of sshfs;
  later the binary does it itself.
- Host binaries: static musl for Linux, cross-built on a Mac client in a `rust:1-alpine` container
  (`scripts/build-linux.sh`, Docker Desktop's Linux VM) [v] (task 1.1, 2026-12-04: 2 min 17 s
  cold, a 581 KB static-pie binary with aws-lc-rs that runs on the 2-CPU host and on
  the many-core host). The 2-CPU host's own Rust (1.75) is too old for the workspace (edition 2024). FreeBSD and macOS
  binaries later (task 11.3). One-off checks are standalone Cargo projects under
  `tests/checks/` (own `[workspace]`), built the same way by `tests/checks/build.sh NAME`.
  `acola --install HOST` picks the binary by the host's `uname -sm` and copies it beside the
  installed one, which it replaces only once the copy's `agent --version` succeeds. `acola-agent
  --version` fails, as `acola --version` does, when the aws-lc-rs self-test fails; it used to
  print an empty line and exit 0. An agent of another release within the support window needs
  no install (D5).

### D15. Observability

- `--stats` prints at exit:
  - stall time, as a sum and per class;
  - misses by kind;
  - requests, replies and bytes per class and lane;
  - push precision and timeliness, and cache hits;
  - RTT, rate and window;
  - transport, profile and cipher, with the CPU per GB of ssh and sshd (D20).
- `--trace-out FILE` writes every frame header with a timestamp.
- Specs and performance gates are stated in these counters.
- M1 (task 5.6) prints: transport and cipher; the link's smoothed RTT and the rate of what the
  client sent; the build's wait on the network as a sum, for metadata (C1) and data (C2); the
  agent's requests, misses, coalesced waits and content-store hits; journal operations, uploads,
  unchanged and cancelled outputs, results not applied; and per class the messages and wire bytes
  sent and the messages and body bytes received. Push and metadata-cache lines say they come with
  M3 and M2. `--trace-out` writes a line per message as the client sends or receives it: seconds
  since the start, direction, type, name and body length, flushed line by line.
- [?] Per-lane counters, CPU per GB of ssh and sshd, and skipped FUSE options are not in
  `--stats` yet.

### D16. Transport modes

| Mode | Data path | Used |
|---|---|---|
| `ssh` | the session's stdin/stdout | default |
| `tcp` | TLS 1.3 over TCP, straight to acola's listener on the build host; no ssh | `--transport tcp`, or `auto` when the host has a listener configured |
| `tcp-plain` | TCP without encryption, keys checked when the connection starts; no ssh | only in trusted mode (D19) |
| `quic` | QUIC over UDP: one stream per priority class, DATAGRAM frames for hints | not in this change: a follow-up if task 9.4 calls for it |

- ssh is the first priority: the default, the only way into hosts that open only port 22, and the path that
  milestones M1–M4 make fast before direct sockets come in M5.
- A socket session uses no ssh: no ssh process runs and no ssh session stays open. The build host
  runs acola's listener, and the two ends check each other's keys (D17).
- With `auto`, acola uses the listener when the host's settings name one, with a connect timeout
  of 1 s, or 3 × the last round trip to that host when it is known. When the listener does not
  answer, acola uses ssh and remembers that for the host for a day. A listener that answers with
  another key is an error, never a reason to fall back (D17).
- Messages can now arrive out of order across lanes. Every DIR, ATTR and DATA carries its version,
  and the remote drops anything older than what an INVAL announced. Journal operations stay on one
  lane.
- A direct socket is under our control: TCP_NODELAY, TCP_NOTSENT_LOWAT (a small send queue, so
  demand frames do not wait in the kernel), RTT and window from TCP_INFO or TCP_CONNECTION_INFO
  [?] macOS support, task 8.2, and BBR on the Linux side where it is loaded.
- QUIC is for lossy or mobile WAN paths:
  - loss recovery per stream, so a lost bulk packet does not stall demand replies;
  - congestion control in user space on both ends (BBR without kernel support; macOS TCP cannot
    use BBR, the 2-CPU host did not have it loaded);
  - the connection survives a network change (Wi-Fi to LTE, laptop sleep).

  It is not used on a LAN: every packet costs more CPU in user space, and there is no loss to
  recover from.

  It is not part of this change. The 2-CPU host's 2.9% resent bytes were measured with cubic filling the
  path; with D8's pacing, TCP may lose little. Task 9.4 measures that and decides, and a follow-up
  change adds `quic` if it pays. A sans-I/O library (quiche or quinn-proto [?] task 9.4) would keep
  D14's threads.
- Rejected:
  - a UDP protocol of our own: reliability, congestion control and encryption together are what
    QUIC already is;
  - TCP forwarded through ssh (`-L`): ssh's process hops and window remain.
  - Sockets started and keyed through ssh (mosh's model, this design's first version): the ssh
    session's setup (275 ms to 1.8 s on the 2-CPU host [v]) stays on every start, and the host must
    accept ssh as well as the socket.
- The 2-CPU host accepted only ssh [v]. On such a host socket modes need a port opened, or an
  ssh-forwarded port, and the listener running (Open Questions).

### D17. Socket listener and keys

- The listener is `acola-agent --listen [ADDRESS:]PORT`, run as the build host's user: a systemd
  user unit, a launchd agent on macOS, or started by hand. It needs no root. It starts one session per connection, with the
  namespaces and the kill on disconnect of a session started over ssh. In the later modes the
  persistent agent (persistent-mode) and the server (server-mode) listen the same way.
- Keys are made once, where they are used, and only public keys are exchanged:
  - the listener makes its Ed25519 key on first start (`~/.acola/listener_key`, mode 0600), and
    `acola-agent --key` prints the public key and its fingerprint;
  - the client makes its key with `acola --key-gen` (`~/.config/acola/key`, mode 0600);
  - the user adds the client's public key on the build host (`acola-agent --allow KEY`, into
    `~/.acola/allowed_keys`), and the listener's key and address on the client
    (`acola --trust HOST KEY`);
  - `acola --pair HOST` does both over ssh, once, for users who have ssh to the host. It is a
    convenience: connections never use ssh.
- `tcp`: TLS 1.3, rustls on aws-lc-rs. Both ends present self-signed certificates, and each checks
  the other's key against the keys it was given; nothing else counts, so there is no PKI. Nothing
  but the TLS handshake is read before both checks pass.
- Cipher suite (D20): the client lists `TLS13_CHACHA20_POLY1305_SHA256` first when its CPU lacks
  AES instructions, `TLS13_AES_128_GCM_SHA256` first otherwise. The listener picks
  ChaCha20-Poly1305 when its own CPU lacks them or the client listed it first, and AES-128-GCM
  otherwise. Cost per GB [?] task 8.2; kTLS and sendfile on Linux later.
- `tcp-plain` (D19): no TLS. CONNECT and AUTH carry nonces and Ed25519 signatures over both
  nonces and both keys, so a connection starts only between keys that were added; the frames
  after them are plain.
- Lanes: the session gives a 256-bit lane token inside the first, authenticated connection.
  Further connections authenticate the same way and present it.
- The session starts the command as sshd would for the same user: through the user's shell, with
  the variables an ssh session gets (HOME, USER, LOGNAME, SHELL, PATH, and those of
  `/etc/environment`), so PATH and tool versions match ssh mode [?] task 8.1.
- Start cost: the TCP and TLS handshakes, two round trips (≈ 242 ms at a 121 ms round trip, est.), against
  ≈ 275 ms for an ssh session over a kept master [v]. Persistent mode keeps the connection open.
- Exposure: the listener binds only the configured addresses, reads nothing before the keys are
  checked, and slows down repeated failed handshakes from one address.

### D18. LAN profile

Most parameters follow the measured RTT and rate and need no switch: frame size (D5), compression
(D6), the pacing window (D8) and the push horizon (D12). The LAN profile covers the rest. It is on
when the round trip is under 2 ms and the rate at least 50 MB/s, or with `--profile lan`. At
0.1–0.5 ms per round trip, per-message processing costs more than the network:

- Transport: a direct socket when allowed: `tcp`, or `tcp-plain` on a trusted host (D19); never
  QUIC.
- On ssh, when no socket is allowed, the cipher matters most (D20): on the Intel Mac client,
  ChaCha20-Poly1305 alone held Apple's ssh near 88 MB/s per core [v]. ssh's and sshd's CPU per GB
  at LAN rates, from modern machines [?] task 8.11.
- No hand-offs: when nothing is queued, the thread that makes a frame writes it itself, and the
  socket reader answers the waiting FUSE request itself. A thread wake-up costs about 5–20 µs [?],
  a LAN round trip about 100–500 µs.
- The local side keeps the listings it produced in memory, kept current by the watcher (D22), so a
  repeated GETDIR costs microseconds.
- Larger units: whole files up to 4 MiB, readahead up to 8 MiB.
- Prediction: metadata pushes and changed files only. Trace-driven content pushes run only while
  the link is idle, since a miss costs about 0.2 ms.
- `--busy-poll`: socket readers spin up to 50 µs before sleeping. Opt-in, because it costs CPU
  (a 2-CPU build host has little to spare).
- On the remote, the cost of FUSE itself per request dominates, so passthrough and FUSE over
  io_uring matter more here (task 9.2).
- Zero copy for raw DATA frames: sendfile on the local side in `tcp-plain`, kTLS for `tcp` later.

### D19. Trusted mode

- `--trusted`, or `trusted = true` for a host in acola's config, allows `tcp-plain`: no
  encryption and no per-frame MAC. `auto` never picks it otherwise.
- Keys are still checked when a connection starts (D17), which costs nothing per frame. That keeps
  stray connections and other users out, not attackers on the LAN.
- Trusted means everyone who can see or inject packets on the path is trusted with the tree's
  contents and the build's outputs. acola prints that once per host.

### D20. Ciphers

Encryption costs CPU on both ends: on a LAN it can cap the rate, and on a small build host it
competes with the build. The cheapest cipher depends on the crypto library as much as on the CPU,
so acola ranks ciphers per library and CPU, from measurements on modern clients and on an
older Intel Mac client.

- ssh: OpenSSH puts `chacha20-poly1305@openssh.com` first, and the 2-CPU host negotiated it [v].
  acola reorders the host's effective `Ciphers` (from `ssh -G`) by the table below and passes the
  list to its master, so a cipher the user's configuration excludes stays excluded. The table is
  keyed by the local ssh's crypto library (from `ssh -V`) and the CPU:

| Local ssh | Measured | Order |
|---|---|---|
| OpenSSL 3, AES instructions | The 2-CPU host's OpenSSL: AES-128-GCM 4.7 GB/s, ChaCha20-Poly1305 2.0 GB/s [v]. ssh end to end [v] (task 1.6, 2026-12-04; no OpenSSL-based ssh on the Intel Mac client, so from the performance host's client VM, OpenSSH 10.2p1 with OpenSSL 3.5.5 on a modern Xeon with VAES, to its builder VM over a LAN link; 64 MiB of random data, handshake subtracted): ssh 0.018 s of user time with AES-128-GCM, 0.012 s with AES-256-GCM, 0.069 s with ChaCha20-Poly1305; the builder's sshd 0.11–0.12 s with AES-GCM, 0.17–0.18 s with ChaCha20-Poly1305. Older machines with OpenSSL: task 11.1 | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305 |
| Apple's (LibreSSL 3.3.6), Intel | 4.5 times less ssh CPU with AES-128-GCM on the Intel Mac client [v]; to the many-core host too [v] (task 1.6, 2026-12-04, as in Context): ssh 0.16 s of user time with either AES-GCM, 0.60 s with ChaCha20-Poly1305, and that host's sshd 0.28 s against 0.32 s | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305 |
| Apple's (LibreSSL 3.3.6), Apple Silicon | [?] task 11.1: LibreSSL may have no ARMv8 AES code, which would make ChaCha20-Poly1305 cheaper | from task 11.1; until then OpenSSH's order |
| Windows' OpenSSH | [?] windows-client task 1.3 | from that task; until then OpenSSH's order |
| any other | none | OpenSSH's order |

- The build host: without AES instructions (reported in HELLO, remembered per host)
  ChaCha20-Poly1305 goes first, whatever the table says. With them, AES-GCM costs it no more than
  ChaCha20-Poly1305 [v] (the 2-CPU host). A host not seen yet is assumed to have them.
- Key exchange and host keys keep ssh's defaults (post-quantum hybrid): they run once per master
  connection.
- `--stats` names the cipher, read from the master's `-v` output, and reports the CPU per GB of
  ssh locally (the master's CPU time from `ps`) and of sshd on the build host (the agent's
  nearest ancestor named `sshd*`, `/proc/<pid>/stat`), so a wrong table entry shows.
- The build host's AES flag from HELLO is kept in `~/.config/acola/host-cpus` (`HOST aes=0|1`).
- The table matches Apple's ssh by LibreSSL 3.3.x on an Intel Mac, and OpenSSL by major version
  3 with AES instructions on the local CPU (`acola-link` `cipher`).
- TLS (D17) and the metadata cache (D11) use aws-lc-rs, the same library everywhere: AES-128-GCM
  where the CPU has AES instructions (AES-NI, ARMv8 AES), ChaCha20-Poly1305 otherwise; cost per GB
  on modern clients and an older Intel Mac client [?] task 8.2.
- Rejected: an SSH client of our own (fast crypto, but the user's ssh configuration, agent,
  ProxyJump and Keychain would no longer apply); switching to a Homebrew or MacPorts ssh behind the
  user's back (it reads the configuration differently, for example `UseKeychain`).

### D21. Command, output and signals

- RUN carries the command over every transport: argv, the working directory (a NodeRef), and the
  variables the user's ssh configuration sends to the host (`SendEnv` from `ssh -G`; LANG and LC_*
  on macOS by default), so ssh and sockets pass the same ones. Over ssh, ssh's command line only
  starts the agent, and arguments no longer pass through a remote shell's quoting.
- RUN also carries the client's umask (tagged field 1), which the agent sets before it starts the
  build, so new files get the modes a local run would give; FUSE create and mkdir apply the
  caller's umask. Ignoring it is safe (the build host's umask, as before), so it needs no
  capability (D5): an older agent skips it, and an agent given none keeps its own.
- IO carries the build's standard output and standard error as two streams, in frames of at most
  16 KiB, in class U1: the user watches them, and demand requests, being shorter, still go first.
  The build's stdout goes to acola's stdout and its stderr to acola's stderr. The prototype
  merges both into stderr (`sshfs/acola-agent` redirects stdout [v]).
- Each stream keeps its order; across the two, frames keep the order in which the agent read
  them. The agent reads the pipes only while less than 1 MiB of output waits to be sent (est.), so
  a build that prints faster than the link carries blocks, as it would on a slow terminal.
- EXIT leaves only after the last IO frame, so all output is out before acola exits.
- Standard input is `/dev/null`, as in the prototype. IO's stream number leaves room for stdin in a
  later protocol version.
- SIGNAL carries Ctrl-C (SIGINT), SIGTERM and SIGHUP from acola to the build's process group. A
  build still running 1 s later is killed with all its processes (D23), so remote-build's 2-second limit
  holds. Over ssh the build used to learn of Ctrl-C only from the connection dropping; now it can
  clean up first.
- If the FUSE session ends while the build runs, with an error or a panic in the file system,
  the agent closes its FUSE descriptor, so the kernel aborts the connection and the build's file
  system calls fail with ENOTCONN, and kills a build still running 1 s later. It prints the
  reason, and that it kills the build, on stderr, which ssh passes to the user, counts each in
  EXIT's `errors` ("agent errors"), and sends EXIT with the build's status as usual. A session
  that ends cleanly while the build runs, as after an abort through fusectl, is reported only
  by the kill.
  - [v] Fixed 2026-12-06: the agent kept its FUSE descriptor until the build exited, so after the
    session's end the kernel's requests waited for a reader that was gone: the build hung, the
    client waited for an EXIT that never came, and nothing said why. Test: the session's end
    gives its error or its panic's message, and an agent error counts in the statistics
    (`acola-remote` tests). [v] (an aarch64 Linux build host, the client on it over ssh to
    localhost, 2026-12-06): a build reading a file every 0.2 s, its connection aborted by
    writing 1 to `/sys/fs/fuse/connections/N/abort`, got ENOTCONN, was killed, and acola exited
    137 1.04 s after the abort with the agent's line on stderr. The abort that closing the last
    descriptor causes after a session's error or panic is not checked on a host: nothing makes
    the session fail on demand.
- Rejected: the build's output on ssh's stderr, as in the prototype. A socket has no such channel,
  ssh gives no order between it and EXIT, and stdout and stderr would stay merged.
- M1 (task 5.5): IO frames of both streams share one scheduler key, so they leave in the order
  read. ssh gets its own pipe for stderr, which a thread copies to acola's: ssh makes a
  descriptor it shares non-blocking, and acola's writes to it failed with EAGAIN and lost the end
  of a 1.3 MB output [v]. ssh starts with SIGINT and SIGQUIT ignored, which OpenSSH keeps, so
  Ctrl-C reaches acola only and goes to the build as SIGNAL; a second Ctrl-C ends the session
  without waiting (exit 255).
- A second Ctrl-C also stops applying results (D13), also while the client waits for the
  results before EXIT: what is queued is dropped, a file being hashed stops being hashed, and
  later WDATA is ignored; files still waiting for content are listed and their temporary files
  removed. A file being rewritten in place is finished first, so it is not left partial.
  - [v] Fixed 2026-12-06: after a second Ctrl-C the client still applied the queued results,
    hashes of large outputs included, before it exited. Test: nothing is written after the
    applier finishes; a stop ends a hash after the piece in progress (`acola-local` tests); a
    second Ctrl-C ends the session with 255 and no BYE; one with the applier held, before EXIT
    and after it, stops the applier at once; one Ctrl-C after EXIT keeps the build's status
    (`acola` tests).
- The client writes the output on one thread of its own, in the order the frames arrived, from a
  queue of at most 1 MiB. When the queue is full the lane's reader waits for it, holding no lock:
  the agent gets no ACKs for what is not read, stops sending, and then stops reading the build's
  pipes, so a stdout that blocks holds up the build as a slow terminal would. Signals still go
  out, as SIGNAL leaves on the lane's writer. EXIT is read after every IO frame before it, and
  the client writes all of them before it sends BYE and exits; a second signal stops waiting
  for a stdout that does not drain, and the session ends as interrupted (exit 255, no BYE).
  - [v] Fixed 2026-12-06: the lane's reader wrote the output itself while it held the session's
    lock, which the signal loop needs, so with stdout blocked (a paused terminal, a pipe nobody
    reads) Ctrl-C was not forwarded and a second one did not end the session. Test: SIGNAL leaves
    while stdout is blocked and all output follows once it drains; a second Ctrl-C ends the
    session with stdout still blocked, also after EXIT (255); 4 MiB of interleaved stdout and
    stderr to a slow stdout arrive whole and in order before the session returns (`acola`
    tests).
- An output stream that fails takes no more output, and the build goes on. A closed pipe (EPIPE,
  as in `acola … | head`) is how a reader says it has seen enough: not an error, and the
  build's status stands. Any other error is reported with the stream it hit, and acola exits 70,
  as for a result that cannot be applied (D13). Writes are retried on EINTR, and on EAGAIN after
  1 ms for a descriptor another process made non-blocking.
  - [v] Fixed 2026-12-06: errors writing the output were ignored, so output lost to a full disk
    (`> build.log`) or an I/O error still exited with the build's status, often 0; and
    `write_all` gave up on EAGAIN without saying how much it had written. Test: a closed stdout
    keeps the build's status and stderr is still written; EIO on stdout exits 70 naming the
    stream; short writes with EINTR and EAGAIN between them arrive whole (`acola` tests).
- The build starts through `acola agent --exec` (the subcommand form, so the agent binary's name
  does not matter), which resets SIGHUP, SIGINT, SIGQUIT, SIGTERM and SIGPIPE to their defaults
  and unblocks all signals: util-linux `unshare --fork` on the many-core host (RHEL 9) left SIGINT
  and SIGTERM ignored in the namespace, and a shell cannot trap a signal ignored when it started,
  so a CMD trapping SIGINT was killed after 1 s instead [v].
  A command not found exits 127, one that cannot run 126.
- If the agent can read `~/.acola/env/profile`, the build runs as
  `sh -c 'p() { . "$1"; }; p "$1"; shift; exec "$@"' acola-profile PROFILE CMD...`, as
  `sshfs/acola-agent` sources it, on every platform. The agent checks outside the namespace,
  where its uid is the user's (mapped root inside reads any file of the user's). The profile is
  sourced in the build's working directory, in a function, so it cannot change CMD's arguments;
  sh's `exec` then starts CMD (127 not found, 126 not runnable; a script without `#!` runs in
  sh). The agent adds nothing to `PATH`; the prototype's file form of `~/.acola/env` is not read.
  [v] (2026-12-05, the Intel Mac client to the development host): the smoke suite passes without
  a client wrapper that sources the profile; cargo and go come from it.
- [v] (the Intel Mac client to the many-core host over the internet, about 115 ms RTT,
  2026-12-04): `out` and `err` arrive on acola's stdout and stderr; 10 MiB of stdout arrive whole
  before exit code 3; a line written while a 200 MB output uploaded (1.8–58 s) arrived with no
  added delay against a line written while idle; Ctrl-C to a CMD trapping SIGINT wrote its marker
  file, which came back, and acola exited 130 after 350 ms; in the smoke suite Ctrl-C ended the
  build in 48 ms.

### D22. Local platform layer

Clients run on macOS, Linux and Windows (project-requirements, platform-support). Everything
platform-specific on the local side sits behind one interface in `acola-local`, so the tree server,
predictor and applier are the same code everywhere:

| Part | macOS | Linux | Windows (windows-client) |
|---|---|---|---|
| File id, birth time, change time | inode, `st_birthtime`, ctime | inode, `statx` btime, ctime | file index, CreationTime, ChangeTime |
| Listing in bulk | `getattrlistbulk` | `getdents64` + `statx` | `FileIdExtdDirectoryInfo` |
| Open without following links | `openat`, `O_NOFOLLOW` | `openat2`, `RESOLVE_BENEATH`, or `openat`, `O_NOFOLLOW` | `NtCreateFile` relative to the parent, `FILE_OPEN_REPARSE_POINT` |
| Persistent journal (D11) | FSEvents history since an event id, startup disk's volumes only | none: VALIDATE | NTFS/ReFS USN journal |
| Live watcher | FSEvents stream | inotify, watch added before listing | `notify` (ReadDirectoryChangesW) |
| Flush at a barrier (persistent-mode D3) | `FSEventStreamFlushSync` | drain inotify | read the USN journal to its end |

- The `notify` crate covers inotify, ReadDirectoryChangesW, kqueue and FSEvents behind one API,
  and is the live watcher on Windows. It has no history and no flush, so on macOS acola keeps its
  own FSEvents stream, which gives history, live events and flush from one source; on Linux it
  adds new directories' watches too late (below).
- No portable library gives changes since the last run; that needs each platform's journal. Where
  there is none, VALIDATE is the portable path: a bulk `stat` check driven by the remote, one round
  trip per batch (D11). Persistent mode avoids it by watching between builds.
- A watcher overflow never leaves stale data. On macOS the watcher reads history from the last
  event id it handled, the same code as the start (D11) from another id. inotify's
  `IN_Q_OVERFLOW` and a full ReadDirectoryChangesW buffer name no subtree, so the whole tree is
  checked with VALIDATE.
- A volume with no FSEvents UUID (mounted `nobrowse`) gets no events, live or history [v]; acola
  runs a tree there without the remote cache, with kernel timeouts of 1 s instead of D10's hour,
  and says so.
- macOS overflow [v] (`tests/checks/fsevents/macos`, 2026-12-04): a live stream whose callback
  sleeps 2 s while 100,000 files are created gets `MustScanSubDirs,UserDropped` on the root;
  history from before the burst then gives every event, without drop flags.
- `notify` with inotify [v] (`tests/checks/fsevents/linux-notify`, `notify` 8.2.2; the 2-CPU host,
  ext4; the many-core host, XFS and tmpfs; 2026-12-04): a recursive watch reports file-level
  create, data modify, rename (From, To and Both) and remove in nested directories, plus `Access`
  events, which the watcher ignores. What is made in a new directory before notify has added its
  watch there is missed (`mkdir -p n1/n2` and a file in `n2` right away: no event for `n2` or the
  file); later changes there are seen. notify hands a batch's events to the handler before it adds
  the new directories' watches (its `inotify.rs`), so listing on the create event can still miss a
  file. With notify's thread stalled, inotify's queue (`max_queued_events` 16,384) overflows and
  notify sends one `Rescan`.
- Hence the Linux watcher uses inotify directly (the `inotify` crate notify wraps): for a created or
  renamed-in directory it adds the watch first, then lists the directory and sends what it finds
  as changed, recursively. notify stays the watcher on Windows.
- Names travel as UTF-8. The layer converts Windows' UTF-16 names and reports names it cannot
  convert (windows-client).
- No Watchman: acola does not depend on an external watcher daemon, even where one runs.
- Rejected: one portable stat-scan of the whole tree at every start. It costs a full local walk
  before the first compile (1M entries: seconds), which D2 rules out.
- Mount points: `ATTR_DIR_MOUNTSTATUS` or another device on macOS; on Linux a mount id
  (`STATX_MNT_ID`, 5.8+; the device before) other than the directory's, which also catches bind
  mounts of the same device.
- Errors go on the wire with Linux's errno numbers; the macOS layer maps its own.
- [v] Listings (`acola-local` tests, 2026-12-04): `getattrlistbulk` on APFS (case-insensitive and
  case-sensitive) and `getdents64` + `statx` on XFS and tmpfs on the many-core host give the same
  listing of one sample tree (names, kinds, modes, sizes, mtimes in ns, link counts, symlink
  targets), and each matches `readdir` + one stat per entry. Symlinks show mode 0755 on APFS and
  0777 on Linux, as each reports them.

### D23. Remote platform layer

Build hosts are Unix systems with FUSE. The remote code assumes POSIX and FUSE only; what only Linux
has is a fast path behind this layer, never something the protocol depends on.

| Part | Linux (now) | FreeBSD (change freebsd-host) | macOS (later) |
|---|---|---|---|
| FUSE | kernel FUSE, mounted in a user namespace (4.18+) | `fusefs`, mounted by the agent with `nmount`, `vfs.usermount=1`; `/dev/fuse` 0666 [v] 2026-12-18, FreeBSD 15.2 | macFUSE 5's kernel extension, mounted through its helper; FSKit later (change macos-host M1) |
| Tree visible to | the build only (mount namespace) | the build's user (no `allow_other`) | the build's user (no `allow_other`) |
| Mount path | `~/.acola/work/<tree id>/src` (D24); the build sees it at the client's path (change same-path) | `~/.acola/work/<tree id>/src` | same |
| Output directories | bind mounts in the namespace | nullfs mounts, removed when the build ends (freebsd-host H8) | served from the host's disk by the agent's file system (change fuse-outputs) |
| Overlay mode | overlayfs over the FUSE mount (overlay-mode) | unionfs (freebsd-overlay) | the union served by the agent's file system (change macos-overlay) |
| Ending every process | PID namespace | the agent a reaper (`PROC_REAP_ACQUIRE`), the build one subtree of it, `PROC_REAP_KILL` (freebsd-host H3) | process group, descendants at the kill, a guard for the agent's death (macos-host M3) |
| Fast paths | passthrough, FUSE over io_uring, cloned queues (D10, group 9) | none yet | none yet |
| Memory pressure (persistent mode) | `/proc/pressure/memory` | `vm.stats` | `kern.memorystatus_level` |
| Swap check (project-requirements P4) | `/proc/swaps`, dm-crypt | `swapinfo`, `.eli` devices | swap is encrypted by default [?] |
| Listener service (D17) | systemd user unit | started by hand or from cron `@reboot` | launchd agent |

- Linux hosts checked [v] (2026-12-04: `/etc/os-release`, `getenforce`, `ls -l /dev/fuse`,
  `fusermount3 -V`, `/etc/fuse.conf`, `sysctl`, `df -T`, and task 1.2's mounts): the 2-CPU host (Ubuntu
  22.04.5, `fusermount3` 3.10.5) and the many-core host (RHEL CoreOS 9.8, SELinux enforcing,
  `fusermount3` 3.10.2) have `/dev/fuse` 0666 and no `user_allow_other`, and both mount FUSE
  without privileges, in a user namespace and through `fusermount3` (D10 has their kernels and
  FUSE options). On the many-core host io_uring is off entirely (`kernel.io_uring_disabled`
  2), `/var` is XFS (no fscrypt) and `/dev/shm` is a 135 GB tmpfs.
- Linux column as built (task 5.1): the agent runs `unshare --user --map-root-user --mount
  --propagation private --pid --fork --kill-child --mount-proc` with the namespace script, in a
  process group of its own and with `PR_SET_PDEATHSIG` SIGKILL. The kernel lets only a descriptor
  opened in the mount's user namespace mount FUSE there, so `acola agent --mount SRC` opens
  `/dev/fuse` inside, mounts `fuse.acola` (`MS_NOSUID|MS_NODEV`) and hands the descriptor to the
  agent over a socket (SCM_RIGHTS); the agent serves it with `fuser`, accepting requests from the
  namespace's uid 0. A signal goes to every process of `unshare`'s group but `unshare`; killing
  `unshare` ends the namespace with every process in it.
- [v] (the many-core host, 2026-12-04): the smoke suite's isolation and cleanup checks pass: the
  mount is invisible outside the namespace, and Ctrl-C and a dropped connection leave no process.
- [v] The builder VM (Ubuntu 26.04.1, kernel 7.0) has `kernel.apparmor_restrict_unprivileged_userns`
  1: `unshare --user --map-root-user` fails writing `uid_map`, so the agent cannot run there
  until an administrator relaxes it or adds a profile.
- Without a mount namespace, two sessions of one tree at once cannot share the mount path: on
  FreeBSD the second waits for the first (change freebsd-host H5; `src.2` was rejected there).
- HELLO carries the host's system and architecture; the client picks per-host defaults by them.
- Alternatives to FUSE, considered:
  - NFS loopback (a user-space NFS server mounted by the kernel's client), as FUSE-T does on macOS:
    portable, but mounting needs root on Linux and FreeBSD (not allowed in a user namespace), and
    NFS caches attributes for a timeout instead of taking invalidations. Used only through FUSE-T.
  - 9P or virtiofs: 9P mounts need root, virtiofs needs a VM. Rejected.
  - Syscall interception (`LD_PRELOAD`, ptrace, seccomp user notification): no mount at all, but
    static binaries such as Go's bypass `LD_PRELOAD`, ptrace costs a context switch per call, and
    seccomp notification is Linux-only. Rejected.
  - Kernel-only paths without a user-space hop (EROFS over fscache, fanotify pre-content events,
    a block device through ublk, virtiofs with DAX): D28.
  - So FUSE stays. Speed comes from fewer requests (D10–D12) and Linux's fast paths (D28).
- overlayfs on Linux, considered: acola's mount as the lower layer and the host's disk as the
  upper, so writes stay in the kernel at disk speed, without root in a user namespace (5.11+).
  Not the default: overlayfs leaves changes to the lower layer while mounted undefined, and
  acola's lower layer changes with every local edit (INVAL, persistent mode); copy-up reads a
  whole file through FUSE before an append; renaming a lower directory fails with EXDEV without
  `redirect_dir`, which unprivileged mounts lack [?] task 9.5; results would need whiteouts and
  opaque directories parsed. Staging in acola's file system with passthrough for staged files
  (task 9.2) gives disk-speed writes without these. Task 9.5 measures both on a write-heavy build;
  overlayfs becomes an opt-in fast path only if it wins there.
  Change overlay-mode plans that opt-in mode (host outputs by pattern, copy-back, recovery after
  interrupts and power loss); its task 6.2 is task 9.5. Since 2026-12-19 the mode is on by
  default on a Linux build host (overlay-mode V1, task 6.5).
  Measured 2026-12-15 over a LAN link, builder with 32 jobs, no failures in 12 runs, no fallback:
  | build, in-tree | staging | overlay mode |
  |---|---|---|
  | Rust workspace, `target` kept, cold | 26.7–26.8 s, 0 B back | 26.8–26.9 s, 0 B back |
  | the same, warm (no change) | 0.1–0.2 s | 0.1 s |
  | Linux `defconfig`, `*.o` and dot files kept | 113.0 s, 1.45 GB back, 540k FUSE requests | 110.9–111.2 s, 602 MB back, 58k FUSE requests |
  With `target` kept on the host either way, the Rust workspace gains nothing. On the kernel the
  mode is 1.7 % faster, sends 59 % fewer bytes back and has no FUSE writes; the file globs, which
  staging can't keep, make the difference.

### D24. Tree identity

- A tree has a random 128-bit tree id, assigned by the client the first time it builds that tree
  root. The client's tree registry (in its data directory) maps the root's (volume id, file id) to
  the tree id, the tree key (D11) and the root's last path. Nothing is written into the tree.
- Tree root: the nearest ancestor of the working directory with a regular file `.acola` (a
  directory of that name, such as `~/.acola`, does not count) or with `.git`, else the working
  directory. An `.acola` above the git work tree does not count: a git worktree or submodule
  inside another tree is a tree of its own (2026-12-21: four worktrees of one checkout with an
  untracked `.acola` built as one tree, each copying back into the others). A build
  started in a subdirectory belongs to the same tree and runs in that subdirectory.
- A tree moved or renamed within its volume keeps its id (its file id stays). A copy or a new clone
  gets a new id. A root with an unknown file id whose path matches a registry entry whose own root
  is gone takes that entry over (a move across volumes, a restore).
- On the host, `~/.acola/work/<tree id>/` holds what the tree keeps between sessions: the mount
  point `src`, output directories, the metadata cache (D11) and the kept outputs (D25). The mount
  path is the same in every session, so absolute paths in outputs and in tools' caches stay valid.
  Output directories live in `upper/`, which the overlay mode (change overlay-mode V12) uses as
  its upper layer, beside `ovl-work/` and `overlay/` (its lock, journal and session markers), so
  a tree can switch modes between builds; `acola --drop-outputs HOST` removes them.
- Change same-path makes the build see the tree at the client's own path by default on Linux
  hosts (`same_path`), bind-mounted from `src` in the build's namespace. Host state stays keyed by
  tree id; the fixed host path above remains with `same_path = false` and where the host cannot do
  it.
- Host state of a tree unused for 30 days (default) is removed when the agent starts;
  `acola --forget [HOST]` removes it at once. That of a tree whose folder the client deleted goes a
  day after its last build, after a session of another tree (change deleted-trees).
- The registry is the file `trees` in the client's data directory (`~/Library/Application
  Support/acola` on macOS, `$XDG_DATA_HOME/acola` elsewhere), mode 0600, under a lock. The volume
  id is the volume UUID on macOS and `f_fsid` on Linux and on macOS volumes without a UUID (FAT,
  network volumes), the device where that is 0; whether Linux's stays the same across reboots
  [?] task 10.2.
- A moved root cannot be found by file id without privileges (`open_by_handle_at`), so an entry's
  root counts as gone when its path holds another directory or nothing: a new tree at the path of
  a tree moved away takes the entry over, and the moved tree gets a new id when it next builds.
- On the host a tree's last use is the mtime of `~/.acola/work/<tree id>/used`; removal follows
  no symlink and leaves a mount inside (a session's `src`) in place.
- A session holds a shared `flock` on `~/.acola/work/<tree id>/lock` from HELLO to its end. A
  removal takes it exclusively, renames the tree to `gone-<tree id>-<random>` while holding it, and
  deletes it under that name without the lock (change deleted-trees C5); a tree whose lock is held, or one of whose staging locks (D13) is held by a session of an older
  agent, is in use: expiry skips it and `--forget` fails, saying so. Expiry checks the last use
  again under the lock. A session that opens the tree during a removal waits for the rename, then
  makes the tree again.
  - [v] Fixed 2026-12-06: a removal did not know a session used the tree. The mount `src` is
    visible only in the build's namespace, so to another agent it is an empty directory:
    `acola --forget HOST` during a build, or an expiry that read the last use just before a
    session started, removed the session's staged files and output directories under the build.
    Test: a tree with its lock held, or a staging lock held, is neither expired nor forgotten;
    a tree removed while a session waits to open it is made again (`acola-remote` tests).
- [v] (`acola-local` and `acola-remote` tests, 2026-12-04): a renamed tree keeps its id and key;
  another tree at the old path while the first exists, and the same path in a second registry,
  get other ids; a tree at the path of a removed root takes its entry over; a subdirectory finds
  the marker's or the git work tree's root; expired and forgotten host state is removed, symlinks
  inside not followed.
- [v] (the Intel Mac client to the many-core host, 2026-12-04): the remote-build "Tree identity"
  scenarios: a renamed tree built again at the same host path with nothing recompiled; a tree at
  the same local path with another client registry (another `HOME`) did not see the first one's
  output directory; a build from `src/lib` of a git work tree ran in `src/lib` of the same tree
  with its output directories. `acola --forget HOST` removed the registry entry and the host's
  `~/.acola/work/<tree id>`. The agent gets `-R` on its command line (`session --read-only`).
- Rejected: the path as identity, as in the prototype (directory name plus a checksum of the
  path). Two machines with the same path would share state on a host, a moved tree would lose it,
  and a new tree at an old path would inherit the old one's outputs on the host.

### D25. Kept outputs for incremental builds

- An incremental build reads what the last build wrote: object files, class files, generated
  sources. Outside output directories these live in the local tree, so without help the next
  session reads them back over the link, although the host made them.
- The agent keeps each output it uploaded under `~/.acola/work/<tree id>/outputs/`, by content id
  (BLAKE3), encrypted with the tree key as in D11. APPLIED reports each output's local NodeRef and
  version after the apply. When a later session's metadata shows that file unchanged since then, a
  read is served from the kept copy, without a transfer. A local change gives the file a new
  version, and the kept copy is no longer used.
- Only content the host wrote is kept; sources the build read are not, as before. Outputs can hold
  source text (copied resources), which is why they are encrypted with a key only the client
  holds.
- Caps: 2 GiB per tree, 10 GiB in total (est., set by task 6.6), least recently used first;
  `keep_outputs = false` per host turns it off.
- What comes back from output directories is decided by `pull_files` in `.acola` (none without
  one; change pull-files, task 6.8); kept outputs are for outputs the user also needs locally.
- Rejected: keeping source content as well. It breaks the project's premise (the tree is not
  copied to the host's disk), and predictive push (D12) already covers sources.

### D26. Custom connection commands and forwarded ports

- None of the environment variables is an acola setting, for this or any other setting: settings
  come only from the command line, `.acola` in the tree and `~/.config/acola/config.toml`. The
  exceptions only locate files: `HOME`, and on Linux `XDG_DATA_HOME` for the client's data
  directory (D24's registry), as the XDG convention says. `ACOLA_BLESS` and `ACOLA_TEST_DIR` are
  read by tests, never by acola. The client's variables that RUN carries to the build (D21) are
  the build's, not acola's.
- The ssh command is a setting from the first milestone (M1), as rsync's `-e` is: the
  `--ssh CMD` option, else `ssh_command` per host in the configuration; the default is `ssh`.
  CMD is split into words like a shell would, without running a shell. It names any
  ssh-compatible client and its own options
  (`--ssh "ssh -F ~/.ssh/build_config -i ~/.ssh/build_key"`, Teleport's `tsh ssh`). acola still
  adds its options (master socket, cipher order, `Compression=no`), so every ssh feature stays.
- Word splitting follows the POSIX shell's quoting: blanks separate words, single quotes keep
  everything, double quotes keep everything but `\"`, `\\`, `\$` and `` \` ``, a backslash
  outside quotes keeps the next character, and an unquoted `~` or `~/` at a word's start is the
  home directory; nothing else is expanded. In `~/.config/acola/config.toml`, `ssh_command` and
  `connect` take a list of words or a string split the same way. The first source that sets
  either command decides between ssh and connect; one source setting both is an error.
- `--connect CMD` or `connect` per host names a command that gives a byte stream to a shell on the host on its
  stdin and stdout, such as `virtctl ssh --command`, `kubectl exec -i` or `docker exec -i`. acola
  appends the agent's command line as the last argument. Nothing ssh-specific applies: no master,
  no cipher choice; each lane runs the command again.

```toml
[hosts.vm1]
connect = ["virtctl", "ssh", "-n", "builds", "vmi/vm1", "--local-ssh=false", "--command"]

[hosts.vm2]   # every ssh feature kept: a ProxyCommand in ~/.ssh/config does the same
ssh_command = ["ssh", "-o", "ProxyCommand=virtctl port-forward --stdio=true vmi/vm2.builds 22"]
```

- A ProxyCommand in the user's ssh configuration (`virtctl port-forward --stdio=true`) needs no
  acola setting and keeps the master; the README shows it first.
- Forwarded ports: `address = "127.0.0.1:7700"` per host makes `tcp` connect there instead of to
  the host's name, for a port that `ssh -L`, `kubectl port-forward` or `virtctl port-forward`
  forwards to the listener, which can then bind only the host's loopback
  (`acola-agent --listen 127.0.0.1:7700`). The listener's key is still checked (D17), so a forward
  cannot stand in for another host.
- `forward = ["kubectl", "port-forward", "pod/builder-0", "7700:7700"]` per host lets acola start
  the forward itself: it runs the command, waits until the local port accepts (up to 10 s), keeps
  it for the persist period (remote-build, "Session reuse") and stops it then. Lanes open more
  connections to the same port.
- `tcp-plain` over a forward is allowed in trusted mode only, as anywhere (D19).

### D27. Benchmark corpus and smoke suite

- The smoke suite checks function, the corpus checks performance. The smoke suite
  (`tests/smoke/smoke.sh`, task 1.7) is a small Rust workspace plus the prototype's checks; it
  runs in under 2 minutes over a WAN link and after every task that changes behaviour. Corpus runs take
  from tens of minutes to hours, so they run only when the user confirms them (execution plan,
  Rules).
- `tests/smoke/smoke.sh sshfs/acola HOST` passed in 55–77 s [v] (2026-12-04, from
  the Intel Mac client to the 2-CPU host, 121 ms RTT): 21 checks pass, the workspace's cold build takes about 20 s and
  Ctrl-C ends the remote build in 0.2–0.5 s. One skip: separate stdout and stderr, since the
  prototype sends the build's stdout to stderr. Each tree's checks run as a group of their own,
  side by side; in sequence the suite takes 160 s. In 12 runs, "build stdout does not corrupt
  SFTP" failed once and did not recur.
- `tests/smoke/smoke.sh target/release/acola HOST` with native acola (task 5.7), from the Intel
  Mac client to the many-core host over the internet (about 115 ms RTT), 2026-12-04: 19–22 s in
  the last five runs; every check passes but the three that need `make` or `go`, which the host lacks (C
  build, output-directory build, Go build), and Java is skipped (no `mvn`). With Go 1.27.4 in `~/.acola/env`
  (installed with the `g` version manager) the Go build passes too. With GNU make 4.4.1 built through acola itself (33 s: 2.5 MB read,
  100 results of 5.4 MB written back) every check passes, 0 failed, Java skipped [v].
- [?] In the first two runs a session hung after the build's output until the suite's 120 s
  timeout, and one more did in a manual run; none in about 30 runs since. A likely cause, fixed:
  answers to readahead the build never used stayed queued after BYE, waiting for ACKs the agent
  had stopped sending, and the agent's stdout stayed open in a child, so ssh never saw EOF. The
  client now stops answering at EXIT and drops what is queued, and the agent's link owns its
  stdout, so closing the link ends the stream.
- Over an ssh control master the mux client keeps its own copy of its stdin and stdout until the
  remote command exits, so neither side sees EOF while the other waits [v]: an agent that fails
  before EXIT reports the error and exits without waiting for the client, which then sees the
  connection end (exit 255, the agent's message on stderr, 0.5 s) [v]. After EXIT a signal stops
  the client waiting for the agent's end. A hashed CLOSE_WRITE that cannot be applied is answered
  "have", since the agent waits for every answer before EXIT.

- Projects that take 5 to 10 minutes to build cold on an older Intel Mac client itself, one or more per
  supported tool, pinned by commit in `tests/bench/corpus.toml`, plus acola building itself.
  Candidates, timed in task 1.5; one outside 5–10 minutes is replaced by the next candidate:

| Tool | Project (candidates) | Command | Checks and tests (tool-integration T9, T11) |
|---|---|---|---|
| Cargo (self-hosted) | acola's own workspace | `cargo build --release` | clippy |
| Make, autotools | curl | `./configure --with-openssl && make` | — |
| Make | git | `make` | — |
| CMake, C++ | Protocol Buffers | `cmake -B build && cmake --build build` | clang-tidy |
| Cargo | Nushell, or rust-analyzer | `cargo build --release` | clippy, cargo-audit |
| Go | Prometheus, or Hugo | `go build ./...` | golangci-lint, govulncheck |
| Maven | Apache Maven | `mvn -DskipTests package` | — |
| Gradle | JUnit 5 | `./gradlew assemble` | — |
| npm, TypeScript | the TypeScript compiler | `npm ci && npx hereby local` | tsc, ESLint |
| Bun | a Bun-built project, for example Elysia or Hono's monorepo | `bun install && bun run build` | `bun test` |
| .NET | Jellyfin, or PowerShell | `dotnet build -c Release` | `dotnet format --verify-no-changes` |
| SwiftPM, cross-built for macOS | Apple's Containerization | `swift build -c release --swift-sdk x86_64-apple-macosx` | — |
| Python with native extensions | pydantic-core (maturin), or NumPy (Meson) | `uv build --wheel` | Ruff, mypy, pip-audit |
| all | the whole corpus | — | Trivy, Semgrep |

- Lower bound on the builder VM (32 CPUs, 62 GiB, Ubuntu 26.04, toolchains from apt), 2026-12-04
  [v]: `tests/bench/baseline.sh tests/bench/corpus.toml DIR` clones each project at its pinned
  commit, warms its download caches, empties its build caches, then times a build of a clean tree with every CPU
  in use. Wall seconds: curl 23.4, git 12.4, Protocol Buffers 56.0, Nushell 183.4, Prometheus
  52.0, Apache Maven 23.4, JUnit 5 59.2, TypeScript 21.7, pydantic-core 104.8 (`python3 -m build
  --wheel --no-isolation` with apt's maturin: apt has no uv), Jellyfin 9.1–9.8. Jellyfin 12.x
  needs Roslyn 5.9, newer than Ubuntu's SDK 10.0.115; it builds with SDK 11.0.100 from the
  Ubuntu .NET team's backports PPA (Microsoft's feed has no .NET for Ubuntu 24.04 and later),
  with `global.json` allowed a later major and CA1860 lowered from error, since SDK 11's analyzer
  finds 14 cases SDK 10's did not. Missing: Bun (not in apt), and acola itself (the repository is
  not copied to hosts). For comparison, acola's
  workspace builds in 96.8 s on the Intel Mac client and 35.9 s through acola on the
  many-core host. [?] Which projects take 5–10 minutes on the Intel Mac client (task 1.5's
  selection), and the sshfs and prototype columns.
- A second set, timed when their presets come (tool-integration task 2.4): Meson (GLib), Zig
  (Ghostty), sbt (Cats, or the Scala 3 compiler), Mix
  (Plausible Analytics, with Credo and Dialyzer).
- Later, on hosts that can take them: the Linux kernel (`defconfig`, on a 2-CPU and a many-core
  build host) and the FreeBSD kernel (`GENERIC`, natively on a FreeBSD runner and from Linux through
  `make.py`) (tool-integration T6).
- Download caches warm, build caches clean. Downloaded dependencies (the Cargo registry and git
  checkouts, Go modules, `~/.m2`, the npm cache, NuGet packages, Gradle's downloaded jars and
  wrapper, SwiftPM's repository cache with the checkouts in `.build`) come from the host's own caches, warmed once before timing, so the corpus measures the
  tree's traffic, not the registries'. Caches of compiled output (Go's build cache, Gradle's
  transforms and build cache, any target or object directory outside `$obj`) are emptied before
  every timed build, with Gradle's daemon stopped, so no column reuses an earlier build's work.
  Bun's cache is emptied too, since its row measures Bun's install. The table's Build cache
  column says "warm download", "cold" for Bun, or "—" for a row with neither cache.
  Every timed corpus build is a clean build: "cold" and "warm" in the tasks name the state of
  acola's own caches (metadata cache, kept content, traces), never the build's. The one
  exception is an incremental build after an edit (tasks 6.7 and 10.3, persistent-mode task 5.2),
  which reuses its own previous build's output by design.
- How the corpus is built, queued, re-run and recorded: [tests/bench/README.md](../../../bench/README.md).

### D28. Keeping requests in the kernel

FUSE costs a round trip from the kernel to acola and back for every request that reaches it
(est. 5–20 µs, plus a context switch each way). The aim is that, once a file is known, the build's
system calls never leave the kernel, and that the alternatives without any user-space hop are
measured before they are ruled out.

In order of what they remove, all without root but passthrough and FUSE over io_uring:

| Technique | What stays in the kernel | Where |
|---|---|---|
| Long entry and attribute timeouts with invalidation, negative entries (D10) | repeated `lookup`, `stat` | every FUSE |
| READDIRPLUS with long timeouts: one listing fills the kernel's entries and attributes for a whole directory | the first `lookup` and `stat` of each listed name | Linux, FreeBSD [?] task 9.6 |
| Notify store (D10): pushed content goes straight into the page cache | the first `read` of pushed files | Linux [v] task 1.2 |
| `FOPEN_KEEP_CACHE`, `FOPEN_CACHE_DIR`, writeback cache | reads after open, `readdir`, small writes | Linux; macFUSE in part [?] task 11.3 |
| Passthrough: an open file is backed by a file in tmpfs or staging, read and written by the kernel directly | every `read`, `write` and `mmap` of an open file | Linux 6.9+; registering a backing file needs `CAP_SYS_ADMIN` in the initial user namespace [v] task 9.2 |
| FUSE over io_uring: requests through shared rings, one queue per CPU | the system call per request, wake-ups | Linux 6.14+ with the `fuse` module's `enable_uring` set by root; not in `fuser` (D14) (task 9.2) |
| `splice` on `/dev/fuse` (`FUSE_SPLICE_READ`, `SPLICE_WRITE`, `SPLICE_MOVE`): write data and read replies pass through a pipe as page references | the copy of each read and write body through the agent's buffers | Linux; `fuser` support [?] task 9.2; pays off only for large bodies, so not for files passthrough already serves |

- What reaches acola then is mostly the first `open` of a file not yet fetched, and misses, which
  wait on the network anyway. Task 9.6 measures how many requests and how much time per corpus
  build go to acola after a warm start; the alternatives below are prototyped only if that time
  is a real share of the build.
- Measured (task 9.6, 2026-12-14; table in tests/bench/fuse-requests.md) [v]: on
  the LAN with every option of D10 on, what reached acola was open, flush and release of files
  already present: 97–100% of requests on curl, Protocol Buffers, Linux and FreeBSD (Linux
  `allmodconfig`: 171M requests in 1450 s, 39% of its wall summed in replies, 2.7–3.1 µs each in
  the agent). Lookups were 0.1–2% (READDIRPLUS fills the kernel's entries), and reads were few and
  waited on the network. Cold and warm runs sent the same requests: the agent's store and
  metadata live for one session.
- So the first cut is inside FUSE: FLUSH answered ENOSYS (fuse-dispatch F4) removes a third of
  them, without root. The open and release of read-only files stay, since `NO_OPEN_SUPPORT` is
  per connection and opens for writing need their handle (D13). Tasks 9.8, 9.10 and 9.11 are
  decided on what one hop costs: fuse-dispatch task 1.7 measures Linux with FLUSH off and
  task 9.9 with more queues; only if Linux `defconfig` then stays more than 3% over Local with
  open and release as its requests is 9.8 prototyped (no root), then 9.10, and 9.11 only if both
  fall short. Measured (fuse-dispatch task 1.7, 2026-12-14) [v]: without FLUSH, Linux
  `defconfig` sent 9.0M requests instead of 13.5M and took 115.4–115.7 s instead of 117.0–117.1 s
  (−1.3%), `allmodconfig` 114M instead of 171M and 1420–1422 s instead of 1450–1459 s
  (−2.0 to −2.5%); about 0.3–0.6 µs of wall per hop. Linux stays 9–10% over Local (105.2 s,
  1299.5 s), and open and release are 99.5% of its requests, so 9.8 gets a prototype. By the same
  rate, removing every open and release would save at most ~3 s (2.6%) on `defconfig` and ~65 s
  (4.6%) on `allmodconfig`; the rest of the gap is mostly data reads (5.8 s and 68 s of stall).
  The maintainer deferred 9.8 for that ceiling (2026-12-15), and 9.10 and 9.11 with it.
  9.7 is not prototyped: seccomp would send every `openat` and `statx` to the agent,
  including the lookups and attributes the kernel now answers, so it adds hops where FUSE has
  none.
- Checked (task 9.2, 2026-12-15, the development host, kernel 7.0; `tests/checks/passthrough`)
  [v]: the kernel offers `FUSE_PASSTHROUGH` to any mount, but `FUSE_DEV_IOC_BACKING_OPEN` fails
  with EPERM in the agent script's user namespace, whose root counts only there; as root it
  works. A 1 GiB file on tmpfs read through the mount with passthrough: 5.5–7.0 GB/s, the same as
  the backing file, and no READ reached the file system; without it 2.2–3.0 GB/s in 8192 READs.
  `mmap` ran at the backing file's rate either way once the page cache held the file. The
  kernel has FUSE over io_uring built in with `enable_uring` off; `fuser` 0.19 has no `splice`
  and no io_uring. So 9.2's paths serve only an agent running as root.
- Measured (fuse-uring task 1.3, 2026-12-15, the many-core build host over the LAN, kernel 7.0
  with `enable_uring` set, warm, one queue, runs alternating): FUSE over io_uring needs no
  capability, only root's `enable_uring`, and cut the time to reply summed over requests to a
  third (Linux `defconfig` 30.9–32.2 s to 10.2–11.1 s; curl 1.42–1.58 s to 0.70–0.80 s), but
  not the wall time (Linux 115.3–116.1 s off, 116.1–116.6 s on; curl 24.5–24.8 s either way):
  the build does not wait on the agent's dispatch. The agent uses it wherever offered, without
  a setting (the maintainer, 2026-12-15), but only when built with it: compiled out until a
  `fuser` release has the transport (D14).
- Measured (fuse-no-open task 1.5, 2026-12-15, same host and link, warm, runs alternating) [v]:
  with OPEN and RELEASE kept in the kernel (`NO_OPEN_SUPPORT`), Linux `defconfig` sent 48k
  requests instead of 9.0M and took 109.9–111.0 s instead of 116.1–116.8 s (−5.4%),
  `allmodconfig` 0.30–0.32M instead of 114M and 1365.0–1367.3 s instead of 1460.7–1465.6 s
  (−6.6%); curl 4.4–4.7k instead of 100k, 24.5–24.8 s either way. The agent's CPU fell from 33%
  to 2%, and with it the data stall (`defconfig` 6.3–6.9 s to 4.6–5.2 s, `allmodconfig` 77 s to
  50 s), so the saving exceeds the ceiling estimated from the hop alone. Linux now stays 4–5%
  over Local (105.2 s, 1299.5 s). With io_uring on or off the wall times match (109.9–110.2 s
  against 109.9–111.0 s).
- On the data path, `splice` and `sendfile` carry only raw frames acola does not compress, hash
  or encrypt in user space (D18's zero copy; never over ssh or rustls), on Linux behind D22; task
  8.11 measures them.

Without any user-space hop, considered (each needs root, so a host where the user has root, never
an ordinary account):

| Alternative | How it works | Against |
|---|---|---|
| fanotify pre-content events on a real file system (the "HSM" hooks) | the agent lays the tree out on ext4, XFS or tmpfs with empty placeholder files; the first access to a file blocks until the agent fills it; afterwards the kernel serves it natively | Linux 6.14+ [?] task 9.10; needs `CAP_SYS_ADMIN`; names must all exist up front (no hook for lookups), so the whole listing comes first, which D2 avoids; content lands on disk unless the file system is tmpfs |
| EROFS over fscache on demand (Nydus's path) | acola writes an EROFS metadata image of the tree; data blobs are fetched by the agent on demand through cachefiles; the kernel serves everything from the page cache | root; one image per snapshot of the tree, so local edits mean a new image or an overlay on top; cachefiles keeps data on disk (encrypt or tmpfs) |
| composefs (EROFS metadata, overlayfs, content-addressed backing files) | the tree as an image whose files point to content files fetched by id | root for EROFS mounts [?]; content files must be present before a file opens, so no lazy loading without fanotify |
| ublk with a file-system image | a block device served by the agent over io_uring, with EROFS or ext4 on it; the kernel's file-system code does all metadata work, only missing blocks reach the agent | root to mount; the tree must be laid out as an image first |
| virtiofs with DAX | builds in a microVM; the host's virtiofs daemon maps file pages into the guest's memory | a VM per build or session; the daemon is still user space, but the guest reads mapped pages without requests |
| FUSE-BPF | BPF programs answer lookups and attributes in the kernel and pass I/O to backing files | not in mainline Linux (Android) [?] |
| acola's own kernel file system (a Linux VFS module, `acolafs`) | the module keeps acola's model in the kernel: whole-directory replies go into the dentry and inode caches, pushed content into the page cache, invalidations apply in place; only misses go to the agent, through a shared-memory ring, and data could even arrive by kTLS sockets owned by the module | root to load it, a module per kernel version, signing under Secure Boot, a kernel crash takes the host down, Linux only (FreeBSD would need its own) |

A custom kernel file system removes FUSE's generic protocol and lets acola decide what the
kernel caches ahead of requests, which FUSE's notify messages do only in part. It is the most
work and the most risk, so it is worth it only for a fleet of hosts acola's operator controls,
and only if task 9.6 shows the user-space share is large after the first table's techniques.
Task 9.11 prototypes the miss path (lookups and reads through a ring) to measure the gain.

Purely in user space, with no kernel file system at all (no root):

| Approach | How it works | Against |
|---|---|---|
| seccomp user notification with fd injection (Linux 5.9+) | path-based calls of the build (`openat`, `statx`, `access`, `readlink`, `execve`) stop in the kernel and wake the agent, which opens the file in a tmpfs it fills on demand and injects the descriptor (`SECCOMP_IOCTL_NOTIF_ADDFD`); reads, `getdents` and `mmap` on that descriptor then run natively | a BPF filter cannot read path strings, so every path-based call of every path goes to the agent, including repeats that FUSE answers from the dentry cache; io_uring's file operations bypass seccomp, so it must be blocked for the build; many calls to cover (`openat2`, `*at` variants, `execveat`) |
| `LD_PRELOAD` interposition | the C library's file calls are answered in the build's own processes, from memory shared with the agent | static binaries and direct system calls bypass it; evaluated below as a fast path on top of FUSE, not a replacement |
| ptrace (as PRoot does) | the agent edits each system call | two context switches per call; several times slower on builds |
| A user-space kernel (gVisor's `runsc --rootless`) | the build runs on gVisor's own VFS in user space, with files served by acola | every system call of the build is handled in user space, a large overhead on compiler workloads [?]; its value is sandboxing, which servers could use separately |

- None of these takes the kernel–user-space hop away: they move it from the file system to the
  system-call boundary, where the kernel's caches no longer help. seccomp with fd injection is the
  best of them, since reads stay native; task 9.7 measures it against FUSE on a many-core build host.

#### `LD_PRELOAD` as a fast path

Builds whose binaries are static (the Go toolchain, `-static` musl tools) are not served by it;
they keep using FUSE, and so does everything else the library does not cover. FUSE stays the
ground truth, so a call the library misses is slower, never wrong.

- `libacola_preload.so` is set in the build's `LD_PRELOAD` by the agent. It maps a read-only
  table the agent shares (a `memfd`): path → attributes, state and, for content already in the RAM
  store, the backing file in the session's tmpfs. Entries carry a generation, read under a seqlock,
  so invalidations (D10) apply without locks in the build.
- Answered in process, with no system call: `stat`, `lstat`, `fstatat`, `statx`, `access`,
  `faccessat`, `readlink` of known names, and negative lookups. `open` and `fopen` for reading
  of a file whose content is present open the tmpfs backing file directly: reads and `mmap` then
  run at tmpfs speed with no FUSE request, on every kernel (passthrough needs Linux 6.9+, and
  FreeBSD and macOS hosts have none).
- Left to FUSE: opens for writing (outputs must be journaled, D13), directories (`opendir` and
  `getdents`; READDIRPLUS already keeps them in the kernel), unknown names and misses.
- Identity: a descriptor opened on a backing file would show tmpfs's device and inode, so the
  library tracks the descriptors it opened and answers `fstat`, `readlink("/proc/self/fd/N")` and
  `realpath` on them with the mount's identity and path; tools that compare `st_dev`/`st_ino`
  (`cp`, `make`, `git`) see one file. `dup`, `fork` and `exec` keep the table consistent (it lives
  in the shared mapping, keyed by descriptor and pid).
- Coverage: glibc's internal calls do not go through the interposed symbols (`fopen` does not
  call `open`), so each entry point is wrapped on its own: the `open`, `stat` and `access`
  families with their `64` and `*at` variants, `fopen`, `freopen`, `realpath`, `canonicalize_file_name`.
  musl's dynamic binaries need their own symbol list [?] task 9.8.
- Where it does not apply, silently: static binaries; set-uid binaries (the loader ignores
  `LD_PRELOAD`); builds that clear the environment (`env -i`, some sandboxes); direct system
  calls (Go's runtime even in dynamic binaries). On macOS hosts, `DYLD_INSERT_LIBRARIES` is
  stripped for SIP-protected binaries (`/bin/sh`, `/usr/bin/*`) and for hardened-runtime binaries
  without the entitlement, so it helps Homebrew and toolchain binaries only. FreeBSD's loader
  takes `LD_PRELOAD` as Linux's does.
- What it saves: a stat that FUSE's caches answer costs about 1 µs in the kernel (est.); from the
  shared table, under 0.1 µs. The bigger saving is the first `open` of a known file (one FUSE
  request, est. 10–20 µs) and reads where passthrough is missing. Task 9.8 measures it on a many-core build host.
- Risk: an interposition bug gives a wrong answer, not an error. `ACOLA_PRELOAD_CHECK=1` makes the
  library ask FUSE as well and abort on any difference; the corpus runs with it in task 9.8, and
  the same-results check (project-requirements task 1.1) runs with the library on.

#### The miss path without user space

A kernel file system (`acolafs`, above) still sends misses to the agent in user space, and the
agent to the network. A kernel module can own sockets itself (`sock_create_kern`), as NFS, SMB,
Ceph and 9p do, so the miss path could stay in the kernel:

- Encryption: kTLS encrypts and decrypts TLS records in the kernel, and the handshake is done in
  user space once per connection through the kernel's handshake upcall (`net/handshake`, Linux
  6.5+, used by NFS over TLS with `tlshd`). ssh cannot run in the kernel, so this applies only to
  direct sockets (D16, D17) and trusted mode, never to the ssh path, which already crosses user
  space twice (agent and ssh).
- Design: the module owns one data lane with kTLS for demand reads and listings; the agent keeps
  control, pushes and the journal, and hands the lane to the module after the handshake.
- What it gains: user-space hops on a miss cost about 20–40 µs together (FUSE request and reply,
  the socket send and the wake-up on the reply; est.). Against a 121 ms WAN round trip that is
  0.03%; on a LAN with 100–500 µs round trips, 4–30%; on a 25 µs link, most of the time.
- A user-space alternative with the same effect: FUSE over io_uring (task 9.2) and the lane's
  socket on one ring, with a polling thread (`SQPOLL`) and busy polling on the socket, removes the
  context switches and system calls at the cost of a core spinning while builds run. It needs no
  module and works with rustls.
- NFS or SMB from the local machine instead, with the kernel's own clients: rejected. A round trip
  per lookup and per open (NFSv4 compounds help only in part), no prediction or push, root to
  mount on the host, and a server exported from the user's machine.
- Verdict: only for a LAN with direct sockets, and only after the polling variant has been
  measured; task 9.11 adds a kTLS lane to the `acolafs` prototype to compare the two.

- Verdict for now: FUSE with the techniques of the first table, everywhere; seccomp interception
  and a custom kernel module only if tasks 9.7 and 9.11 show a clear gain; the `LD_PRELOAD` fast
  path if task 9.8 shows one on dynamic toolchains, on every host system. fanotify pre-content
  on tmpfs is the strongest candidate for servers with root: placeholders cost nothing on tmpfs,
  content stays in RAM, and the metadata cache makes the up-front listing cheap on warm starts.
  Task 9.10 prototypes it on a host with root and a 6.14+ kernel, and compares it with FUSE on the
  corpus.

## Messages

All integers are varints; ids are NodeRefs or remote ids; `req` pairs a reply with its request.

Local → remote:

| Frame | Class | Body |
|---|---|---|
| HELLO | C0 | version, capabilities, session token, tree id, cache key, root NodeRef and attributes, journal token; tagged: the message codes it decodes (D5) |
| RUN | C0 | argv, working directory, environment variables (D21) |
| SIGNAL | C0 | INT, TERM or HUP (D21) |
| CONNECT | C0 | first frame on a direct socket: a new session, or a lane number and the lane token (also the first frame of an ssh lane, D4); with `tcp-plain` also the client's key and a nonce (D17) |
| AUTH | C0 | `tcp-plain` only: signature over both nonces and both keys (D17) |
| CACHE_DELTA | C0 | base token, new token, items: (NodeRef, scope: attrs, data, listing or subtree), last flag |
| DIR | C1 or C3 | req or push flag, dir, version, page, last flag, entries: name, NodeRef, kind, mode, size, mtime, ctime, nlink, birth time, link target |
| ENTRY | C1 | req, dir, name, entry or absent |
| ATTR | C1 | req, NodeRef, attributes |
| DATA | C2 or C4 | req or push flag, NodeRef, version, offset, eof and raw flags, bytes |
| PLAN | C3 | items: kind (listing or data), NodeRef, version, size |
| INVAL | C0 | items: NodeRef, scope, new attributes if known |
| VALID | C1 | req, changed NodeRefs |
| APPLIED | C0 | journal sequence applied, errors, each output's local NodeRef and version (D25) |
| ERR | C1 | req, errno |
| ACK, PING, PONG, BYE | C0 | lane bytes, decompression rate (D6); timestamps |

Remote → local:

| Frame | Class | Body |
|---|---|---|
| HELLO | U0 | version, capabilities, system and architecture (D23), CPU crypto features (D20), cache token or none, staging free space, lane token on a direct socket; tagged: the message codes it decodes (D5) |
| AUTH | U0 | `tcp-plain` only: the listener's nonce and signature (D17) |
| IO | U1 | stream (stdout or stderr), bytes (D21) |
| GETDIR | U1 | req, dir, cached version if any, wanted name |
| LOOKUP | U1 | req, dir, name |
| GETATTR | U1 | req, NodeRef |
| READ | U1 | req, NodeRef, version, offset, length, whole-file flag |
| PROMOTE | U1 | items |
| VALIDATE | U1 | req, (NodeRef, version) pairs |
| TOUCH | U2 | (ms since start, NodeRef, kind, process count) |
| HAVE, DECLINE | U2 | items |
| CREATE, MKDIR, SYMLINK, LINK, UNLINK, RMDIR, RENAME, SETATTR | U3 | journal sequence, parent and name, object, mode, size, times, flags |
| CLOSE_WRITE | U3 | journal sequence, object, content id, size, BLAKE3 for ≥ 1 MiB |
| WDATA | U4 | content id, offset, bytes |
| EXIT | U0 | exit code or signal, statistics, new cache token; sent after the last IO frame |
| PLAIN | U0 | the build runs without the overlay: results after the given journal operation need no sync (change overlay-mode V5); optional |
| ACK, PING, PONG, BYE | U0 | as above |

## Expected costs on a WAN link (121 ms, ~6 MB/s)

| First access | sshfs [v] | Native, no cache or trace (est.) | Native, warm (est.) |
|---|---|---|---|
| Existing name in a new directory | 133 ms per name | 121 ms per directory, then 0 | 0 (cached listing) |
| Missing name | 133 ms each time | 0 once the listing is there | 0 |
| Open + read, small file | ≈ 220 ms | ≈ 121 ms | 0 when pushed in time |
| 8 MiB sequential read | 3.1 s | ≈ 1.6 s (link rate) | same, overlapped with the build |

## Risks / Trade-offs

- [First build of a new project, no trace] → structure and reference predictors; a miss costs one
  round trip, not three.
- [Journal history gaps, which FSEvents does not report] → a new volume UUID drops the cache, and
  a missing coverage marker turns the start into VALIDATE (D11).
- [A watcher that drops events: inotify out of watches or queue, a full ReadDirectoryChangesW
  buffer] → on macOS history from the last id; elsewhere VALIDATE of the tree (D22).
- [One FUSE dispatch thread saturates on many-core hosts] → seen with trivial requests (task 1.2,
  D10); cloned queues (tasks 9.1, 9.9).
- [Nagle on non-tty ssh sessions] → not seen on either host (task 1.3); sockets acola owns set
  TCP_NODELAY.
- [Remote RAM on small hosts (the 2-CPU host: 7 GiB)] → content store cap; pushes stop when it is full.
- [Case and Unicode normalization: a Mac usually folds both, Linux neither] → names are used as
  stored; a lookup that works only on a Mac fails on the build host, as it would on any Linux;
  write collisions are reported (exit 70).
- [Tree metadata on the build host's disk] → encrypted, key kept locally.
- [Staged outputs on the build host's disk] → same exposure as output directories: owner-only
  files in a 0700 directory of the session, removed when it ends (D13).
- [Trusted mode on a network that is not trusted] → opt-in per run or per host, never automatic,
  and a warning.
- [UDP blocked or throttled, as on many corporate networks] → `auto` never uses QUIC (D16); it
  tries TCP, then stays on ssh.
- [Build hosts that open only port 22, like the 2-CPU host] → socket modes are optional; ssh does
  everything.
- [A listener open to the network] → it binds only the configured addresses, reads nothing before
  both keys are checked, and slows down failed handshakes (D17).
- [A socket session's environment differs from an ssh session's] → it starts the command as sshd
  does; task 8.1 compares the two.
- [Cipher table wrong or missing for an ssh build] → OpenSSH's own order; `--stats` shows the CPU
  per GB of ssh and sshd.
- [Reordering across lanes] → versions on every reply; journal on one lane.
- [Much more code than the prototype] → milestones with gates; `sshfs/` stays as the fallback.

## Migration Plan

ssh comes first: M1–M4 make the ssh path fast, and direct sockets follow in M5.

- M1, demand only, over ssh (D1–D10, D13, D21, D24, and D23's Linux column): passes the ported
  smoke suite, and is faster than `sshfs/` on every corpus project from an older Intel Mac client to
  a build host over a WAN link, the environment at hand; modern machines repeat the gate later (task 11.2).
  - [v] 2026-12-05, from the Intel Mac client to the builder VM over the internet (113 ms RTT),
    clean builds, wall seconds, `sshfs/acola` against native acola @ 7cbc3a2 (tests/bench/BENCHMARKS-32cpu.md):
    acola 54.0 / 38.0, curl 750.0 / 76.0, Protocol Buffers 1044.0 / 72.0, Nushell 1887.0 / 404.0,
    Prometheus 1170.0 / 296.0, pydantic-core 196.0 / 132.0, TypeScript with npm 120.0 / 24.0 and
    with Bun 109.0 / 22.0. Native acola is faster on all 8, by 1.4–14.5×. The other rows have no
    WAN `sshfs/` time: the maintainer skipped them, since each takes hours. git, Maven, JUnit 5 and
    Jellyfin fail through native acola until the descriptor and read-after-write fixes (D13).
- M2: remote metadata cache (D11) and kept outputs (D25). Tree identity (D24) comes with M1.
- M3: trace-driven push. M4: changed-file, reference and structure predictors.
- M5: socket transports without ssh: the listener and its keys, `tcp` and `tcp-plain`, trusted
  mode and the LAN profile (D16–D19, without QUIC).
- M6: scale-out (multi-queue FUSE, lanes, passthrough), only where the gates call for it, and the
  QUIC decision (task 9.4).
- `sshfs/` stays until M3. Then the native version becomes the default, and whether `sshfs/` stays
  as a fallback is decided then.
- After M6: the changes persistent-mode, server-mode and cluster-mode, in that order
  (project-requirements P2). They reuse this change's protocol and agent, and add their messages
  under new protocol versions.

## Open Questions

- Which FreeBSD and macOS build hosts, for D23's other columns (task 11.3)?
- Which Apple Silicon Mac and which modern Intel machine run the local-side measurements (tasks 1.6
  and 3.2) and the performance gates?
- Socket modes on a host that opens only port 22 need one inbound port (security group or host
  firewall) or an ssh-forwarded port, and the listener running there.
- Default values (whole-file limit, horizon, waste budget, store sizes) are tuned from `--stats` on
  the corpus.
