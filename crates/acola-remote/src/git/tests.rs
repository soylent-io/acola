//! Tests with real `git` against a local HTTPS server (change git-source tasks 2.2, 2.3, 2.4,
//! 2.7, 2.8). Credentials are tested in `crates/acola/tests/git.rs`, which has the binary that
//! answers git's prompts.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use acola_tools::PullRules;

use super::test_server::{Server, git as sh_git};
use super::*;

struct Env {
    dir: tempfile::TempDir,
    server: Server,
    git: Git,
}

impl Env {
    fn new() -> Option<Env> {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(dir.path(), None).unwrap()?;
        let git = Git {
            agent: PathBuf::from("/nonexistent"),
            extra_env: server.git_env(),
            cancel: None,
        };
        Some(Env { dir, server, git })
    }

    fn home(&self) -> PathBuf {
        let h = self.dir.path().join("home");
        fs::create_dir_all(&h).unwrap();
        h
    }

    /// A source repository `name` with `files`, served as `/NAME.git`; its first commit.
    fn repo(&self, name: &str, files: &[(&str, &[u8])]) -> (PathBuf, String) {
        let src = self.dir.path().join(format!("src-{name}"));
        fs::create_dir_all(&src).unwrap();
        sh_git(&src, &["init", "-q"]);
        self.server.bare(name);
        let hash = self.commit(&src, name, files);
        (src, hash)
    }

