//! Task 9.12: does sshd keep a session's channel working after the session's process hands its
//! stdin and stdout to another process (SCM_RIGHTS) and exits?
//!   ssh-stub-lane local exit|stay -- CMD...   run both cases through CMD, e.g.
//!                                              ssh -S MASTER host /path/ssh-stub-lane
//!   ssh-stub-lane hold SOCK                    on the host: start the holder, which stands in for
//!                                              the session agent, and return once it listens
//!   ssh-stub-lane stub SOCK exit|stay          on the host: hand stdin and stdout to the holder,
//!                                              then exit, or stay until the holder is done
//! The holder waits until the stub has exited, then runs a line protocol on the descriptors it got
//! and logs what it saw to SOCK.log, which `local` prints. Cases:
//!   in-first   output after the exit, echoes, 4 MiB each way, then EOF from the client: does the
//!              holder see it, does its EOF reach the client, does ssh exit?
//!   out-first  the holder closes its output first: does the client see EOF before the stub
//!              exits, and do lines the client sends afterwards, and its EOF, reach the holder?
//! A run against one host takes about a minute: each wait that fails takes 10 s.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BULK: usize = 4 << 20;
const WAIT: Duration = Duration::from_secs(10);

// ---- host side ----

fn send_fds(sock: &UnixStream, fds: &[RawFd], byte: u8) {
    unsafe {
        let space = libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut b = [byte];
        let mut iov = libc::iovec {
            iov_base: b.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        assert_eq!(libc::sendmsg(sock.as_raw_fd(), &msg, 0), 1, "sendmsg");
    }
}

fn recv_fds(sock: &UnixStream) -> (u8, Vec<OwnedFd>) {
    unsafe {
        let space = libc::CMSG_SPACE(8 * 4) as usize;
        let mut cbuf = vec![0u8; space];
        let mut b = [0u8];
        let mut iov = libc::iovec {
            iov_base: b.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        assert_eq!(libc::recvmsg(sock.as_raw_fd(), &mut msg, 0), 1, "recvmsg");
        let mut fds = Vec::new();
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let n = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                let p: *const RawFd = libc::CMSG_DATA(c).cast();
                for i in 0..n {
                    fds.push(OwnedFd::from_raw_fd(*p.add(i)));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        (b[0], fds)
    }
}

#[cfg(target_os = "linux")]
fn peer_pid(sock: &UnixStream) -> i32 {
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        );
        cred.pid
    }
}

#[cfg(not(target_os = "linux"))]
fn peer_pid(_: &UnixStream) -> i32 {
    panic!("the holder runs on Linux")
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn null_std() {
    unsafe {
        let n = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        for fd in 0..3 {
            libc::dup2(n, fd);
        }
    }
}

fn hold(path: &str) {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).expect("bind");
    let mut log = File::create(format!("{path}.log")).expect("log");
    // The holder must hold none of this session's pipes: it gets the stub's by SCM_RIGHTS only.
    match unsafe { libc::fork() } {
        0 => {
            unsafe { libc::setsid() };
            null_std();
        }
        pid if pid > 0 => {
            println!("ready");
            return;
        }
        _ => panic!("fork"),
    }
    let start = Instant::now();
    let mut note = |s: &str| {
        let _ = writeln!(log, "{:>6} ms {s}", start.elapsed().as_millis());
    };
    let (conn, _) = listener.accept().expect("accept");
    let _ = std::fs::remove_file(path);
    let pid = peer_pid(&conn);
    let (mode, mut fds) = recv_fds(&conn);
    note(&format!("got {} descriptors, stub {}", fds.len(), mode as char));
    let out = File::from(fds.pop().expect("stdout"));
    let input = File::from(fds.pop().expect("stdin"));
    note(if same_file(&input, &out) {
        "stdin and stdout are one socket"
    } else {
        "stdin and stdout are separate"
    });
    if mode == b'x' {
        while alive(pid) && start.elapsed() < WAIT {
            thread::sleep(Duration::from_millis(5));
        }
        note(if alive(pid) { "stub still alive" } else { "stub exited" });
    }
    let mut out = Some(out);
    let say = |out: &mut Option<File>, s: &str| {
        if let Some(o) = out.as_mut() {
            let _ = o.write_all(s.as_bytes());
        }
    };
    say(&mut out, "after-exit\n");
    let mut r = BufReader::new(input);
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) => {
                note("input EOF");
                say(&mut out, "in-eof\n");
                close_out(&mut out);
                note("output closed; the stub may go in 1 s");
                thread::sleep(Duration::from_secs(1));
                break;
            }
            Err(e) => {
                note(&format!("input error: {e}"));
                break;
            }
            Ok(_) => {}
        }
        let l = line.trim_end();
        let (cmd, arg) = l.split_once(' ').unwrap_or((l, ""));
        match cmd {
            "echo" => say(&mut out, &format!("{arg}\n")),
            "up" => {
                let n: usize = arg.parse().unwrap();
                let mut buf = vec![0u8; n];
                let got = r.read_exact(&mut buf).is_ok();
                note(&format!("up {n}: {}", if got { "all" } else { "short" }));
                say(&mut out, &format!("got {n}\n"));
            }
            "down" => {
                let n: usize = arg.parse().unwrap();
                say(&mut out, &"d".repeat(n));
            }
            "close-out" => {
                note("closing output");
                close_out(&mut out);
            }
            _ => note(&format!("line after output closed: {l}")),
        }
    }
    drop(out);
    note("done");
    drop(conn);
}

