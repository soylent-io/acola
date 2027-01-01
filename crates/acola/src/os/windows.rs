use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::null;
use std::time::Duration;

use acola_proto::SigNum;
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    GetConsoleMode, SetConsoleCtrlHandler, SetConsoleMode, WriteConsoleW,
};

use super::utf16::{Utf16Output, piece};
use super::{Output, note_signal};

/// git here may check files out with CRLF line ends.
pub(crate) const CRLF_CHECKOUTS: bool = true;
/// Else `tar` reads zip files.
pub(crate) const HAS_UNZIP: bool = false;

/// Runs a command line given after it.
pub(crate) const SHELL: [&str; 2] = ["cmd", "/C"];

pub(crate) fn command(argv: &[&str]) -> Command {
    let mut c = Command::new(argv[0]);
    match argv {
        // cmd does not read the quoting of other programs: with /S it takes off the outer quotes
        // and leaves the line as it is.
        [shell, option, line] if [*shell, *option] == SHELL => {
            c.raw_arg(format!("/S {option} \"{line}\""));
        }
        _ => {
            c.args(&argv[1..]);
        }
    }
    c
}

/// Windows' own, which reads zip files too: Git's takes `C:` for a host.
pub(crate) fn tar() -> PathBuf {
    acola_link::settings::system_program("tar.exe").unwrap_or_else(|| "tar".into())
}

/// There is no such limit.
pub(crate) fn raise_nofile() -> io::Result<()> {
    Ok(())
}

/// Every file is.
pub(crate) fn make_executable(_file: &Path) -> io::Result<()> {
    Ok(())
}

fn file(h: BorrowedHandle) -> io::Result<File> {
    Ok(h.try_clone_to_owned()?.into())
}

/// Stdout as it is: bytes, also on a console.
pub(crate) fn raw_stdout() -> io::Result<File> {
    file(io::stdout().as_handle())
}

/// Where the build's stdout and stderr go: text to a console (change windows-client W8), its
/// bytes to anything else.
pub(crate) fn outputs() -> io::Result<(Output, Output)> {
    Ok((
        output(raw_stdout()?),
        output(file(io::stderr().as_handle())?),
    ))
}

fn output(f: File) -> Output {
    let mut mode = 0;
    // SAFETY: valid handle; it fails for anything but a console.
    if unsafe { GetConsoleMode(f.as_raw_handle(), &mut mode) } == 0 {
        return Box::new(f);
    }
    // Colours; a console without them shows the sequences.
    let wanted = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    // SAFETY: valid console handle.
    unsafe { SetConsoleMode(f.as_raw_handle(), wanted) };
    Box::new(Console {
        out: f,
        text: Utf16Output::default(),
    })
}

struct Console {
    out: File,
    text: Utf16Output,
}

/// Units per call: older consoles take at most 64 KiB.
const PIECE: usize = 8 << 10;

impl Console {
    fn show(&self, mut text: &[u16]) -> io::Result<()> {
        while !text.is_empty() {
            let p = piece(text, PIECE);
            let mut n = 0;
            // SAFETY: valid console handle and a buffer of the length passed.
            let ok = unsafe {
                WriteConsoleW(
                    self.out.as_raw_handle(),
                    p.as_ptr(),
                    p.len() as u32,
                    &mut n,
                    null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            text = &text[n as usize..];
        }
        Ok(())
    }
}

impl Write for Console {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = self.text.push(bytes);
        self.show(&text)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let text = self.text.finish();
        let _ = self.show(&text);
    }
}

/// What a build gets from a client without a umask.
pub(crate) fn umask() -> u32 {
    0o022
}

unsafe extern "system" fn on_event(event: u32) -> i32 {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        note_signal(SigNum::Int);
        return 1;
    }
    // The console closes, or the user logs off: Windows ends the process when this returns, or
    // after some seconds, which the session has to end in.
    note_signal(SigNum::Hup);
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Ctrl-C and Ctrl-Break are forwarded to the build as SIGINT, the console's end as SIGHUP.
pub(crate) fn catch_signals() {
    // SAFETY: the handler only stores to an atomic and sleeps.
    unsafe { SetConsoleCtrlHandler(Some(on_event), 1) };
}
