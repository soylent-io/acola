//! `acola --git REPO@REV` (change git-source): the commit to build (G1), the results directory
//! (G2), the credential the agent asks for (G7), RUN's plan from the commit's `.acola`, and the
//! `--stats` line (G9).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use acola_link::settings::GitSettings;
use zeroize::Zeroizing;

use crate::session::Outputs;

/// The user name sent with a token when the settings name none: GitHub takes it for any token.
const TOKEN_USER: &str = "x-access-token";
/// Results directories and their repositories, in acola's data directory.
const DIRS: &str = "git-dirs";

/// The commit to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub url: String,
    /// A full hash, a branch or a tag; the agent tells them apart.
    pub rev: String,
    /// The repository's name, the default results directory.
    pub name: String,
}

/// `HOST[:PORT]` of an `https://` URL with no user or password.
pub fn server_of(url: &str) -> Result<&str, String> {
    use acola_proto::git;
    git::server_of(url).map_err(|why| match why {
        git::NOT_HTTPS => format!("{url}: not an https:// URL or OWNER/REPO"),
        git::USERINFO => {
            format!("{url}: {why}; credentials come from config.toml or git")
        }
        _ => format!("{url}: {why}"),
    })
}

/// Parses `REPO@REV`, split at the last `@`: `OWNER/REPO` on GitHub or an `https://` URL.
pub fn parse(spec: &str) -> Result<Source, String> {
    let (repo, rev) = spec
        .rsplit_once('@')
        .filter(|(r, v)| !r.is_empty() && !v.is_empty())
        .ok_or_else(|| format!("--git {spec}: give REPO@REV, e.g. OWNER/REPO@main"))?;
    let url = if repo.starts_with("https://") {
        server_of(repo)?;
        repo.to_string()
    } else {
        let ok = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        match repo.split_once('/') {
            Some((owner, name)) if ok(owner) && ok(name) => {
                format!("https://github.com/{owner}/{name}")
            }
            _ => return Err(format!("{repo}: not an https:// URL or OWNER/REPO")),
        }
    };
    // The last segment of the path, not the server.
    let path = &url["https://".len()..];
    let path = path.split_once('/').map_or("", |(_, p)| p);
    let last = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let name = last.strip_suffix(".git").unwrap_or(last).to_string();
    if name.is_empty() || name.starts_with('.') || name.contains(['?', '#']) {
        return Err(format!("{url}: no repository name; give --out DIR"));
    }
    Ok(Source {
        url,
        rev: rev.to_string(),
        name,
    })
}

/// One line of the record: hex path, then URL.
fn record_line(path: &Path, url: &str) -> String {
    format!(
        "{} {url}\n",
        acola_proto::hex(path.as_os_str().as_encoded_bytes())
    )
}

/// The repository `data_dir`'s record says `path` was made for.
fn recorded(data_dir: &Path, path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join(DIRS)).ok()?;
    let key = acola_proto::hex(path.as_os_str().as_encoded_bytes());
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(k, _)| *k == key)
        .map(|(_, u)| u.to_string())
        .next_back()
}

/// Whether `path` is a results directory acola made, which is its own tree.
pub fn is_results_dir(data_dir: &Path, path: &Path) -> bool {
    recorded(data_dir, path).is_some()
}

fn record(data_dir: &Path, path: &Path, url: &str) -> io::Result<()> {
    if recorded(data_dir, path).as_deref() == Some(url) {
        return Ok(());
    }
    std::fs::create_dir_all(data_dir)?;
    let mut f = std::fs::File::options()
        .create(true)
        .append(true)
        .open(data_dir.join(DIRS))?;
    f.write_all(record_line(path, url).as_bytes())
}

/// The results directory `out` for `url`, made if absent; refused when it holds files and was
/// not made for the same repository (G2). Its canonical path.
pub fn results_dir(out: &Path, url: &str, data_dir: &Path) -> Result<PathBuf, String> {
    let shown = out.display();
    match std::fs::metadata(out) {
        Ok(m) if !m.is_dir() => return Err(format!("{shown}: not a directory")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(out).map_err(|e| format!("{shown}: {e}"))?
        }
        Err(e) => return Err(format!("{shown}: {e}")),
    }
    let path = out.canonicalize().map_err(|e| format!("{shown}: {e}"))?;
    let empty = std::fs::read_dir(&path)
        .map_err(|e| format!("{shown}: {e}"))?
        .next()
        .is_none();
    if !empty && recorded(data_dir, &path).as_deref() != Some(url) {
        return Err(format!(
            "{shown} holds files and acola did not make it for {url}; give an empty or new directory with --out"
        ));
    }
    record(data_dir, &path, url).map_err(|e| format!("{}: {e}", data_dir.join(DIRS).display()))?;
    Ok(path)
}

