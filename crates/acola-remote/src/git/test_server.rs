//! A local HTTPS git server for tests (change git-source): `test_server.py` under `python3`,
//! with a certificate `openssl` makes. Tests skip where a tool is missing.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SCRIPT: &str = include_str!("test_server.py");

/// A request the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub status: u16,
    pub path: String,
    pub bytes: u64,
    /// Processes whose command line or environment held the secret while it was served.
    pub hits: String,
}

pub struct Server {
    child: Child,
    pub port: u16,
    /// Bare repositories served at `/NAME.git`.
    pub root: PathBuf,
    ca: PathBuf,
    log: PathBuf,
}

/// Whether `tool` runs.
pub fn has(tool: &str, arg: &str) -> bool {
    Command::new(tool)
        .arg(arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Server {
    /// Starts a server in `dir`; with `login`, every request needs that user and secret.
    /// None where `git`, `python3` or `openssl` is missing.
    pub fn start(dir: &Path, login: Option<(&str, &str)>) -> io::Result<Option<Server>> {
        if !(has("git", "--version") && has("python3", "--version") && has("openssl", "version")) {
            eprintln!("skipped: git, python3 or openssl missing");
            return Ok(None);
        }
        let root = dir.join("repos");
        fs::create_dir_all(&root)?;
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        // Its own configuration: an openssl may lack the default one.
        let conf = dir.join("openssl.cnf");
        fs::write(
            &conf,
            "[req]\ndistinguished_name = dn\nx509_extensions = ext\nprompt = no\n\
             [dn]\nCN = localhost\n\
             [ext]\nbasicConstraints = CA:TRUE\nsubjectAltName = DNS:localhost,IP:127.0.0.1\n",
        )?;
        let ok = Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config",
            ])
            .arg(&conf)
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success();
        if !ok {
            return Err(io::Error::other("openssl req failed"));
        }
        let script = dir.join("server.py");
        fs::write(&script, SCRIPT)?;
        let secret = dir.join("secret");
        fs::write(&secret, login.map_or("", |l| l.1))?;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
        let (port_file, log) = (dir.join("port"), dir.join("log"));
        let child = Command::new("python3")
            .arg("-I")
            .arg(&script)
            .arg(&port_file)
            .arg(&cert)
            .arg(&key)
            .arg(&root)
            .arg(login.map_or("", |l| l.0))
            .arg(&secret)
            .arg(&log)
            .stdin(Stdio::null())
            .spawn()?;
        let mut server = Server {
            child,
            port: 0,
            root,
            ca: cert,
            log,
        };
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            if let Ok(p) = fs::read_to_string(&port_file) {
                server.port = p.trim().parse().map_err(io::Error::other)?;
                return Ok(Some(server));
            }
            if let Some(st) = server.child.try_wait()? {
                return Err(io::Error::other(format!("test server exited: {st}")));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::other("test server did not start"))
    }

    pub fn url(&self, name: &str) -> String {
        format!("https://localhost:{}/{name}.git", self.port)
    }

    /// `HOST:PORT` of the server.
    pub fn server(&self) -> String {
        format!("localhost:{}", self.port)
    }

    /// git's environment to trust the server's certificate.
    pub fn git_env(&self) -> Vec<(OsString, OsString)> {
        vec![("GIT_SSL_CAINFO".into(), self.ca.clone().into())]
    }

    /// Requests answered so far.
    pub fn requests(&self) -> Vec<Request> {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        text.lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split(' ').collect();
                let [status, _, path, bytes, hits] = w[..] else {
                    return None;
                };
                Some(Request {
                    status: status.parse().ok()?,
                    path: path.to_string(),
                    bytes: bytes.parse().ok()?,
                    hits: if hits == "-" {
                        String::new()
                    } else {
                        hits.into()
                    },
                })
            })
            .collect()
    }
}

/// git for making test repositories, outside acola's isolation; its stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(["-c", "protocol.file.allow=always"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Server {
    /// A bare repository served as `/NAME.git`, which serves any commit by hash.
    pub fn bare(&self, name: &str) -> PathBuf {
        let bare = self.root.join(format!("{name}.git"));
        git(
            &self.root,
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        bare
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
