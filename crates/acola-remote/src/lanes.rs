//! The agent's extra lanes (native-protocol D4, change ssh-lanes L3, L5): the lane socket, the
//! connections it accepts, and the stub that hands an ssh session's stdin and stdout over.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use acola_link::lanes::{SocketWriter, read_connect};
use acola_proto::Secret;

use crate::platform::{recv_fds, send_fds};

/// A socket path's limit without its NUL: 108 bytes with it on Linux, 104 on FreeBSD and macOS.
#[cfg(target_os = "linux")]
const SOCKET_PATH_MAX: usize = 107;
#[cfg(not(target_os = "linux"))]
const SOCKET_PATH_MAX: usize = 103;
/// A connection has this long to show its kind and send CONNECT.
const JOIN_WAIT: Duration = Duration::from_secs(10);

/// Random bytes from the kernel.
#[cfg(target_os = "macos")]
pub fn random(buf: &mut [u8]) -> io::Result<()> {
    // SAFETY: the pointer and length are of `buf`.
    unsafe { libc::arc4random_buf(buf.as_mut_ptr().cast(), buf.len()) };
    Ok(())
}

/// Random bytes from the kernel.
#[cfg(not(target_os = "macos"))]
pub fn random(buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: the pointer and length are of `buf`'s unfilled part.
        let n = unsafe { libc::getrandom(buf[done..].as_mut_ptr().cast(), buf.len() - done, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
            continue;
        }
        done += n as usize;
    }
    Ok(())
}

/// Makes `dir` with mode 0700 if it is missing, and checks that it is a directory of this user,
/// not a symlink, closed to group and others.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let m = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: not a private directory of this user", dir.display()),
        ));
    }
    Ok(())
}

/// Removes the sockets in `dir` that refuse connections: their sessions are gone.
fn remove_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "sock")
            && UnixStream::connect(&p).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Where the socket `<id>.sock` goes: `~/.acola/run`, or `/tmp/acola-<uid>` when that path
/// would be too long.
fn socket_path(home: &Path, tmp: &Path, id: &str) -> PathBuf {
    let name = format!("{id}.sock");
    let p = home.join(".acola/run").join(&name);
    if p.as_os_str().len() <= SOCKET_PATH_MAX {
        return p;
    }
    // SAFETY: geteuid has no preconditions.
    tmp.join(format!("acola-{}", unsafe { libc::geteuid() }))
        .join(name)
}

/// A session's lane socket; removed when dropped.
pub struct LaneSocket {
    pub path: PathBuf,
    listener: UnixListener,
    closed: Arc<AtomicBool>,
}

impl LaneSocket {
    /// Binds a new socket for the session, after removing stale ones beside it.
    pub fn bind(home: &Path) -> io::Result<LaneSocket> {
        Self::bind_in(home, Path::new("/tmp"), || {})
    }

    /// [`bind`] with `/tmp` as `tmp`, calling `bound` before the socket gets its name. Until it
    /// listens it refuses connections, and another session would remove it as stale; so it is
    /// bound under a name [`remove_stale`] passes over.
    ///
    /// [`bind`]: LaneSocket::bind
    fn bind_in(home: &Path, tmp: &Path, bound: impl FnOnce()) -> io::Result<LaneSocket> {
        let mut id = [0u8; 8];
        random(&mut id)?;
        let path = socket_path(home, tmp, &acola_proto::hex(&id));
        let dir = path.parent().expect("a socket path has a directory");
        private_dir(dir)?;
        remove_stale(dir);
        // As long as the final name, so within the limit too.
        let unnamed = path.with_extension("bind");
        let listener = UnixListener::bind(&unnamed)?;
        bound();
        if let Err(e) = std::fs::rename(&unnamed, &path) {
            let _ = std::fs::remove_file(&unnamed);
            return Err(e);
        }
        Ok(LaneSocket {
            path,
            listener,
            closed: Arc::default(),
        })
    }

    /// Accepts connections and hands each to `f` on a thread of its own, until [`close`].
    ///
    /// [`close`]: LaneSocket::close
    pub fn serve(&self, f: impl Fn(UnixStream) + Send + Sync + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        let closed = self.closed.clone();
        let f = Arc::new(f);
        std::thread::Builder::new()
            .name("acola-lanes".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { return };
                    if closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let f = f.clone();
                    let _ = std::thread::Builder::new()
                        .name("acola-lane-join".into())
                        .spawn(move || f(conn));
                }
            })?;
        Ok(())
    }

    /// Stops accepting, which wakes the accept thread, and removes the socket.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // SAFETY: shutting a listening socket down wakes its accept; the descriptor stays open.
        let r = unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        if r != 0 {
            // macOS refuses to shut a listening socket down: a connection wakes the accept.
            let _ = UnixStream::connect(&self.path);
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for LaneSocket {
    fn drop(&mut self) {
        self.close();
    }
}

/// A stub lane's output: dropping it closes the descriptor and then the stub's connection, so
/// the stub exits and sshd ends the channel (sshd sends no EOF while the stub lives).
struct StubWriter {
    out: File,
    _stub: UnixStream,
}

impl Write for StubWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.out.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>);

