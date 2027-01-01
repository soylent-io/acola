//! Builds of a repository's commit that the build host fetches itself (change git-source): a
//! bare cache per repository under `~/.acola/git` (G3), a checkout per tree whose objects come
//! from it (G4), and the results the build left in that checkout (G5). `git` runs isolated from
//! the host account's settings (G8); credentials reach it only through [`cred`] (G7).

pub mod cred;
pub mod results;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cred::{Askpass, Credential};

use crate::lanes::private_dir;
use crate::workdir::Lock;

/// Caches and refs unused this long go (G3).
pub const MAX_AGE: Duration = crate::workdir::MAX_AGE;

/// The checkout below a tree's host directory.
pub const CHECKOUT: &str = "checkout";
/// What came back from the checkout, below a tree's host directory (G5).
pub const SENT: &str = "checkout.sent";
/// The tree's repository and commit: `CACHE-NAME HASH`, below its host directory.
const USES: &str = "git-commit";
/// Each cached commit's last use, by hash, below its cache.
const USED_DIR: &str = "acola-used";
/// The repository's URL, below its cache.
const URL_FILE: &str = "acola-url";

/// `~/.acola/git`.
pub fn cache_root(home: &Path) -> PathBuf {
    home.join(".acola/git")
}

/// The cache's directory name for `url`.
pub fn cache_name(url: &str) -> String {
    format!(
        "{}.git",
        acola_proto::hex(&blake3::hash(url.as_bytes()).as_bytes()[..16])
    )
}

/// `HOST[:PORT]` of an `https://` URL with no user or password; an error says what is wrong.
pub fn server_of(url: &str) -> Result<&str, String> {
    acola_proto::git::server_of(url).map_err(|why| format!("{url}: {why}"))
}

