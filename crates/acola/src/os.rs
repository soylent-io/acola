//! What the command line needs of the system: signals, the umask and raw output, per platform.

use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

use acola_proto::SigNum;

#[cfg(unix)]
mod unix;
#[cfg(any(windows, test))]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used on Windows; tested everywhere")
)]
mod utf16;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

static PENDING: AtomicU8 = AtomicU8::new(0);

/// Takes note of `sig`, in a signal handler too.
fn note_signal(sig: SigNum) {
    PENDING.store(sig as u8, Ordering::SeqCst);
}

/// The signal that came since the last call (D21).
pub(crate) fn pending_signal() -> Option<SigNum> {
    let got = PENDING.swap(0, Ordering::SeqCst);
    [SigNum::Int, SigNum::Hup, SigNum::Term]
        .into_iter()
        .find(|s| *s as u8 == got)
}

/// The build's stdout and stderr, here.
pub(crate) type Output = Box<dyn Write + Send>;