/// A user name and its secret, overwritten when dropped.
pub struct Login {
    pub user: Zeroizing<Vec<u8>>,
    pub secret: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Login(<hidden>)")
    }
}

/// Runs a command with `input` on stdin; its stdout when it succeeds.
pub trait Runner {
    fn run(&self, argv: &[&str], env: &[(&str, &str)], input: &[u8])
    -> io::Result<Option<Vec<u8>>>;
}

/// Processes of the client, without a terminal for prompts.
pub struct Processes;

impl Runner for Processes {
    fn run(
        &self,
        argv: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        let mut child = crate::os::command(argv)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        // A command that does not read its input closes the pipe: not an error here.
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output()?;
        Ok(out.status.success().then_some(out.stdout))
    }
}

/// `username=` and `password=` of `git credential fill`'s answer.
fn parse_fill(out: &[u8]) -> Option<Login> {
    let mut user = None;
    let mut secret = None;
    for line in out.split(|&b| b == b'\n') {
        if let Some(v) = line.strip_prefix(b"username=") {
            user = Some(Zeroizing::new(v.to_vec()));
        } else if let Some(v) = line.strip_prefix(b"password=") {
            secret = Some(Zeroizing::new(v.to_vec()));
        }
    }
    Some(Login {
        user: user.filter(|u| !u.is_empty())?,
        secret: secret.filter(|s| !s.is_empty())?,
    })
}

/// The credential for `server`: from `credential_command`, else from `git credential fill`
/// without a prompt; none when neither has one (G7).
pub fn credential(
    server: &str,
    settings: &GitSettings,
    runner: &dyn Runner,
) -> Result<Option<Login>, String> {
    if let Some(cmd) = &settings.credential_command {
        let [shell, option] = crate::os::SHELL;
        let out = runner
            .run(&[shell, option, cmd], &[], b"")
            .map_err(|e| format!("credential_command for {server}: {e}"))?
            .ok_or_else(|| format!("credential_command for {server} failed"))?;
        let out = Zeroizing::new(out);
        let token = out
            .split(|&b| b == b'\n')
            .next()
            .unwrap_or_default()
            .trim_ascii();
        if token.is_empty() {
            return Err(format!("credential_command for {server} printed no token"));
        }
        let user = settings.user.as_deref().unwrap_or(TOKEN_USER);
        return Ok(Some(Login {
            user: Zeroizing::new(user.as_bytes().to_vec()),
            secret: Zeroizing::new(token.to_vec()),
        }));
    }
    let input = format!("protocol=https\nhost={server}\n\n");
    let env = [("GIT_TERMINAL_PROMPT", "0")];
    let out = runner
        .run(&["git", "credential", "fill"], &env, input.as_bytes())
        .map_err(|e| format!("git credential fill: {e}"))?;
    Ok(out.map(Zeroizing::new).and_then(|o| parse_fill(&o)))
}

/// What to say of a checkout git gave CRLF line ends (change windows-client W8), once per tree:
/// `warned` is made then.
pub fn crlf_warning(root: &Path, warned: &Path, runner: &dyn Runner) -> Option<String> {
    if warned.exists() || acola_local::git_top(root).is_none() {
        return None;
    }
    let argv = ["git", "-C", root.to_str()?, "config", "core.autocrlf"];
    let set = runner.run(&argv, &[], b"").ok()??;
    if !set.trim_ascii().eq_ignore_ascii_case(b"true") {
        return None;
    }
    let _ = std::fs::write(warned, "");
    Some(
        "git's core.autocrlf is true: this checkout may have CRLF line ends, which scripts and tools on the build host may not take (core.autocrlf=input and a new checkout give LF)"
            .into(),
    )
}

/// What COMMIT said of the commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Built {
    pub hash: String,
    pub fetched: Option<u64>,
    pub fetch_ms: u64,
    pub checkout_ms: u64,
    pub rewritten: u64,
}

/// The `--stats` line (G9).
pub fn stats_line(b: &Built) -> String {
    let secs = |ms: u64| ms as f64 / 1000.0;
    let fetch = match b.fetched {
        None => "cached".to_string(),
        Some(n) => format!("fetched {n} bytes in {:.2} s", secs(b.fetch_ms)),
    };
    format!(
        "git: {}, {fetch}, checkout {:.2} s, {} files rewritten",
        b.hash,
        secs(b.checkout_ms),
        b.rewritten
    )
}

