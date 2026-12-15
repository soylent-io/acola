//! Remote platform layer (design.md D23): mounting the tree where only the build sees it, and
//! ending every process of the build. Linux now; FreeBSD and macOS hosts later (task 11.3).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// What the build runs and where.
#[derive(Debug, Clone)]
pub struct Launch {
    /// The agent's own binary, which mounts inside the namespace.
    pub agent: PathBuf,
    /// The tree's host directory, `~/.acola/work/<tree id>`.
    pub work: PathBuf,
    /// The working directory below the mount.
    pub cwd: PathBuf,
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The umask the build starts with; none keeps the agent's.
    pub umask: Option<u32>,
    /// Mount an overlay over the tree where the host allows it (change overlay-mode V1).
    pub overlay: bool,
    /// The same-path request, an argument of the namespace script.
    pub same_path: crate::samepath::Request,
}

/// The tree's mount point, below its host directory.
pub const SRC_DIR: &str = "src";
/// The namespace's own files, below the tree's host directory.
pub const RUN_DIR: &str = "run";

/// `~/.acola/env/profile`, if the agent can read it (design.md D21).
fn profile(home: &Path) -> Option<PathBuf> {
    let p = home.join(".acola/env/profile");
    let f = std::fs::File::open(&p).ok()?;
    f.metadata().ok()?.is_file().then_some(p)
}

/// The build's argv with `~/.acola/env/profile`, if readable, sourced first in the shell that then
/// runs it. Sourced in a function, the profile cannot change the command's arguments.
pub fn with_profile(argv: Vec<OsString>, home: &Path) -> Vec<OsString> {
    let Some(p) = profile(home).filter(|_| !argv.is_empty()) else {
        return argv;
    };
    let head = [
        "sh",
        "-c",
        r#"p() { . "$1"; }; p "$1"; shift; exec "$@""#,
        "acola-profile",
    ];
    head.into_iter()
        .map(OsString::from)
        .chain([p.as_os_str().to_owned()])
        .chain(argv)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    /// A command that prints `$X` and its argument, and a home for it.
    fn setup() -> (tempfile::TempDir, PathBuf, Vec<OsString>) {
        let home = tempfile::tempdir().unwrap();
        let p = home.path().join(".acola/env/profile");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let cmd = ["sh", "-c", r#"echo "${X-}" "$1""#, "-", "a b"];
        (home, p, cmd.map(OsString::from).to_vec())
    }

    #[test]
    fn without_a_profile_the_command_is_unchanged() {
        let (home, p, cmd) = setup();
        assert_eq!(with_profile(cmd.clone(), home.path()), cmd);
        fs::create_dir(&p).unwrap();
        assert_eq!(with_profile(cmd.clone(), home.path()), cmd, "a directory");
    }

    #[test]
    fn the_command_runs_after_the_profile() {
        let (home, p, cmd) = setup();
        // A last command that fails does not stop the build.
        // Nor does a profile that changes its positional parameters.
        fs::write(&p, "export X=from-profile\nset -- x\nshift\nfalse\n").unwrap();
        let full = with_profile(cmd.clone(), home.path());
        assert_eq!(full[4], p);
        assert_eq!(full[5..], cmd);
        let out = Command::new(&full[0]).args(&full[1..]).output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"from-profile a b\n");
        assert_eq!(with_profile(vec![], home.path()), Vec::<OsString>::new());
    }

    #[test]
    fn an_unreadable_profile_is_skipped() {
        let (home, p, cmd) = setup();
        fs::write(&p, "export X=1\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        if fs::File::open(&p).is_err() {
            assert_eq!(with_profile(cmd.clone(), home.path()), cmd);
        }
    }
}
