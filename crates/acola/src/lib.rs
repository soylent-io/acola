//! The acola client and agent: the `acola` binary runs [`main`]; `cargo-acola` runs the client
//! in-process with [`run_on`] and [`install_on`].

mod git;
mod lanes;
mod os;
mod queue;
mod release;
mod session;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use acola_link::bench;
use acola_link::cipher::HostCpus;
use acola_link::settings;
use acola_link::ssh::{self, Launcher};
use acola_link::words;
use acola_local::exec::{Executables, Names};
use acola_local::platform::{self, home_dir as home};
use acola_local::{Registry, Tree, tree_root};
use acola_proto::{ItemKind, NodeRef};
use acola_tools::hints;
use os::{catch_signals, pending_signal, raw_stdout, umask};

const USAGE: &str = "usage: acola [--stats] [--trace-out FILE] [-R] [--keep-setid] [--lanes N] [--ssh CMD | --connect CMD] [--agent PATH] HOST [--] CMD [ARG...]
       acola --git REPO@REV [--out DIR] [--pull PATTERN]... [OPTIONS] HOST [--] CMD [ARG...]
       acola --install [--ssh CMD | --connect CMD] [--agent PATH] HOST [FILE]
       acola --forget [--ssh CMD | --connect CMD] [--agent PATH] [HOST]
       acola --drop-outputs [--ssh CMD | --connect CMD] [--agent PATH] HOST
       acola --version
       acola bench-link [--ssh CMD | --connect CMD] [--agent PATH] [--secs N] [--idle-secs N] HOST
       acola-agent session [--read-only] | lane SOCKET | forget TREE-ID | drop-outputs TREE-ID | sweep | --bench-link | --bench-sink | --bench-source SECS
       acola agent ARGS                 (as acola-agent)";

/// The agent's default path on the host, relative to the login directory.
const AGENT: &str = ".acola/bin/acola-agent";

/// The version line, or None when the crypto self-test fails.
fn version() -> Option<String> {
    // Hashing an empty input runs AWS-LC, so a broken crypto build fails here, not mid-session.
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b"");
    if digest.as_ref()[..4] != [0xe3, 0xb0, 0xc4, 0x42] {
        return None;
    }
    Some(format!(
        "acola {} (protocol {}, {}-{}, aws-lc-rs)",
        env!("CARGO_PKG_VERSION"),
        acola_proto::PROTOCOL_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
    ))
}

fn usage() -> ExitCode {
    let _ = writeln!(std::io::stderr(), "{USAGE}");
    ExitCode::from(64)
}

/// Reports `e` as `prog: e` and returns exit code 255; written as in `run_build`, so a closed
/// stderr does not panic.
pub fn fail(prog: &str, e: impl std::fmt::Display) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "{prog}: {e}");
    ExitCode::from(255)
}

/// `acola-agent`: the host's side.
fn agent(args: &[String]) -> ExitCode {
    let r: Result<(), Box<dyn std::error::Error>> =
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["--bench-link"] => raw_stdout()
                .map_err(Into::into)
                .and_then(|out| bench::agent(std::io::stdin(), out).map_err(Into::into)),
            ["--bench-sink"] => {
                bench::sink(std::io::stdin().lock(), std::io::stdout().lock()).map_err(Into::into)
            }
            ["--bench-source", secs] => match bench::secs_arg(secs) {
                Some(s) => raw_stdout()
                    .and_then(|out| bench::source(s, out))
                    .map_err(Into::into),
                None => return usage(),
            },
            ["--version"] => version()
                .map(|line| println!("{line}"))
                .ok_or_else(|| "crypto self-test failed (aws-lc-rs)".into()),
            ["session", ref flags @ ..] if flags.iter().all(|f| *f == "--read-only") => {
                agent_session(!flags.is_empty())
            }
            ["--mount", src] => agent_mount(Path::new(src)),
            ["lane", socket] => agent_lane(Path::new(socket)),
            ["--output-dirs", src] => agent_output_dirs(Path::new(src)),
            ["--same-path", work, src, req] => {
                agent_same_path(Path::new(work), Path::new(src), req)
            }
            ["forget", id] => agent_forget(id),
            ["drop-outputs", id] => agent_drop_outputs(id),
            ["sweep"] => agent_sweep(),
            _ => return usage(),
        };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail("acola-agent", e),
    }
}

/// `acola-agent --output-dirs SRC`: the in-tree output directories of `SRC/.acola`, one per
/// line, for the namespace script to mount.
fn agent_output_dirs(src: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let Some(config) = acola_tools::Config::load(src)? else {
        return Ok(());
    };
    let plan = acola_tools::Plan::without_presets(src, &config)?;
    // File globs keep files only in the overlay mode (overlay-mode V2, pull-list L3).
    for g in &plan.output_globs {
        eprintln!(
            "acola: pull_files `!{g}` keeps nothing on the host in plain mode; a directory \
             ends in `/`"
        );
    }
    std::io::stdout().write_all(output_dir_lines(&plan.output_dirs)?.as_bytes())?;
    Ok(())
}

