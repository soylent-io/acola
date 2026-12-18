//! The agent from the GitHub release of this client's own version, for a client with no
//! agent beside it, such as one built by `cargo install` (tool-integration design.md T12).

use std::ffi::OsStr;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Downloads a URL into a file.
pub(crate) trait Fetch {
    fn fetch(&self, url: &str, to: &Path) -> io::Result<()>;
}

/// Downloads with curl(1), HTTPS only.
pub(crate) struct Curl;

impl Fetch for Curl {
    fn fetch(&self, url: &str, to: &Path) -> io::Result<()> {
        let status = Command::new("curl")
            .args(["-fsSL", "--proto", "=https", "--retry", "2", "-o"])
            .arg(to)
            .arg(url)
            .status()
            .map_err(|e| io::Error::new(e.kind(), format!("curl: {e}")))?;
        if !status.success() {
            return Err(io::Error::other(format!("curl {url}: {status}")));
        }
        Ok(())
    }
}

/// Where the release of `version` keeps its files.
pub(crate) fn release_url(repository: &str, version: &str) -> String {
    format!(
        "{}/releases/download/v{version}",
        repository.trim_end_matches('/')
    )
}

/// The hash `sums` (sha256sum's output) lists for `name`.
fn listed_sum<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(' ')?;
        (file.trim_start_matches([' ', '*']) == name).then_some(hash)
    })
}

fn sha256_hex(path: &Path) -> io::Result<String> {
    let data = std::fs::read(path)?;
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &data);
    Ok(acola_proto::hex(digest.as_ref()))
}