/// The two halves of a lane from a new connection: a stub's descriptors (a 0 byte with two of
/// them), or the connection itself, whose first byte begins its CONNECT. Reads on the
/// connection time out after `wait` until [`accept`] clears it.
fn halves(conn: UnixStream, wait: Duration) -> io::Result<Halves> {
    conn.set_read_timeout(Some(wait))?;
    let (byte, mut fds) = recv_fds(conn.as_raw_fd())?;
    match (byte, fds.len()) {
        (None, _) => Err(io::ErrorKind::UnexpectedEof.into()),
        (Some(0), 2) => {
            let out = File::from(fds.pop().unwrap());
            let input = File::from(fds.pop().unwrap());
            Ok((Box::new(input), Box::new(StubWriter { out, _stub: conn })))
        }
        (Some(b), 0) => {
            let reader = io::Cursor::new([b]).chain(conn.try_clone()?);
            Ok((Box::new(reader), Box::new(SocketWriter(conn))))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a lane connection sent descriptors it should not",
        )),
    }
}

/// A new connection's lane number and halves, once its CONNECT carries `token`.
pub fn accept(conn: UnixStream, token: &Secret<32>) -> acola_link::Result<(u32, Halves)> {
    let ctl = conn.try_clone()?;
    let mut h = halves(conn, JOIN_WAIT)?;
    let lane = read_connect(&mut h.0, token)?;
    // Joined: reads wait without a limit again.
    ctl.set_read_timeout(None)?;
    Ok((lane, h))
}

