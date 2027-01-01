//! The message table: every field enum, record and message of both directions. Codecs, property
//! tests, the fuzz target and `docs/protocol.md` are generated from it.
//!
//! Fields are encoded in the order listed; the encoding and evolution rules are in
//! `protocol.md`. A row with two classes `[reply | push]` uses the first when its `req` is set.

use crate::wire::{NodeRef, Secret, SecretBytes};

protocol! {
    enums {
        /// File type of an object.
        Kind {
            File = 1,
            Dir = 2,
            Symlink = 3,
            Fifo = 4,
            Socket = 5,
            CharDevice = 6,
            BlockDevice = 7,
        }
        /// What an invalidation or cache delta item covers (D11).
        Scope {
            /// Attributes only.
            Attrs = 1,
            /// Content and attributes.
            Data = 2,
            /// The directory listing.
            Listing = 3,
            /// Everything at and below the object.
            Subtree = 4,
        }
        /// What a predicted item or a touch is about (D12).
        ItemKind {
            Listing = 1,
            Data = 2,
        }
        /// An output stream of the build (D21). 0 stays free for stdin.
        Stream {
            Stdout = 1,
            Stderr = 2,
        }
        /// Which files of a `pull_files` entry come back (change pull-files P2).
        PullKind {
            Any = 1,
            /// An execute bit or `.exe`, not a library.
            Executable = 2,
            /// `.so`, `.so.N`, `.dylib`, `.dll`, `.a`, `.lib`, `.rlib`.
            Library = 3,
            /// An executable or a library.
            Artifact = 4,
        }
        /// A signal for the build's process group (D21), by its POSIX number.
        SigNum {
            Hup = 1,
            Int = 2,
            Term = 15,
        }
    }