/// RUN's plan from the commit's `.acola`: what stays on the host and comes back.
#[derive(Debug, Default)]
pub struct Plan {
    pub outputs: Outputs,
    pub pull_files: Vec<acola_tools::Pull>,
    /// `same_path` of the commit's `.acola`.
    pub same_path: Option<bool>,
}

/// The plan from the commit's `.acola` with `--pull` entries after its own, so they win.
pub fn plan(
    root: &Path,
    config: Option<&[u8]>,
    pulls: &[String],
    host_overlay: Option<bool>,
) -> Result<Plan, String> {
    let text = match config {
        Some(c) => {
            std::str::from_utf8(c).map_err(|_| "the commit's .acola: not UTF-8".to_string())?
        }
        None => "",
    };
    let mut config = acola_tools::Config::parse(text).map_err(|e| format!("the commit's {e}"))?;
    for p in pulls {
        config
            .pull_files
            .push(p)
            .map_err(|e| format!("--pull: {e}"))?;
    }
    let p = acola_tools::Plan::without_presets(root, &config).map_err(|e| e.to_string())?;
    Ok(Plan {
        pull_files: config.pull_files.pulls.clone(),
        same_path: config.same_path,
        outputs: crate::tree_outputs(Some(p), &config, host_overlay, false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn repositories_and_revisions() {
        let s = parse("o/r@main").unwrap();
        assert_eq!(
            s,
            Source {
                url: "https://github.com/o/r".into(),
                rev: "main".into(),
                name: "r".into()
            }
        );
        let s = parse("https://git.example.com:8443/a/b.git@v1.0").unwrap();
        assert_eq!(
            (s.url.as_str(), s.rev.as_str(), s.name.as_str()),
            ("https://git.example.com:8443/a/b.git", "v1.0", "b")
        );
        // Split at the last @.
        assert_eq!(
            parse("o/r@a@b").unwrap_err(),
            "o/r@a: not an https:// URL or OWNER/REPO"
        );
        for bad in [
            "o/r",
            "o/r@",
            "@main",
            "r@main",
            "o/r/x@main",
            "../r@x",
            "http://h/r@x",
            "ssh://h/r@x",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let e = parse("https://u:p@h/r@main").unwrap_err();
        assert!(e.contains("user or password"), "{e}");
        assert!(parse("https://h/@main").is_err());
    }

    #[test]
    fn results_directory_rules() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path().join("data");
        let out = d.path().join("r");
        let url = "https://h/o/r";
        // Made when absent, recorded, taken again with files in it.
        let p = results_dir(&out, url, &data).unwrap();
        assert_eq!(p, out.canonicalize().unwrap());
        std::fs::write(out.join("app"), b"x").unwrap();
        assert_eq!(results_dir(&out, url, &data).unwrap(), p);
        assert!(is_results_dir(&data, &p) && !is_results_dir(&data, d.path()));
        // Another repository's: refused, nothing changed.
        let e = results_dir(&out, "https://h/o/other", &data).unwrap_err();
        assert!(e.contains("did not make it"), "{e}");
        assert_eq!(std::fs::read(out.join("app")).unwrap(), b"x");
        // Someone else's directory with files: refused; empty: taken.
        let mine = d.path().join("mine");
        std::fs::create_dir(&mine).unwrap();
        results_dir(&mine, url, &data).unwrap();
        let theirs = d.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("f"), b"").unwrap();
        assert!(results_dir(&theirs, url, &data).is_err());
        assert!(
            results_dir(&out.join("app"), url, &data)
                .unwrap_err()
                .contains("not a directory")
        );
    }

    /// Answers by program name; records what ran.
    #[derive(Default)]
    struct Fake {
        out: Option<Vec<u8>>,
        ran: RefCell<Vec<String>>,
    }

    impl Runner for Fake {
        fn run(
            &self,
            argv: &[&str],
            env: &[(&str, &str)],
            input: &[u8],
        ) -> io::Result<Option<Vec<u8>>> {
            self.ran.borrow_mut().push(format!(
                "{} {env:?} {}",
                argv.join(" "),
                String::from_utf8_lossy(input).replace('\n', "|")
            ));
            Ok(self.out.clone())
        }
    }

    #[test]
    fn credentials_from_settings_or_git() {
        let cmd = GitSettings {
            credential_command: Some("gh auth token".into()),
            user: None,
        };
        let f = Fake {
            out: Some(b"tok123\n".to_vec()),
            ..Default::default()
        };
        let l = credential("github.com", &cmd, &f).unwrap().unwrap();
        assert_eq!(
            (&l.user[..], &l.secret[..]),
            (&b"x-access-token"[..], &b"tok123"[..])
        );
        let shell = crate::os::SHELL.join(" ");
        assert_eq!(f.ran.borrow()[0], format!("{shell} gh auth token [] "));
        assert_eq!(format!("{l:?}"), "Login(<hidden>)");
        let empty = Fake {
            out: Some(b"\n".to_vec()),
            ..Default::default()
        };
        assert!(
            credential("h", &cmd, &empty)
                .unwrap_err()
                .contains("no token")
        );
        assert!(
            credential("h", &cmd, &Fake::default())
                .unwrap_err()
                .contains("failed")
        );

        let f = Fake {
            out: Some(b"protocol=https\nhost=h:1\nusername=me\npassword=pw\n".to_vec()),
            ..Default::default()
        };
        let l = credential("h:1", &GitSettings::default(), &f)
            .unwrap()
            .unwrap();
        assert_eq!((&l.user[..], &l.secret[..]), (&b"me"[..], &b"pw"[..]));
        assert_eq!(
            f.ran.borrow()[0],
            "git credential fill [(\"GIT_TERMINAL_PROMPT\", \"0\")] protocol=https|host=h:1||"
        );
        // No helper had one.
        let none = Fake::default();
        assert!(
            credential("h", &GitSettings::default(), &none)
                .unwrap()
                .is_none()
        );
        let half = Fake {
            out: Some(b"username=me\n".to_vec()),
            ..Default::default()
        };
        assert!(
            credential("h", &GitSettings::default(), &half)
                .unwrap()
                .is_none()
        );
    }

    /// Quotes in a command line reach the shell as they are.
    #[test]
    fn a_command_line_runs_in_the_shell() {
        let [shell, option] = crate::os::SHELL;
        let argv = [shell, option, "echo \"a  b\" && echo c"];
        let out = Processes.run(&argv, &[], b"").unwrap().unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<_> = out.lines().map(|l| l.trim().trim_matches('"')).collect();
        assert_eq!(lines, ["a  b", "c"]);
    }

    #[test]
    fn crlf_line_ends_are_warned_of_once() {
        let d = tempfile::tempdir().unwrap();
        let warned = d.path().join("warned");
        let git = |out: &[u8]| Fake {
            out: Some(out.to_vec()),
            ..Default::default()
        };
        // No repository here: git is not asked.
        let f = git(b"true\n");
        assert_eq!(crlf_warning(d.path(), &warned, &f), None);
        assert!(f.ran.borrow().is_empty());
        std::fs::create_dir(d.path().join(".git")).unwrap();
        assert_eq!(crlf_warning(d.path(), &warned, &git(b"input\n")), None);
        assert_eq!(crlf_warning(d.path(), &warned, &Fake::default()), None);
        let text = crlf_warning(d.path(), &warned, &git(b"true\r\n")).unwrap();
        assert!(text.contains("core.autocrlf"), "{text}");
        assert_eq!(crlf_warning(d.path(), &warned, &git(b"true\n")), None);
    }

    #[test]
    fn the_stats_line() {
        let mut b = Built {
            hash: "abc".into(),
            fetched: Some(5_000_000),
            fetch_ms: 750,
            checkout_ms: 150,
            rewritten: 3000,
        };
        assert_eq!(
            stats_line(&b),
            "git: abc, fetched 5000000 bytes in 0.75 s, checkout 0.15 s, 3000 files rewritten"
        );
        b.fetched = None;
        assert!(stats_line(&b).starts_with("git: abc, cached, checkout"));
    }

    #[test]
    fn plans_from_the_commit_and_pull() {
        let d = tempfile::tempdir().unwrap();
        // Spec "A repository without configuration".
        let pulls = ["!target/".to_string(), "target/release/app".to_string()];
        let p = plan(d.path(), None, &pulls, None).unwrap();
        assert_eq!(p.outputs.dirs, [PathBuf::from("target")]);
        assert_eq!(p.pull_files.len(), 1);
        let rules = acola_tools::PullRules::new(&p.outputs.dirs, &p.pull_files).unwrap();
        assert!(rules.pulls(Path::new("target/release/app"), true));
        assert!(!rules.pulls(Path::new("target/release/deps/x"), true));
        // The commit's own entries, then --pull's, which win.
        let acola = b"same_path = false\npull_files = [\"!out/\", \"out/a\"]\n";
        let p = plan(d.path(), Some(acola), &["!out/a".into()], None).unwrap();
        assert_eq!(p.same_path, Some(false));
        let rules = acola_tools::PullRules::new(&p.outputs.dirs, &p.pull_files).unwrap();
        assert!(!rules.pulls(Path::new("out/a"), false));
        assert!(plan(d.path(), Some(b"nonsense = 1"), &[], None).is_err());
        assert!(plan(d.path(), None, &["../x".into()], None).is_err());
    }
}
