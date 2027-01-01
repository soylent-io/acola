//! How to reach a host (D26): the ssh command or a connect command, from `--ssh` / `--connect`,
//! else the host's entry in `config.toml` ([`config_dir`]).
//!
//! ```toml
//! [hosts.vm1]
//! connect = ["virtctl", "ssh", "-n", "builds", "vmi/vm1", "--local-ssh=false", "--command"]
//!
//! [hosts.build]
//! ssh_command = "ssh -F ~/.ssh/build_config"   # a string is split into words
//! breadth_threads = 2                           # listings pushed ahead (native-protocol D12)
//! store_size = "8G"                             # the agent's content store: bytes, K, M, G, T
//! fuse_queues = 4                               # readers of /dev/fuse; 0: one per CPU
//! lanes = 4                                     # bulk lanes beside lane 0, at least 1 (D4)
//! same_path = false                             # the build sees the tree at the host path
//! overlay = false                               # no overlay mode here; FreeBSD: true turns it on
//!
//! [hosts.slow]
//! breadth = false                               # none pushed ahead to this host
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::words;
use crate::{Error, Result};

/// A command: a list of words, or a string split like a shell would.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "a command: a string or a list of words")]
pub enum Command {
    Words(Vec<String>),
    Line(String),
}

impl Command {
    fn words(&self, home: Option<&str>) -> Result<Vec<String>> {
        match self {
            Command::Words(w) if w.is_empty() => Err(Error::Launch("empty command".into())),
            Command::Words(w) => Ok(w.clone()),
            Command::Line(s) => words::split(s, home),
        }
    }
}

/// A host's entry; other keys are ignored, and `Config::unknown` lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct HostSettings {
    pub ssh_command: Option<Command>,
    pub connect: Option<Command>,
    /// `false` turns off the walk that pushes listings ahead of the build.
    pub breadth: Option<bool>,
    /// Threads of that walk; 0 turns it off.
    pub breadth_threads: Option<usize>,
    /// The agent's content store; absent: the agent's default.
    pub store_size: Option<Size>,
    /// Readers of `/dev/fuse` on the agent; 0: one per CPU; absent: the agent's default.
    pub fuse_queues: Option<u32>,
    /// Lanes of a session, lane 0 included; absent: 1.
    pub lanes: Option<u32>,
    /// The build sees the tree at the client's path (change same-path); `.acola` wins; absent:
    /// on.
    pub same_path: Option<bool>,
    /// `false` turns the overlay mode off on the host. `true`: on a FreeBSD host whose unionfs has
    /// the `rmdir` fix, the mode may run when `.acola` sets `overlay = true` (change
    /// freebsd-overlay G7). Absent: as `.acola` and the host's default decide.
    pub overlay: Option<bool>,
}

/// A size in bytes: a number of bytes, or a string with a binary multiplier: `"512M"`,
/// `"8 GiB"` (K, M, G, T with or without `iB`, any case).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size(pub u64);

impl std::str::FromStr for Size {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Size, String> {
        let s = s.trim();
        let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let (n, unit) = s.split_at(digits);
        let shift = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => Some(0),
            "k" | "kib" => Some(10),
            "m" | "mib" => Some(20),
            "g" | "gib" => Some(30),
            "t" | "tib" => Some(40),
            _ => None,
        };
        let bad = || format!("{s:?}: not a size, e.g. \"512M\" or \"8GiB\"");
        let n: u64 = n.parse().map_err(|_| bad())?;
        n.checked_mul(1 << shift.ok_or_else(bad)?)
            .map(Size)
            .ok_or_else(|| format!("{s:?}: too large"))
    }
}

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Size, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "a size: a number of bytes or a string like \"8G\""
        )]
        enum Raw {
            Bytes(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Bytes(n) => Ok(Size(n)),
            Raw::Text(t) => t.parse().map_err(serde::de::Error::custom),
        }
    }
}

/// A git server's entry, `[git."SERVER"]` (change git-source G7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct GitSettings {
    /// A command that prints the server's token; absent: git's credential helper.
    pub credential_command: Option<String>,
    /// The user name sent with the token; absent: `x-access-token`.
    pub user: Option<String>,
}