fn same_file(a: &File, b: &File) -> bool {
    let (x, y) = (a.metadata().unwrap(), b.metadata().unwrap());
    use std::os::unix::fs::MetadataExt;
    (x.dev(), x.ino()) == (y.dev(), y.ino())
}

/// Ends the output: shuts a socket's write side (the input may share it), closes a pipe.
fn close_out(out: &mut Option<File>) {
    if let Some(o) = out.take() {
        unsafe { libc::shutdown(o.as_raw_fd(), libc::SHUT_WR) };
    }
}

fn stub(path: &str, stay: bool) {
    let conn = UnixStream::connect(path).expect("connect");
    send_fds(&conn, &[0, 1], if stay { b's' } else { b'x' });
    null_std();
    if stay {
        let _ = (&conn).read(&mut [0u8]);
    }
}

// ---- client side ----

enum Ev {
    Data(Vec<u8>),
    Eof,
}

struct Lane {
    rx: mpsc::Receiver<Ev>,
    buf: Vec<u8>,
    eof: bool,
    tx: Option<mpsc::Sender<Vec<u8>>>,
}

impl Lane {
    /// Bytes up to `n` or a line, within WAIT; None on timeout, Some(partial) on EOF.
    fn take(&mut self, want: impl Fn(&[u8]) -> Option<usize>) -> Result<Vec<u8>, &'static str> {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(n) = want(&self.buf) {
                return Ok(self.buf.drain(..n).collect());
            }
            if self.eof {
                return Err("EOF");
            }
            match self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Ev::Data(d)) => self.buf.extend(d),
                Ok(Ev::Eof) => self.eof = true,
                Err(_) => return Err("timeout"),
            }
        }
    }

    fn line(&mut self) -> Result<String, &'static str> {
        self.take(|b| b.iter().position(|&c| c == b'\n').map(|i| i + 1))
            .map(|v| String::from_utf8_lossy(&v).trim_end().to_string())
    }

    fn expect(&mut self, want: &str) -> String {
        match self.line() {
            Ok(l) if l == want => "ok".into(),
            Ok(l) => format!("got {l:?}"),
            Err(e) => e.into(),
        }
    }

    fn eof(&mut self) -> String {
        match self.take(|_| None) {
            Err("EOF") if self.buf.is_empty() => "ok".into(),
            Err(e) => format!("{e} ({} bytes)", self.buf.len()),
            Ok(_) => unreachable!(),
        }
    }

    fn send(&self, b: &[u8]) {
        if let Some(t) = &self.tx {
            let _ = t.send(b.to_vec());
        }
    }
}

fn run(cmd: &[String], args: &[&str]) -> std::process::Output {
    Command::new(&cmd[0])
        .args(&cmd[1..])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run")
}

