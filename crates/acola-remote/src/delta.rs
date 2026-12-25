//! The agent's half of the delta copy-back (delta-copy-back D1, D4): a staged output scanned
//! against the client's signature, sent as DELTA frames.

use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use acola_local::delta::{self, Index, Part, Piece};
use acola_proto::{Class, Delta, DeltaPiece, RemoteMsg};

use crate::fs::Upstream;
use crate::staging::Blob;

/// DELTA frames wait while the upload class holds this much.
const ROOM: usize = 2 << 20;
/// Parts per DELTA frame at most; literal bytes are bounded by [`delta::LITERAL_MAX`].
const FRAME_PARTS: usize = 4096;

/// An output to send as a delta against the client's file.
pub(crate) struct Job {
    pub content: u64,
    pub blob: Arc<Blob>,
    pub size: u64,
    /// The client file's size and block size, and its sums (SIGNATURE).
    pub base: u64,
    pub block: u32,
    pub sums: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Every frame is queued; this many literal bytes.
    Sent(u64),
    /// `go` said stop.
    Stopped,
    /// The sums do not fit their file: nothing was sent.
    BadSignature,
}

/// DELTA frames of one content being cut.
struct Frames<'a> {
    job: &'a Job,
    up: &'a dyn Upstream,
    go: &'a dyn Fn() -> bool,
    parts: Vec<Part>,
    /// Where the frame's first part starts in the content, and the bytes its parts make.
    offset: u64,
    len: u64,
    literal: u64,
    frame_literal: usize,
}

impl Frames<'_> {
    fn push(&mut self, p: Piece<'_>) -> bool {
        self.len += match &p {
            Piece::Literal(b) => {
                self.literal += b.len() as u64;
                self.frame_literal += b.len();
                b.len() as u64
            }
            Piece::Block(i) => {
                delta::block_at(self.job.base, self.job.block, *i).map_or(0, |b| b.1)
            }
        };
        delta::add(&mut self.parts, p);
        if self.frame_literal >= delta::LITERAL_MAX || self.parts.len() >= FRAME_PARTS {
            return self.flush();
        }
        true
    }

    /// Queues the frame once the upload class has room; false when `go` says stop.
    fn flush(&mut self) -> bool {
        while self.up.queued(Class::U4) >= ROOM {
            if !(self.go)() {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        if !(self.go)() {
            return false;
        }
        let pieces = (self.parts.iter())
            .map(|p| DeltaPiece {
                literal: &p.literal,
                block: p.block,
                blocks: p.blocks,
            })
            .collect();
        self.up.bulk(&RemoteMsg::Delta(Delta {
            content: self.job.content,
            offset: self.offset,
            pieces,
        }));
        self.offset += self.len;
        (self.len, self.frame_literal) = (0, 0);
        self.parts.clear();
        true
    }
}

/// Scans `job`'s staged content against its signature and queues it as DELTA frames to `up`,
/// while `go` answers true.
pub(crate) fn send(job: &Job, up: &dyn Upstream, go: &dyn Fn() -> bool) -> io::Result<Outcome> {
    let Some(ix) = Index::new(job.base, job.block, &job.sums) else {
        return Ok(Outcome::BadSignature);
    };
    let file = job.blob.file()?;
    let mut f = Frames {
        job,
        up,
        go,
        parts: Vec::new(),
        offset: 0,
        len: 0,
        literal: 0,
        frame_literal: 0,
    };
    let done = delta::scan(&ix, &file, job.size, &mut |p| f.push(p))?;
    if !done || !f.parts.is_empty() && !f.flush() {
        return Ok(Outcome::Stopped);
    }
    Ok(Outcome::Sent(f.literal))
}