    records {
        /// Attributes of an object. Its version (D3) is `ctime`.
        Attr<'a> {
            kind: Kind,
            /// Permission bits (`st_mode & 0o7777`).
            mode: u32,
            size: u64,
            mtime: i64,
            ctime: i64,
            nlink: u32,
            /// Birth time, where the file system has one.
            birth: Option<i64>,
            /// Symlink target; empty for other kinds.
            target: &'a [u8],
        }
        /// One entry of a directory listing.
        Entry<'a> {
            name: &'a [u8],
            node: NodeRef,
            attr: Attr<'a>,
        }
        /// An object and its attributes.
        NodeAttr<'a> {
            node: NodeRef,
            attr: Attr<'a>,
        }
        /// Position in the local change journal (D11): FSEvents event id on macOS.
        JournalToken {
            /// Volume UUID.
            volume: [u8; 16],
            position: u64,
        }
        /// An environment variable for RUN.
        EnvVar<'a> {
            name: &'a [u8],
            value: &'a [u8],
        }
        /// An entry of `.acola`'s `pull_files` for RUN (change pull-files P2).
        PullFile<'a> {
            /// A glob relative to the tree root; `!` first excludes.
            pattern: &'a [u8],
            kind: PullKind,
        }
        /// A lane joining an existing session (D17).
        LaneJoin {
            /// Lane number, 1 or more.
            lane: u32,
            /// The lane token the session's HELLO gave.
            token: Secret<32>,
        }
        /// `tcp-plain` only: the client's Ed25519 public key and its nonce (D17).
        PlainKey {
            key: [u8; 32],
            nonce: [u8; 32],
        }
        DeltaItem {
            node: NodeRef,
            scope: Scope,
        }
        Invalidation<'a> {
            node: NodeRef,
            scope: Scope,
            /// New attributes, when known.
            attr: Option<Attr<'a>>,
        }
        /// An item a PLAN announces (D12).
        PlanItem {
            kind: ItemKind,
            node: NodeRef,
            version: u64,
            size: u64,
        }
        /// A reference to a PLAN item.
        PlanKey {
            kind: ItemKind,
            node: NodeRef,
            version: u64,
        }
        NodeVersion {
            node: NodeRef,
            version: u64,
        }
        /// A journal operation the local side could not apply (exit 70, D13).
        ApplyError<'a> {
            seq: u64,
            errno: u32,
            detail: &'a [u8],
        }
        /// An applied output, for kept outputs (D25).
        AppliedOutput {
            /// CLOSE_WRITE's content id.
            content: u64,
            /// Local NodeRef after the apply.
            node: NodeRef,
            /// Local version after the apply.
            version: u64,
        }
        /// A piece of DELTA.
        DeltaPiece<'a> {
            literal: &'a [u8],
            block: u64,
            blocks: u64,
        }
        /// The answer to a CLOSE_WRITE that carried a hash (D13).
        HashAnswer {
            content: u64,
            /// The target already holds this content: the remote sends no WDATA for it.
            have: bool,
        }
        /// A first touch of an item by the build (D12).
        TouchItem {
            /// Milliseconds since the session started.
            ms: u64,
            node: NodeRef,
            kind: ItemKind,
            /// Processes that touched it so far.
            procs: u32,
        }
        /// A named counter in EXIT's statistics (D15). `fuse_skipped OPTION`, value 1, names a
        /// FUSE option the agent's kernel did not grant (`FUSE_SKIPPED`).
        Stat<'a> {
            name: &'a [u8],
            value: u64,
        }
        /// An operation of the build that waited on the link, in EXIT (D15).
        Wait {
            /// The directory of a listing wait, the file of a data wait.
            node: NodeRef,
            kind: ItemKind,
            /// Microseconds since the agent's file system started.
            start_us: u64,
            wait_us: u64,
        }

        /// What a peer offers; the first field of both HELLOs. Its layout never changes, so
        /// `HelloHead::peek` reads it alone.
        HelloHead<'a> {
            /// Protocol version spoken.
            version: u32,
            /// Oldest peer protocol version accepted.
            min_version: u32,
            /// Release, e.g. `0.1.0`, for error messages.
            release: &'a [u8],
            /// Capability bits offered (`hello::CAPABILITIES`).
            capabilities: u64,
        }

        /// A user name and its secret, for one server (change git-source G7).
        Login<'a> {
            user: &'a [u8],
            secret: SecretBytes<'a>,
        }

        // ---- shared bodies ----
        /// Bytes received on a lane, every 16 KiB or 5 ms (D8).
        Ack {
            lane: u32,
            /// Bytes received on this lane since it opened.
            received: u64,
            /// The receiver's decompression rate in bytes per second, 0 if unknown (D6).
            decompress_rate: u64,
        }
        Ping {
            seq: u64,
            /// Sender's wall clock.
            time: i64,
        }
        Pong {
            seq: u64,
            /// PING's `time`.
            echo: i64,
            /// Responder's wall clock; gives the clock offset (D13).
            time: i64,
        }
        /// End of the session.
        Bye {}

        // ---- local → remote bodies ----
        LocalHello<'a> {
            /// Never moves (D5).
            head: HelloHead<'a>,
            /// Identifies the session to its lanes (D4).
            session_token: Secret<32>,
            /// Tree id (D24).
            tree_id: [u8; 16],
            /// Per-tree key of the metadata cache and kept outputs (D11, D25); AES-128-GCM uses
            /// its first 16 bytes.
            cache_key: Secret<32>,
            root: NodeRef,
            root_attr: Attr<'a>,
            /// Local journal position now; none where there is no persistent journal.
            journal: Option<JournalToken>;
            /// Remote → local message codes the client decodes (`hello::Codes`); absent: protocol
            /// 1's. Tag 1 is kept for capabilities past 64 bits.
            2 => decodes: [u8; 32],
            /// The content store's size in bytes, from the host's `store_size` setting, which the
            /// agent bounds; absent: the agent's default.
            3 => store_size: u64,
            /// Readers of `/dev/fuse`, from the host's `fuse_queues` setting; 0: one per online
            /// CPU; absent: the agent's default (fuse-dispatch F2).
            4 => fuse_queues: u32,
            /// Extra lanes the client wants (D4); absent: none.
            5 => lanes: u32,
        }
        /// First frame on a direct socket (D17).
        Connect {
            /// None starts a new session.
            lane: Option<LaneJoin>,
            /// `tcp-plain` only.
            plain: Option<PlainKey>,
        }
        /// `tcp-plain` only: the client's signature over both nonces and both keys (D17).
        LocalAuth {
            signature: [u8; 64],
        }
        /// The command (D21).
        Run<'a> {
            argv: Vec<&'a [u8]>,
            /// Working directory.
            cwd: NodeRef,
            env: Vec<EnvVar<'a>>;
            /// The client's umask, which the build runs under; absent: the agent's own.
            1 => umask: u32,
            /// Log the build's waits on the link and send them in EXIT (push hints); absent:
            /// none.
            2 => log_waits: bool,
            /// The client asks for the overlay mode: neither `.acola` nor the host's entry in
            /// `config.toml` sets `overlay = false`, and the session is not read-only
            /// (overlay-mode V1). Absent: a client before the mode, which sends no outputs either.
            3 => overlay: bool,
            /// In-tree output directories of `.acola`, resolved, relative to the tree root
            /// (overlay-mode V2); absent: none.
            4 => outputs: Vec<&'a [u8]>,
            /// File globs of `.acola`'s `!` entries of `pull_files` outside output directories
            /// (overlay-mode V2, pull-list L2); absent: none.
            5 => output_globs: Vec<&'a [u8]>,
            /// `.acola`'s pull rules, in order (changes pull-files, pull-list): files of what
            /// stays on the host that come back after the build; absent: none.
            6 => pull_files: Vec<PullFile<'a>>,
            /// The client's canonical tree root path, for the build to see the tree at (change
            /// same-path); absent: the host path.
            8 => same_path: &'a [u8],
            /// `same_path` was set in `.acola` or `config.toml`, not taken by default.
            9 => same_path_explicit: bool,
            /// `overlay = true` in the host's entry of `config.toml`: the overlay mode may run
            /// where the agent needs the host's word for it (change freebsd-overlay G7); absent:
            /// not given.
            10 => host_overlay: bool,
            /// `overlay = true` set in `.acola`, not taken by default (overlay-mode V1); absent:
            /// not set.
            11 => overlay_explicit: bool,
            /// `git_index` in `.acola`: git indexes are matched with the mount (change git-index
            /// GI6); absent: they are.
            12 => git_index: bool,
        }
        Signal {
            signal: SigNum,
        }
        /// Invalidations since the token the remote confirmed (D11).
        CacheDelta {
            base: JournalToken,
            new: JournalToken,
            items: Vec<DeltaItem>,
            /// The delta is complete.
            last: bool,
        }
        /// A directory listing, or one page of it (D1).
        Dir<'a> {
            /// The GETDIR this answers; none for a push.
            req: Option<u64>,
            dir: NodeRef,
            version: u64,
            /// Page number, from 0.
            page: u32,
            last: bool,
            entries: Vec<Entry<'a>>,
        }
        /// Answer to LOOKUP.
        EntryReply<'a> {
            req: u64,
            dir: NodeRef,
            name: &'a [u8],
            /// None: the name is absent.
            found: Option<NodeAttr<'a>>,
        }
        /// Answer to GETATTR.
        AttrReply<'a> {
            req: u64,
            node: NodeRef,
            attr: Attr<'a>,
        }
        Data<'a> {
            /// The READ this answers; none for a push.
            req: Option<u64>,
            node: NodeRef,
            version: u64,
            offset: u64,
            /// The bytes end at the end of the file.
            eof: bool,
            /// The content does not compress (known format or failed probe, D6): the link sends
            /// it raw.
            raw: bool,
            /// Content, last so it can be sent from the file's buffer.
            bytes: &'a [u8],
        }
        Plan {
            items: Vec<PlanItem>,
        }
        Inval<'a> {
            items: Vec<Invalidation<'a>>,
        }
        /// Answer to VALIDATE.
        Valid {
            req: u64,
            changed: Vec<NodeRef>,
        }
        Applied<'a> {
            /// Journal operations up to this sequence number are applied.
            seq: u64,
            errors: Vec<ApplyError<'a>>,
            outputs: Vec<AppliedOutput>,
            /// Answers to CLOSE_WRITEs with a hash, each once.
            hashed: Vec<HashAnswer>,
        }
        /// The answer to a CLOSE_WRITE that asked for a delta, when the content replaces a
        /// client file (delta-copy-back D3): the file's block sums.
        Signature<'a> {
            content: u64,
            /// The client file's size.
            size: u64,
            /// Block size; the last block may be shorter.
            block: u32,
            /// Per block: the rolling sum (4 bytes, little-endian), then 16 bytes of BLAKE3.
            sums: &'a [u8],
        }
        /// The client is done with a delta: placed, dropped, or `refetch` (the result did not
        /// match its hash, or the client file changed): the agent then sends the whole file.
        DeltaEnd {
            content: u64,
            refetch: bool,
        }
        /// Trees of the client whose folder is deleted: the agent removes the state it holds of
        /// them (change deleted-trees C1, C4).
        DeletedTrees {
            /// Tree ids, at most `DELETED_TREES_MAX` in a message.
            ids: Vec<[u8; 16]>,
        }
        ErrReply {
            req: u64,
            /// Linux errno.
            errno: u32,
        }

        /// A build of a repository's commit, which the agent fetches itself (change git-source
        /// G1, G6). Sent after HELLO, before RUN.
        GitSource<'a> {
            /// An `https://` URL without a user or password.
            url: &'a [u8],
            /// A full commit hash, a branch or a tag.
            rev: &'a [u8],
        }
        /// The answer to CRED_NEEDED (G7).
        Cred<'a> {
            /// CRED_NEEDED's server.
            server: &'a [u8],
            /// None: the client has no credential for it.
            login: Option<Login<'a>>,
        }

        // ---- remote → local bodies ----
        RemoteHello<'a> {
            /// Never moves (D5).
            head: HelloHead<'a>,
            /// `uname -s` (D23).
            system: &'a [u8],
            /// `uname -m`.
            arch: &'a [u8],
            /// CPU crypto features (`cpu` bits, D20).
            cpu: u32,
            /// Token of the metadata cache; none when there is no cache (D11).
            cache: Option<JournalToken>,
            /// Free bytes in staging.
            staging_free: u64,
            /// The token further lanes present in CONNECT (D4, D17): on a direct socket, and
            /// over ssh when the client asked for lanes and the agent opened a lane socket.
            lane_token: Option<Secret<32>>;
            /// Local → remote message codes the agent decodes (`hello::Codes`); absent: protocol
            /// 1's. Tag 1 is kept for capabilities past 64 bits.
            2 => decodes: [u8; 32],
            /// Over ssh: the path of the agent's lane socket (D4); absent: no extra lanes.
            3 => lane_socket: &'a [u8],
            /// The agent's wall clock when it answered (`wire_time`), for the client's clock
            /// skew check (change clock-skew K1); absent: not sent.
            4 => time: i64,
        }
        /// `tcp-plain` only: the listener's nonce and signature (D17).
        RemoteAuth {
            nonce: [u8; 32],
            signature: [u8; 64],
        }
        /// Build output, at most 16 KiB per frame (D21).
        Io<'a> {
            stream: Stream,
            bytes: &'a [u8],
        }
        GetDir<'a> {
            req: u64,
            dir: NodeRef,
            /// Version of the listing the remote already has.
            cached: Option<u64>,
            /// The name being looked up: its page goes first.
            wanted: Option<&'a [u8]>,
            ;
            /// The build has seen nothing of the directory yet: what this shows replaces what
            /// earlier listings did as the files the build saw. Absent: false.
            1 => afresh: bool,
        }
        Lookup<'a> {
            req: u64,
            dir: NodeRef,
            name: &'a [u8],
        }
        GetAttr {
            req: u64,
            node: NodeRef,
        }
        Read {
            req: u64,
            node: NodeRef,
            version: u64,
            offset: u64,
            length: u64,
            /// Send the whole file.
            whole: bool,
        }
        /// Items of earlier PLANs.
        PlanRefs {
            items: Vec<PlanKey>,
        }
        Validate {
            req: u64,
            items: Vec<NodeVersion>,
        }
        Touch {
            items: Vec<TouchItem>,
        }
        /// CREATE and MKDIR.
        NewNode<'a> {
            /// Journal sequence number.
            seq: u64,
            parent: NodeRef,
            name: &'a [u8],
            /// Remote id of the new object.
            object: NodeRef,
            mode: u32,
        }
        NewSymlink<'a> {
            seq: u64,
            parent: NodeRef,
            name: &'a [u8],
            object: NodeRef,
            target: &'a [u8],
        }
        NewLink<'a> {
            seq: u64,
            parent: NodeRef,
            name: &'a [u8],
            /// The existing object.
            object: NodeRef,
        }
        /// UNLINK and RMDIR.
        Remove<'a> {
            seq: u64,
            parent: NodeRef,
            name: &'a [u8],
        }
        Rename<'a> {
            seq: u64,
            parent: NodeRef,
            name: &'a [u8],
            new_parent: NodeRef,
            new_name: &'a [u8],
            /// `renameat2` flags (Linux values).
            flags: u32,
        }
        SetAttr {
            seq: u64,
            object: NodeRef,
            mode: Option<u32>,
            size: Option<u64>,
            atime: Option<i64>,
            mtime: Option<i64>,
        }
        CloseWrite {
            seq: u64,
            object: NodeRef,
            /// Staged content, named by WDATA.
            content: u64,
            size: u64,
            /// BLAKE3 of the content, for files of 1 MiB or more (D13).
            hash: Option<[u8; 32]>;
            /// The agent takes a delta (delta-copy-back D3): a client file this content
            /// replaces is answered with SIGNATURE instead of `have = false`.
            1 => delta: bool,
        }
        WData<'a> {
            content: u64,
            offset: u64,
            bytes: &'a [u8],
        }
        /// Content as a delta against the client's file (delta-copy-back D3): each piece is
        /// literal bytes, then `blocks` blocks of the signature from `block` on.
        Delta<'a> {
            content: u64,
            /// Where the first piece starts in the content.
            offset: u64,
            pieces: Vec<DeltaPiece<'a>>,
        }
        /// The build runs without the overlay (overlay-mode V1, V5): results after
        /// journal operation `after` need not be synced before they are confirmed.
        Plain {
            after: u64,
        }
        /// The server refused an anonymous fetch: the agent asks for a credential, once (G7).
        CredNeeded<'a> {
            /// `HOST` or `HOST:PORT` of the URL.
            server: &'a [u8],
        }
        /// The commit GIT resolved to, checked out, or why not (G6). RUN may follow it.
        Commit<'a> {
            /// The full commit hash, in hex; empty with an error.
            hash: &'a [u8],
            /// The commit's `.acola`; none when it has none.
            config: Option<&'a [u8]>,
            /// Why the build cannot run; none when it can.
            error: Option<&'a [u8]>,
            /// Bytes fetched; none when the commit was in the cache (G9).
            fetched: Option<u64>,
            /// Milliseconds the fetch and the checkout took.
            fetch_ms: u64,
            checkout_ms: u64,
            /// Files the checkout wrote.
            rewritten: u64,
        }
        /// The build's end; sent after the last IO frame (D21).
        Exit<'a> {
            /// Exit code, if the build exited.
            code: Option<i32>,
            /// Signal number, if a signal ended it.
            signal: Option<u32>,
            stats: Vec<Stat<'a>>,
            /// The new cache token, once the cache is committed (D11).
            cache: Option<JournalToken>;
            /// The build's waits on the link, in start order, for push hints.
            1 => waits: Vec<Wait>,
        }
    }

    /// Messages from the local side (acola) to the remote side (the agent).
    messages LocalMsg("local → remote") {
        0x01 HELLO Hello(LocalHello<'a>) [C0] required;
        0x02 ACK Ack(Ack) [C0] required;
        0x03 PING Ping(Ping) [C0] required;
        0x04 PONG Pong(Pong) [C0] required;
        0x05 BYE Bye(Bye) [C0] required;
        0x06 CONNECT Connect(Connect) [C0] required;
        0x07 AUTH Auth(LocalAuth) [C0] required;
        0x08 RUN Run(Run<'a>) [C0] required;
        0x09 SIGNAL Signal(Signal) [C0] required;
        0x0a CACHE_DELTA CacheDelta(CacheDelta) [C0] required;
        0x0b INVAL Inval(Inval<'a>) [C0] required;
        0x0c APPLIED Applied(Applied<'a>) [C0] required;
        /// C1 when it answers a GETDIR, C3 when pushed.
        0x10 DIR Dir(Dir<'a>) [C1 | C3] required;
        0x11 ENTRY Entry(EntryReply<'a>) [C1] required;
        0x12 ATTR Attr(AttrReply<'a>) [C1] required;
        0x13 VALID Valid(Valid) [C1] required;
        0x14 ERR Err(ErrReply) [C1] required;
        /// C2 when it answers a READ, C4 when pushed (the predictor may demote it to C5).
        0x18 DATA Data(Data<'a>) [C2 | C4] required;
        0x20 PLAN Plan(Plan) [C3] required;
        0x28 DELETED_TREES DeletedTrees(DeletedTrees) [C5] optional;
        0x38 SIGNATURE Signature(Signature<'a>) [C4] optional;
        0x39 DELTA_END DeltaEnd(DeltaEnd) [C0] optional;
        /// Codes 0x50 and up: change git-source.
        0x50 GIT Git(GitSource<'a>) [C0] optional;
        0x51 CRED Cred(Cred<'a>) [C0] optional;
    }

    /// Messages from the remote side (the agent) to the local side (acola).
    messages RemoteMsg("remote → local") {
        0x01 HELLO Hello(RemoteHello<'a>) [U0] required;
        0x02 ACK Ack(Ack) [U0] required;
        0x03 PING Ping(Ping) [U0] required;
        0x04 PONG Pong(Pong) [U0] required;
        0x05 BYE Bye(Bye) [U0] required;
        0x07 AUTH Auth(RemoteAuth) [U0] required;
        0x08 EXIT Exit(Exit<'a>) [U0] required;
        0x09 PLAIN Plain(Plain) [U0] optional;
        0x10 IO Io(Io<'a>) [U1] required;
        0x11 GETDIR GetDir(GetDir<'a>) [U1] required;
        0x12 LOOKUP Lookup(Lookup<'a>) [U1] required;
        0x13 GETATTR GetAttr(GetAttr) [U1] required;
        0x14 READ Read(Read) [U1] required;
        /// Announced items needed now: the local side sends them at demand priority (D9).
        0x15 PROMOTE Promote(PlanRefs) [U1] required;
        0x16 VALIDATE Validate(Validate) [U1] required;
        0x20 TOUCH Touch(Touch) [U2] required;
        /// Announced items the remote already holds.
        0x21 HAVE Have(PlanRefs) [U2] required;
        /// Announced items the remote does not want.
        0x22 DECLINE Decline(PlanRefs) [U2] required;
        0x30 CREATE Create(NewNode<'a>) [U3] required;
        0x31 MKDIR Mkdir(NewNode<'a>) [U3] required;
        0x32 SYMLINK Symlink(NewSymlink<'a>) [U3] required;
        0x33 LINK Link(NewLink<'a>) [U3] required;
        0x34 UNLINK Unlink(Remove<'a>) [U3] required;
        0x35 RMDIR Rmdir(Remove<'a>) [U3] required;
        0x36 RENAME Rename(Rename<'a>) [U3] required;
        0x37 SETATTR SetAttr(SetAttr) [U3] required;
        0x38 CLOSE_WRITE CloseWrite(CloseWrite) [U3] required;
        0x40 WDATA WData(WData<'a>) [U4] required;
        0x48 DELTA Delta(Delta<'a>) [U4] optional;
        /// Codes 0x50 and up: change git-source.
        0x50 CRED_NEEDED CredNeeded(CredNeeded<'a>) [U0] optional;
        0x51 COMMIT Commit(Commit<'a>) [U0] optional;
    }
}