/// The agent for a host of `os` and `arch`, from `~/.acola/agents/<version>/`; if it is not
/// there, taken from `acola_<version>_<os>_<arch>.tar.gz` of the release at `base`, checked
/// against the release's `SHA256SUMS`, and put there.
pub(crate) fn agent(
    home: &Path,
    base: &str,
    version: &str,
    (os, arch): (&str, &str),
    fetch: &dyn Fetch,
) -> Result<PathBuf> {
    let cache = home.join(".acola/agents").join(version);
    let dest = cache.join(format!("acola-{os}-{arch}"));
    if dest.is_file() {
        return Ok(dest);
    }
    std::fs::create_dir_all(&cache)?;
    let tmp = cache.join(format!(".download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir(&tmp)?;
    let r = download(&tmp, base, &format!("acola_{version}_{os}_{arch}"), fetch)
        .and_then(|bin| std::fs::rename(bin, &dest).map_err(Into::into));
    let _ = std::fs::remove_dir_all(&tmp);
    r.map(|()| dest)
}

/// Downloads and checks `<name>.tar.gz` into `tmp`, and returns its `<name>/acola`.
fn download(tmp: &Path, base: &str, name: &str, fetch: &dyn Fetch) -> Result<PathBuf> {
    let archive = format!("{name}.tar.gz");
    let sums_file = tmp.join("SHA256SUMS");
    fetch.fetch(&format!("{base}/SHA256SUMS"), &sums_file)?;
    let sums = std::fs::read_to_string(&sums_file)?;
    let want = listed_sum(&sums, &archive)
        .ok_or_else(|| format!("{base}/SHA256SUMS does not list {archive}"))?;
    let _ = writeln!(io::stderr(), "acola: downloading {base}/{archive}");
    let path = tmp.join(&archive);
    fetch.fetch(&format!("{base}/{archive}"), &path)?;
    let got = sha256_hex(&path)?;
    if !got.eq_ignore_ascii_case(want) {
        return Err(format!("{archive}: SHA-256 is {got}, SHA256SUMS lists {want}").into());
    }
    let member = format!("{name}/acola");
    let status = Command::new("tar")
        .args([OsStr::new("-xzf"), path.as_os_str(), OsStr::new("-C")])
        .args([tmp.as_os_str(), OsStr::new(&member)])
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar: {archive}: no {member} ({status})").into());
    }
    let bin = tmp.join(&member);
    if !std::fs::symlink_metadata(&bin)?.is_file() {
        return Err(format!("{archive}: {member} is not a regular file").into());
    }
    std::fs::set_permissions(&bin, PermissionsExt::from_mode(0o755))?;
    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const BASE: &str = "https://example.invalid/r/releases/download/v1.2.3";

    /// Serves `BASE/<file>` from `root` and records each URL.
    struct Release {
        root: tempfile::TempDir,
        urls: RefCell<Vec<String>>,
    }

    impl Fetch for Release {
        fn fetch(&self, url: &str, to: &Path) -> io::Result<()> {
            self.urls.borrow_mut().push(url.to_string());
            let file = url.strip_prefix(&format!("{BASE}/")).unwrap();
            std::fs::copy(self.root.path().join(file), to).map(|_| ())
        }
    }

    /// A release with `acola_1.2.3_linux_x86_64.tar.gz` holding `agent` as its `acola` (a
    /// symlink when empty), and a `SHA256SUMS` listing `sum` for it (its real hash when None).
    fn release(agent: &[u8], sum: Option<&str>) -> Release {
        let root = tempfile::tempdir().unwrap();
        let name = "acola_1.2.3_linux_x86_64";
        let stage = root.path().join("stage");
        std::fs::create_dir_all(stage.join(name)).unwrap();
        let bin = stage.join(name).join("acola");
        if agent.is_empty() {
            std::os::unix::fs::symlink("/etc/hosts", bin).unwrap();
        } else {
            std::fs::write(bin, agent).unwrap();
        }
        let archive = root.path().join(format!("{name}.tar.gz"));
        let ok = Command::new("tar")
            .args([OsStr::new("-czf"), archive.as_os_str(), OsStr::new("-C")])
            .args([stage.as_os_str(), OsStr::new(name)])
            .status()
            .unwrap();
        assert!(ok.success());
        let real = sha256_hex(&archive).unwrap();
        let sums = format!(
            "{}  acola_1.2.3_macos_x86_64.zip\n{}  {name}.tar.gz\n",
            "0".repeat(64),
            sum.unwrap_or(&real)
        );
        std::fs::write(root.path().join("SHA256SUMS"), sums).unwrap();
        Release {
            root,
            urls: RefCell::default(),
        }
    }

    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect()
    }

    #[test]
    fn the_release_url_names_the_version_tag() {
        assert_eq!(
            release_url("https://github.com/soylent-io/acola", "26.12.0-rc0"),
            "https://github.com/soylent-io/acola/releases/download/v26.12.0-rc0"
        );
        assert_eq!(
            env!("CARGO_PKG_REPOSITORY"),
            "https://github.com/soylent-io/acola"
        );
    }

    #[test]
    fn listed_sum_reads_text_and_binary_mode_lines() {
        let sums = "aa  a.tar.gz\nbb *b.zip\n";
        assert_eq!(listed_sum(sums, "a.tar.gz"), Some("aa"));
        assert_eq!(listed_sum(sums, "b.zip"), Some("bb"));
        assert_eq!(listed_sum(sums, "a.tar"), None);
    }

    #[test]
    fn the_agent_is_downloaded_checked_and_cached() {
        let r = release(b"agent", None);
        let home = tempfile::tempdir().unwrap();
        let got = agent(home.path(), BASE, "1.2.3", ("linux", "x86_64"), &r).unwrap();
        let cache = home.path().join(".acola/agents/1.2.3");
        assert_eq!(got, cache.join("acola-linux-x86_64"));
        assert_eq!(std::fs::read(&got).unwrap(), b"agent");
        let mode = got.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(
            *r.urls.borrow(),
            [
                format!("{BASE}/SHA256SUMS"),
                format!("{BASE}/acola_1.2.3_linux_x86_64.tar.gz")
            ]
        );
        assert_eq!(entries(&cache), ["acola-linux-x86_64"]);

        // The second time it comes from the cache.
        r.urls.borrow_mut().clear();
        let again = agent(home.path(), BASE, "1.2.3", ("linux", "x86_64"), &r).unwrap();
        assert_eq!(again, got);
        assert!(r.urls.borrow().is_empty());
    }

    #[test]
    fn a_wrong_checksum_fails_and_caches_nothing() {
        let r = release(b"agent", Some(&"1".repeat(64)));
        let home = tempfile::tempdir().unwrap();
        let e = agent(home.path(), BASE, "1.2.3", ("linux", "x86_64"), &r).unwrap_err();
        assert!(e.to_string().contains("SHA256SUMS lists 1111"), "{e}");
        assert!(entries(&home.path().join(".acola/agents/1.2.3")).is_empty());
    }

    #[test]
    fn an_agent_that_is_not_a_regular_file_fails() {
        let r = release(b"", None);
        let home = tempfile::tempdir().unwrap();
        let e = agent(home.path(), BASE, "1.2.3", ("linux", "x86_64"), &r).unwrap_err();
        assert!(e.to_string().contains("not a regular file"), "{e}");
        assert!(entries(&home.path().join(".acola/agents/1.2.3")).is_empty());
    }

    #[test]
    fn an_archive_missing_from_the_sums_fails() {
        let r = release(b"agent", None);
        let home = tempfile::tempdir().unwrap();
        let e = agent(home.path(), BASE, "1.2.3", ("linux", "aarch64"), &r).unwrap_err();
        assert!(
            e.to_string()
                .contains("does not list acola_1.2.3_linux_aarch64.tar.gz"),
            "{e}"
        );
        assert_eq!(r.urls.borrow().len(), 1);
    }
}