/// `acola-agent --same-path WORK SRC REQUEST`, in the build's namespaces: gives the build the
/// client's path where it can, and prints the directory the build runs below.
fn agent_same_path(work: &Path, src: &Path, req: &str) -> Result<(), Box<dyn std::error::Error>> {
    // The agent runs on Linux, FreeBSD and macOS only: elsewhere the build stays at `src`.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    let base = acola_remote::platform::samepath::helper(work, src, req.as_bytes())?;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
    let base = {
        let _ = (work, req);
        src.to_path_buf()
    };
    let mut out = base.into_os_string().into_encoded_bytes();
    out.push(b'\n');
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// `.acola`'s overlay setting, output directories and file globs, for RUN (overlay-mode V1,
/// V2). The overlay is asked for unless `.acola` sets `overlay = false`. An invalid `.acola` (no
/// plan) gives none, not known: the agent reports it and leaves the host state alone. `-R` never
/// asks for the overlay, nor does a host whose entry in `config.toml` has `overlay = false`
/// (freebsd-overlay G7).
fn tree_outputs(
    plan: Option<acola_tools::Plan>,
    config: &acola_tools::Config,
    host_overlay: Option<bool>,
    read_only: bool,
) -> session::Outputs {
    match plan {
        Some(plan) => session::Outputs {
            known: true,
            overlay: config.overlay != Some(false) && host_overlay != Some(false) && !read_only,
            overlay_explicit: config.overlay == Some(true),
            dirs: plan.output_dirs,
            globs: plan.output_globs,
        },
        None => session::Outputs::default(),
    }
}

/// One line per directory; a name that is not one line of UTF-8 is an error.
fn output_dir_lines(dirs: &[PathBuf]) -> Result<String, String> {
    let mut out = String::new();
    for d in dirs {
        match d.to_str() {
            Some(s) if !s.contains('\n') => out.extend([s, "\n"]),
            _ => return Err(format!("output directory {d:?}: not one line of UTF-8")),
        }
    }
    Ok(out)
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_session(read_only: bool) -> Result<(), Box<dyn std::error::Error>> {
    let opts = acola_remote::agent::Options {
        home: home()?,
        agent: std::env::current_exe()?,
        read_only,
        git_env: Vec::new(),
        sweep: Box::new(acola_remote::sweep::start),
    };
    // The lane owns fd 1 itself: closing it is the end of the stream the client waits for.
    // SAFETY: nothing else in the agent writes to stdout.
    let out = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(1) };
    acola_remote::agent::run(opts, std::io::stdin(), out)?;
    Ok(())
}

/// `acola-agent lane SOCKET`: an extra lane's stub (D4).
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_lane(socket: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Ok(acola_remote::lanes::stub(socket)?)
}

#[cfg(target_os = "linux")]
fn agent_mount(src: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Ok(acola_remote::platform::mount_helper(src)?)
}

/// `acola-agent --exec CMD...`: the build's command, as a shell would run it (126, 127).
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_exec(argv: &[OsString]) -> ExitCode {
    let e = acola_remote::platform::exec_build(argv);
    let cmd = argv
        .first()
        .map(|c| c.to_string_lossy())
        .unwrap_or_default();
    eprintln!("acola: {cmd}: {e}");
    ExitCode::from(match e.kind() {
        std::io::ErrorKind::NotFound => 127,
        _ => 126,
    })
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_forget(id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let home = home()?;
    if !acola_remote::agent::forget(&home, id)? {
        eprintln!("acola-agent: no state for tree {id}");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_drop_outputs(id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let home = home()?;
    if acola_remote::agent::drop_outputs(&home, id)? {
        println!("dropped the host outputs of tree {id}");
    } else {
        println!("no host outputs of tree {id} here");
    }
    Ok(())
}

/// `acola-agent sweep`: removes the state of the deleted trees on stdin (change deleted-trees
/// C6).
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn agent_sweep() -> Result<(), Box<dyn std::error::Error>> {
    let home = home().ok_or("HOME is not set")?;
    Ok(acola_remote::sweep::main(&home, std::io::stdin())?)
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
const NOT_A_HOST: &str = "build hosts run Linux, FreeBSD or macOS";

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_session(_: bool) -> Result<(), Box<dyn std::error::Error>> {
    Err(NOT_A_HOST.into())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_lane(_: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Err(NOT_A_HOST.into())
}

/// Only Linux mounts through a helper in the build's namespace.
#[cfg(not(target_os = "linux"))]
fn agent_mount(_: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Err("--mount is for Linux build hosts".into())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_exec(_: &[OsString]) -> ExitCode {
    usage()
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_forget(_: &str) -> Result<(), Box<dyn std::error::Error>> {
    Err(NOT_A_HOST.into())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_drop_outputs(_: &str) -> Result<(), Box<dyn std::error::Error>> {
    Err(NOT_A_HOST.into())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn agent_sweep() -> Result<(), Box<dyn std::error::Error>> {
    Err(NOT_A_HOST.into())
}

/// How to reach the host, from the command line.
#[derive(Default)]
struct Reach {
    ssh: Option<String>,
    connect: Option<String>,
    agent: Option<String>,
}

impl Reach {
    /// Takes `--ssh CMD`, `--connect CMD` or `--agent PATH`: Some(false) if one lacks its value.
    fn take<'a>(&mut self, a: &str, it: &mut impl Iterator<Item = &'a String>) -> Option<bool> {
        let slot = match a {
            "--ssh" => &mut self.ssh,
            "--connect" => &mut self.connect,
            "--agent" => &mut self.agent,
            _ => return None,
        };
        *slot = it.next().cloned();
        Some(slot.is_some())
    }

    fn agent(&self) -> &str {
        self.agent.as_deref().unwrap_or(AGENT)
    }

    fn launcher(&self, home: &Path, host: &str) -> acola_link::Result<Launcher> {
        let cpus = HostCpus::load(&settings::host_cpus_path(home));
        self.launcher_with(home, host, &cpus)
    }

    /// Resolves how to reach `host` (`--ssh`/`--connect`, else the configuration).
    fn launcher_with(
        &self,
        home: &Path,
        host: &str,
        cpus: &HostCpus,
    ) -> acola_link::Result<Launcher> {
        let path = settings::config_path(home);
        let config = settings::Config::load(&path)?;
        for key in &config.unknown {
            eprintln!("acola: {}: unknown key {key} (ignored)", path.display());
        }
        let via = settings::via(
            self.ssh.as_deref(),
            self.connect.as_deref(),
            &config.host(host),
            home.to_str(),
        )?;
        Launcher::new(via, host, home, cpus.aes(host))
    }
}

/// Runs `remote` through `launcher`, with `input` as its stdin and its stdout written to `out`.
fn run_remote(
    launcher: &Launcher,
    remote: &str,
    input: Option<std::fs::File>,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut s = launcher.spawn(remote, ssh::Terminal::Shared)?;
    if let Some(mut f) = input {
        std::io::copy(&mut f, &mut s.stdin)?;
    }
    drop(s.stdin);
    std::io::copy(&mut s.stdout, out)?;
    let status = s.child.wait()?;
    if !status.success() {
        return Err(format!("{}: {status}", launcher.host).into());
    }
    Ok(())
}

/// The options of `acola HOST CMD` that shape the run.
#[derive(Default)]
struct RunOptions {
    /// `--stats`.
    stats: bool,
    /// `--trace-out FILE`.
    trace: Option<String>,
    /// `-R`.
    read_only: bool,
    /// `--keep-setid`.
    keep_setid: bool,
    /// `--lanes N`.
    lanes: Option<u32>,
    /// `--git REPO@REV`, `--out DIR` and `--pull PATTERN` (change git-source).
    git: Option<String>,
    out: Option<PathBuf>,
    pulls: Vec<String>,
}

/// `acola HOST CMD`. Options and HOST are text; CMD goes to the host as it is.
fn run(args: &[OsString]) -> ExitCode {
    let text: Vec<String> = args
        .iter()
        .map_while(|a| a.to_str().map(str::to_string))
        .collect();
    let mut reach = Reach::default();
    let mut opts = RunOptions::default();
    let mut it = text.iter();
    let host = loop {
        let Some(a) = it.next() else {
            return usage();
        };
        match reach.take(a, &mut it) {
            Some(true) => continue,
            Some(false) => return usage(),
            None => {}
        }
        match a.as_str() {
            "--stats" => opts.stats = true,
            "-R" => opts.read_only = true,
            "--keep-setid" => opts.keep_setid = true,
            "--trace-out" => match it.next() {
                Some(f) => opts.trace = Some(f.clone()),
                None => return usage(),
            },
            "--lanes" => match it.next().and_then(|n| n.parse().ok()) {
                Some(n) => opts.lanes = Some(n),
                None => return usage(),
            },
            "--git" => match it.next() {
                Some(g) => opts.git = Some(g.clone()),
                None => return usage(),
            },
            "--out" => match it.next() {
                Some(d) => opts.out = Some(PathBuf::from(d)),
                None => return usage(),
            },
            "--pull" => match it.next() {
                Some(p) => opts.pulls.push(p.clone()),
                None => return usage(),
            },
            h if !h.starts_with('-') => break h.to_string(),
            _ => return usage(),
        }
    };
    let mut argv = &args[text.len() - it.len()..];
    if argv.first().is_some_and(|a| a == "--") {
        argv = &argv[1..];
    }
    if argv.is_empty() {
        return usage();
    }
    if let Some(why) = git_refusal(&opts) {
        let _ = writeln!(std::io::stderr(), "acola: {why}");
        return ExitCode::from(64);
    }
    build(&host, &reach, argv, opts)
}

/// Options that do not go with `--git`, or only with it (change git-source G1, G2).
fn git_refusal(o: &RunOptions) -> Option<&'static str> {
    match (
        o.git.is_some(),
        o.read_only,
        o.out.is_some() || !o.pulls.is_empty(),
    ) {
        (true, true, _) => Some("-R does not go with --git: the build runs in the host's checkout"),
        (false, _, true) => Some("--out and --pull go with --git"),
        _ => None,
    }
}

/// `acola HOST -- CMD [ARG...]` without options: runs `argv` on `host`.
pub fn run_on(host: &str, argv: &[OsString]) -> ExitCode {
    build(host, &Reach::default(), argv, RunOptions::default())
}

fn build(host: &str, reach: &Reach, argv: &[OsString], opts: RunOptions) -> ExitCode {
    // Copy-back and pulls write many files at once; a shell may start at 256.
    if let Err(e) = os::raise_nofile() {
        eprintln!("acola: open files limit: {e}");
    }
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail("acola", e),
    };
    match run_build(&home, host, reach, argv, opts) {
        Ok(code) => ExitCode::from(code),
        Err(e) => fail("acola", e),
    }
}

/// The local tree, with the files that are executable where the system does not say (change
/// windows-client W4).
fn open_tree(root: &Path, config: &acola_tools::Config) -> std::io::Result<Tree> {
    let tree = Tree::open(root)?;
    if platform::EXEC_BIT {
        return Ok(tree);
    }
    // The agent reports an invalid `exec`.
    let names = config.exec().ok().flatten();
    let names = names.map(|n| -> Names { Box::new(move |p: &Path| n.matches(p)) });
    Ok(tree.with_executables(Executables::new(root, names)))
}

fn run_build(
    home: &Path,
    host: &str,
    reach: &Reach,
    argv: &[OsString],
    RunOptions {
        stats,
        trace,
        read_only,
        keep_setid,
        lanes,
        git,
        out,
        pulls,
    }: RunOptions,
) -> Result<u8, Box<dyn std::error::Error>> {
    let umask = umask();
    let cwd = std::env::current_dir()?;
    let data_dir = Registry::default_dir()?;
    let source = git.as_deref().map(git::parse).transpose()?;
    // A commit's results directory is the session's tree (change git-source G2).
    let (root, rel) = match &source {
        Some(src) => {
            let out = out.unwrap_or_else(|| cwd.join(&src.name));
            (git::results_dir(&out, &src.url, &data_dir)?, PathBuf::new())
        }
        None => {
            let root = tree_root(&cwd);
            let rel = cwd.strip_prefix(&root)?.to_path_buf();
            (root, rel)
        }
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let entry = Registry::at(&data_dir).identify(&root, now)?;
    // A connection of the session's own (separate-flows F1); with every slot held, slot 0's
    // master, shared.
    let shared = reach.launcher(home, host)?;
    let launcher = shared.another()?.unwrap_or(shared);
    // The agent reports an invalid `.acola`; here it only means the defaults. A commit's
    // `.acola` comes with COMMIT.
    let tree_config = match source {
        Some(_) => Ok(None),
        None => acola_tools::Config::load(&root),
    };
    let tree_config_ok = tree_config.is_ok() && source.is_none();
    let tree_config = tree_config.ok().flatten().unwrap_or_default();
    let tree = Arc::new(open_tree(&root, &tree_config)?);
    let settings_file = settings::Config::load(&settings::config_path(home))?;
    let host_config = settings_file.host(host);
    // Nothing of a results directory is worth pushing.
    let breadth = match source {
        Some(_) => 0,
        None => breadth_threads(tree_config.breadth, &host_config)?,
    };
    let store_size = store_size(&host_config)?;
    let fuse_queues = fuse_queues(&host_config)?;
    let lanes = lane_count(lanes, &host_config)?;
    // A connection per bulk lane, as many as there are free slots.
    let mut bulk = Vec::new();
    while bulk.len() < lanes as usize
        && let Some(b) = launcher.bulk()?
    {
        bulk.push(b);
    }
    let slots = (
        launcher.slot(),
        bulk.iter().filter_map(Launcher::slot).collect::<Vec<_>>(),
    );
    let same_path_set = tree_config.same_path.or(host_config.same_path);
    // None when turned off, else the path or why the build host cannot have it.
    let same_path = (same_path_set != Some(false))
        .then(|| client_path(&root).map(unix_path))
        .transpose()?;
    let no_same_path = same_path.as_ref().and_then(|p| p.as_ref().err()).cloned();
    let same_path_wanted = same_path_set == Some(true) && no_same_path.is_none();
    // Without the setting only `--stats` says so.
    if let (Some(true), Some(why)) = (same_path_set, &no_same_path) {
        eprintln!("acola: same_path is off: {why}");
    }
    // The agent reports an invalid `push_files`; here it only means none. The hints leave out
    // what it names even with the walk off.
    let push_files = tree_config.push_files().ok().flatten();
    let plan =
        (acola_tools::Plan::without_presets(&root, &tree_config).ok()).filter(|_| tree_config_ok);
    for p in plan.iter().flat_map(|p| p.pull_rules().idle()) {
        eprintln!("acola: pull_files `{p}` names nothing kept on the host");
    }
    // The pull rules without the output directories, which RUN's `outputs` carries.
    let pull_files = match plan {
        Some(_) => tree_config.pull_files.pulls.clone(),
        None => Vec::new(),
    };
    let outputs = tree_outputs(plan, &tree_config, host_config.overlay, read_only);
    // The walk skips the output directories; pull_files names files in them.
    let output_dirs = match breadth {
        0 => Vec::new(),
        _ => outputs.dirs.clone(),
    };
    // Durable applies: results up to PLAIN's are synced, so an overlay session's copy-back is,
    // whichever mode this build takes (V5, V12). What a killed or powered-off client left goes
    // first.
    let temp_log = if !read_only {
        let path = acola_local::templog::path(&data_dir, &entry.id);
        let (log, removed) = acola_local::templog::TempLog::open(&path, &root)?;
        if removed > 0 {
            eprintln!("acola: removed {removed} temporary files an earlier run left");
        }
        Some(log)
    } else {
        None
    };
    let env = std::env::vars_os()
        .filter(|(k, _)| {
            k.to_str()
                .is_some_and(|k| launcher.send_env.iter().any(|p| ssh::pattern_matches(p, k)))
        })
        .collect();
    let trace = trace.map(std::fs::File::create).transpose()?;
    // The hints go to the end of the trace, after the session.
    let trace_end = trace.as_ref().map(std::fs::File::try_clone).transpose()?;
    let log_waits = stats || trace.is_some();
    let remote = words::command(
        reach.agent(),
        if read_only {
            "session --read-only"
        } else {
            "session"
        },
    );
    // It runs git, which nothing waits for.
    if os::CRLF_CHECKOUTS && source.is_none() {
        let root = root.clone();
        let warned = data_dir.join(format!("crlf-{}", entry.id_hex()));
        std::thread::spawn(move || {
            if let Some(text) = git::crlf_warning(&root, &warned, &git::Processes) {
                eprintln!("acola: {text}");
            }
        });
    }
    let mut child = launcher.spawn(&remote, ssh::Terminal::Session)?;
    catch_signals();
    let params = session::Params {
        tree: tree.clone(),
        entry,
        cwd: rel,
        argv: argv.to_vec(),
        env,
        umask,
        trace,
        read_only,
        keep_setid,
        breadth,
        output_dirs: output_dirs.clone(),
        push_files: push_files
            .clone()
            .filter(|_| breadth > 0)
            .map(|m| -> acola_local::breadth::Matcher { Arc::new(Pushed(m)) }),
        log_waits,
        pull_files,
        store_size,
        fuse_queues,
        git_index: tree_config.git_index,
        lanes,
        same_path: same_path.and_then(Result::ok),
        same_path_explicit: same_path_wanted,
        host_overlay: host_config.overlay == Some(true),
        // The bulk lanes' own connections (separate-flows F2), brought up once the agent has
        // answered, a few at a time over all sessions: sshd drops logins when too many come at
        // once, and builds may start together. With no slot free, lane 0 carries everything. They
        // never prompt and connect within 10 s, so the wait for them is bounded.
        dial: (!bulk.is_empty()).then(|| -> lanes::MakeDial {
            let agent = reach.agent().to_string();
            Box::new(move |socket: &str| {
                let until = std::time::Instant::now() + WARM_LIMIT;
                let dials = bulk.into_iter().map(|b| {
                    let warm = b.warm();
                    ssh::LaneDial::new(b, &agent, socket).warming(warm, until)
                });
                Box::new(acola_link::lanes::Spread::new(dials.collect()))
                    as Box<dyn acola_link::lanes::Dial + Send>
            })
        }),
        outputs,
        temp_log,
        git: source.map(|src| {
            let server = git::server_of(&src.url).unwrap_or_default().to_string();
            let git_settings = settings_file.git(&server);
            let (root, host_overlay) = (root.clone(), host_config.overlay);
            session::GitStart {
                url: src.url,
                rev: src.rev,
                host: host.to_string(),
                credential: Box::new(move || {
                    git::credential(&server, &git_settings, &git::Processes)
                }),
                plan: Box::new(move |c| git::plan(&root, c, &pulls, host_overlay)),
            }
        }),
        // A registry that cannot be read was an error above already.
        deleted: Some(Box::new(move || {
            Registry::at(&data_dir).deleted(now).unwrap_or_default()
        })),
    };
    let (stdout, stderr) = os::outputs()?;
    let outcome = session::run(
        params,
        child.stdout,
        child.stdin,
        stdout,
        stderr,
        pending_signal,
    )?;
    if outcome.gave_up {
        let _ = child.child.kill();
    } else if matches!(outcome.end, session::End::Lost(_)) {
        // The agent's reason, e.g. a refused HELLO (D5), may still be on its way on stderr.
        exit_or_kill(&mut child.child, LAST_WORDS, || pending_signal().is_some());
    }
    let _ = child.child.wait();
    ssh::stderr_done(child.stderr);
    // Not eprintln!, which panics when stderr is a closed pipe (`2>&1 | head`) or the stream
    // that failed.
    let mut err = std::io::stderr();
    for f in &outcome.failures {
        let _ = writeln!(err, "acola: not applied: {}", f.detail);
    }
    if let Some(e) = &outcome.output_error {
        let _ = writeln!(err, "acola: {e}");
    }
    if let session::End::Lost(why) = &outcome.end {
        let _ = writeln!(err, "acola: connection lost: {why}");
    }
    if let session::End::Refused(why) = &outcome.end {
        let _ = writeln!(err, "acola: {why}");
    }
    if same_path_wanted
        && matches!(outcome.end, session::End::Exit { .. })
        && same_path_got(&outcome.stats).is_none()
    {
        let _ = writeln!(
            err,
            "acola: same_path is off: the agent on {host} did not say how the build saw the tree; it is too old (`acola --install {host}` updates it), or the build stopped before"
        );
    }
    if let Some(hint) =
        drop_outputs_hint(outcome.stat("overlay_power_loss") > 0, outcome.code(), host)
    {
        let _ = writeln!(err, "{hint}");
    }
    let hints = if log_waits {
        push_hints(&outcome, &tree, push_files.as_ref(), &output_dirs)
    } else {
        None
    };
    // A session given up on may still write the trace: no hints then.
    if let (Some(mut f), Some((waits, r)), false) = (trace_end, &hints, outcome.gave_up) {
        for l in r.trace_lines(waits) {
            let _ = f.write_all(format!("{l}\n").as_bytes());
        }
    }
    if stats {
        let mut lines = stats_lines(&outcome, &launcher, no_same_path.as_deref());
        lines.insert(1, connections_line(launcher.transport(), slots));
        if let Some(b) = &outcome.built {
            lines.insert(0, git::stats_line(b));
        }
        match &hints {
            Some((_, r)) => lines.extend(r.stats_lines(&hints::Context {
                dropped: outcome.stat("waits_dropped"),
                dir_requests: outcome.stat("dir_requests"),
                walk: breadth > 0,
            })),
            None if matches!(outcome.end, session::End::Lost(_)) => {
                lines.push("chained reads: - (the connection ended before EXIT)".into());
            }
            None => lines.push(hints::NO_WAITS.into()),
        }
        let mut e = std::io::stderr().lock();
        let _ = writeln!(e, "acola stats:");
        for l in lines {
            let _ = writeln!(e, "  {l}");
        }
    }
    Ok(outcome.code())
}

/// The line for git indexes the build read (change git-index GI6); none when it read none.
fn git_index_line(stat: &dyn Fn(&str) -> u64) -> Option<String> {
    let names = [
        "git_index_matched",
        "git_index_left",
        "git_index_unknown",
        "git_index_large",
        "git_index_returned",
    ];
    let [matched, left, unknown, large, returned] = names.map(stat);
    let mut parts = Vec::new();
    if matched + left > 0 {
        parts.push(format!("{matched} entries matched, {left} left"));
    }
    if returned > 0 {
        parts.push(format!("{returned} sent back with the client's numbers"));
    }
    for (n, why) in [(unknown, "unknown form"), (large, "too large")] {
        if n > 0 {
            parts.push(format!("{n} served as they are ({why})"));
        }
    }
    (!parts.is_empty()).then(|| format!("git index: {}", parts.join(", ")))
}

/// The overlay mode's line, for a build that ran in it, settled an earlier one, or was refused it.
fn overlay_line(stat: &dyn Fn(&str) -> u64) -> Option<String> {
    let names = [
        "overlay",
        "overlay_sent",
        "overlay_conflicts",
        "overlay_reconciled",
        "overlay_lost",
        "overlay_refused",
        "overlay_failed",
    ];
    let [on, sent, conflicts, reconciled, lost, refused, failed] = names.map(stat);
    (on + reconciled + lost + conflicts + refused + failed > 0).then(|| {
        let mode = match (on, refused) {
            (1.., _) => "on",
            (0, 1..) => "off, refused by the host",
            _ => "off",
        };
        format!(
            "overlay: {mode}, {sent} copied back, {conflicts} conflicts, {reconciled} reconciled, {lost} lost, {failed} failed"
        )
    })
}

/// The line for the deleted trees whose state the host removes after the session (change
/// deleted-trees C7); none for 0.
fn deleted_line(trees: u64) -> Option<String> {
    (trees > 0).then(|| format!("deleted trees: {trees}, their state on the host is being removed"))
}

/// The command that drops the tree's host outputs, for a failed build after a power loss of
/// the host (overlay-mode V10).
fn drop_outputs_hint(power_loss: bool, code: u8, host: &str) -> Option<String> {
    (power_loss && code != 0).then(|| {
        format!(
            "acola: host outputs may be torn after the restart; to drop them: acola --drop-outputs {}",
            words::quote(host)
        )
    })
}

/// The breadth walk's threads: none when `.acola` or the host's entry says `breadth = false`,
/// else the host's `breadth_threads`, else 1.
fn breadth_threads(tree: Option<bool>, host: &settings::HostSettings) -> Result<usize, String> {
    let max = acola_local::breadth::MAX_THREADS;
    match host.breadth_threads {
        Some(n) if n > max => Err(format!("breadth_threads: 0 to {max}, not {n}")),
        _ if tree == Some(false) || host.breadth == Some(false) => Ok(0),
        n => Ok(n.unwrap_or(1)),
    }
}

/// How long the bulk lanes wait for their masters to come up.
const WARM_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The session's bulk lanes, beside lane 0: `--lanes`, else the host's `lanes`, else 2: over
/// connections of their own, two carry more when packets are lost (D4, separate-flows F2).
fn lane_count(cli: Option<u32>, host: &settings::HostSettings) -> Result<u32, String> {
    let max = acola_proto::LANES_MAX - 1;
    match cli.or(host.lanes).unwrap_or(2) {
        n if (1..=max).contains(&n) => Ok(n),
        n => Err(format!("lanes: 1 to {max}, not {n}")),
    }
}

/// The agent's readers of `/dev/fuse` from the host's `fuse_queues`; none: the agent's default.
fn fuse_queues(host: &settings::HostSettings) -> Result<Option<u32>, String> {
    match host.fuse_queues {
        Some(n) if n > acola_proto::FUSE_QUEUES_MAX => Err(format!(
            "fuse_queues: 0 to {}, not {n}",
            acola_proto::FUSE_QUEUES_MAX
        )),
        n => Ok(n),
    }
}

/// The agent's content store from the host's `store_size`, in bytes; none: the agent's default.
fn store_size(host: &settings::HostSettings) -> Result<Option<u64>, String> {
    match host.store_size.map(|s| s.0) {
        Some(n) if n < acola_proto::MIN_STORE => Err(format!(
            "store_size: at least {}M, not {}",
            acola_proto::MIN_STORE >> 20,
            if n % (1 << 20) == 0 {
                format!("{}M", n >> 20)
            } else {
                format!("{n} bytes")
            }
        )),
        n => Ok(n),
    }
}

/// How long ssh gets to pass on the agent's stderr after the lane ended.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Waits up to `t` for `child` to exit, then kills it; `stop` (e.g. Ctrl-C) kills it at once.
fn exit_or_kill(child: &mut std::process::Child, t: Duration, stop: impl Fn() -> bool) {
    let end = Instant::now() + t;
    while Instant::now() < end && !stop() {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
}

/// The build's waits with their paths, and what they suggest (push-hints H3, H4); none from an
/// agent that logs no waits.
fn push_hints(
    o: &session::Outcome,
    tree: &Tree,
    pushed: Option<&acola_tools::PathPatterns>,
    output_dirs: &[PathBuf],
) -> Option<(Vec<hints::Wait>, hints::Report)> {
    // A file read in pieces waits once per piece: each node is resolved once.
    let mut paths: HashMap<NodeRef, Option<PathBuf>> = HashMap::new();
    let waits: Vec<hints::Wait> = o
        .waits
        .as_ref()?
        .iter()
        .map(|w| hints::Wait {
            path: paths
                .entry(w.node)
                .or_insert_with(|| tree.path_of(w.node))
                .clone(),
            data: w.kind == ItemKind::Data,
            start_us: w.start_us,
            wait_us: w.wait_us,
        })
        .collect();
    // The walk never enters output directories.
    let mut files = tree.files();
    files.retain(|(p, _)| !output_dirs.iter().any(|d| p.starts_with(d)));
    let report = hints::analyse(&hints::Input {
        waits: &waits,
        files: &files,
        pushed,
        rate: o.rate,
        wall_us: o.elapsed.as_micros() as u64,
        file_max: acola_local::breadth::FILE_MAX,
    });
    Some((waits, report))
}

/// The agent's push drops by reason, as " (1 read first, 2 changed)"; empty when there are none.
fn drop_reasons(stat: impl Fn(&str) -> u64) -> String {
    let reasons = [
        ("push_dropped_held", "read first"),
        ("push_dropped_stale", "changed"),
        ("push_dropped_written", "written by the build"),
        ("push_dropped_full", "no room"),
        ("push_dropped_not_file", "not a file"),
        ("push_dropped_unlisted", "not listed"),
    ];
    let parts: Vec<String> = reasons
        .iter()
        .filter_map(|&(name, label)| match stat(name) {
            0 => None,
            n => Some(format!("{n} {label}")),
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// `push_files` for the walk.
struct Pushed(acola_tools::PathPatterns);

impl acola_local::breadth::Named for Pushed {
    fn last(&self, path: &Path, above: Option<usize>) -> Option<usize> {
        self.0.last(path, above)
    }

    fn names(&self, last: Option<usize>) -> bool {
        self.0.names(last)
    }
}

/// The build host's clock against this machine's (change clock-skew K3).
fn clock_line(skew: Option<session::Skew>) -> String {
    match skew {
        Some(k) => format!(
            "clock: the build host's {:+.3} s (±{:.3} s)",
            k.offset as f64 / 1e9,
            k.bound as f64 / 1e9
        ),
        None => "clock: - (not reported by the agent)".into(),
    }
}

/// `--stats`: the session's ssh connections, as (lane 0's slot, the bulk lanes' slots)
/// (separate-flows F1, F2).
fn connections_line(transport: &str, (zero, bulk): (Option<u32>, Vec<u32>)) -> String {
    let slot = |s: Option<u32>| s.map_or("shared".to_string(), |n| format!("slot {n}"));
    match transport {
        "ssh" => format!(
            "connections: lane 0 on {}, bulk lanes on {}",
            slot(zero),
            match &bulk[..] {
                [] => "lane 0 (no slot free)".into(),
                [n] => slot(Some(*n)),
                all => {
                    let all: Vec<_> = all.iter().map(u32::to_string).collect();
                    format!("slots {}", all.join(", "))
                }
            }
        ),
        t => format!("connections: one {t} per lane"),
    }
}

/// `--stats` (D15), for stderr after the build's output.
fn stats_lines(
    o: &session::Outcome,
    launcher: &Launcher,
    no_same_path: Option<&str>,
) -> Vec<String> {
    let stat = |name: &str| o.stat(name);
    let transport = launcher.transport();
    let cipher = launcher.cipher().unwrap_or_else(|| "-".into());
    let mut lines = vec![format!("transport {transport}, cipher {cipher}")];
    let rtt = o
        .rtt
        .map_or("-".into(), |r| format!("{:.1} ms", r.as_secs_f64() * 1e3));
    // The rate of what this side sent: a build that only reads sends little.
    let rate = o
        .rate
        .map_or("-".into(), |r| format!("{:.0} kB/s", r / 1e3));
    lines.push(format!("rtt {rtt}, rate {rate}"));
    lines.push(clock_line(o.skew));
    if let Some(r) = &o.lanes {
        lines.extend(r.lines());
    }
    let (meta, data) = (stat("stall_meta_ns"), stat("stall_data_ns"));
    lines.push(format!(
        "stall {:.1} ms: metadata (C1) {:.1} ms, data (C2) {:.1} ms",
        ms(meta + data),
        ms(meta),
        ms(data)
    ));
    lines.push(format!(
        "requests: directories {} ({} pages), reads {}, copies {}; {} data bytes",
        stat("dir_requests"),
        stat("dir_pages"),
        stat("read_requests"),
        stat("copy_requests"),
        stat("data_bytes")
    ));
    lines.push(format!(
        "misses: directories {}, data {}; coalesced {}",
        stat("dir_misses"),
        stat("data_misses"),
        stat("coalesced")
    ));
    lines.push(format!(
        "cache hits: content store {} ({}); metadata cache - (M2)",
        stat("store_hits"),
        // An agent from before `store_size` sends none.
        match stat("store_size") >> 20 {
            0 => "- MiB".to_string(),
            m => format!("{m} MiB"),
        }
    ));
    lines.push(match &o.breadth {
        Some(b) => format!(
            "push: {} listings, {} entries, {} pauses, {} files ({} B); agent: {} pages received, {} listings whole before asked, {} files stored ({} B), {} dropped{}, {} read, {} never read ({} evicted)",
            b.listings,
            b.entries,
            b.pauses,
            b.files,
            b.file_bytes,
            stat("dir_pushed"),
            stat("dir_ahead"),
            stat("push_files"),
            stat("push_bytes"),
            stat("push_dropped"),
            drop_reasons(stat),
            stat("push_read"),
            stat("push_files").saturating_sub(stat("push_read")),
            stat("push_evicted")
        ),
        None => "push: off".into(),
    });
    lines.push(format!(
        "results: {} journal ops, {} uploads, {} bytes, {} unchanged, {} cancelled, {} not applied, {} agent errors",
        stat("journal_ops"),
        stat("uploads"),
        stat("upload_bytes"),
        stat("upload_skipped"),
        stat("upload_cancelled"),
        o.failures.len(),
        stat("errors")
    ));
    lines.push(format!(
        "delta: {} files, {} literal bytes, {} bytes saved, {} refetched, {} not tried on a fast link",
        stat("delta_files"),
        stat("delta_bytes"),
        stat("delta_saved"),
        stat("delta_refetched"),
        stat("delta_fast_link")
    ));
    lines.extend(pull_line(&o.stats));
    lines.extend(git_index_line(&stat));
    lines.extend(overlay_line(&stat));
    lines.extend(deleted_line(stat("deleted_trees")));
    lines.extend(fuse_line(&o.stats));
    lines.push(match no_same_path {
        Some(why) => format!("same_path: off: {why}"),
        None => format!(
            "same_path: {}",
            same_path_got(&o.stats).unwrap_or("off: not reported by the agent")
        ),
    });
    lines.extend(fuse_requests_line(&o.stats, o.elapsed));
    for c in &o.classes {
        lines.push(format!(
            "{:?}: sent {} msgs {} B, received {} msgs {} B",
            c.class, c.sent, c.sent_bytes, c.received, c.received_bytes
        ));
    }
    lines
}

/// The path the build sees the tree root at (change same-path P2): its canonical path, as
/// `getcwd` gives it, with the spelling stored on disk on a case-insensitive volume.
fn client_path(root: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(root)
}

/// `path` if a build host can have it: not one of Windows (same-path P2).
fn unix_path(path: PathBuf) -> Result<PathBuf, String> {
    if path.to_string_lossy().starts_with('/') {
        return Ok(path);
    }
    let shown = platform::plain_path(&path);
    Err(format!(
        "{} cannot be a path on the build host",
        shown.display()
    ))
}

/// What the build got for the client's path (change same-path), as the agent's `same_path`
/// statistic says; none from an agent before it.
fn same_path_got(stats: &[(String, u64)]) -> Option<&str> {
    stats
        .iter()
        .find_map(|(n, _)| n.strip_prefix(acola_proto::SAME_PATH))
}

/// The `--stats` line for `pull_files` (change pull-files P9); none when the agent pulled
/// nothing for this build.
fn pull_line(stats: &[(String, u64)]) -> Option<String> {
    let get = |name: &str| stats.iter().find(|(n, _)| n == name).map(|&(_, v)| v);
    let sent = get("pull_sent")?;
    let stat = |name: &str| get(name).unwrap_or(0);
    // An older agent does not count round trips.
    let trips = (get("pull_round_trips").map(|n| format!(", {n} round trips"))).unwrap_or_default();
    Some(format!(
        "pulled: {sent} sent ({:.1} MB), {} unchanged, {} removed, {} left (changed locally), {} failed{trips}",
        stat("pull_bytes") as f64 / 1e6,
        stat("pull_unchanged"),
        stat("pull_removed"),
        stat("pull_left"),
        stat("pull_failed"),
    ))
}

/// The `--stats` line for the FUSE options the agent's kernel did not grant, if any: the agent
/// sends one `fuse_skipped <option>` entry per option.
fn fuse_line(stats: &[(String, u64)]) -> Option<String> {
    let items: Vec<&str> = stats
        .iter()
        .filter_map(|(n, _)| n.strip_prefix(acola_proto::FUSE_SKIPPED))
        .collect();
    (!items.is_empty()).then(|| format!("fuse options skipped: {}", items.join(", ")))
}

/// The `--stats` line for FUSE requests per opcode (fuse-dispatch F1), largest time to reply
/// first; none from an agent that sends none.
fn fuse_requests_line(stats: &[(String, u64)], wall: Duration) -> Option<String> {
    let get = |name: &str| stats.iter().find(|(n, _)| n == name).map(|&(_, v)| v);
    let mut ops: Vec<(&str, u64, u64)> = stats
        .iter()
        .filter_map(|(n, count)| {
            let op = n.strip_prefix(acola_proto::FUSE_OP)?;
            Some((
                op,
                *count,
                get(&format!("{}{op}", acola_proto::FUSE_OP_NS))?,
            ))
        })
        .collect();
    if ops.is_empty() {
        return None;
    }
    ops.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
    let (requests, ns) = ops.iter().fold((0, 0), |(r, t), &(_, c, n)| (r + c, t + n));
    let queues = get("fuse_queues").map_or(String::new(), |q| format!(", queues {q}"));
    let rings = get("fuse_uring_rings")
        .filter(|&r| r > 0)
        .map_or(String::new(), |r| format!(", io_uring rings {r}"));
    let each: Vec<String> = ops
        .iter()
        .map(|&(op, c, n)| format!("{op} {c} ({:.1} ms)", ms(n)))
        .collect();
    Some(format!(
        "fuse: {requests} requests, {:.1} ms to reply (wall {:.1} ms{queues}{rings}): {}",
        ms(ns),
        wall.as_secs_f64() * 1e3,
        each.join(", ")
    ))
}

/// Nanoseconds as milliseconds.
fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

/// The system and architecture of a build host from its `uname -sm`, as release binaries name
/// them.
fn host_target(uname: &str) -> Result<(&'static str, &'static str), String> {
    match uname.split_whitespace().collect::<Vec<_>>()[..] {
        ["Linux", "x86_64" | "amd64"] => Ok(("linux", "x86_64")),
        ["Linux", "aarch64" | "arm64"] => Ok(("linux", "aarch64")),
        ["FreeBSD", "amd64" | "x86_64"] => Ok(("freebsd", "x86_64")),
        ["Darwin", "x86_64"] => Ok(("macos", "x86_64")),
        ["Darwin", "arm64"] => Ok(("macos", "aarch64")),
        _ => Err(format!("no agent for a {} host", uname.trim())),
    }
}

/// The agent binary for a host of `os` and `arch`: this one on such a client when it is `acola`
/// (`self_is_agent`; not `cargo-acola`), else `acola-<os>-<arch>` beside it, or `<os>-<arch>/acola`
/// in `dist/` (scripts/build.sh) next to a client in `dist/<os>-<arch>/` or in
/// `target/release/`, else the one from the release of this version (cached in
/// `~/.acola/agents/<version>/`).
fn host_agent(
    (os, arch): (&str, &str),
    self_is_agent: bool,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    if self_is_agent && os == std::env::consts::OS && arch == std::env::consts::ARCH {
        return Ok(exe);
    }
    let dir = exe.parent().ok_or("no directory")?;
    if let Some(p) = local_agent(dir, os, arch) {
        return Ok(p);
    }
    let version = env!("CARGO_PKG_VERSION");
    let home = home()?;
    let base = release::release_url(env!("CARGO_PKG_REPOSITORY"), version);
    release::agent(&home, &base, version, (os, arch), &release::Curl).map_err(|e| {
        format!(
            "no acola-{os}-{arch} beside {} or in dist/{os}-{arch}/, and none from release v{version} ({e}): name the agent binary",
            exe.display()
        )
        .into()
    })
}

/// Where an agent for `os` and `arch` may sit, relative to the client's directory.
fn agent_candidates(dir: &std::path::Path, os: &str, arch: &str) -> [PathBuf; 3] {
    [
        dir.join(format!("acola-{os}-{arch}")),
        dir.join(format!("../{os}-{arch}/acola")),
        dir.join(format!("../../dist/{os}-{arch}/acola")),
    ]
}

/// The agent for `os` and `arch` that came with the client in `dir`.
fn local_agent(dir: &Path, os: &str, arch: &str) -> Option<PathBuf> {
    agent_candidates(dir, os, arch)
        .into_iter()
        .find(|p| p.is_file())
}

/// `acola --install HOST [FILE]`: copies the agent (this binary by default) to the host.
fn install(args: &[String]) -> ExitCode {
    let mut reach = Reach::default();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match reach.take(a, &mut it) {
            Some(true) => {}
            Some(false) => return usage(),
            None if a.starts_with('-') => return usage(),
            None => rest.push(a.clone()),
        }
    }
    let (host, file) = match &rest[..] {
        [h] => (h, None),
        [h, f] => (h, Some(PathBuf::from(f))),
        _ => return usage(),
    };
    match install_agent(host, &reach, file, true) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail("acola", e),
    }
}

/// `acola --install HOST` without options, for a client that is not itself an agent
/// (`cargo-acola`): copies the agent `host` needs.
pub fn install_on(host: &str) -> Result<(), Box<dyn std::error::Error>> {
    install_agent(host, &Reach::default(), None, false)
}

/// Copies `file`, else the agent for the host's system and architecture ([`host_agent`]), to the
/// host.
fn install_agent(
    host: &str,
    reach: &Reach,
    file: Option<PathBuf>,
    self_is_agent: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let home = home()?;
    let launcher = reach.launcher(&home, host)?;
    let file = match file {
        Some(f) => f,
        None => {
            let mut uname = Vec::new();
            run_remote(&launcher, "uname -sm", None, &mut uname)?;
            host_agent(
                host_target(&String::from_utf8_lossy(&uname))?,
                self_is_agent,
            )?
        }
    };
    let src = std::fs::File::open(&file)?;
    run_remote(
        &launcher,
        &install_command(reach.agent()),
        Some(src),
        &mut std::io::stdout(),
    )
}

/// The host's side of `--install`: the agent arrives on stdin as `AGENT.new`, and replaces the
/// installed one only once it runs and passes its self-test (`agent --version`, as its name
/// is not `acola-agent`), so a binary for the wrong system
/// or a broken one leaves the old agent in place.
fn install_command(agent: &str) -> String {
    let agent = words::quote(agent);
    format!(
        "mkdir -p \"$(dirname {agent})\" && cat > {agent}.new && chmod 755 {agent}.new && {agent}.new agent --version && mv -f {agent}.new {agent}"
    )
}

/// `acola --forget [HOST]` forgets the tree of the working directory, and its state on HOST.
/// `acola --drop-outputs HOST` (`drop`) removes only its host outputs there (overlay-mode V10).
fn tree_command(args: &[String], drop: bool) -> ExitCode {
    let mut reach = Reach::default();
    let mut host = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match reach.take(a, &mut it) {
            Some(true) => {}
            Some(false) => return usage(),
            None if a.starts_with('-') || host.is_some() => return usage(),
            None => host = Some(a.clone()),
        }
    }
    if drop && host.is_none() {
        return usage();
    }
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail("acola", e),
    };
    let r = (|| -> Result<(), Box<dyn std::error::Error>> {
        let cwd = std::env::current_dir()?;
        let data_dir = Registry::default_dir()?;
        // A commit's results directory is its own tree, inside whatever tree holds it.
        let root = match cwd.canonicalize() {
            Ok(c) if git::is_results_dir(&data_dir, &c) => c,
            _ => tree_root(&cwd),
        };
        let registry = Registry::at(&data_dir);
        let id = match registry.entries()?.into_iter().find(|e| e.path == root) {
            Some(e) => e.id_hex(),
            None => return Err(format!("{}: no tree known here", root.display()).into()),
        };
        if let Some(host) = host {
            let verb = if drop { "drop-outputs" } else { "forget" };
            let remote = words::command(reach.agent(), &format!("{verb} {id}"));
            run_remote(
                &reach.launcher(&home, &host)?,
                &remote,
                None,
                &mut std::io::stdout(),
            )?;
        }
        if !drop {
            registry.forget(&root)?;
            println!("forgot tree {id} ({})", root.display());
        }
        Ok(())
    })();
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail("acola", e),
    }
}

fn bench_link(args: &[String]) -> ExitCode {
    let (mut reach, mut host) = (Reach::default(), None);
    let mut opt = bench::Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match reach.take(a, &mut it) {
            Some(true) => continue,
            Some(false) => return usage(),
            None => {}
        }
        match a.as_str() {
            "--secs" | "--idle-secs" => {
                let slot = if a == "--secs" {
                    &mut opt.secs
                } else {
                    &mut opt.idle_secs
                };
                match it.next().map(String::as_str).and_then(bench::secs_arg) {
                    Some(v) => *slot = v,
                    None => return usage(),
                }
            }
            h if !h.starts_with('-') && host.is_none() => host = Some(h.to_string()),
            _ => return usage(),
        }
    }
    let (Some(host), Some(home)) = (host, home().ok()) else {
        return usage();
    };
    let report = match run_bench(&home, &host, &reach, &opt) {
        Ok(r) => r,
        Err(e) => return fail("acola", e),
    };
    let _ = report.print(&mut std::io::stdout());
    if report.verdicts().iter().all(|v| v.1) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Runs the benchmark, and remembers the host's AES flag.
fn run_bench(
    home: &Path,
    host: &str,
    reach: &Reach,
    opt: &bench::Options,
) -> acola_link::Result<bench::Report> {
    let cpus_path = settings::host_cpus_path(home);
    let mut cpus = HostCpus::load(&cpus_path);
    let launcher = reach.launcher_with(home, host, &cpus)?;
    let report = bench::run(&launcher, reach.agent(), opt)?;
    if cpus.set(host, report.host_aes)
        && let Err(e) = cpus.save(&cpus_path)
    {
        eprintln!("acola: {}: {e}", cpus_path.display());
    }
    Ok(report)
}

/// The arguments as text, or None if one is not UTF-8.
fn text(args: &[OsString]) -> Option<Vec<String>> {
    args.iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect()
}

/// The `acola` and `acola-agent` command line.
pub fn main() -> ExitCode {
    let os: Vec<OsString> = std::env::args_os().collect();
    // git's askpass helper for the agent's fetch (change git-source G7): one argument, the prompt.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    if let (Some(fd), [_, prompt]) = (
        std::env::var_os(acola_remote::git::cred::ASKPASS_FD),
        os.as_slice(),
    ) {
        let (fd, prompt) = (fd.to_string_lossy(), prompt.to_string_lossy());
        return match acola_remote::git::cred::helper(&fd, &prompt) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let argv0 = os
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str());
    // `acola-agent ARGS` or `acola agent ARGS`; the namespace script uses the latter, as the
    // agent's own path may have another name.
    let agent_args = match (argv0, os.get(1)) {
        (_, Some(a)) if a == "agent" => Some(&os[2..]),
        (Some("acola-agent"), _) => Some(&os[1..]),
        _ => None,
    };
    if let Some(a) = agent_args {
        if a.first().is_some_and(|x| x == "--exec") {
            return agent_exec(&a[1..]);
        }
        return text(a).map_or_else(usage, |a| agent(&a));
    }
    let Some(first) = os.get(1) else {
        return usage();
    };
    let rest = || text(&os[2..]);
    match first.to_str() {
        Some("--version" | "-V") => match version() {
            Some(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("acola: crypto self-test failed (aws-lc-rs)");
                ExitCode::FAILURE
            }
        },
        Some("bench-link") => rest().map_or_else(usage, |a| bench_link(&a)),
        Some("--install") => rest().map_or_else(usage, |a| install(&a)),
        Some("--forget") => rest().map_or_else(usage, |a| tree_command(&a, false)),
        Some("--drop-outputs") => rest().map_or_else(usage, |a| tree_command(&a, true)),
        _ => run(&os[1..]),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::client_path;
    use super::{
        Duration, Instant, agent_candidates, breadth_threads, clock_line, connections_line,
        deleted_line, drop_outputs_hint, drop_reasons, exit_or_kill, fuse_line, fuse_queues, fuse_requests_line,
        git_index_line, install_command, overlay_line, pull_line, session, store_size,
        tree_outputs, unix_path,
    };
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[test]
    fn a_windows_path_is_none_of_the_build_hosts() {
        let unix = PathBuf::from("/home/me/src");
        assert_eq!(unix_path(unix.clone()), Ok(unix));
        for (path, shown) in [
            (r"C:\src\app", r"C:\src\app"),
            (r"\\?\C:\src", r"C:\src"),
            (r"\\server\share\src", r"\\server\share\src"),
            (r"\\?\UNC\server\share", r"\\server\share"),
        ] {
            assert_eq!(
                unix_path(path.into()),
                Err(format!("{shown} cannot be a path on the build host"))
            );
        }
    }

    #[test]
    fn connections_line_names_the_slots() {
        assert_eq!(
            connections_line("ssh", (Some(0), vec![1])),
            "connections: lane 0 on slot 0, bulk lanes on slot 1"
        );
        assert_eq!(
            connections_line("ssh", (Some(0), vec![1, 2])),
            "connections: lane 0 on slot 0, bulk lanes on slots 1, 2"
        );
        assert_eq!(
            connections_line("ssh", (None, vec![])),
            "connections: lane 0 on shared, bulk lanes on lane 0 (no slot free)"
        );
        assert_eq!(
            connections_line("connect", (None, vec![])),
            "connections: one connect per lane"
        );
    }

    #[test]
    fn clock_line_gives_the_offset() {
        let k = session::Skew {
            offset: -2_500_000_000,
            bound: 60_000_000,
        };
        assert_eq!(
            clock_line(Some(k)),
            "clock: the build host's -2.500 s (±0.060 s)"
        );
        assert_eq!(clock_line(None), "clock: - (not reported by the agent)");
    }

    /// The client path is the one `getcwd` gives for each spelling of the root, on a
    /// case-insensitive volume and on a case-sensitive one (`TMPDIR` on each).
    #[cfg(unix)]
    #[test]
    fn the_client_path_is_the_spelling_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("Proj");
        std::fs::create_dir_all(real.join("Sub")).unwrap();
        std::os::unix::fs::symlink(&real, t.path().join("link")).unwrap();
        let canon = client_path(&real).unwrap();
        assert!(canon.ends_with("Proj") && canon.is_absolute());
        let getcwd = |dir: &Path| {
            let out = Command::new("/bin/pwd")
                .arg("-P")
                .current_dir(dir)
                .output()
                .unwrap();
            PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end())
        };
        assert_eq!(getcwd(&real), canon);
        let link = t.path().join("link");
        assert_eq!(
            (client_path(&link).unwrap(), getcwd(&link)),
            (canon.clone(), canon.clone())
        );
        let other = t.path().join("pROJ");
        if other.exists() {
            // Case-insensitive: the spelling on disk, not the one typed.
            assert_eq!(client_path(&other).unwrap(), canon);
            assert_eq!(getcwd(&other), canon);
        } else {
            assert!(client_path(&other).is_err());
        }
    }

    #[test]
    fn an_invalid_acola_names_no_outputs() {
        // Without a plan the agent must leave the host state alone: RUN names no outputs.
        let config = acola_tools::Config::parse("overlay = true").unwrap();
        let o = tree_outputs(None, &config, None, false);
        assert!(!o.known && !o.overlay && o.dirs.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let plan = acola_tools::Plan::without_presets(dir.path(), &config).ok();
        let o = tree_outputs(plan, &config, None, false);
        assert!(o.known && o.overlay);
        assert!(!tree_outputs(None, &config, None, true).overlay);
    }

    #[test]
    fn outputs_come_from_the_kept_entries() {
        // RUN's outputs and globs are the `!` entries; the pull rules keep the others.
        let config = acola_tools::Config::parse(
            "pull_files = [\"!target/\", \"!**/*.o\", \"target/app\", \"!target/x/*.o\"]",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let plan = acola_tools::Plan::without_presets(dir.path(), &config).ok();
        let o = tree_outputs(plan, &config, None, false);
        assert_eq!(o.dirs, [PathBuf::from("target")]);
        assert_eq!(o.globs, ["**/*.o"]);
        let pulls: Vec<_> = config.pull_files.pulls.iter().map(|p| p.text()).collect();
        assert_eq!(pulls, ["!**/*.o", "target/app", "!target/x/*.o"]);
    }

    #[test]
    fn the_pull_line_shows_only_after_a_pull() {
        assert_eq!(pull_line(&[("uploads".into(), 3)]), None);
        let mut stats: Vec<(String, u64)> = [
            ("pull_sent", 2),
            ("pull_bytes", 4_500_000),
            ("pull_unchanged", 7),
            ("pull_left", 1),
        ]
        .into_iter()
        .map(|(n, v)| (n.into(), v))
        .collect();
        assert_eq!(
            pull_line(&stats).unwrap(),
            "pulled: 2 sent (4.5 MB), 7 unchanged, 0 removed, 1 left (changed locally), 0 failed"
        );
        stats.push(("pull_round_trips".into(), 2));
        assert!(
            pull_line(&stats)
                .unwrap()
                .ends_with("0 failed, 2 round trips")
        );
    }

    #[test]
    fn drop_reasons_name_each_nonzero_count() {
        assert_eq!(drop_reasons(|_| 0), "");
        let stats = |name: &str| match name {
            "push_dropped_held" => 1,
            "push_dropped_stale" => 2,
            _ => 0,
        };
        assert_eq!(drop_reasons(stats), " (1 read first, 2 changed)");
    }

    #[test]
    fn a_failed_build_after_a_power_loss_offers_the_drop() {
        assert_eq!(drop_outputs_hint(true, 0, "h"), None);
        assert_eq!(drop_outputs_hint(false, 2, "h"), None);
        let hint = drop_outputs_hint(true, 2, "my host").unwrap();
        assert!(hint.ends_with("acola --drop-outputs 'my host'"), "{hint}");
    }

    #[test]
    fn the_git_index_line_only_when_one_was_read() {
        let line = |stats: &[(&str, u64)]| {
            git_index_line(&|n: &str| stats.iter().find(|s| s.0 == n).map_or(0, |s| s.1))
        };
        assert_eq!(line(&[]), None);
        assert_eq!(
            line(&[("git_index_matched", 7), ("git_index_left", 1)]).unwrap(),
            "git index: 7 entries matched, 1 left"
        );
        assert_eq!(
            line(&[("git_index_matched", 7), ("git_index_returned", 6)]).unwrap(),
            "git index: 7 entries matched, 0 left, 6 sent back with the client's numbers"
        );
        assert_eq!(
            line(&[("git_index_unknown", 1)]).unwrap(),
            "git index: 1 served as they are (unknown form)"
        );
    }

    #[test]
    fn the_overlay_line_only_when_the_mode_did_something() {
        let none = |_: &str| 0;
        assert_eq!(overlay_line(&none), None);
        let some = |n: &str| match n {
            "overlay" => 1,
            "overlay_sent" => 3,
            _ => 0,
        };
        assert_eq!(
            overlay_line(&some).unwrap(),
            "overlay: on, 3 copied back, 0 conflicts, 0 reconciled, 0 lost, 0 failed"
        );
        let refused = |n: &str| (n == "overlay_refused") as u64;
        assert_eq!(
            overlay_line(&refused).unwrap(),
            "overlay: off, refused by the host, 0 copied back, 0 conflicts, 0 reconciled, 0 lost, 0 failed"
        );
    }

    #[test]
    fn the_deleted_trees_line_only_when_some_go() {
        assert_eq!(deleted_line(0), None);
        assert_eq!(
            deleted_line(3).unwrap(),
            "deleted trees: 3, their state on the host is being removed"
        );
    }

    #[test]
    fn install_tests_the_new_agent_before_it_replaces_the_old() {
        let cmd = install_command(".acola/bin/acola-agent");
        let steps: Vec<&str> = cmd.split(" && ").collect();
        assert_eq!(
            steps,
            [
                "mkdir -p \"$(dirname '.acola/bin/acola-agent')\"",
                "cat > '.acola/bin/acola-agent'.new",
                "chmod 755 '.acola/bin/acola-agent'.new",
                "'.acola/bin/acola-agent'.new agent --version",
                "mv -f '.acola/bin/acola-agent'.new '.acola/bin/acola-agent'",
            ]
        );

        // Run by sh with a stand-in agent: one that fails its self-test keeps the old agent.
        let home = tempfile::tempdir().unwrap();
        let install = |script: &str| {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(install_command("bin/acola-agent"))
                .current_dir(home.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), script.as_bytes()).unwrap();
            child.wait().unwrap().success()
        };
        let agent = home.path().join("bin/acola-agent");
        assert!(install("#!/bin/sh\necho old\n"));
        assert!(!install("#!/bin/sh\nexit 1\n"));
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            "#!/bin/sh\necho old\n"
        );
        assert!(install("#!/bin/sh\necho new\n"));
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            "#!/bin/sh\necho new\n"
        );
    }

    #[test]
    fn fuse_line_lists_skipped_options() {
        let s = |n: &str, v| (n.to_string(), v);
        assert_eq!(fuse_line(&[s("reads", 3)]), None);
        assert_eq!(
            fuse_line(&[
                s("reads", 3),
                s("fuse_skipped FUSE_MAX_PAGES", 1),
                s("fuse_skipped max_write (kernel limit 65536)", 1),
            ])
            .as_deref(),
            Some("fuse options skipped: FUSE_MAX_PAGES, max_write (kernel limit 65536)")
        );
    }

    #[test]
    fn fuse_requests_line_orders_opcodes_by_time() {
        let s = |n: &str, v| (n.to_string(), v);
        let wall = Duration::from_millis(2500);
        assert_eq!(fuse_requests_line(&[s("reads", 3)], wall), None);
        let stats = [
            s("fuse_skipped FUSE_MAX_PAGES", 1),
            s("fuse_op lookup", 10),
            s("fuse_op_ns lookup", 2_000_000),
            s("fuse_op read", 4),
            s("fuse_op_ns read", 6_500_000),
            s("fuse_op forget", 3),
            s("fuse_op_ns forget", 0),
            s("fuse_queues", 2),
        ];
        assert_eq!(
            fuse_requests_line(&stats, wall).as_deref(),
            Some(
                "fuse: 17 requests, 8.5 ms to reply (wall 2500.0 ms, queues 2): read 4 (6.5 ms), lookup 10 (2.0 ms), forget 3 (0.0 ms)"
            )
        );
        // Rings only where the session ran over io_uring.
        let mut rings = stats.to_vec();
        rings.push(s("fuse_uring_rings", 0));
        assert!(
            !fuse_requests_line(&rings, wall)
                .unwrap()
                .contains("io_uring")
        );
        *rings.last_mut().unwrap() = s("fuse_uring_rings", 2);
        assert!(
            fuse_requests_line(&rings, wall)
                .unwrap()
                .contains("(wall 2500.0 ms, queues 2, io_uring rings 2)")
        );
    }

    #[test]
    fn exit_or_kill_waits_then_kills() {
        let mut quick = Command::new("true").spawn().unwrap();
        exit_or_kill(&mut quick, Duration::from_secs(5), || false);
        assert!(quick.wait().unwrap().success());

        let mut slow = Command::new("sleep").arg("30").spawn().unwrap();
        let start = Instant::now();
        exit_or_kill(&mut slow, Duration::from_millis(100), || false);
        assert!(!slow.wait().unwrap().success());
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(5));

        let mut stopped = Command::new("sleep").arg("30").spawn().unwrap();
        let start = Instant::now();
        exit_or_kill(&mut stopped, Duration::from_secs(30), || true);
        assert!(!stopped.wait().unwrap().success());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn breadth_threads_from_the_setting() {
        let host = |breadth, threads| acola_link::settings::HostSettings {
            breadth,
            breadth_threads: threads,
            ..Default::default()
        };
        assert_eq!(breadth_threads(None, &host(None, None)), Ok(1));
        assert_eq!(breadth_threads(Some(true), &host(None, Some(0))), Ok(0));
        assert_eq!(breadth_threads(None, &host(Some(true), Some(4))), Ok(4));
        assert_eq!(breadth_threads(Some(false), &host(None, Some(4))), Ok(0));
        assert_eq!(
            breadth_threads(Some(true), &host(Some(false), Some(4))),
            Ok(0)
        );
        assert!(breadth_threads(None, &host(None, Some(5))).is_err());
        assert!(breadth_threads(Some(false), &host(None, Some(5))).is_err());
    }

    #[test]
    fn the_overlay_is_asked_for_unless_acola_turns_it_off() {
        let t = tempfile::tempdir().unwrap();
        let asks = |text: &str| {
            let config = acola_tools::Config::parse(text).unwrap();
            let plan = acola_tools::Plan::without_presets(t.path(), &config).ok();
            let o = tree_outputs(plan, &config, None, false);
            (o.overlay, o.overlay_explicit)
        };
        assert_eq!(asks(""), (true, false));
        assert_eq!(asks("overlay = true"), (true, true));
        assert_eq!(asks("overlay = false"), (false, false));
    }

    #[test]
    fn a_host_entry_turns_the_overlay_off() {
        let t = tempfile::tempdir().unwrap();
        let config = acola_tools::Config {
            overlay: Some(true),
            ..Default::default()
        };
        let asks = |host, read_only| {
            let plan = acola_tools::Plan::without_presets(t.path(), &config).ok();
            tree_outputs(plan, &config, host, read_only).overlay
        };
        assert!(asks(None, false) && asks(Some(true), false));
        assert!(!asks(Some(false), false) && !asks(None, true));
    }

    #[test]
    fn store_size_from_the_setting() {
        let host = |n: Option<u64>| acola_link::settings::HostSettings {
            store_size: n.map(acola_link::settings::Size),
            ..Default::default()
        };
        assert_eq!(store_size(&host(None)), Ok(None));
        assert_eq!(store_size(&host(Some(64 << 20))), Ok(Some(64 << 20)));
        assert_eq!(store_size(&host(Some(u64::MAX))), Ok(Some(u64::MAX)));
        let e = store_size(&host(Some((64 << 20) - 1))).unwrap_err();
        assert!(e.contains("store_size") && e.contains("64M"), "{e}");
    }

    #[test]
    fn fuse_queues_from_the_setting() {
        let host = |n| acola_link::settings::HostSettings {
            fuse_queues: n,
            ..Default::default()
        };
        assert_eq!(fuse_queues(&host(None)), Ok(None));
        assert_eq!(fuse_queues(&host(Some(0))), Ok(Some(0)));
        assert_eq!(fuse_queues(&host(Some(256))), Ok(Some(256)));
        let e = fuse_queues(&host(Some(1000))).unwrap_err();
        assert!(e.contains("fuse_queues") && e.contains("1000"), "{e}");
    }

    #[test]
    fn output_dir_lines_one_per_line() {
        let d = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            super::output_dir_lines(&d(&["obj", "a b/c"])).unwrap(),
            "obj\na b/c\n"
        );
        assert_eq!(super::output_dir_lines(&[]).unwrap(), "");
        assert!(super::output_dir_lines(&d(&["build-\nx"])).is_err());
    }

    /// As a release archive is unpacked (scripts/package.sh), on Windows too.
    #[test]
    fn an_unpacked_release_has_its_agents() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("acola_1.2.3_windows_x86_64");
        std::fs::create_dir(&dir).unwrap();
        let hosts = [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("freebsd", "x86_64"),
        ];
        for (os, arch) in hosts {
            assert_eq!(super::local_agent(&dir, os, arch), None);
            let agent = dir.join(format!("acola-{os}-{arch}"));
            std::fs::write(&agent, "").unwrap();
            assert_eq!(super::local_agent(&dir, os, arch), Some(agent));
        }
        assert_eq!(super::local_agent(&dir, "macos", "aarch64"), None);
    }

    #[test]
    fn the_agent_is_found_beside_dist_and_target_clients() {
        let c = agent_candidates(Path::new("/r/dist/macos-x86_64"), "linux", "x86_64");
        assert_eq!(c[0], Path::new("/r/dist/macos-x86_64/acola-linux-x86_64"));
        assert_eq!(
            c[1].components().collect::<Vec<_>>(),
            Path::new("/r/dist/macos-x86_64/../linux-x86_64/acola")
                .components()
                .collect::<Vec<_>>()
        );
        let t = agent_candidates(Path::new("/r/target/release"), "linux", "aarch64");
        assert!(t[2].ends_with("../../dist/linux-aarch64/acola"));
        let f = agent_candidates(Path::new("/r/dist/macos-x86_64"), "freebsd", "x86_64");
        assert_eq!(f[0], Path::new("/r/dist/macos-x86_64/acola-freebsd-x86_64"));
        assert!(f[2].ends_with("../../dist/freebsd-x86_64/acola"));
    }

    #[test]
    fn the_agent_follows_the_host_system_and_architecture() {
        use super::host_target;
        assert_eq!(host_target("Linux x86_64\n"), Ok(("linux", "x86_64")));
        assert_eq!(host_target("Linux aarch64\n"), Ok(("linux", "aarch64")));
        assert_eq!(host_target("Linux arm64"), Ok(("linux", "aarch64")));
        assert_eq!(host_target("FreeBSD amd64\n"), Ok(("freebsd", "x86_64")));
        assert!(host_target("FreeBSD arm64").is_err());
        assert_eq!(host_target("Darwin x86_64\n"), Ok(("macos", "x86_64")));
        assert_eq!(host_target("Darwin arm64\n"), Ok(("macos", "aarch64")));
        assert!(host_target("Linux riscv64").is_err());
        assert!(host_target("").is_err());
    }
}
