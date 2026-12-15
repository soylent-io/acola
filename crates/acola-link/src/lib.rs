//! Lanes, priority scheduler, pacing, compression and the ssh launcher (design.md D4–D8, D20,
//! D26).
//!
//! The lane core is sans-I/O: [`lane::Outbound`] cuts, compresses and paces frames, and
//! [`lane::Inbound`] splits and decompresses them, both driven with explicit time. [`io`] runs
//! them on threads over a byte stream, and the tests' `sim` over a simulated link.

use std::fmt;

pub mod bench;
pub mod cipher;
pub mod codec;
pub mod io;
pub mod lane;
pub mod lanes;
pub mod pace;
pub mod sched;
pub mod settings;
#[cfg(test)]
mod sim;
pub mod ssh;
pub mod words;

pub use lane::{Control, Event, Inbound, Outbound, Stats};
pub use sched::{DataOut, Job, Piece, WDataOut};

#[derive(Debug)]
pub enum Error {
    /// A malformed frame or message.
    Proto(acola_proto::Error),
    /// A codec refused a body.
    Codec(String),
    /// A body decompresses to more than a frame may hold.
    Decompressed,
    Io(std::io::Error),
    /// The ssh or connect command, or the settings that name it.
    Launch(String),
    /// The peer broke the protocol, e.g. an unexpected message.
    Peer(String),
    /// A fault of this side, e.g. a lane thread that panicked.
    Internal(String),
}

impl Error {
    pub(crate) fn codec(e: impl fmt::Display) -> Error {
        Error::Codec(e.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Proto(e) => write!(f, "protocol: {e}"),
            Error::Codec(e) => write!(f, "compression: {e}"),
            Error::Decompressed => f.write_str("compressed body larger than a frame"),
            Error::Io(e) => e.fmt(f),
            Error::Launch(e) => f.write_str(e),
            Error::Peer(e) => write!(f, "peer: {e}"),
            Error::Internal(e) => write!(f, "internal: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// "WHAT panicked", with the panic's message when it has one.
pub fn panicked(what: &str, payload: &(dyn std::any::Any + Send)) -> String {
    let msg = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    match msg {
        Some(m) => format!("{what} panicked: {m}"),
        None => format!("{what} panicked"),
    }
}

impl From<acola_proto::Error> for Error {
    fn from(e: acola_proto::Error) -> Error {
        Error::Proto(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
