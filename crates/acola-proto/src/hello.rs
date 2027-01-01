//! Version, capability and message negotiation in HELLO (D5, tasks 2.3, 2.5 and 2.6).
//!
//! Both HELLOs start with a [`HelloHead`], whose layout never changes, and the rest of a HELLO
//! only gains tagged fields, so every peer's HELLO decodes far enough to negotiate.
//! [`HelloHead::peek`] reads the head alone. Peers within the support window always overlap; the
//! session speaks the lower version.

use std::fmt;

use crate::docs::MessageInfo;
use crate::error::{Error, Result};
use crate::message::Message;
use crate::messages::{HelloHead, LocalMsg, RemoteMsg};
use crate::wire::{Reader, Wire};

/// Protocol version spoken by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// Oldest peer protocol version this build accepts. It rises only past every version of the
/// releases from the last 12 months, and accepts at least the two versions before
/// [`PROTOCOL_VERSION`] where they exist (D5).
pub const MIN_PEER_VERSION: u32 = 1;
const _: () =
    assert!(MIN_PEER_VERSION <= PROTOCOL_VERSION.saturating_sub(2) || MIN_PEER_VERSION == 1);

/// This build's release, sent in HELLO for error messages.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// The capabilities this release offers. A feature is used only when both sides offer it (D5).
pub const OFFER: u64 = caps::ZSTD
    | caps::FAST_CODEC
    | caps::LANES
    | caps::OVERLAY
    | caps::PACED_READS
    | caps::GIT
    | caps::DELTA;

/// Capability bits in HELLO. A peer ignores bits it does not know.
pub mod caps {
    pub const ZSTD: u64 = 1 << 0;
    pub const FAST_CODEC: u64 = 1 << 1;
    pub const LANES: u64 = 1 << 2;
    pub const METADATA_CACHE: u64 = 1 << 3;
    pub const KEPT_OUTPUTS: u64 = 1 << 4;
    pub const OVERLAY: u64 = 1 << 5;
    pub const PACED_READS: u64 = 1 << 6;
    pub const GIT: u64 = 1 << 7;
    pub const DELTA: u64 = 1 << 8;
}

/// Every capability bit: value, name, meaning.
pub const CAPABILITIES: &[(u64, &str, &str)] = &[
    (
        caps::ZSTD,
        "ZSTD",
        "zstd stream per lane and direction (D6)",
    ),
    (caps::FAST_CODEC, "FAST_CODEC", "the fast codec (D6)"),
    (caps::LANES, "LANES", "bulk lanes (D4)"),
    (
        caps::METADATA_CACHE,
        "METADATA_CACHE",
        "remote metadata cache (D11)",
    ),
    (caps::KEPT_OUTPUTS, "KEPT_OUTPUTS", "kept outputs (D25)"),
    (
        caps::OVERLAY,
        "OVERLAY",
        "the overlay mode, and PLAIN when the build runs without it (overlay-mode V1, V5)",
    ),
    (
        caps::PACED_READS,
        "PACED_READS",
        "a READ's reply in C2L may come in parts of a chunk and on an extra lane (separate-flows F5)",
    ),
    (
        caps::GIT,
        "GIT",
        "builds of a repository's commit: GIT, CRED_NEEDED, CRED, COMMIT (git-source G6)",
    ),
    (
        caps::DELTA,
        "DELTA",
        "delta copy-back: SIGNATURE, DELTA, DELTA_END (delta-copy-back D3)",
    ),
];

/// CPU feature bits in the remote HELLO (D20).
pub mod cpu {
    pub const AES: u32 = 1 << 0;
}

/// Every CPU feature bit: value, name, meaning.
pub const CPU_FEATURES: &[(u32, &str, &str)] =
    &[(cpu::AES, "AES", "AES instructions: AES-NI, ARMv8 AES (D20)")];

impl<'a> HelloHead<'a> {
    /// This build's offer.
    pub fn ours(capabilities: u64) -> HelloHead<'static> {
        HelloHead {
            version: PROTOCOL_VERSION,
            min_version: MIN_PEER_VERSION,
            release: RELEASE.as_bytes(),
            capabilities,
        }
    }

    /// Reads the head of a HELLO body of either direction, ignoring the rest.
    pub fn peek(body: &'a [u8]) -> Result<Self> {
        Self::decode(&mut Reader::new(body))
    }
}