/// A full commit hash: 40 or 64 hex digits.
pub fn is_full_hash(rev: &str) -> bool {
    matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Hex that may be an abbreviated hash.
fn may_be_short_hash(rev: &str) -> bool {
    (4..40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A branch or tag name git would take as one argument, not an option.
fn valid_ref(rev: &str) -> bool {
    !rev.is_empty()
        && !rev.starts_with(['-', '/', '.'])
        && !rev.ends_with(['/', '.'])
        && !rev.contains("..")
        && !rev.contains("@{")
        && !rev.ends_with(".lock")
        && rev
            .chars()
            .all(|c| !c.is_control() && !" ~^:?*[\\".contains(c))
}

/// `git` isolated from the host account (G8).
#[derive(Clone, Debug)]
pub struct Git {
    /// The agent's binary, git's askpass helper.
    pub agent: PathBuf,
    /// Added to git's environment, e.g. a test server's CA file.
    pub extra_env: Vec<(OsString, OsString)>,
    /// Set when the session ends: a running git is killed.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// A failed git command: its stderr, redacted, and whether the server asked for access.
#[derive(Debug)]
pub struct Failed {
    pub text: String,
    pub auth: bool,
}

/// git's words for a server that wants a credential, or refused one (`LC_ALL=C`).
fn needs_auth(stderr: &str) -> bool {
    [
        "could not read Username",
        "could not read Password",
        "Authentication failed",
        "terminal prompts disabled",
        "returned error: 401",
        "returned error: 403",
        "HTTP Basic: Access denied",
    ]
    .iter()
    .any(|p| stderr.contains(p))
}

impl Git {
    /// `git -C dir ARGS`, with the host account's settings, hooks, templates and other
    /// protocols out of reach.
    pub fn command(&self, dir: &Path) -> Command {
        let mut c = Command::new("git");
        for (k, _) in std::env::vars_os() {
            if k.as_encoded_bytes().starts_with(b"GIT_") {
                c.env_remove(k);
            }
        }
        c.env_remove("SSH_ASKPASS")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_TEMPLATE_DIR", "")
            .env("LC_ALL", "C")
            .env_remove("XDG_CONFIG_HOME")
            .envs(self.extra_env.iter().map(|(k, v)| (k, v)))
            // No file of the account's home, `.netrc` included: git ignores what it cannot reach.
            .env("HOME", "/dev/null")
            .arg("-C")
            .arg(dir);
        for kv in [
            "core.hooksPath=/dev/null",
            "core.attributesFile=/dev/null",
            "core.excludesFile=/dev/null",
            "core.fsmonitor=false",
            "credential.helper=",
            "protocol.allow=never",
            "protocol.https.allow=always",
            "submodule.fetchJobs=1",
            "gc.auto=0",
            "maintenance.auto=false",
        ] {
            c.arg("-c").arg(kv);
        }
        c.stdin(Stdio::null());
        c
    }

    /// Runs `git -C dir ARGS`; its stderr redacted of `cred`'s secret on failure.
    fn run(
        &self,
        dir: &Path,
        args: &[&str],
        server: Option<&str>,
        cred: Option<&Arc<Credential>>,
    ) -> Result<Output, Failed> {
        let mut cmd = self.command(dir);
        cmd.args(args);
        let askpass = match (server, cred) {
            (Some(s), Some(c)) => {
                let a = Askpass::start(s, c.clone()).map_err(|e| Failed {
                    text: format!("askpass: {e}"),
                    auth: false,
                })?;
                a.attach(&mut cmd, &self.agent);
                Some(a)
            }
            _ => None,
        };
        let out = output(cmd, self.cancel.as_deref()).map_err(|e| Failed {
            text: format!("git: {e}"),
            auth: false,
        });
        drop(askpass);
        let out = out?;
        if out.status.success() {
            return Ok(out);
        }
        let text = cred::redact(
            String::from_utf8_lossy(&out.stderr).trim(),
            cred.map(|c| &**c),
        );
        Err(Failed {
            auth: needs_auth(&text),
            text: if text.is_empty() {
                format!("git {}: {}", args.first().unwrap_or(&""), out.status)
            } else {
                text
            },
        })
    }

    /// [`Git::run`] for a command that needs no credential; its stdout.
    fn out(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        self.run(dir, args, None, None)
            .map(|o| o.stdout)
            .map_err(|f| f.text)
    }
}

/// Removes the `*.lock` files git leaves in `gitdir` when it is killed, outside `objects`.
fn clear_locks(gitdir: &Path) {
    let mut stack = vec![gitdir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() && e.file_name() != "objects" {
                stack.push(e.path());
            } else if t.is_file() && e.file_name().as_encoded_bytes().ends_with(b".lock") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// `cmd`'s output, its process group killed once `cancel` is set.
fn output(mut cmd: Command, cancel: Option<&AtomicBool>) -> io::Result<Output> {
    let Some(cancel) = cancel else {
        return cmd.output();
    };
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let read = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            b
        })
    };
    let out = read(Box::new(child.stdout.take().unwrap()));
    let err = read(Box::new(child.stderr.take().unwrap()));
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if cancel.load(Ordering::SeqCst) {
            // SAFETY: kill has no memory preconditions; the group is the child's own.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// Asks the client for a credential for a server (CRED_NEEDED, CRED).
pub trait Asker {
    fn ask(&mut self, server: &str) -> Option<Credential>;
}

/// The credential of a session: none until a server refuses an anonymous fetch, then asked for
/// once, and only for the repository's server (G7).
pub struct Creds<'a> {
    server: String,
    asker: &'a mut dyn Asker,
    held: Option<Arc<Credential>>,
}

impl<'a> Creds<'a> {
    pub fn new(server: &str, asker: &'a mut dyn Asker) -> Creds<'a> {
        Creds {
            server: server.to_string(),
            asker,
            held: None,
        }
    }

    /// Runs `f`, with the credential once the server asked for one; the error names the server
    /// and how to set a credential.
    fn with<T>(
        &mut self,
        mut f: impl FnMut(Option<&Arc<Credential>>) -> Result<T, Failed>,
    ) -> Result<T, String> {
        loop {
            match f(self.held.as_ref()) {
                Ok(v) => return Ok(v),
                // Asked once: an answer is kept, and no answer ends here.
                Err(e) if e.auth && self.held.is_none() => {
                    self.held = self.asker.ask(&self.server).map(Arc::new);
                    if self.held.is_none() {
                        return Err(no_access(&self.server, false));
                    }
                }
                Err(e) if e.auth => return Err(no_access(&self.server, true)),
                Err(e) => return Err(e.text),
            }
        }
    }
}

/// Why a fetch had no access, and how to set a credential.
fn no_access(server: &str, rejected: bool) -> String {
    let why = match rejected {
        true => format!("{server} rejected the credential"),
        false => format!(
            "{server} needs a credential (the repository is private or does not exist), and the client has none"
        ),
    };
    format!(
        "{why}; set one with credential_command in [git.\"{server}\"] of ~/.config/acola/config.toml, or in git's credential helper"
    )
}

/// The exclusive lock at `path`, held until dropped; none when `wait` is false and another
/// holds it.
fn lock(path: &Path, wait: bool) -> io::Result<Option<Lock>> {
    loop {
        let f = crate::workdir::open_lock_at(path)?;
        if wait {
            f.lock()?;
        } else {
            match f.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        // The cache's removal takes the lock file with it: lock the new one.
        if crate::workdir::same_file(&f, path)? {
            return Ok(Some(f));
        }
    }
}

/// Packs in `pack`, by name, and their sizes.
fn packs(pack: &Path) -> std::collections::BTreeMap<OsString, u64> {
    (fs::read_dir(pack).into_iter().flatten().flatten())
        .filter_map(|e| Some((e.file_name(), e.metadata().ok()?.len())))
        .collect()
}

/// A repository's cache, locked while it fetches.
pub struct Cache {
    pub dir: PathBuf,
}

/// What a fetch did (G9).
#[derive(Debug)]
pub struct Fetched {
    pub hash: String,
    /// Bytes added to the cache; none when the commit was there.
    pub bytes: Option<u64>,
    pub took: Duration,
}

impl Cache {
    pub fn open(home: &Path, url: &str) -> io::Result<Cache> {
        let root = cache_root(home);
        private_dir(&root)?;
        Ok(Cache {
            dir: root.join(cache_name(url)),
        })
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.with_extension("lock")
    }

    fn ensure(&self, git: &Git, url: &str) -> Result<(), String> {
        if self.dir.join("HEAD").is_file() {
            return Ok(());
        }
        let err = |e: io::Error| format!("{}: {e}", self.dir.display());
        private_dir(&self.dir).map_err(err)?;
        git.out(&self.dir, &["init", "-q", "--bare"])?;
        // Which repository it holds, for people.
        fs::write(self.dir.join(URL_FILE), format!("{url}\n")).map_err(err)
    }

    /// Whether the cache holds `hash` as a commit.
    fn has(&self, git: &Git, hash: &str) -> bool {
        let spec = format!("{hash}^{{commit}}");
        git.run(&self.dir, &["cat-file", "-e", &spec], None, None)
            .is_ok()
    }

    /// Fetches `rev` of `url` at depth 1, unless it is a hash the cache holds, and keeps it
    /// under `refs/acola/HASH` so the next fetch gets only what a later commit adds.
    pub fn fetch(
        &self,
        git: &Git,
        url: &str,
        rev: &str,
        creds: &mut Creds,
    ) -> Result<Fetched, String> {
        let _lock = lock(&self.lock_path(), true).map_err(|e| format!("cache lock: {e}"))?;
        self.ensure(git, url)?;
        // Held here, no git runs in the cache: a lock file is a killed fetch's.
        clear_locks(&self.dir);
        let start = Instant::now();
        let full = is_full_hash(rev);
        let hash = rev.to_ascii_lowercase();
        if full && self.has(git, &hash) {
            self.used(&hash);
            return Ok(Fetched {
                hash,
                bytes: None,
                took: start.elapsed(),
            });
        }
        if !full && !valid_ref(rev) {
            return Err(format!("{rev}: not a commit hash, branch or tag"));
        }
        // Each fetch lands as one pack, whose size is what it fetched.
        let pack = self.dir.join("objects/pack");
        let before = packs(&pack);
        // A hash goes straight to its ref; a branch or tag through FETCH_HEAD.
        let target = match full {
            true => format!("+{hash}:refs/acola/{hash}"),
            false => rev.to_string(),
        };
        let server = creds.server.clone();
        creds
            .with(|c| {
                let args = [
                    "-c",
                    "fetch.unpackLimit=1",
                    "fetch",
                    "-q",
                    "--depth",
                    "1",
                    "--no-tags",
                    url,
                    &target,
                ];
                git.run(&self.dir, &args, Some(&server), c)
            })
            .map_err(|e| not_found(e, rev, &server))?;
        let hash = match full {
            true => hash,
            false => {
                let out = git.out(
                    &self.dir,
                    &["rev-parse", "--verify", "-q", "FETCH_HEAD^{commit}"],
                )?;
                let hash = String::from_utf8_lossy(&out).trim().to_string();
                if !is_full_hash(&hash) {
                    return Err(format!("{rev}: no commit"));
                }
                git.out(
                    &self.dir,
                    &["update-ref", &format!("refs/acola/{hash}"), &hash],
                )?;
                hash
            }
        };
        self.used(&hash);
        let bytes = (packs(&pack).into_iter())
            .filter(|(name, _)| !before.contains_key(name))
            .map(|(_, n)| n)
            .sum();
        Ok(Fetched {
            bytes: Some(bytes),
            hash,
            took: start.elapsed(),
        })
    }

    /// Marks `hash` used now.
    fn used(&self, hash: &str) {
        let dir = self.dir.join(USED_DIR);
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(dir.join(hash), b"");
    }

    /// Refs unused for `max_age` that no checkout uses go, then unreferenced objects; a cache
    /// left without refs is removed (G3). Skipped while another session holds the cache.
    pub fn expire(
        &self,
        git: &Git,
        in_use: &BTreeSet<String>,
        now: SystemTime,
        max_age: Duration,
    ) -> io::Result<bool> {
        let Some(_lock) = lock(&self.lock_path(), false)? else {
            return Ok(false);
        };
        let used = self.dir.join(USED_DIR);
        let mut dropped = false;
        let mut left = 0;
        for e in fs::read_dir(&used).into_iter().flatten().flatten() {
            let hash = e.file_name().to_string_lossy().into_owned();
            let old = crate::workdir::older_than(&e.path(), now, max_age);
            if old && !in_use.contains(&hash) && is_full_hash(&hash) {
                let r = format!("refs/acola/{hash}");
                let _ = git.out(&self.dir, &["update-ref", "-d", &r]);
                let _ = fs::remove_file(e.path());
                dropped = true;
            } else {
                left += 1;
            }
        }
        if left == 0 && self.dir.exists() {
            fs::remove_dir_all(&self.dir)?;
            let _ = fs::remove_file(self.lock_path());
            return Ok(true);
        }
        if dropped {
            let _ = git.out(
                &self.dir,
                &["-c", "gc.reflogExpire=now", "gc", "-q", "--prune=now"],
            );
        }
        Ok(dropped)
    }
}

fn not_found(e: String, rev: &str, server: &str) -> String {
    let missing = [
        "couldn't find remote ref",
        "not our ref",
        "unadvertised object",
        "no such remote ref",
    ]
    .iter()
    .any(|p| e.contains(p));
    match missing {
        true if is_full_hash(rev) => format!("{server} has no commit {rev}"),
        true if may_be_short_hash(rev) => format!(
            "{rev} is not a branch or tag on {server}; an abbreviated hash does not do: give the full commit hash"
        ),
        true => format!("{server} has no branch or tag {rev}"),
        false => e,
    }
}

/// Resolves a submodule URL of `.gitmodules` against the repository's URL.
fn resolve_url(base: &str, url: &str) -> String {
    if !(url.starts_with("./") || url.starts_with("../")) {
        return url.to_string();
    }
    let mut parts: Vec<&str> = base.trim_end_matches('/').split('/').collect();
    for c in url.split('/') {
        match c {
            "." => {}
            ".." => {
                if parts.len() > 3 {
                    parts.pop();
                }
            }
            c => parts.push(c),
        }
    }
    parts.join("/")
}

/// The submodules of `.gitmodules` text that are refused: name and why (G8).
pub fn refused_submodules(base: &str, entries: &[(String, String)]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|(name, url)| {
            let url = resolve_url(base, url);
            server_of(&url)
                .err()
                .map(|why| format!("submodule {name}: {why}; only https:// is fetched"))
        })
        .collect()
}

/// `submodule.NAME.url VALUE` lines of `git config --get-regexp`.
fn submodule_urls(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            let name = k.strip_prefix("submodule.")?.strip_suffix(".url")?;
            Some((name.to_string(), v.to_string()))
        })
        .collect()
}

/// A commit fetched and checked out, ready to build (G6).
#[derive(Debug)]
pub struct Prepared {
    pub fetched: Fetched,
    /// The commit's `.acola`.
    pub config: Option<Vec<u8>>,
    pub checkout_took: Duration,
    pub rewritten: u64,
}

/// Fetches `rev` of `url` into the cache, checks it out in `work`'s checkout with its
/// submodules, and drops the credential (G3, G4, G7, G8). Held under the tree's exclusive lock.
pub fn prepare(
    git: &Git,
    home: &Path,
    work: &Path,
    url: &str,
    rev: &str,
    asker: &mut dyn Asker,
) -> Result<Prepared, String> {
    let server = server_of(url)?;
    // Dropped, and the credential with it, when this returns.
    let mut creds = Creds::new(server, asker);
    let cache = Cache::open(home, url).map_err(|e| format!("git cache: {e}"))?;
    // Before the fetch: the removal of another tree keeps the cache from here on.
    if uses_of(work).as_deref() != Some(&cache_name(url)) {
        fs::write(work.join(USES), format!("{} fetching\n", cache_name(url)))
            .map_err(|e| format!("{USES}: {e}"))?;
    }
    let fetched = cache.fetch(git, url, rev, &mut creds)?;
    let hash = fetched.hash.clone();
    // No `.gitmodules`: no output.
    let blob = format!("--blob={hash}:.gitmodules");
    let out = git
        .run(
            &cache.dir,
            &["config", &blob, "--get-regexp", r"^submodule\..*\.url$"],
            None,
            None,
        )
        .map(|o| o.stdout)
        .unwrap_or_default();
    let urls = submodule_urls(&String::from_utf8_lossy(&out));
    if let Some(why) = refused_submodules(url, &urls).into_iter().next() {
        return Err(why);
    }
    let lfs = git
        .run(
            &cache.dir,
            &[
                "grep",
                "-q",
                "-e",
                "filter=lfs",
                &hash,
                "--",
                ".gitattributes",
                ":(glob)**/.gitattributes",
            ],
            None,
            None,
        )
        .is_ok();
    if lfs
        && git
            .run(&cache.dir, &["lfs", "version"], None, None)
            .is_err()
    {
        return Err(
            "the commit stores files in Git LFS (filter=lfs), and git-lfs is not on the build host; install it there"
                .into(),
        );
    }
    let start = Instant::now();
    let rewritten = checkout(git, &cache, work, url, &hash)?;
    if !urls.is_empty() {
        creds.with(|c| {
            let args = [
                "submodule",
                "update",
                "-q",
                "--init",
                "--recursive",
                "--depth",
                "1",
                "--force",
            ];
            git.run(&work.join(CHECKOUT), &args, Some(server), c)
        })?;
    }
    if lfs {
        creds.with(|c| git.run(&work.join(CHECKOUT), &["lfs", "pull"], Some(server), c))?;
    }
    drop(creds);
    let checkout_took = start.elapsed();
    fs::write(work.join(USES), format!("{} {hash}\n", cache_name(url)))
        .map_err(|e| format!("{USES}: {e}"))?;
    let config = fs::read(work.join(CHECKOUT).join(acola_tools::config::FILE)).ok();
    Ok(Prepared {
        fetched,
        config,
        checkout_took,
        rewritten,
    })
}

/// Puts the checkout at `hash`: a repository of its own whose objects come from the cache;
/// tracked files at the commit, untracked ones left (G4). Returns the files it wrote.
fn checkout(git: &Git, cache: &Cache, work: &Path, url: &str, hash: &str) -> Result<u64, String> {
    let dir = work.join(CHECKOUT);
    let err = |e: io::Error| format!("{}: {e}", dir.display());
    // Another repository's checkout, from a results directory emptied and taken again: none
    // of it, nor what came back from it, is this build's.
    if dir.join(".git/HEAD").is_file() {
        let origin = git
            .out(&dir, &["config", "remote.origin.url"])
            .unwrap_or_default();
        if origin.trim_ascii() != url.as_bytes() {
            fs::remove_dir_all(&dir).map_err(err)?;
            let _ = fs::remove_file(work.join(SENT));
        }
    }
    // Under the tree's lock: a lock file is a killed git's.
    clear_locks(&dir.join(".git"));
    if !dir.join(".git/HEAD").is_file() {
        private_dir(&dir).map_err(err)?;
        git.out(&dir, &["init", "-q"])?;
    }
    let info = dir.join(".git/objects/info");
    fs::create_dir_all(&info).map_err(err)?;
    let objects = cache.dir.join("objects");
    fs::write(info.join("alternates"), format!("{}\n", objects.display())).map_err(err)?;
    // The cache's shallow commits, so history stops where the cache's does.
    match fs::read(cache.dir.join("shallow")) {
        Ok(s) => fs::write(dir.join(".git/shallow"), s).map_err(err)?,
        Err(_) => {
            let _ = fs::remove_file(dir.join(".git/shallow"));
        }
    }
    git.out(&dir, &["config", "remote.origin.url", url])?;
    let has_head = git
        .out(&dir, &["rev-parse", "-q", "--verify", "HEAD"])
        .is_ok();
    let changed = match has_head {
        true => git.out(
            &dir,
            &["diff", "--name-only", "-z", "--no-renames", hash, "--"],
        )?,
        false => git.out(&dir, &["ls-tree", "-r", "-z", "--name-only", hash])?,
    };
    let rewritten = changed.split(|&b| b == 0).filter(|p| !p.is_empty()).count() as u64;
    git.out(&dir, &["checkout", "-q", "--force", "--detach", hash])?;
    Ok(rewritten)
}

/// Hashes of commits the trees' checkouts use, by cache name.
fn in_use(home: &Path) -> std::collections::BTreeMap<String, BTreeSet<String>> {
    let mut m: std::collections::BTreeMap<String, BTreeSet<String>> = Default::default();
    for e in fs::read_dir(crate::workdir::work_root(home))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !e
            .file_name()
            .to_str()
            .is_some_and(crate::workdir::is_tree_id)
        {
            continue;
        }
        if let Ok(text) = fs::read_to_string(e.path().join(USES))
            && let Some((cache, hash)) = text.trim().split_once(' ')
        {
            m.entry(cache.to_string())
                .or_default()
                .insert(hash.to_string());
        }
    }
    m
}

/// Expires every cache (G3).
pub fn expire_all(git: &Git, home: &Path, now: SystemTime) {
    let uses = in_use(home);
    let none = BTreeSet::new();
    for e in fs::read_dir(cache_root(home))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".git") || !e.path().is_dir() {
            continue;
        }
        let cache = Cache { dir: e.path() };
        let _ = cache.expire(git, uses.get(&name).unwrap_or(&none), now, MAX_AGE);
    }
}

