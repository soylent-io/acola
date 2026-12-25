//! Credentials for a fetch (change git-source G7): held only while git needs them, handed to
//! git through an askpass helper on an inherited socket, and kept out of what is shown.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use zeroize::Zeroizing;

/// The environment variable that tells the agent's binary it runs as git's askpass helper, and
/// which descriptor reaches the agent. It holds a descriptor number, nothing secret.
pub const ASKPASS_FD: &str = "ACOLA_ASKPASS_FD";

/// The longest answer the helper reads.
const ANSWER_MAX: usize = 64 << 10;

/// A user name and its secret, for one server. Both are overwritten when dropped.
pub struct Credential {
    pub user: Zeroizing<Vec<u8>>,
    pub secret: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credential(<hidden>)")
    }
}

/// What git asks for in a prompt.
#[derive(Debug, PartialEq, Eq)]
enum Ask<'a> {
    User { server: &'a str },
    Secret { server: &'a str, user: &'a str },
}

/// Reads git's prompt (`LC_ALL=C`): `Username for 'https://HOST[:PORT]': ` or
/// `Password for 'https://USER@HOST[:PORT]': `.
fn parse_prompt(prompt: &str) -> Option<Ask<'_>> {
    let (user, rest) = if let Some(r) = prompt.strip_prefix("Username for '") {
        (true, r)
    } else {
        (false, prompt.strip_prefix("Password for '")?)
    };
    let url = &rest[..rest.find('\'')?];
    let authority = url.strip_prefix("https://")?;
    let authority = &authority[..authority.find('/').unwrap_or(authority.len())];
    match (user, authority.rsplit_once('@')) {
        (true, None) => Some(Ask::User { server: authority }),
        (false, Some((user, server))) => Some(Ask::Secret { server, user }),
        _ => None,
    }
}

/// The answer to `prompt` with `cred`, which is only for `server`: none for another server, a
/// prompt git would not send, or a user other than the credential's.
fn answer<'a>(prompt: &str, server: &str, cred: &'a Credential) -> Option<&'a [u8]> {
    let same = |s: &str| s.eq_ignore_ascii_case(server);
    match parse_prompt(prompt)? {
        Ask::User { server } if same(server) => Some(&cred.user),
        Ask::Secret { server, user } if same(server) && user.as_bytes() == &cred.user[..] => {
            Some(&cred.secret)
        }
        _ => None,
    }
}

/// The agent's end of the askpass socket while one git command runs: a thread answers each
/// prompt that names the server, with an empty line otherwise.
pub struct Askpass {
    theirs: OwnedFd,
    ours: UnixStream,
    thread: Option<thread::JoinHandle<()>>,
}

impl Askpass {
    pub fn start(server: &str, cred: Arc<Credential>) -> io::Result<Askpass> {
        let (ours, theirs) = UnixStream::pair()?;
        let reader = ours.try_clone()?;
        let server = server.to_string();
        let thread = thread::Builder::new()
            .name("acola-askpass".into())
            .spawn(move || serve(reader, &server, &cred))?;
        Ok(Askpass {
            theirs: theirs.into(),
            ours,
            thread: Some(thread),
        })
    }

    /// Makes `cmd` reach this socket: the helper's path in `GIT_ASKPASS`, the descriptor kept
    /// across exec in the child only.
    pub fn attach(&self, cmd: &mut Command, helper: &std::path::Path) {
        let fd: RawFd = self.theirs.as_raw_fd();
        cmd.env("GIT_ASKPASS", helper)
            .env(ASKPASS_FD, fd.to_string());
        use std::os::unix::process::CommandExt;
        // SAFETY: fcntl is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        let _ = self.ours.shutdown(std::net::Shutdown::Both);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(stream: UnixStream, server: &str, cred: &Credential) {
    let mut w = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let mut reply = Zeroizing::new(Vec::new());
        if let Some(a) = answer(line.trim_end_matches('\n'), server, cred) {
            reply.extend_from_slice(a);
        }
        reply.push(b'\n');
        if w.write_all(&reply).is_err() {
            return;
        }
    }
}