/// `~/.config/acola/config.toml`, the parts the link reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub hosts: BTreeMap<String, HostSettings>,
    /// Git servers by `HOST` or `HOST:PORT`.
    #[serde(default)]
    pub git: BTreeMap<String, GitSettings>,
    /// Keys the link does not read, as paths like `hosts.vm1.address`; they are ignored, not
    /// refused, so a file written for another acola version still works (D5).
    #[serde(skip)]
    pub unknown: Vec<String>,
}

/// A key as a path segment: bare if it is a TOML bare key, else quoted, so `hosts."my.host".x`
/// cannot be read as another path and no control character is printed raw.
fn segment(k: &str) -> String {
    if !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        k.to_string()
    } else {
        format!("{k:?}")
    }
}

/// The key paths of `table` other than the top-level `hosts` and, inside it, each host's
/// `ssh_command`, `connect`, `breadth`, `breadth_threads`, `store_size`, `fuse_queues`,
/// `lanes`, `same_path` and `overlay`, and `git` with each server's `credential_command` and
/// `user`. An unknown table is named once, not walked.
fn unknown_keys(table: &toml::Table) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in table {
        match (k.as_str(), v.as_table()) {
            ("hosts", Some(hosts)) => {
                for (name, host) in hosts {
                    let Some(host) = host.as_table() else {
                        continue;
                    };
                    for key in host.keys().filter(|k| {
                        !matches!(
                            k.as_str(),
                            "ssh_command"
                                | "connect"
                                | "breadth"
                                | "breadth_threads"
                                | "store_size"
                                | "fuse_queues"
                                | "lanes"
                                | "same_path"
                                | "overlay"
                        )
                    }) {
                        out.push(format!("hosts.{}.{}", segment(name), segment(key)));
                    }
                }
            }
            ("git", Some(servers)) => {
                for (name, server) in servers {
                    let Some(server) = server.as_table() else {
                        continue;
                    };
                    for key in server
                        .keys()
                        .filter(|k| !matches!(k.as_str(), "credential_command" | "user"))
                    {
                        out.push(format!("git.{}.{}", segment(name), segment(key)));
                    }
                }
            }
            _ => out.push(segment(k)),
        }
    }
    out
}

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let mut config: Config =
            toml::from_str(text).map_err(|e| Error::Launch(format!("config: {e}")))?;
        let table: toml::Table = text
            .parse()
            .map_err(|e| Error::Launch(format!("config: {e}")))?;
        config.unknown = unknown_keys(&table);
        Ok(config)
    }

    /// Reads the file; a missing file is an empty configuration.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                Config::parse(&text).map_err(|e| Error::Launch(format!("{}: {e}", path.display())))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(Error::Launch(format!("{}: {e}", path.display()))),
        }
    }

    /// The entry of a git server, `HOST` or `HOST:PORT`.
    pub fn git(&self, server: &str) -> GitSettings {
        self.git.get(server).cloned().unwrap_or_default()
    }

    pub fn host(&self, name: &str) -> HostSettings {
        self.hosts.get(name).cloned().unwrap_or_default()
    }
}

/// acola's configuration and state directory: `~/.config/acola`, `%APPDATA%\acola` on Windows.
pub fn config_dir(home: &Path) -> PathBuf {
    #[cfg(windows)]
    return windows_dir(home, std::env::var_os("APPDATA"));
    #[cfg(not(windows))]
    home.join(".config/acola")
}

/// `acola` in the user's roaming data.
#[cfg(any(windows, test))]
fn windows_dir(home: &Path, appdata: Option<std::ffi::OsString>) -> PathBuf {
    appdata
        .map(PathBuf::from)
        .filter(|d| d.is_absolute())
        .unwrap_or_else(|| home.join("AppData").join("Roaming"))
        .join("acola")
}

/// The ssh used when none is configured: Windows' own, as another one on PATH (Git's) reads
/// other files and another agent.
fn default_ssh() -> String {
    #[cfg(windows)]
    if let Some(ssh) = system_program(r"OpenSSH\ssh.exe").and_then(|p| p.to_str().map(String::from))
    {
        return ssh;
    }
    "ssh".into()
}

/// The program at `path` in Windows' system directory, if it is there.
#[cfg(windows)]
pub fn system_program(path: &str) -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let program = Path::new(&root).join("System32").join(path);
    program.is_file().then_some(program)
}

/// The configuration file.
pub fn config_path(home: &Path) -> PathBuf {
    config_dir(home).join("config.toml")
}