/// A set of message codes of one direction, as HELLO's `decodes` carries it: bit `c % 8` of byte
/// `c / 8` for code `c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codes(pub [u8; 32]);

impl Codes {
    pub const fn of(codes: &[u8]) -> Codes {
        let mut set = [0u8; 32];
        let mut i = 0;
        while i < codes.len() {
            set[codes[i] as usize / 8] |= 1 << (codes[i] % 8);
            i += 1;
        }
        Codes(set)
    }

    /// The codes of a message table.
    pub fn table(table: &[MessageInfo]) -> Codes {
        let mut set = [0u8; 32];
        for m in table {
            set[m.code as usize / 8] |= 1 << (m.code % 8);
        }
        Codes(set)
    }

    pub const fn has(&self, code: u8) -> bool {
        self.0[code as usize / 8] & 1 << (code % 8) != 0
    }

    /// What a peer decodes: its HELLO's `decodes`, or `protocol_1` when it sent none.
    pub fn peer(decodes: Option<[u8; 32]>, protocol_1: Codes) -> Codes {
        decodes.map_or(protocol_1, Codes)
    }
}

/// HELLO's `decodes` for this build, which receives messages `M`.
pub fn decodes<'a, M: Message<'a>>() -> Option<[u8; 32]> {
    Some(Codes::table(M::MESSAGES).0)
}

/// The local → remote codes of protocol 1, which an agent that sends no `decodes` decodes. Frozen.
pub const PROTOCOL_1_LOCAL: Codes = Codes::of(&[
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x10, 0x11, 0x12, 0x13,
    0x14, 0x18, 0x20,
]);

/// The remote → local codes of protocol 1, which a client that sends no `decodes` decodes. Frozen.
pub const PROTOCOL_1_REMOTE: Codes = Codes::of(&[
    0x01, 0x02, 0x03, 0x04, 0x05, 0x07, 0x08, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x20, 0x21,
    0x22, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x40,
]);

/// How to fix a release this build refuses: the client's, or an agent matching it.
const UPDATE: &str = "update it (the agent with acola --install HOST)";

/// The messages one side sends, and what a peer that lists none decodes of them.
pub trait Outgoing<'a>: Message<'a> {
    const PROTOCOL_1: Codes;
}

impl<'a> Outgoing<'a> for LocalMsg<'a> {
    const PROTOCOL_1: Codes = PROTOCOL_1_LOCAL;
}

impl<'a> Outgoing<'a> for RemoteMsg<'a> {
    const PROTOCOL_1: Codes = PROTOCOL_1_REMOTE;
}

/// What the peer of `head` and `decodes` (its HELLO) decodes of the messages `M` this side sends,
/// once it lists every required one (D5). Codes it lists that this build does not know are kept:
/// they belong to a newer release.
pub fn check_peer<'a, M: Outgoing<'a>>(
    head: &HelloHead<'_>,
    decodes: Option<[u8; 32]>,
) -> Result<Codes> {
    let peer = Codes::peer(decodes, M::PROTOCOL_1);
    let missing: Vec<&'static str> = M::MESSAGES
        .iter()
        .filter(|m| m.required && !peer.has(m.code))
        .map(|m| m.name)
        .collect();
    if missing.is_empty() {
        Ok(peer)
    } else {
        Err(Error::MissingMessages(Box::new(MissingMessages {
            peer: head.into(),
            missing,
        })))
    }
}

/// Settles the session from the peer's HELLO, `head` and `decodes`: the version and capabilities
/// ([`negotiate`]), and that the peer decodes every required message `M` this side sends
/// ([`check_peer`]). Returns what the peer decodes too.
pub fn settle<'a, M: Outgoing<'a>>(
    head: &HelloHead<'_>,
    decodes: Option<[u8; 32]>,
) -> Result<(Agreed, Codes)> {
    let agreed = negotiate(&HelloHead::ours(OFFER), head)?;
    Ok((agreed, check_peer::<M>(head, decodes)?))
}