/// The agent's binary as git's askpass helper: asks the agent on `fd` with `prompt` and prints
/// its answer. An empty answer fails, which git takes as no credential.
pub fn helper(fd: &str, prompt: &str) -> io::Result<()> {
    let fd: RawFd = fd
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad descriptor"))?;
    // SAFETY: the descriptor was inherited for this helper and is not used elsewhere.
    let mut sock = unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let mut ask = prompt.replace(['\n', '\r'], " ").into_bytes();
    ask.push(b'\n');
    sock.write_all(&ask)?;
    let mut answer = Zeroizing::new(Vec::new());
    let mut byte = [0u8; 1];
    loop {
        if sock.read(&mut byte)? == 0 || answer.len() > ANSWER_MAX {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
    }
    if answer.is_empty() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "no answer"));
    }
    answer.push(b'\n');
    let mut out = io::stdout().lock();
    out.write_all(&answer)?;
    out.flush()
}

/// `text` with every copy of the secret replaced.
pub fn redact(text: &str, cred: Option<&Credential>) -> String {
    // Lossy as the text is, so a secret that is not UTF-8 is found too.
    match cred.map(|c| String::from_utf8_lossy(&c.secret)) {
        Some(s) if !s.is_empty() => text.replace(&*s, "<credential>"),
        _ => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred() -> Credential {
        Credential {
            user: Zeroizing::new(b"u".to_vec()),
            secret: Zeroizing::new(b"tok".to_vec()),
        }
    }

    #[test]
    fn prompts_are_answered_for_their_server_only() {
        let c = cred();
        let a = |p: &str| answer(p, "example.com:8443", &c);
        assert_eq!(
            a("Username for 'https://example.com:8443': "),
            Some(&b"u"[..])
        );
        assert_eq!(
            a("Password for 'https://u@example.com:8443': "),
            Some(&b"tok"[..])
        );
        assert_eq!(
            a("Username for 'https://EXAMPLE.com:8443/x.git': "),
            Some(&b"u"[..])
        );
        assert_eq!(a("Username for 'https://example.com': "), None);
        assert_eq!(a("Username for 'https://other.org:8443': "), None);
        assert_eq!(a("Password for 'https://other.org:8443': "), None);
        assert_eq!(a("Password for 'https://v@example.com:8443': "), None);
        assert_eq!(a("Password for 'https://example.com:8443': "), None);
        assert_eq!(a("Username for 'http://example.com:8443': "), None);
        assert_eq!(a("Are you sure? "), None);
        assert_eq!(a(""), None);
    }

    #[test]
    fn secrets_are_redacted() {
        let c = cred();
        assert_eq!(
            redact("a tok b tok", Some(&c)),
            "a <credential> b <credential>"
        );
        assert_eq!(redact("a tok", None), "a tok");
        let odd = Credential {
            user: Zeroizing::new(b"u".to_vec()),
            secret: Zeroizing::new(b"t\xffk".to_vec()),
        };
        let shown = String::from_utf8_lossy(b"x t\xffk y").into_owned();
        assert_eq!(redact(&shown, Some(&odd)), "x <credential> y");
        assert_eq!(format!("{c:?}"), "Credential(<hidden>)");
    }

    #[test]
    fn the_helper_asks_and_the_agent_answers() {
        let a = Askpass::start("h", Arc::new(cred())).unwrap();
        let fd = a.theirs.try_clone().unwrap();
        let mut s = UnixStream::from(fd);
        s.write_all(b"Username for 'https://h': \n").unwrap();
        s.write_all(b"Password for 'https://u@h': \n").unwrap();
        s.write_all(b"Username for 'https://evil': \n").unwrap();
        let mut r = BufReader::new(s);
        let mut lines = Vec::new();
        for _ in 0..3 {
            let mut l = String::new();
            r.read_line(&mut l).unwrap();
            lines.push(l);
        }
        assert_eq!(lines, ["u\n", "tok\n", "\n"]);
        drop(a);
    }
}
