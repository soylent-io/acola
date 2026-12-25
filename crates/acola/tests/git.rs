//! Credentials of a git build (change git-source G7, task 2.6) against a local HTTPS server with
//! basic authentication, with acola's binary as git's askpass helper. Made-up tokens only.
#![cfg(target_os = "linux")]

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use acola_remote::git::cred::Credential;
use acola_remote::git::test_server::{Server, git as sh_git};
use acola_remote::git::{Asker, CHECKOUT, Git, prepare};

const MARKER: &str = "tok-MARKER-9f3c2a";

/// Answers with `secret` for `user`, or none; counts the questions.
struct Client {
    login: Option<(&'static str, &'static str)>,
    asked: Cell<u32>,
    servers: std::cell::RefCell<Vec<String>>,
}

impl Asker for Client {
    fn ask(&mut self, server: &str) -> Option<Credential> {
        self.asked.set(self.asked.get() + 1);
        self.servers.borrow_mut().push(server.to_string());
        self.login.map(|(u, s)| Credential {
            user: u.as_bytes().to_vec().into(),
            secret: s.as_bytes().to_vec().into(),
        })
    }
}

fn client(login: Option<(&'static str, &'static str)>) -> Client {
    Client {
        login,
        asked: Cell::new(0),
        servers: Default::default(),
    }
}

struct Env {
    dir: tempfile::TempDir,
    server: Server,
    git: Git,
}

/// A private repository `main` with a private submodule `lib` on the same server.
fn private() -> Option<(Env, String)> {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), Some(("u", MARKER))).unwrap()?;
    let git = Git {
        agent: PathBuf::from(env!("CARGO_BIN_EXE_acola")),
        extra_env: server.git_env(),
        cancel: None,
    };
    let d = dir.path();
    server.bare("lib");
    server.bare("main");
    let lib = d.join("src-lib");
    fs::create_dir_all(&lib).unwrap();
    sh_git(&lib, &["init", "-q"]);
    fs::write(lib.join("lib.c"), "l").unwrap();
    sh_git(&lib, &["add", "-A"]);
    sh_git(&lib, &["commit", "-q", "-m", "l"]);
    sh_git(
        &lib,
        &[
            "push",
            "-q",
            server.root.join("lib.git").to_str().unwrap(),
            "HEAD:main",
        ],
    );
    let main = d.join("src-main");
    fs::create_dir_all(&main).unwrap();
    sh_git(&main, &["init", "-q"]);
    fs::write(main.join("m.c"), "m").unwrap();
    sh_git(
        &main,
        &["submodule", "add", "-q", lib.to_str().unwrap(), "lib"],
    );
    sh_git(
        &main,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.lib.url",
            "../lib.git",
        ],
    );
    sh_git(&main, &["add", "-A"]);
    sh_git(&main, &["commit", "-q", "-m", "m"]);
    sh_git(
        &main,
        &[
            "push",
            "-q",
            server.root.join("main.git").to_str().unwrap(),
            "HEAD:main",
        ],
    );
    let hash = sh_git(&main, &["rev-parse", "HEAD"]);
    Some((Env { dir, server, git }, hash))
}

/// Files below `dir` holding `needle`.
fn holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t)
                    if t.is_file()
                        && fs::read(&p)
                            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)) =>
                {
                    hits.push(p)
                }
                _ => {}
            }
        }
    }
    hits
}

/// Spec "A marker token" and "A private repository": fetched with the credential, the
/// submodule too, asked for once, and the marker nowhere: not in any process's arguments or
/// environment while git used it, nor in the cache, the checkout or the account's files.
#[test]
fn a_private_repository_with_a_marker_token() {
    let Some((e, hash)) = private() else { return };
    let home = e.dir.path().join("home");
    let work = home.join(".acola/work/t");
    fs::create_dir_all(&work).unwrap();
    let mut c = client(Some(("u", MARKER)));
    let p = prepare(&e.git, &home, &work, &e.server.url("main"), "main", &mut c).unwrap();
    assert_eq!(p.fetched.hash, hash);
    assert_eq!(c.asked.get(), 1);
    assert_eq!(*c.servers.borrow(), [e.server.server()]);
    assert_eq!(
        fs::read(work.join(CHECKOUT).join("lib/lib.c")).unwrap(),
        b"l"
    );
    let reqs = e.server.requests();
    assert!(reqs.iter().any(|r| r.status == 401));
    let served: Vec<_> = reqs.iter().filter(|r| r.status == 200).collect();
    assert!(
        served.iter().any(|r| r.path.starts_with("/lib.git")),
        "{reqs:?}"
    );
    for r in &served {
        assert!(r.hits.is_empty(), "the marker was visible: {r:?}");
    }
    assert_eq!(holding(&home, MARKER.as_bytes()), Vec::<PathBuf>::new());
}

