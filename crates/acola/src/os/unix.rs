use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use acola_proto::SigNum;

use super::{Output, note_signal};

/// git here checks files out with LF line ends.
pub(crate) const CRLF_CHECKOUTS: bool = false;
/// Else `tar` reads zip files.
pub(crate) const HAS_UNZIP: bool = true;

/// Runs a command line given after it.
pub(crate) const SHELL: [&str; 2] = ["sh", "-c"];

pub(crate) fn command(argv: &[&str]) -> Command {
    let mut c = Command::new(argv[0]);
    c.args(&argv[1..]);
    c
}

pub(crate) fn tar() -> PathBuf {
    "tar".into()
}

/// Raises the limit on open files.
pub(crate) fn raise_nofile() -> io::Result<()> {
    acola_remote::platform::raise_nofile().map(drop)
}

pub(crate) fn make_executable(file: &Path) -> io::Result<()> {
    std::fs::set_permissions(file, PermissionsExt::from_mode(0o755))
}

/// Stdout without `Stdout`'s line buffering, which would split binary writes at each newline.
pub(crate) fn raw_stdout() -> io::Result<File> {
    Ok(io::stdout().as_fd().try_clone_to_owned()?.into())
}

/// Where the build's stdout and stderr go.
pub(crate) fn outputs() -> io::Result<(Output, Output)> {
    Ok((Box::new(raw_stdout()?), Box::new(io::stderr())))
}

/// The process's umask. Reading it sets it for a moment, so this runs while acola has one
/// thread.
pub(crate) fn umask() -> u32 {
    // SAFETY: umask has no preconditions; the old value is put back at once.
    let m = unsafe { libc::umask(0o022) };
    // SAFETY: as above.
    unsafe { libc::umask(m) };
    #[allow(clippy::useless_conversion, reason = "mode_t is u16 on macOS")]
    u32::from(m)
}

extern "C" fn on_signal(sig: libc::c_int) {
    note_signal(match sig {
        libc::SIGINT => SigNum::Int,
        libc::SIGHUP => SigNum::Hup,
        _ => SigNum::Term,
    });
}

/// Ctrl-C, SIGTERM and SIGHUP are forwarded to the build (D21).
pub(crate) fn catch_signals() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
}
