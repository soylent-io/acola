//! The agent's extra lanes (native-protocol D4, change ssh-lanes L3, L5): the lane socket, the
//! connections it accepts, and the stub that hands an ssh session's stdin and stdout over.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use acola_link::lanes::{SocketWriter, read_connect};
use acola_proto::Secret;

/// Linux caps a socket path at 108 bytes with its NUL.
const SOCKET_PATH_MAX: usize = 107;
/// A connection has this long to show its kind and send CONNECT.
const JOIN_WAIT: Duration = Duration::from_secs(10);

/// Random bytes from the kernel.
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
fn private_dir(dir: &Path) -> io::Result<()> {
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
}

impl LaneSocket {
    /// Binds a new socket for the session, after removing stale ones beside it.
    pub fn bind(home: &Path) -> io::Result<LaneSocket> {
        Self::bind_in(home, Path::new("/tmp"))
    }

    fn bind_in(home: &Path, tmp: &Path) -> io::Result<LaneSocket> {
        let mut id = [0u8; 8];
        random(&mut id)?;
        let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let path = socket_path(home, tmp, &id);
        let dir = path.parent().expect("a socket path has a directory");
        private_dir(dir)?;
        remove_stale(dir);
        let listener = UnixListener::bind(&path)?;
        Ok(LaneSocket { path, listener })
    }

    /// Accepts connections and hands each to `f` on a thread of its own, until [`stop`].
    ///
    /// [`stop`]: LaneSocket::stop
    pub fn serve(
        &self,
        f: impl Fn(UnixStream) + Send + Sync + 'static,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        let listener = self.listener.try_clone()?;
        let f = std::sync::Arc::new(f);
        std::thread::Builder::new()
            .name("acola-lanes".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { return };
                    let f = f.clone();
                    let _ = std::thread::Builder::new()
                        .name("acola-lane-join".into())
                        .spawn(move || f(conn));
                }
            })
    }

    /// Stops accepting: the accept thread's call returns.
    pub fn stop(&self) {
        // SAFETY: shutting a listening socket down wakes its accept; the descriptor stays open.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

impl Drop for LaneSocket {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.path);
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

pub type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>);

/// The two halves of a lane from a new connection: a stub's descriptors (a 0 byte with two of
/// them), or the connection itself, whose first byte begins its CONNECT.
pub fn halves(conn: UnixStream) -> io::Result<Halves> {
    halves_with(conn, JOIN_WAIT)
}

fn halves_with(conn: UnixStream, wait: Duration) -> io::Result<Halves> {
    conn.set_read_timeout(Some(wait))?;
    let (byte, mut fds) = recv_fds(&conn)?;
    match (byte, fds.len()) {
        (None, _) => Err(io::ErrorKind::UnexpectedEof.into()),
        (Some(0), 2) => {
            let out = File::from(fds.pop().unwrap());
            let input = File::from(fds.pop().unwrap());
            conn.set_read_timeout(None)?;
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
    let mut h = halves(conn)?;
    let lane = read_connect(&mut h.0, token)?;
    // Joined: reads wait without a limit again.
    ctl.set_read_timeout(None)?;
    Ok((lane, h))
}

fn cmsg_space(fds: usize) -> usize {
    // SAFETY: CMSG_SPACE only computes a size.
    unsafe { libc::CMSG_SPACE((fds * size_of::<RawFd>()) as u32) as usize }
}

/// Sends one byte with `fds`.
pub fn send_fds(sock: &UnixStream, byte: u8, fds: &[RawFd]) -> io::Result<()> {
    let mut cbuf = vec![0u8; cmsg_space(fds.len())];
    let mut b = [byte];
    let mut iov = libc::iovec {
        iov_base: b.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: the message points at `iov` and `cbuf`, which outlive the call; the control
    // header is written inside `cbuf`, sized by CMSG_SPACE for `fds`.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        if libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) != 1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receives one byte and the descriptors sent with it, at most 4; `None` at the end of the
/// stream.
fn recv_fds(sock: &UnixStream) -> io::Result<(Option<u8>, Vec<OwnedFd>)> {
    let mut cbuf = vec![0u8; cmsg_space(4)];
    let mut b = [0u8];
    let mut iov = libc::iovec {
        iov_base: b.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut fds = Vec::new();
    // SAFETY: as in `send_fds`; each descriptor the kernel passed is owned once, here.
    let n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let p: *const RawFd = libc::CMSG_DATA(c).cast();
                for i in 0..len / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(p.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many descriptors",
            ));
        }
        n
    };
    Ok(((n == 1).then_some(b[0]), fds))
}

/// `acola-agent lane SOCKET`: hands this process's stdin and stdout to the session listening on
/// `socket`, then stays until the session drops the connection: sshd stops passing input to a
/// session whose process has exited (task 9.12).
pub fn stub(socket: &Path) -> io::Result<()> {
    let conn = UnixStream::connect(socket)?;
    send_fds(&conn, 0, &[0, 1])?;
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
        let s = LaneSocket::bind_in(&home, tmp.path()).unwrap();
        assert!(s.path.starts_with(tmp.path()) && s.path.as_os_str().len() <= SOCKET_PATH_MAX);
    }

    #[test]
    fn stale_sockets_go_and_live_ones_stay() {
        let home = tempfile::tempdir().unwrap();
        let live = LaneSocket::bind(home.path()).unwrap();
        let dir = live.path.parent().unwrap().to_path_buf();
        let stale = dir.join("feedfeedfeedfeed.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert!(stale.exists());
        let other = LaneSocket::bind(home.path()).unwrap();
        assert!(!stale.exists() && live.path.exists() && other.path.exists());
    }

    #[test]
    fn a_connection_is_its_own_lane() {
        let (a, b) = UnixStream::pair().unwrap();
        (&a).write_all(b"xyz").unwrap();
        let (mut r, mut w) = halves(b).unwrap();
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
        send_fds(&stub, 0, &[in_r.as_raw_fd(), out_w.as_raw_fd()]).unwrap();
        drop((in_r, out_w));
        let (mut r, mut w) = halves(agent).unwrap();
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
        assert!(halves_with(b, Duration::from_millis(50)).is_err());
    }

    #[test]
    fn a_connection_that_sends_nothing_is_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(a);
        assert!(halves(b).is_err());
    }
}