/// After `acola --forget` removed the tree at `work`, which used `uses`: its repository's cache
/// goes too when no other tree uses it (spec "Fetched source at rest").
pub fn forget_cache(home: &Path, uses: Option<String>) -> io::Result<()> {
    match set_cache_aside(home, uses)? {
        Some(gone) => crate::workdir::delete_gone(&gone, &mut || ()),
        None => Ok(()),
    }
}

/// Renames the cache `uses` names for deletion, as a tree is (change deleted-trees C5), when no
/// tree uses it.
pub(crate) fn set_cache_aside(home: &Path, uses: Option<String>) -> io::Result<Option<PathBuf>> {
    let Some(name) = uses else {
        return Ok(None);
    };
    let Some(id) = name
        .strip_suffix(".git")
        .filter(|n| crate::workdir::is_tree_id(n))
    else {
        return Ok(None);
    };
    let cache = Cache {
        dir: cache_root(home).join(&name),
    };
    if in_use(home).contains_key(&name) || !cache.dir.is_dir() {
        return Ok(None);
    }
    let _lock = lock(&cache.lock_path(), true)?;
    // Again under the lock: a session names its cache before it fetches.
    if in_use(home).contains_key(&name) {
        return Ok(None);
    }
    let gone = match crate::workdir::rename_gone(&cache.dir, id) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        r => Some(r?),
    };
    let _ = fs::remove_file(cache.lock_path());
    Ok(gone)
}

/// The cache the tree at `work` uses, read before the tree is removed.
pub fn uses_of(work: &Path) -> Option<String> {
    let text = fs::read_to_string(work.join(USES)).ok()?;
    text.split_whitespace().next().map(str::to_string)
}

/// `acola --drop-outputs` for a tree built from a commit: the checkout's untracked files go, and
/// with them the record of what came back, so the client's copies stay; false: no checkout.
pub fn drop_outputs(git: &Git, work: &Path) -> io::Result<bool> {
    let dir = work.join(CHECKOUT);
    if !dir.join(".git").exists() {
        return Ok(false);
    }
    git.out(&dir, &["clean", "-q", "-ffdx"])
        .map_err(io::Error::other)?;
    match fs::remove_file(work.join(SENT)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(true),
    }
}

#[cfg(test)]
mod tests;