/// The required messages a peer does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingMessages {
    pub peer: Side,
    pub missing: Vec<&'static str>,
}

impl fmt::Display for MissingMessages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Named by release, not "the peer": the agent's error reaches the user through the client.
        // Either side may be the one to update: an older peer, or a newer one that retired them.
        write!(
            f,
            "acola {RELEASE} needs required messages {} that acola {} does not decode: update the \
             older one (the agent with acola --install HOST)",
            self.missing.join(", "),
            self.peer.release
        )
    }
}

/// What a session uses once both HELLOs are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreed {
    /// The lower of the two versions.
    pub version: u32,
    /// Capabilities both sides offered.
    pub capabilities: u64,
}

impl Agreed {
    pub fn has(&self, cap: u64) -> bool {
        self.capabilities & cap == cap
    }
}

/// One side's versions, for [`VersionMismatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub version: u32,
    pub min_version: u32,
    pub release: String,
}

impl From<&HelloHead<'_>> for Side {
    fn from(h: &HelloHead<'_>) -> Self {
        Side {
            version: h.version,
            min_version: h.min_version,
            release: String::from_utf8_lossy(h.release).into_owned(),
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "acola {} speaks protocol {} (accepts {}-{})",
            self.release, self.version, self.min_version, self.version
        )
    }
}

/// Both sides' versions, when they do not overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionMismatch {
    pub local: Side,
    pub remote: Side,
}

impl fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Within the support window this cannot happen, so one side is older than the other
        // accepts. Named by release: the agent's error reaches the user through the client, where
        // "local" and "remote" would swap.
        let (older, newer) = if self.remote.version < self.local.min_version {
            (&self.remote, &self.local)
        } else {
            (&self.local, &self.remote)
        };
        write!(
            f,
            "incompatible protocol versions: local {}, remote {}; acola {} is older than acola {} \
             supports: {UPDATE}",
            self.local, self.remote, older.release, newer.release
        )
    }
}