/// What acola remembers of build hosts' CPUs (D20).
pub fn host_cpus_path(home: &Path) -> PathBuf {
    config_dir(home).join("host-cpus")
}

/// How the session reaches the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Via {
    /// An ssh-compatible client and its own options; acola adds its options and the host.
    Ssh(Vec<String>),
    /// A command that gives a shell on the host; acola appends the agent's command line.
    Connect(Vec<String>),
}

/// How to reach the host: the first of the command line (`--ssh`, `--connect`) and the host's
/// entry that sets either command wins; one source setting both is an error.
pub fn via(
    cli_ssh: Option<&str>,
    cli_connect: Option<&str>,
    host: &HostSettings,
    home: Option<&str>,
) -> Result<Via> {
    let cli = HostSettings {
        ssh_command: cli_ssh.map(|c| Command::Line(c.into())),
        connect: cli_connect.map(|c| Command::Line(c.into())),
        ..Default::default()
    };
    let levels = [
        ("the command line", &cli, "--ssh", "--connect"),
        ("the host's settings", host, "ssh_command", "connect"),
    ];
    for (from, s, a, b) in levels {
        match (&s.ssh_command, &s.connect) {
            (Some(_), Some(_)) => {
                return Err(Error::Launch(format!("{from} sets both {a} and {b}")));
            }
            (Some(c), None) => return Ok(Via::Ssh(c.words(home)?)),
            (None, Some(c)) => return Ok(Via::Connect(c.words(home)?)),
            (None, None) => {}
        }
    }
    Ok(Via::Ssh(vec![default_ssh()]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(toml: &str) -> HostSettings {
        Config::parse(toml).unwrap().host("h")
    }

    #[test]
    fn windows_keeps_its_configuration_in_appdata() {
        let home = std::env::temp_dir();
        let roaming = home.join("r");
        let dir = windows_dir(&home, Some(roaming.clone().into()));
        assert_eq!(dir, roaming.join("acola"));
        for no in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(windows_dir(&home, no), home.join("AppData/Roaming/acola"));
        }
    }

    #[test]
    fn sizes_with_multipliers() {
        for (s, n) in [
            ("0", 0),
            ("100", 100),
            ("100B", 100),
            ("4K", 4 << 10),
            ("4kib", 4 << 10),
            ("512M", 512 << 20),
            ("512 MiB", 512 << 20),
            (" 8G ", 8 << 30),
            ("8GiB", 8 << 30),
            ("1T", 1 << 40),
            ("1TiB", 1 << 40),
        ] {
            assert_eq!(s.parse::<Size>(), Ok(Size(n)), "{s}");
        }
        for s in ["", "G", "8GB", "8 X", "-1M", "1.5G", "1 2G"] {
            assert!(s.parse::<Size>().unwrap_err().contains("not a size"), "{s}");
        }
        assert!(
            "20000000T"
                .parse::<Size>()
                .unwrap_err()
                .contains("too large")
        );
    }

    #[test]
    fn precedence_cli_then_host() {
        let h = host("[hosts.h]\nssh_command = [\"ssh\", \"-F\", \"host_config\"]\n");
        assert_eq!(
            via(Some("ssh -F cli_config"), None, &h, None).unwrap(),
            Via::Ssh(vec!["ssh".into(), "-F".into(), "cli_config".into()])
        );
        assert_eq!(
            via(None, None, &h, None).unwrap(),
            Via::Ssh(vec!["ssh".into(), "-F".into(), "host_config".into()])
        );
        assert_eq!(
            via(None, None, &HostSettings::default(), None).unwrap(),
            Via::Ssh(vec![default_ssh()])
        );
    }

    #[test]
    fn cli_connect_wins_over_host_ssh() {
        let h = host("[hosts.h]\nssh_command = \"ssh -p 2222\"\n");
        assert_eq!(
            via(None, Some("kubectl exec -i pod --"), &h, None).unwrap(),
            Via::Connect(vec![
                "kubectl".into(),
                "exec".into(),
                "-i".into(),
                "pod".into(),
                "--".into()
            ])
        );
    }

    #[test]
    fn cli_ssh_wins_over_host_connect() {
        let h = host("[hosts.h]\nconnect = \"sh -c\"\n");
        assert_eq!(
            via(Some("ssh"), None, &h, None).unwrap(),
            Via::Ssh(vec!["ssh".into()])
        );
    }

    #[test]
    fn both_at_one_level_is_an_error() {
        assert!(via(Some("ssh"), Some("sh -c"), &HostSettings::default(), None).is_err());
        let h = host("[hosts.h]\nssh_command = \"ssh\"\nconnect = \"sh -c\"\n");
        assert!(via(None, None, &h, None).is_err());
    }

    #[test]
    fn git_servers() {
        let c = Config::parse(
            "[git.\"github.com\"]\ncredential_command = \"gh auth token\"\n\n[git.\"h:8443\"]\nuser = \"u\"\ntoken = \"x\"\n",
        )
        .unwrap();
        assert_eq!(
            c.git("github.com").credential_command.as_deref(),
            Some("gh auth token")
        );
        assert_eq!(c.git("h:8443").user.as_deref(), Some("u"));
        assert_eq!(c.git("other"), GitSettings::default());
        assert_eq!(c.unknown, ["git.\"h:8443\".token"]);
    }

    #[test]
    fn unknown_keys_are_listed_not_refused() {
        let c = Config::parse(
            "[hosts.h]\nssh_command = \"ssh\"\nssh_comand = \"x\"\n\n[daemon]\nport = 1\n\n[hosts.h.extra]\na = 1\n",
        )
        .unwrap();
        assert_eq!(c.unknown, ["daemon", "hosts.h.extra", "hosts.h.ssh_comand"]);
        assert_eq!(c.host("h").ssh_command, Some(Command::Line("ssh".into())));
        assert!(Config::parse("").unwrap().unknown.is_empty());
        let b =
            Config::parse(
            "[hosts.h]\nbreadth = false\nbreadth_threads = 2\nstore_size = \"8G\"\nfuse_queues = 4\nlanes = 3\nsame_path = false\noverlay = true\n",
        )
        .unwrap();
        assert!(b.unknown.is_empty());
        assert_eq!(b.host("h").breadth, Some(false));
        assert_eq!(b.host("h").breadth_threads, Some(2));
        assert_eq!(b.host("h").store_size, Some(Size(8 << 30)));
        assert_eq!(b.host("h").fuse_queues, Some(4));
        assert_eq!(b.host("h").lanes, Some(3));
        assert_eq!(b.host("h").same_path, Some(false));
        assert_eq!(b.host("h").overlay, Some(true));
        let size = |v: &str| Config::parse(&format!("[hosts.h]\nstore_size = {v}\n"));
        assert_eq!(
            size("1048576").unwrap().host("h").store_size,
            Some(Size(1 << 20))
        );
        assert!(size("-1").is_err());
        assert!(size("\"8GB\"").is_err());
        let odd = Config::parse("[hosts.\"my.host\"]\n\"a b\" = 1\n\"q\\\"\" = 2\n").unwrap();
        assert_eq!(
            odd.unknown,
            [r#"hosts."my.host"."a b""#, r#"hosts."my.host"."q\"""#]
        );
        let top = Config::parse("verbose = true\n").unwrap();
        assert_eq!(top.unknown, ["verbose"]);
    }

    #[test]
    fn a_bad_command_says_what_is_expected() {
        let e = Config::parse("[hosts.h]\nconnect = 3\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("a string or a list of words"), "{e}");
    }

    #[test]
    fn config_file() {
        let c = Config::parse(
            "[hosts.vm1]\nconnect = [\"virtctl\", \"ssh\", \"--command\"]\naddress = \"127.0.0.1:7700\"\n\n[hosts.b]\nssh_command = \"ssh -i ~/k\"\n",
        )
        .unwrap();
        assert_eq!(
            c.host("vm1").connect,
            Some(Command::Words(vec![
                "virtctl".into(),
                "ssh".into(),
                "--command".into()
            ]))
        );
        assert_eq!(
            via(None, None, &c.host("b"), Some("/h")).unwrap(),
            Via::Ssh(vec!["ssh".into(), "-i".into(), "/h/k".into()])
        );
        assert_eq!(c.host("unknown"), HostSettings::default());
        assert_eq!(c.unknown, ["hosts.vm1.address"]);
        assert!(
            Config::parse("[hosts.x]\nconnect = []\n")
                .unwrap()
                .host("x")
                .connect
                .unwrap()
                .words(None)
                .is_err()
        );
        assert!(Config::parse("hosts = 3").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Config::load(&dir.path().join("missing.toml"))
                .unwrap()
                .hosts
                .is_empty()
        );
    }
}
