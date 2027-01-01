//! Wire format of the acola protocol: frames and messages, no I/O (design.md D5).
//!
//! One table (`messages.rs`) defines every message of both directions; [`LocalMsg`] and
//! [`RemoteMsg`] encode and decode them, report their priority class (D7), and
//! `docs/protocol.md` is generated from the same table.

#[macro_use]
mod macros;

mod class;
pub mod docs;
pub mod errno;
mod error;
mod frame;
#[cfg(any(test, feature = "arbitrary"))]
pub mod fuzz;
pub mod git;
pub mod git_index;
pub mod hello;
mod message;
mod messages;
pub mod wire;

#[cfg(test)]
mod compat_tests;
#[cfg(test)]
mod tests;

pub use class::Class;
pub use error::{Error, Result};
pub use frame::{Frame, MAX_FRAME, flags, header_len, put_header};
pub use hello::{Agreed, PROTOCOL_VERSION, negotiate};
pub use message::Message;
pub use messages::*;
pub use wire::{NodeRef, Secret, SecretBytes};

/// Prefix of the EXIT statistics that name a FUSE option the agent's kernel did not grant.
pub const FUSE_SKIPPED: &str = "fuse_skipped ";
/// Prefix of the EXIT statistic, value 1, that says what the build got for the client's path
/// (change same-path): `direct`, `binds` or `off: REASON`.
pub const SAME_PATH: &str = "same_path ";
/// Stats names of FUSE requests per opcode: `fuse_op <opcode>` is the requests, `fuse_op_ns
/// <opcode>` their time to reply in nanoseconds (fuse-dispatch F1).
pub const FUSE_OP: &str = "fuse_op ";
pub const FUSE_OP_NS: &str = "fuse_op_ns ";

/// The inverse of [`hex`] for `N` bytes.
pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    unhex_bytes(s)?.try_into().ok()
}

/// The inverse of [`hex`].
pub fn unhex_bytes(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Files up to this size move whole; larger ones in chunks of it (D1).
pub const CHUNK: u64 = 256 << 10;

/// The smallest content store, in bytes: the agent's floor for HELLO's `store_size`.
pub const MIN_STORE: u64 = 64 << 20;

/// The most readers of `/dev/fuse` HELLO's `fuse_queues` asks for.
pub const FUSE_QUEUES_MAX: u32 = 256;
/// The most lanes of a session, lane 0 included (D4).
pub const LANES_MAX: u32 = 8;
/// The most tree ids in a DELETED_TREES (change deleted-trees C4).
pub const DELETED_TREES_MAX: usize = 1024;

/// The longest name, in bytes, either side takes: what Linux and macOS file systems take.
pub const NAME_MAX: usize = 255;

/// RENAME's flags, by their Linux `renameat2` values.
pub mod rename_flags {
    pub const NOREPLACE: u32 = 1;
    pub const EXCHANGE: u32 = 2;
    /// Every flag this protocol defines.
    pub const KNOWN: u32 = NOREPLACE | EXCHANGE;

    /// The bits of `flags` this protocol does not define, from a newer peer: a rename with any
    /// of them is refused with EINVAL, as `renameat2` refuses flags it does not know.
    pub const fn unknown(flags: u32) -> u32 {
        flags & !KNOWN
    }
}

/// A time on the wire (nanoseconds since the epoch, D3) as a `SystemTime`.
pub fn system_time(ns: i64) -> std::time::SystemTime {
    let d = std::time::Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        std::time::SystemTime::UNIX_EPOCH + d
    } else {
        std::time::SystemTime::UNIX_EPOCH - d
    }
}

/// A `SystemTime` as it goes on the wire.
pub fn wire_time(t: std::time::SystemTime) -> i64 {
    match t.duration_since(std::time::SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    }
}

/// Lower-case hex: how both sides name a tree id (D24), e.g. the host's `~/.acola/work/<tree id>`.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(2 * bytes.len()), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}