    /// Commits `files` in `src` and pushes it to the served `name`.
    fn commit(&self, src: &Path, name: &str, files: &[(&str, &[u8])]) -> String {
        for (p, data) in files {
            let path = src.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        sh_git(src, &["add", "-A"]);
        sh_git(src, &["commit", "-q", "-m", "c", "--allow-empty"]);
        let bare = self.server.root.join(format!("{name}.git"));
        sh_git(
            src,
            &["push", "-q", "-f", bare.to_str().unwrap(), "HEAD:main"],
        );
        sh_git(src, &["rev-parse", "HEAD"])
    }

    fn fetch(&self, url: &str, rev: &str) -> Result<Fetched, String> {
        let cache = Cache::open(&self.home(), url).unwrap();
        cache.fetch(
            &self.git,
            url,
            rev,
            &mut Creds::new(server_of(url)?, &mut NoCred),
        )
    }

    fn work(&self, name: &str) -> PathBuf {
        let w = self.dir.path().join("work").join(name);
        fs::create_dir_all(&w).unwrap();
        w
    }

    fn prepare(&self, work: &Path, url: &str, rev: &str) -> Result<Prepared, String> {
        prepare(&self.git, &self.home(), work, url, rev, &mut NoCred)
    }
}

/// A client without credentials, which fails a test that asks.
struct NoCred;

impl Asker for NoCred {
    fn ask(&mut self, server: &str) -> Option<Credential> {
        panic!("asked for a credential for {server}");
    }
}

/// Content that does not compress, so fetched sizes follow it.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[test]
fn urls_hashes_and_refs() {
    assert_eq!(server_of("https://example.com/o/r"), Ok("example.com"));
    assert_eq!(
        server_of("https://example.com:8443/r.git"),
        Ok("example.com:8443")
    );
    assert!(server_of("http://example.com/r").is_err());
    assert!(server_of("https://u:p@example.com/r").is_err());
    assert!(server_of("https:///r").is_err());
    assert!(server_of("ssh://example.com/r").is_err());
    assert!(is_full_hash(&"a".repeat(40)) && is_full_hash(&"0".repeat(64)));
    assert!(!is_full_hash(&"a".repeat(39)) && !is_full_hash(&"g".repeat(40)));
    assert!(may_be_short_hash("abc1234") && !may_be_short_hash("main"));
    for ok in ["main", "v1.2", "release/2026", "feature-x"] {
        assert!(valid_ref(ok), "{ok}");
    }
    for bad in [
        "",
        "-x",
        "--upload-pack=x",
        "a..b",
        "a b",
        "a:b",
        "x.lock",
        "a@{1}",
        "/a",
        "a/",
    ] {
        assert!(!valid_ref(bad), "{bad}");
    }
    assert_eq!(cache_name("https://a/b"), cache_name("https://a/b"));
    assert_ne!(cache_name("https://a/b"), cache_name("https://a/c"));
}

#[test]
fn submodule_urls_are_https_only() {
    let base = "https://example.com/o/r.git";
    assert_eq!(resolve_url(base, "../s.git"), "https://example.com/o/s.git");
    assert_eq!(resolve_url(base, "./s"), "https://example.com/o/r.git/s");
    assert_eq!(resolve_url(base, "../../../../x"), "https://example.com/x");
    let urls = submodule_urls(
        "submodule.a.url ../a.git\nsubmodule.b.url git@example.com:o/b.git\nsubmodule.c.url file:///tmp/c\n",
    );
    assert_eq!(urls.len(), 3);
    let refused = refused_submodules(base, &urls);
    assert_eq!(refused.len(), 2);
    assert!(refused[0].starts_with("submodule b:"), "{refused:?}");
    assert!(refused[1].starts_with("submodule c:"), "{refused:?}");
}

#[test]
fn auth_words_and_no_access() {
    assert!(needs_auth(
        "fatal: could not read Username for 'https://h': terminal prompts disabled"
    ));
    assert!(needs_auth(
        "fatal: Authentication failed for 'https://h/r.git/'"
    ));
    assert!(!needs_auth("fatal: couldn't find remote ref main"));
    let m = no_access("h:1", false);
    assert!(
        m.contains("[git.\"h:1\"]") && m.contains("needs a credential"),
        "{m}"
    );
    assert!(no_access("h", true).contains("rejected"));
}

#[test]
fn fetch_by_hash_branch_and_tag() {
    let Some(e) = Env::new() else { return };
    let (src, a) = e.repo("r", &[("a.txt", b"a"), ("dir/b.txt", b"b")]);
    let url = e.server.url("r");
    let f = e.fetch(&url, &a).unwrap();
    assert_eq!(f.hash, a);
    assert!(f.bytes.is_some_and(|n| n > 0), "{f:?}");
    // A cached hash makes no request.
    let before = e.server.requests().len();
    let again = e.fetch(&url, &a).unwrap();
    assert_eq!((again.hash.as_str(), again.bytes), (a.as_str(), None));
    assert_eq!(e.server.requests().len(), before);
    // A branch and a tag resolve at the server, each build.
    let b = e.commit(&src, "r", &[("a.txt", b"a2")]);
    assert_eq!(e.fetch(&url, "main").unwrap().hash, b);
    sh_git(&src, &["tag", "-a", "-m", "t", "v1", &a]);
    let bare = e.server.root.join("r.git");
    sh_git(&src, &["push", "-q", bare.to_str().unwrap(), "v1"]);
    assert_eq!(e.fetch(&url, "v1").unwrap().hash, a);
    // Every commit is kept under its ref.
    let cache = Cache::open(&e.home(), &url).unwrap();
    let refs = e
        .git
        .out(&cache.dir, &["for-each-ref", "--format=%(refname)"])
        .unwrap();
    let refs = String::from_utf8(refs).unwrap();
    assert!(refs.contains(&format!("refs/acola/{a}")) && refs.contains(&format!("refs/acola/{b}")));
}

#[test]
fn short_and_missing_revisions_are_refused() {
    let Some(e) = Env::new() else { return };
    let (_, a) = e.repo("r", &[("a", b"a")]);
    let url = e.server.url("r");
    let short = e.fetch(&url, &a[..10]).unwrap_err();
    assert!(short.contains("full commit hash"), "{short}");
    let missing = e.fetch(&url, &"1".repeat(40)).unwrap_err();
    assert!(missing.contains("has no commit"), "{missing}");
    let branch = e.fetch(&url, "nope").unwrap_err();
    assert!(branch.contains("no branch or tag nope"), "{branch}");
    assert!(
        e.fetch(&url, "--upload-pack=x")
            .unwrap_err()
            .contains("not a commit hash")
    );
}

#[test]
fn a_later_commit_fetches_what_it_adds() {
    let Some(e) = Env::new() else { return };
    let files: Vec<(String, Vec<u8>)> = (0..100)
        .map(|i| (format!("f/{i}.bin"), noise(i, 4096)))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let (src, a) = e.repo("big", &refs);
    let url = e.server.url("big");
    let first = e.fetch(&url, &a).unwrap().bytes.unwrap();
    let b = e.commit(&src, "big", &[("f/0.bin", &noise(1000, 4096))]);
    let second = e.fetch(&url, &b).unwrap().bytes.unwrap();
    assert!(second * 10 < first, "first {first}, second {second}");
}

#[test]
fn two_fetches_at_once() {
    let Some(e) = Env::new() else { return };
    let (src, a) = e.repo("r", &[("a", b"a")]);
    let b = e.commit(&src, "r", &[("a", b"b")]);
    let url = e.server.url("r");
    std::thread::scope(|s| {
        let t: Vec<_> = [&a, &b]
            .map(|h| s.spawn(|| e.fetch(&url, h)))
            .into_iter()
            .collect();
        for (t, h) in t.into_iter().zip([&a, &b]) {
            assert_eq!(&t.join().unwrap().unwrap().hash, h);
        }
    });
}

#[test]
fn the_accounts_git_settings_are_ignored() {
    let Some(mut e) = Env::new() else { return };
    let (_, a) = e.repo("r", &[("a", b"a")]);
    let url = e.server.url("r");
    // A host account whose settings would send the fetch elsewhere and run a hook.
    let home = e.dir.path().join("account");
    fs::create_dir_all(home.join(".config/git")).unwrap();
    let rules = format!(
        "[url \"https://nowhere.invalid/\"]\n\tinsteadOf = {url}\n[core]\n\thooksPath = {}\n",
        home.join("hooks").display()
    );
    fs::write(home.join(".gitconfig"), &rules).unwrap();
    fs::write(home.join(".config/git/config"), &rules).unwrap();
    fs::create_dir_all(home.join("hooks")).unwrap();
    let hook = home.join("hooks/post-checkout");
    fs::write(
        &hook,
        format!("#!/bin/sh\ntouch {}/hooked\n", home.display()),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    e.git.extra_env.push(("HOME".into(), home.clone().into()));
    e.git
        .extra_env
        .push(("XDG_CONFIG_HOME".into(), home.join(".config").into()));
    let work = e.work("t");
    e.prepare(&work, &url, &a).unwrap();
    assert!(!home.join("hooked").exists());
}

fn mtime(p: &Path) -> SystemTime {
    fs::metadata(p).unwrap().modified().unwrap()
}

#[test]
fn checkout_restores_tracked_files_and_keeps_outputs() {
    let Some(e) = Env::new() else { return };
    let (src, a) = e.repo("r", &[("a.c", b"a1"), ("b.c", b"b1"), ("Makefile", b"m")]);
    let url = e.server.url("r");
    let work = e.work("t");
    let p = e.prepare(&work, &url, &a).unwrap();
    assert_eq!(p.rewritten, 3);
    assert!(p.config.is_none());
    let co = work.join(CHECKOUT);
    assert_eq!(fs::read(co.join("a.c")).unwrap(), b"a1");
    // A build changes a tracked file and leaves an output.
    fs::write(co.join("a.c"), b"changed").unwrap();
    fs::write(co.join("a.o"), b"obj").unwrap();
    let p = e.prepare(&work, &url, &a).unwrap();
    assert_eq!(fs::read(co.join("a.c")).unwrap(), b"a1");
    assert_eq!(fs::read(co.join("a.o")).unwrap(), b"obj");
    assert_eq!(p.rewritten, 1);
    // The next commit: unchanged files keep their mtimes; an untracked file where it now
    // tracks one is replaced.
    std::thread::sleep(Duration::from_millis(20));
    let before = mtime(&co.join("b.c"));
    fs::write(co.join("new.c"), b"untracked").unwrap();
    let b = e.commit(
        &src,
        "r",
        &[
            ("a.c", b"a2"),
            ("new.c", b"tracked"),
            (".acola", b"x = 1\n"),
        ],
    );
    let p = e.prepare(&work, &url, &b).unwrap();
    assert_eq!(mtime(&co.join("b.c")), before);
    assert_eq!(fs::read(co.join("a.c")).unwrap(), b"a2");
    assert_eq!(fs::read(co.join("new.c")).unwrap(), b"tracked");
    assert_eq!(p.config.as_deref(), Some(&b"x = 1\n"[..]));
    // The build's .git: at the commit, detached, objects from the cache.
    assert_eq!(
        e.git.out(&co, &["rev-parse", "HEAD"]).unwrap().trim_ascii(),
        b.as_bytes()
    );
    assert!(e.git.out(&co, &["symbolic-ref", "-q", "HEAD"]).is_err());
    assert!(
        fs::read_to_string(co.join(".git/objects/info/alternates"))
            .unwrap()
            .contains(".acola/git/")
    );
    // Readable by the host account only.
    let cache = Cache::open(&e.home(), &url).unwrap();
    for d in [cache_root(&e.home()), cache.dir, co] {
        assert_eq!(
            fs::metadata(&d).unwrap().permissions().mode() & 0o077,
            0,
            "{d:?}"
        );
    }
}

#[test]
fn results_are_untracked_and_changed_files_and_pulls() {
    let Some(e) = Env::new() else { return };
    let (_, a) = e.repo("r", &[("a.c", b"a"), ("b.c", b"b"), ("sub/c.c", b"c")]);
    let url = e.server.url("r");
    let work = e.work("t");
    e.prepare(&work, &url, &a).unwrap();
    let co = work.join(CHECKOUT);
    fs::write(co.join("a.c"), b"rewritten").unwrap();
    // Same content, new mtime: not a result.
    fs::write(co.join("b.c"), b"b").unwrap();
    fs::write(co.join("app"), b"exe").unwrap();
    fs::create_dir_all(co.join("target/release")).unwrap();
    fs::write(co.join("target/release/app"), b"x").unwrap();
    fs::write(co.join("target/release/dep.o"), b"x").unwrap();
    fs::write(co.join("sub/c.o"), b"x").unwrap();
    let rules = PullRules::new(
        &[PathBuf::from("target")],
        &[acola_tools::Pull::parse("target/release/app", acola_tools::Kind::Any).unwrap()],
    )
    .unwrap()
    .with_globs(&["**/*.o".into()])
    .unwrap();
    let found = results::walk(&e.git, &co, &rules, &mut |w| panic!("{w}")).unwrap();
    let names: BTreeSet<String> = found
        .iter()
        .map(|(p, _)| String::from_utf8_lossy(p).into_owned())
        .collect();
    let want: BTreeSet<String> = ["a.c", "app", "target/release/app"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(names, want);
}

#[test]
fn submodules_on_the_same_server_and_refusals() {
    let Some(e) = Env::new() else { return };
    let (_, s) = e.repo("lib", &[("lib.c", b"l")]);
    let src = e.dir.path().join("src-main");
    fs::create_dir_all(&src).unwrap();
    sh_git(&src, &["init", "-q"]);
    fs::write(src.join("m.c"), b"m").unwrap();
    let lib = e.server.root.join("lib.git");
    sh_git(
        &src,
        &["submodule", "add", "-q", lib.to_str().unwrap(), "lib"],
    );
    sh_git(
        &src,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.lib.url",
            "../lib.git",
        ],
    );
    e.server.bare("main");
    let m = e.commit(&src, "main", &[]);
    let url = e.server.url("main");
    let work = e.work("t");
    e.prepare(&work, &url, &m).unwrap();
    let co = work.join(CHECKOUT);
    assert_eq!(fs::read(co.join("lib/lib.c")).unwrap(), b"l");
    assert_eq!(
        e.git
            .out(&co.join("lib"), &["rev-parse", "HEAD"])
            .unwrap()
            .trim_ascii(),
        s.as_bytes()
    );
    // A submodule is not a result, nor are its files.
    let rules = PullRules::new(&[], &[]).unwrap();
    let found = results::walk(&e.git, &co, &rules, &mut |w| panic!("{w}")).unwrap();
    assert!(found.is_empty(), "{found:?}");
    // A later commit drops the submodule: its directory stays, and its files are no results.
    sh_git(&src, &["rm", "-q", "lib"]);
    let dropped = e.commit(&src, "main", &[]);
    e.prepare(&work, &url, &dropped).unwrap();
    assert!(co.join("lib/lib.c").exists());
    let found = results::walk(&e.git, &co, &rules, &mut |w| panic!("{w}")).unwrap();
    assert!(found.is_empty(), "{found:?}");
    // A submodule over another protocol stops the build before it starts.
    sh_git(
        &src,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.lib.url",
            "git@example.com:o/lib.git",
        ],
    );
    let n = e.commit(&src, "main", &[]);
    let err = e.prepare(&e.work("u"), &url, &n).unwrap_err();
    assert!(
        err.contains("submodule lib") && err.contains("https"),
        "{err}"
    );
}

#[test]
fn lfs_without_git_lfs_is_refused() {
    let Some(e) = Env::new() else { return };
    let (_, a) = e.repo(
        "r",
        &[(
            ".gitattributes",
            b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )],
    );
    let has_lfs = e
        .git
        .run(e.dir.path(), &["lfs", "version"], None, None)
        .is_ok();
    let r = e.prepare(&e.work("t"), &e.server.url("r"), &a);
    match has_lfs {
        false => assert!(r.unwrap_err().contains("git-lfs is not on the build host")),
        true => eprintln!("git-lfs present: its refusal is not tested here"),
    }
}

#[test]
fn expiry_and_forget() {
    let Some(e) = Env::new() else { return };
    let (src, a) = e.repo("r", &[("a", b"a")]);
    let b = e.commit(&src, "r", &[("a", b"b")]);
    let url = e.server.url("r");
    let home = e.home();
    // Two trees of one repository; the second uses commit b.
    let w1 = crate::workdir::work_root(&home).join("1".repeat(32));
    let w2 = crate::workdir::work_root(&home).join("2".repeat(32));
    fs::create_dir_all(&w1).unwrap();
    fs::create_dir_all(&w2).unwrap();
    prepare(&e.git, &home, &w1, &url, &a, &mut NoCred).unwrap();
    prepare(&e.git, &home, &w2, &url, &b, &mut NoCred).unwrap();
    let cache = Cache::open(&home, &url).unwrap();
    let refs =
        |c: &Cache| String::from_utf8(e.git.out(&c.dir, &["for-each-ref"]).unwrap()).unwrap();
    // Not old yet: nothing goes.
    let uses = in_use(&home);
    assert_eq!(uses[&cache_name(&url)].len(), 2);
    let later = SystemTime::now() + MAX_AGE + Duration::from_secs(60);
    assert!(
        !cache
            .expire(&e.git, &BTreeSet::new(), SystemTime::now(), MAX_AGE)
            .unwrap()
    );
    // Old, and only b in use: a's ref goes.
    let only_b: BTreeSet<String> = [b.clone()].into();
    assert!(cache.expire(&e.git, &only_b, later, MAX_AGE).unwrap());
    let r = refs(&cache);
    assert!(!r.contains(&a) && r.contains(&b), "{r}");
    // Forgetting one tree keeps the cache the other uses; forgetting both removes it.
    let u1 = uses_of(&w1);
    fs::remove_dir_all(&w1).unwrap();
    forget_cache(&home, u1).unwrap();
    assert!(cache.dir.exists());
    let u2 = uses_of(&w2);
    fs::remove_dir_all(&w2).unwrap();
    forget_cache(&home, u2).unwrap();
    assert!(!cache.dir.exists());
    // A cache whose refs all expire is removed.
    let w3 = crate::workdir::work_root(&home).join("3".repeat(32));
    fs::create_dir_all(&w3).unwrap();
    prepare(&e.git, &home, &w3, &url, &a, &mut NoCred).unwrap();
    assert!(
        cache
            .expire(&e.git, &BTreeSet::new(), later, MAX_AGE)
            .unwrap()
    );
    assert!(!cache.dir.exists());
}

#[test]
fn drop_outputs_cleans_the_checkout() {
    let Some(e) = Env::new() else { return };
    let (_, a) = e.repo("r", &[("a", b"a")]);
    let work = e.work("t");
    assert!(!drop_outputs(&e.git, &work).unwrap());
    e.prepare(&work, &e.server.url("r"), &a).unwrap();
    let co = work.join(CHECKOUT);
    fs::write(co.join("out.o"), b"o").unwrap();
    fs::write(work.join(SENT), b"").unwrap();
    assert!(drop_outputs(&e.git, &work).unwrap());
    assert!(!co.join("out.o").exists() && co.join("a").exists() && !work.join(SENT).exists());
}

use std::os::unix::fs::PermissionsExt;

#[test]
fn another_repositorys_checkout_starts_over() {
    let Some(e) = Env::new() else { return };
    let (_, a) = e.repo("a", &[("a.c", b"a")]);
    let (_, b) = e.repo("b", &[("b.c", b"b")]);
    let work = e.work("t");
    e.prepare(&work, &e.server.url("a"), &a).unwrap();
    let co = work.join(CHECKOUT);
    fs::write(co.join("a.o"), b"o").unwrap();
    fs::write(work.join(SENT), b"").unwrap();
    e.prepare(&work, &e.server.url("b"), &b).unwrap();
    assert!(co.join("b.c").exists());
    assert!(!co.join("a.o").exists() && !co.join("a.c").exists());
    assert!(!work.join(SENT).exists());
}

#[test]
fn a_killed_git_leaves_no_lock_and_cancel_kills() {
    let d = tempfile::tempdir().unwrap();
    let g = d.path().join(".git");
    fs::create_dir_all(g.join("objects/pack")).unwrap();
    fs::create_dir_all(g.join("refs/acola")).unwrap();
    for f in [
        "index.lock",
        "shallow.lock",
        "refs/acola/x.lock",
        "objects/pack/keep.lock",
        "HEAD",
    ] {
        fs::write(g.join(f), b"").unwrap();
    }
    clear_locks(&g);
    assert!(!g.join("index.lock").exists() && !g.join("shallow.lock").exists());
    assert!(!g.join("refs/acola/x.lock").exists());
    assert!(g.join("objects/pack/keep.lock").exists() && g.join("HEAD").exists());

    let cancel = std::sync::atomic::AtomicBool::new(false);
    let start = std::time::Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let out = output(cmd, Some(&cancel)).unwrap();
        assert!(!out.status.success());
    });
    assert!(start.elapsed() < Duration::from_secs(10));
}