fn case(cmd: &[String], mode: &str, name: &str) {
    let sock = format!("/tmp/ssh-stub-lane-{}-{mode}-{name}.sock", std::process::id());
    let o = run(cmd, &["hold", &sock]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "ready", "{o:?}");
    let start = Instant::now();
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .args(["stub", &sock, mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (etx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut b = vec![0u8; 1 << 16];
        loop {
            match stdout.read(&mut b) {
                Ok(0) | Err(_) => {
                    let _ = etx.send(Ev::Eof);
                    return;
                }
                Ok(n) => {
                    let _ = etx.send(Ev::Data(b[..n].to_vec()));
                }
            }
        }
    });
    let (tx, wrx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        for b in wrx {
            if stdin.write_all(&b).is_err() {
                return;
            }
        }
    });
    let mut lane = Lane {
        rx,
        buf: Vec::new(),
        eof: false,
        tx: Some(tx),
    };
    let mut res = vec![format!("after-exit {}", lane.expect("after-exit"))];
    for i in 0..3 {
        lane.send(format!("echo e{i}\n").as_bytes());
    }
    let echo: Vec<String> = (0..3).map(|i| lane.expect(&format!("e{i}"))).collect();
    res.push(format!("echo {}", echo.join(",")));
    if name == "in-first" {
        lane.send(format!("up {BULK}\n").as_bytes());
        lane.send(&vec![b'u'; BULK]);
        res.push(format!("up {}", lane.expect(&format!("got {BULK}"))));
        lane.send(format!("down {BULK}\n").as_bytes());
        let down = lane.take(|b| (b.len() >= BULK).then_some(BULK));
        res.push(format!("down {}", down.map_or_else(|e| e.to_string(), |_| "ok".into())));
        lane.tx = None;
        res.push(format!("in-eof {}", lane.expect("in-eof")));
        res.push(format!("out-eof {} at {} ms", lane.eof(), start.elapsed().as_millis()));
    } else {
        lane.send(b"close-out\n");
        res.push(format!("out-eof {}", lane.eof()));
        for i in 0..3 {
            lane.send(format!("late {i}\n").as_bytes());
        }
        thread::sleep(Duration::from_millis(500));
        lane.tx = None;
    }
    let end = Instant::now() + WAIT;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break format!("{s} after {} ms", start.elapsed().as_millis());
        }
        if Instant::now() > end {
            let _ = child.kill();
            break "still running, killed".into();
        }
        thread::sleep(Duration::from_millis(10));
    };
    res.push(format!("ssh {status}"));
    println!("stub {mode}, {name}: {}", res.join("; "));
    thread::sleep(Duration::from_secs(1));
    let log = run(cmd, &["log", &format!("{sock}.log")]);
    for l in String::from_utf8_lossy(&log.stdout).lines() {
        println!("  holder: {l}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.get(1..).unwrap_or_default() {
        ["hold", sock] => hold(sock),
        ["stub", sock, m] => stub(sock, *m == "stay"),
        ["log", path] => {
            print!("{}", std::fs::read_to_string(path).unwrap_or_default());
            let _ = std::fs::remove_file(path);
        }
        ["local", mode, "--", ..] if !a[4..].is_empty() => {
            let cmd = &args[4..];
            for name in ["in-first", "out-first"] {
                case(cmd, mode, name);
            }
        }
        _ => {
            eprintln!("usage: ssh-stub-lane local exit|stay -- CMD... | hold SOCK | stub SOCK exit|stay");
            std::process::exit(64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_pass_and_stay_usable_after_the_sender_closes_its_own() {
        let (a, b) = UnixStream::pair().unwrap();
        let (r, mut w) = std::io::pipe().unwrap();
        send_fds(&a, &[r.as_raw_fd(), w.as_raw_fd()], b'x');
        let (mode, fds) = recv_fds(&b);
        assert_eq!((mode, fds.len()), (b'x', 2));
        w.write_all(b"hi").unwrap();
        drop((r, w));
        let mut got = [0u8; 2];
        File::from(fds.into_iter().next().unwrap()).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hi");
    }
}