/// `acola-agent lane SOCKET`: hands this process's stdin and stdout to the session listening on
/// `socket`, then stays until the session drops the connection: sshd stops passing input to a
/// session whose process has exited (task 9.12).
pub fn stub(socket: &Path) -> io::Result<()> {
    let conn = UnixStream::connect(socket)?;
    send_fds(conn.as_raw_fd(), 0, &[0, 1])?;
    let null = File::options().read(true).write(true).open("/dev/null")?;
    for fd in 0..3 {
        // SAFETY: points the standard descriptors at /dev/null; nothing else uses them now.
        unsafe { libc::dup2(null.as_raw_fd(), fd) };
    }
    let mut buf = [0u8; 64];
    while (&conn).read(&mut buf).is_ok_and(|n| n > 0) {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_socket_directory_is_private() {
        let home = tempfile::tempdir().unwrap();
        let s = LaneSocket::bind(home.path()).unwrap();
        let dir = home.path().join(".acola/run");
        assert_eq!(s.path.parent(), Some(dir.as_path()));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let path = s.path.clone();
        drop(s);
        assert!(!path.exists(), "the socket goes with the session");
        // A directory others can enter, or a symlink, is refused.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(LaneSocket::bind(home.path()).is_err());
        std::fs::remove_dir(&dir).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &dir).unwrap();
        assert!(LaneSocket::bind(home.path()).is_err());
    }

    #[test]
    fn a_long_home_puts_the_socket_in_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h".repeat(100));
        let p = socket_path(&home, tmp.path(), "0123456789abcdef");
        assert!(p.starts_with(tmp.path()) && !p.starts_with(&home), "{p:?}");
        let s = LaneSocket::bind_in(&home, tmp.path(), || {}).unwrap();
        assert!(s.path.starts_with(tmp.path()) && s.path.as_os_str().len() <= SOCKET_PATH_MAX);
    }

    /// Leaves a socket at `path` that refuses connections, as a gone session's does. It never
    /// listens: a dropped listener still accepts while a child another test forks holds a copy
    /// of its descriptor.
    fn leave_stale(path: &Path) {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: all zeroes is a valid sockaddr_un.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_encoded_bytes();
        assert!(bytes.len() < addr.sun_path.len());
        for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
            *to = *from as libc::c_char;
        }
        // SAFETY: a new descriptor nothing else owns, bound to an address of the size given.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            let fd = OwnedFd::from_raw_fd(fd);
            let len = size_of_val(&addr) as libc::socklen_t;
            let r = libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len);
            assert_eq!(r, 0, "{}", io::Error::last_os_error());
        }
    }

    #[test]
    fn stale_sockets_go_and_live_ones_stay() {
        let home = tempfile::tempdir().unwrap();
        let live = LaneSocket::bind(home.path()).unwrap();
        let dir = live.path.parent().unwrap().to_path_buf();
        let stale = dir.join("feedfeedfeedfeed.sock");
        leave_stale(&stale);
        assert!(stale.exists());
        let other = LaneSocket::bind(home.path()).unwrap();
        assert!(!stale.exists() && live.path.exists() && other.path.exists());
    }

    /// A session that starts while another binds its socket leaves it alone.
    #[test]
    fn a_socket_not_listening_yet_stays() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join(".acola/run");
        let names = || {
            let entries = std::fs::read_dir(&run).unwrap();
            let mut names: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
            names.sort();
            names
        };
        let mut other = None;
        let s = LaneSocket::bind_in(home.path(), Path::new("/tmp"), || {
            assert!(names().iter().all(|p| p.extension().unwrap() != "sock"));
            // Another socket at the stage before it listens.
            leave_stale(&run.join("feedfeedfeedfeed.bind"));
            other = Some(LaneSocket::bind(home.path()).unwrap());
        })
        .unwrap();
        let other = other.unwrap();
        let mut want = vec![
            s.path.clone(),
            other.path.clone(),
            run.join("feedfeedfeedfeed.bind"),
        ];
        want.sort();
        assert_eq!(names(), want);
        UnixStream::connect(&s.path).unwrap();
        UnixStream::connect(&other.path).unwrap();
    }

    /// Closing ends the accept thread, which drops what it runs for each connection.
    #[test]
    fn closing_ends_the_accept_thread() {
        let home = tempfile::tempdir().unwrap();
        let s = LaneSocket::bind(home.path()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        s.serve(move |_| tx.send(()).unwrap()).unwrap();
        let wait = Duration::from_secs(10);
        UnixStream::connect(&s.path).unwrap();
        assert_eq!(rx.recv_timeout(wait), Ok(()));
        s.close();
        let ended = Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
        assert_eq!(rx.recv_timeout(wait), ended);
    }

    #[test]
    fn a_connection_is_its_own_lane() {
        let (a, b) = UnixStream::pair().unwrap();
        (&a).write_all(b"xyz").unwrap();
        let (mut r, mut w) = halves(b, JOIN_WAIT).unwrap();
        let mut got = [0u8; 3];
        r.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"xyz");
        w.write_all(b"back").unwrap();
        drop(w);
        // The writer's drop shuts the socket's write side although the reader holds it.
        let mut back = Vec::new();
        (&a).read_to_end(&mut back).unwrap();
        assert_eq!(back, b"back");
    }

    #[test]
    fn a_stubs_descriptors_carry_the_lane_and_its_connection_ends_with_it() {
        let (stub, agent) = UnixStream::pair().unwrap();
        let (in_r, mut in_w) = std::io::pipe().unwrap();
        let (mut out_r, out_w) = std::io::pipe().unwrap();
        send_fds(stub.as_raw_fd(), 0, &[in_r.as_raw_fd(), out_w.as_raw_fd()]).unwrap();
        drop((in_r, out_w));
        let (mut r, mut w) = halves(agent, JOIN_WAIT).unwrap();
        in_w.write_all(b"in").unwrap();
        let mut got = [0u8; 2];
        r.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"in");
        w.write_all(b"out").unwrap();
        drop(w);
        let mut out = Vec::new();
        out_r.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"out");
        // The stub sees its connection end once the lane's writer is gone.
        let mut buf = [0u8; 1];
        assert_eq!((&stub).read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn a_lane_joins_with_the_token_only() {
        let token = Secret([9; 32]);
        let (a, b) = UnixStream::pair().unwrap();
        (&a).write_all(&acola_link::lanes::connect_frame(2, &token))
            .unwrap();
        (&a).write_all(b"frames").unwrap();
        let (lane, (mut r, _w)) = accept(b, &token).unwrap();
        assert_eq!(lane, 2);
        let mut got = [0u8; 6];
        r.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"frames");
        let (a, b) = UnixStream::pair().unwrap();
        (&a).write_all(&acola_link::lanes::connect_frame(2, &Secret([8; 32])))
            .unwrap();
        assert!(accept(b, &token).is_err());
        // No CONNECT within the wait: refused, not waited on forever.
        let (_a, b) = UnixStream::pair().unwrap();
        assert!(halves(b, Duration::from_millis(50)).is_err());
    }

    #[test]
    fn a_connection_that_sends_nothing_is_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(a);
        assert!(halves(b, JOIN_WAIT).is_err());
    }
}