#[test]
fn no_credential_or_a_rejected_one_names_the_server() {
    let Some((e, _)) = private() else { return };
    let home = e.dir.path().join("home");
    let url = e.server.url("main");
    let server = e.server.server();
    let work = home.join(".acola/work/a");
    fs::create_dir_all(&work).unwrap();
    let mut none = client(None);
    let err = prepare(&e.git, &home, &work, &url, "main", &mut none).unwrap_err();
    assert!(
        err.contains(&server) && err.contains("needs a credential"),
        "{err}"
    );
    assert!(err.contains(&format!("[git.\"{server}\"]")), "{err}");
    let mut wrong = client(Some(("u", "tok-wrong-1")));
    let err = prepare(&e.git, &home, &work, &url, "main", &mut wrong).unwrap_err();
    assert!(err.contains("rejected the credential"), "{err}");
    assert!(!err.contains("tok-wrong-1"), "{err}");
    assert_eq!(wrong.asked.get(), 1);
}

/// The host account's `.netrc` does not answer for the client (G8).
#[test]
fn the_accounts_netrc_is_not_used() {
    let Some((mut e, _)) = private() else { return };
    let account = e.dir.path().join("account");
    fs::create_dir_all(&account).unwrap();
    fs::write(
        account.join(".netrc"),
        format!("machine localhost login u password {MARKER}\n"),
    )
    .unwrap();
    e.git.extra_env.push(("HOME".into(), account.into()));
    let home = e.dir.path().join("home");
    let work = home.join(".acola/work/n");
    fs::create_dir_all(&work).unwrap();
    let mut none = client(None);
    let err = prepare(
        &e.git,
        &home,
        &work,
        &e.server.url("main"),
        "main",
        &mut none,
    )
    .unwrap_err();
    assert!(err.contains("needs a credential"), "{err}");
    assert_eq!(none.asked.get(), 1);
}

/// A submodule on another server gets no credential (G8): that server takes the same login, and
/// still serves nothing, so the build stops naming the failure.
#[test]
fn a_submodule_on_another_server_gets_no_credential() {
    let Some((e, _)) = private() else { return };
    let other_dir = e.dir.path().join("other");
    fs::create_dir_all(&other_dir).unwrap();
    let Some(other) = Server::start(&other_dir, Some(("u", MARKER))).unwrap() else {
        return;
    };
    other.bare("lib");
    let d = e.dir.path();
    sh_git(
        &d.join("src-lib"),
        &[
            "push",
            "-q",
            other.root.join("lib.git").to_str().unwrap(),
            "HEAD:main",
        ],
    );
    let main = d.join("src-main");
    sh_git(
        &main,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.lib.url",
            &other.url("lib"),
        ],
    );
    sh_git(&main, &["commit", "-q", "-am", "elsewhere"]);
    sh_git(
        &main,
        &[
            "push",
            "-q",
            e.server.root.join("main.git").to_str().unwrap(),
            "HEAD:main",
        ],
    );
    let mut git = e.git.clone();
    // Both servers' certificates: the second's CA file goes last, so give git a bundle.
    let bundle = d.join("bundle.pem");
    let mut pems = Vec::new();
    for (_, ca) in e.server.git_env().into_iter().chain(other.git_env()) {
        pems.extend(fs::read(ca).unwrap());
    }
    fs::write(&bundle, pems).unwrap();
    git.extra_env = vec![("GIT_SSL_CAINFO".into(), bundle.into())];
    let home = d.join("home");
    let work = home.join(".acola/work/o");
    fs::create_dir_all(&work).unwrap();
    let mut c = client(Some(("u", MARKER)));
    let err = prepare(&git, &home, &work, &e.server.url("main"), "main", &mut c).unwrap_err();
    assert_eq!(*c.servers.borrow(), [e.server.server()]);
    assert!(!other.requests().is_empty(), "{err}");
    assert!(
        other.requests().iter().all(|r| r.status == 401),
        "{:?}",
        other.requests()
    );
    assert!(!err.contains(MARKER), "{err}");
}