/// Settles the session's version and capabilities. Symmetric: both sides get the same result.
pub fn negotiate(local: &HelloHead<'_>, remote: &HelloHead<'_>) -> Result<Agreed> {
    if remote.version < local.min_version || local.version < remote.min_version {
        return Err(Error::IncompatibleVersion(Box::new(VersionMismatch {
            local: local.into(),
            remote: remote.into(),
        })));
    }
    Ok(Agreed {
        version: local.version.min(remote.version),
        capabilities: local.capabilities & remote.capabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{Attr, Kind, LocalHello, LocalMsg, RemoteHello, RemoteMsg};
    use crate::{Frame, Message, NodeRef, Secret};

    fn head(version: u32, min_version: u32, release: &[u8], caps: u64) -> HelloHead<'_> {
        HelloHead {
            version,
            min_version,
            release,
            capabilities: caps,
        }
    }

    fn remote_hello(head: HelloHead<'_>) -> RemoteHello<'_> {
        RemoteHello {
            head,
            system: b"Linux",
            arch: b"x86_64",
            cpu: cpu::AES,
            cache: None,
            staging_free: 1 << 30,
            lane_token: None,
            decodes: None,
            lane_socket: None,
            time: None,
        }
    }

    #[test]
    fn same_version_agrees_on_common_capabilities() {
        let local = HelloHead::ours(caps::ZSTD | caps::LANES);
        let remote = head(
            PROTOCOL_VERSION,
            1,
            b"0.1.0",
            caps::ZSTD | caps::FAST_CODEC | 1 << 40 | 1 << 63,
        );
        let agreed = negotiate(&local, &remote).unwrap();
        assert_eq!(
            agreed,
            Agreed {
                version: PROTOCOL_VERSION,
                capabilities: caps::ZSTD
            }
        );
        assert!(agreed.has(caps::ZSTD));
        assert!(!agreed.has(caps::LANES));
        assert_eq!(negotiate(&remote, &local).unwrap(), agreed);
    }

    #[test]
    fn overlapping_versions_use_the_lower() {
        let new = head(3, 1, b"0.3.0", 0);
        let old = head(2, 2, b"0.2.0", 0);
        assert_eq!(negotiate(&new, &old).unwrap().version, 2);
        assert_eq!(negotiate(&old, &new).unwrap().version, 2);
    }

    #[test]
    fn incompatible_versions_name_both() {
        // A malformed HELLO that does not decode past its head: `peek` still names both versions.
        let mut body = Vec::new();
        crate::wire::Body::encode_body(&remote_hello(head(9, 7, b"0.9.0", 0)), &mut body);
        body.truncate(12);
        body.extend_from_slice(&[0xff; 4]);
        let mut frame = Vec::new();
        Frame {
            ty: 0x01,
            flags: 0,
            body: &body,
        }
        .encode(&mut frame)
        .unwrap();

        let (f, _) = Frame::split(&frame).unwrap().unwrap();
        assert!(
            RemoteMsg::decode_frame(f).is_err(),
            "the full HELLO does not decode"
        );
        let theirs = HelloHead::peek(f.body).unwrap();
        let text = negotiate(&HelloHead::ours(0), &theirs)
            .unwrap_err()
            .to_string();
        for want in [
            format!("local acola {RELEASE} speaks protocol {PROTOCOL_VERSION}"),
            "remote acola 0.9.0 speaks protocol 9 (accepts 7-9)".into(),
            format!("acola {RELEASE} is older than acola 0.9.0 supports"),
        ] {
            assert!(text.contains(&want), "{text:?} lacks {want:?}");
        }

        // And the other way round: an old agent below our minimum.
        let ours = head(5, 4, b"0.5.0", 0);
        let text = negotiate(&ours, &head(2, 1, b"0.2.0", 0))
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("local acola 0.5.0 speaks protocol 5 (accepts 4-5)"),
            "{text}"
        );
        assert!(
            text.contains("remote acola 0.2.0 speaks protocol 2"),
            "{text}"
        );
        assert!(
            text.contains("acola 0.2.0 is older than acola 0.5.0"),
            "{text}"
        );
        assert!(text.contains("acola --install HOST"), "{text}");
    }

    /// A peer that lacks a required message is refused at HELLO, naming the messages and
    /// its release; a newer peer's codes this build does not know are accepted and kept.
    #[test]
    fn peer_must_decode_required_messages() {
        let older = head(PROTOCOL_VERSION, 1, b"0.0.9", 0);
        let lacks = codes(PROTOCOL_1_LOCAL, &[0x10, 0x18], &[]);
        let e = check_peer::<LocalMsg>(&older, Some(lacks.0)).unwrap_err();
        let text = e.to_string();
        assert!(
            text.contains(&format!("acola {RELEASE} needs required messages DIR, DATA that acola 0.0.9 does not decode: update the older one (the agent with acola --install HOST)")),
            "{text}"
        );

        let newer = codes(PROTOCOL_1_REMOTE, &[], &[0xfe]);
        let peer =
            check_peer::<RemoteMsg>(&head(PROTOCOL_VERSION + 1, 1, b"9.0.0", 0), Some(newer.0))
                .unwrap();
        assert!(peer.has(0xfe));
    }

    /// Every peer in the support window decodes the required messages: while protocol 1 is in
    /// it, a message it lacks must be optional, and a peer that sends no list is accepted.
    #[test]
    fn old_peers_decode_every_required_message() {
        // Raising the minimum needs the frozen sets of each protocol in the window here.
        assert_eq!(MIN_PEER_VERSION, 1);
        for (v1, table) in [
            (PROTOCOL_1_LOCAL, LocalMsg::MESSAGES),
            (PROTOCOL_1_REMOTE, RemoteMsg::MESSAGES),
        ] {
            for m in table.iter().filter(|m| m.required) {
                assert!(
                    v1.has(m.code),
                    "{} is required but not in protocol 1",
                    m.name
                );
            }
        }
        let older = head(1, 1, b"0.0.9", 0);
        assert!(check_peer::<LocalMsg>(&older, None).is_ok());
        assert!(check_peer::<RemoteMsg>(&older, None).is_ok());
    }

    /// The version is settled first; then the messages.
    #[test]
    fn settle_checks_version_then_messages() {
        let ok = head(PROTOCOL_VERSION, MIN_PEER_VERSION, b"0.0.9", OFFER);
        let (agreed, codes) = settle::<LocalMsg>(&ok, None).unwrap();
        assert_eq!(agreed.version, PROTOCOL_VERSION);
        assert_eq!(codes, PROTOCOL_1_LOCAL);
        let few = Some(Codes::of(&[0x01]).0);
        let e = settle::<LocalMsg>(&ok, few).unwrap_err();
        assert!(matches!(e, Error::MissingMessages(_)), "{e}");
        let old = head(0, 0, b"0.0.1", 0);
        let e = settle::<LocalMsg>(&old, few).unwrap_err();
        assert!(matches!(e, Error::IncompatibleVersion(_)), "{e}");
    }

    /// `set` without the codes `drop`, plus `add`.
    fn codes(set: Codes, drop: &[u8], add: &[u8]) -> Codes {
        let mut list: Vec<u8> = (0..=255)
            .filter(|&c| set.has(c) && !drop.contains(&c))
            .collect();
        list.extend(add);
        Codes::of(&list)
    }

    #[test]
    fn message_codes() {
        // Protocol 1's sets are frozen: this build still decodes every code in them.
        for (v1, table) in [
            (PROTOCOL_1_LOCAL, LocalMsg::MESSAGES),
            (PROTOCOL_1_REMOTE, RemoteMsg::MESSAGES),
        ] {
            let ours = Codes::table(table);
            assert!((0..=255).all(|c| !v1.has(c) || ours.has(c)));
        }

        // A peer that sends no set (an older build) decodes protocol 1; a newer peer's set is
        // taken as it is, codes this build does not know included.
        assert_eq!(Codes::peer(None, PROTOCOL_1_LOCAL), PROTOCOL_1_LOCAL);
        let newer = Codes::of(&[0x01, 0x10, 0xfe]);
        let peer = Codes::peer(Some(newer.0), PROTOCOL_1_LOCAL);
        assert!(peer.has(0xfe) && peer.has(0x10) && !peer.has(0x18));
        assert_eq!(
            decodes::<RemoteMsg>(),
            Some(Codes::table(RemoteMsg::MESSAGES).0)
        );
    }

    #[test]
    fn peek_reads_both_directions() {
        let attr = Attr {
            kind: Kind::Dir,
            mode: 0o755,
            size: 0,
            mtime: 1,
            ctime: 2,
            nlink: 3,
            birth: None,
            target: b"",
        };
        let local = LocalHello {
            head: head(4, 2, b"x", caps::KEPT_OUTPUTS),
            session_token: Secret([1; 32]),
            tree_id: [2; 16],
            cache_key: Secret([3; 32]),
            root: NodeRef(7),
            root_attr: attr,
            journal: None,
            decodes: None,
            store_size: Some(1 << 30),
            fuse_queues: Some(2),
            lanes: Some(3),
        };
        let remote = remote_hello(head(5, 3, b"y", caps::LANES));
        let mut frames = Vec::new();
        LocalMsg::Hello(local.clone())
            .encode_frame(&mut frames)
            .unwrap();
        RemoteMsg::Hello(remote.clone())
            .encode_frame(&mut frames)
            .unwrap();
        let (f, n) = Frame::split(&frames).unwrap().unwrap();
        assert_eq!(HelloHead::peek(f.body).unwrap(), local.head);
        let (f, _) = Frame::split(&frames[n..]).unwrap().unwrap();
        assert_eq!(HelloHead::peek(f.body).unwrap(), remote.head);
    }

    #[test]
    fn a_hello_never_prints_its_secrets() {
        let mut hello = remote_hello(head(5, 3, b"y", caps::LANES));
        hello.lane_token = Some(Secret([0x5a; 32]));
        let text = format!("{hello:?}");
        assert!(text.contains("Secret(<32 bytes>)"), "{text}");
        assert!(!text.contains("90, 90"), "{text}");
    }
}
