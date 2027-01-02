use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use super::*;

/// The client's tree in memory.
#[derive(Default)]
pub(crate) struct Fake {
    objs: BTreeMap<Vec<u8>, Obj>,
    /// Paths written or removed, in order.
    log: Vec<String>,
    /// Writes of files fail.
    fail_puts: bool,
    /// What the client says of files streamed to it; taken where nothing is set.
    answers: BTreeMap<Vec<u8>, Option<bool>>,
}

fn attr(kind: Kind, mode: u32, size: u64, mtime: i64) -> Attr {
    Attr {
        ino: 0,
        kind,
        mode,
        size,
        atime: mtime,
        mtime,
        ctime: mtime,
        nlink: 1,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Obj {
    File {
        mode: u32,
        mtime: i64,
        data: Vec<u8>,
    },
    Link(Vec<u8>),
    Dir,
}

impl Fake {
    fn parents(&mut self, rel: &[u8]) -> io::Result<()> {
        let p = Path::new(std::ffi::OsStr::from_bytes(rel));
        for a in p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()) {
            let a = a.as_os_str().as_bytes().to_vec();
            if *self.objs.entry(a).or_insert(Obj::Dir) != Obj::Dir {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
        }
        Ok(())
    }

    pub(crate) fn file(&self, rel: &str) -> Option<&[u8]> {
        match self.objs.get(rel.as_bytes()) {
            Some(Obj::File { data, .. }) => Some(data),
            _ => None,
        }
    }

    fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }
}

impl stream::Client for Fake {
    fn stream(
        &mut self,
        rel: &[u8],
        host: &HostFile,
        stamp: &Stamp,
        _: &dyn Fn() -> bool,
    ) -> io::Result<bool> {
        if Stamp::of(&host.meta()?) != *stamp {
            return Ok(false);
        }
        self.put_file(rel, host, stamp.mode, stamp.mtime)?;
        Ok(true)
    }

    fn held(&mut self, _: &[u8]) -> io::Result<bool> {
        Ok(false)
    }

    fn taken(&mut self, rel: &[u8]) -> io::Result<Option<bool>> {
        Ok(self.answers.get(rel).copied().unwrap_or(Some(true)))
    }

    fn wait_taken(&mut self, rel: &[u8]) -> io::Result<bool> {
        Ok(self.taken(rel)?.unwrap_or(true))
    }

    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool> {
        let mut below = rel.to_vec();
        below.push(b'/');
        if self.objs.keys().any(|k| k.starts_with(&below)) {
            return Ok(false);
        }
        if self.objs.remove(rel).is_none() {
            return Ok(false);
        }
        self.log.push(format!("rmdir {}", show(rel)));
        Ok(true)
    }
}

impl Client for Fake {
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Attr>> {
        Ok(self.objs.get(rel).map(|o| match o {
            Obj::File { mode, mtime, data } => attr(Kind::File, *mode, data.len() as u64, *mtime),
            Obj::Link(_) => attr(Kind::Symlink, 0o777, 0, 0),
            Obj::Dir => attr(Kind::Dir, 0o755, 0, 0),
        }))
    }

    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        match self.objs.get(rel) {
            Some(Obj::Link(t)) => Ok(t.clone()),
            _ => Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
    }

    fn put_file(&mut self, rel: &[u8], host: &HostFile, mode: u32, mtime: i64) -> io::Result<()> {
        if self.fail_puts {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.parents(rel)?;
        let mut data = Vec::new();
        io::Read::read_to_end(&mut host.open()?, &mut data)?;
        self.objs
            .insert(rel.to_vec(), Obj::File { mode, mtime, data });
        self.log.push(format!("put {}", show(rel)));
        Ok(())
    }

    fn put_symlink(&mut self, rel: &[u8], target: &[u8]) -> io::Result<()> {
        self.parents(rel)?;
        if self.objs.get(rel) == Some(&Obj::Dir) {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        self.objs.insert(rel.to_vec(), Obj::Link(target.to_vec()));
        self.log.push(format!("link {}", show(rel)));
        Ok(())
    }

    fn remove_empty_tree(&mut self, rel: &[u8]) -> io::Result<bool> {
        let below = |k: &[u8]| k == rel || is_below(k, rel);
        if (self.objs.iter()).any(|(k, o)| below(k) && *o != Obj::Dir) {
            return Ok(false);
        }
        self.objs.retain(|k, _| !below(k));
        Ok(true)
    }

    fn remove(&mut self, rel: &[u8]) -> io::Result<()> {
        self.objs.remove(rel);
        self.log.push(format!("rm {}", show(rel)));
        Ok(())
    }
}

/// A build host's tree directory with the output directories `dirs`.
struct Host {
    work: tempfile::TempDir,
    dirs: Vec<PathBuf>,
}

impl Host {
    fn new(dirs: &[&str]) -> Host {
        let work = tempfile::tempdir().unwrap();
        let dirs: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
        for d in &dirs {
            fs::create_dir_all(host_file(work.path(), d.as_os_str().as_bytes()).path()).unwrap();
        }
        Host { work, dirs }
    }

    /// Writes `rel` (relative to the tree root, in an output directory) on the host.
    fn write(&self, rel: &str, data: &str, mode: u32) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn path(&self, rel: &str) -> PathBuf {
        host_file(self.work.path(), rel.as_bytes()).path()
    }

    fn rules(&self, toml: &str) -> PullRules {
        let c = acola_tools::Config::parse(toml).unwrap();
        PullRules::new(&self.dirs, &c.pull_files.pulls).unwrap()
    }

    fn pull(&self, rules: &PullRules, client: &mut Fake) -> (Counts, Vec<String>) {
        self.pull_after(rules, &[], client)
    }

    /// A pull after the overlay mode's start dropped the host copies `dropped`.
    fn pull_after(
        &self,
        rules: &PullRules,
        dropped: &[Vec<u8>],
        client: &mut Fake,
    ) -> (Counts, Vec<String>) {
        let mut warnings = Vec::new();
        let c = pull(self.work.path(), rules, dropped, client, &mut |w| {
            warnings.push(w)
        });
        (c, warnings)
    }
}

const CARGO: &str =
    r#"pull_files = [{ pattern = "target/*/*", kind = "executable" }, "!target/*/deps"]"#;

#[test]
fn pulls_what_the_patterns_name_and_nothing_twice() {
    // Scenarios "Cargo executable" and "Second build".
    let h = Host::new(&["target"]);
    h.write("target/debug/app", "elf", 0o755);
    h.write("target/debug/app.d", "deps", 0o644);
    h.write("target/debug/deps/app-0123", "elf", 0o755);
    h.write("target/debug/build/x/out/gen.rs", "rs", 0o644);
    let rules = h.rules(CARGO);
    let mut c = Fake::default();
    let (n, w) = h.pull(&rules, &mut c);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(c.take_log(), ["put target/debug/app"]);
    assert_eq!(c.file("target/debug/app"), Some(&b"elf"[..]));
    assert_eq!((n.sent, n.bytes, n.unchanged), (1, 3, 0));

    let (n, _) = h.pull(&rules, &mut c);
    assert!(c.take_log().is_empty());
    assert_eq!((n.sent, n.unchanged), (0, 1));

    // A rewrite is sent again; so is a local copy the user deleted.
    std::thread::sleep(std::time::Duration::from_millis(10));
    h.write("target/debug/app", "elf2", 0o755);
    h.pull(&rules, &mut c);
    assert_eq!(c.file("target/debug/app"), Some(&b"elf2"[..]));
    c.objs.remove(&b"target/debug/app"[..]);
    let (n, _) = h.pull(&rules, &mut c);
    assert_eq!(n.sent, 1);
    assert_eq!(c.file("target/debug/app"), Some(&b"elf2"[..]));
}

#[test]
fn a_directory_pattern_takes_the_bundle_and_a_symlink_stays_one() {
    let h = Host::new(&[".build"]);
    let t = ".build/x86_64-apple-macosx/debug";
    h.write(
        &format!("{t}/PkgTests.xctest/Contents/MacOS/PkgTests"),
        "m",
        0o755,
    );
    h.write(
        &format!("{t}/PkgTests.xctest/Contents/Info.plist"),
        "p",
        0o644,
    );
    h.write(&format!("{t}/Pkg.build/main.swift.o"), "o", 0o644);
    std::os::unix::fs::symlink("x86_64-apple-macosx/debug", h.path(".build/debug")).unwrap();
    // Not reached by any pattern: the scan never lists it.
    h.write(".build/checkouts/dep/locked/x", "x", 0o644);
    let locked = h.path(".build/checkouts/dep/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o0)).unwrap();
    let rules = h.rules(r#"pull_files = [".build/debug", ".build/*/debug/*.xctest"]"#);
    let mut c = Fake::default();
    let (n, w) = h.pull(&rules, &mut c);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(
        c.take_log(),
        [
            "link .build/debug",
            "put .build/x86_64-apple-macosx/debug/PkgTests.xctest/Contents/Info.plist",
            "put .build/x86_64-apple-macosx/debug/PkgTests.xctest/Contents/MacOS/PkgTests",
        ]
    );
    assert_eq!(n.sent, 3);
    let (n, _) = h.pull(&rules, &mut c);
    assert_eq!((n.sent, n.unchanged), (0, 3));
}

/// A signal stops the pull between files: what is left, and every removal, waits for the
/// next pull.
#[test]
fn a_stopped_pull_leaves_the_rest_to_the_next() {
    let h = Host::new(&["target"]);
    h.write("target/release/gone", "g", 0o755);
    let rules = h.rules(r#"pull_files = ["target/release"]"#);
    let mut c = Fake::default();
    h.pull(&rules, &mut c);
    c.take_log();

    fs::remove_file(h.path("target/release/gone")).unwrap();
    for f in ["a", "b", "c"] {
        h.write(&format!("target/release/{f}"), f, 0o755);
    }
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 1
    };
    let n = pull_until(
        &Streamed::new(h.work.path()),
        &rules,
        &[],
        &mut c,
        &mut |_| {},
        &stop,
    );
    // `b` and `c` not pulled, the removal of `gone` held.
    assert_eq!((n.sent, n.removed, n.stopped), (1, 0, Some(3)), "{n:?}");
    assert_eq!(c.take_log(), ["put target/release/a"]);
    assert_eq!(c.file("target/release/gone"), Some(&b"g"[..]));

    let (n, _) = h.pull(&rules, &mut c);
    assert_eq!((n.sent, n.unchanged, n.removed, n.stopped), (2, 1, 1, None));
    assert_eq!(c.file("target/release/c"), Some(&b"c"[..]));
    assert_eq!(c.file("target/release/gone"), None);

    // A signal with nothing to pull still leaves the removals.
    for f in ["a", "b", "c"] {
        fs::remove_file(h.path(&format!("target/release/{f}"))).unwrap();
    }
    let n = pull_until(
        &Streamed::new(h.work.path()),
        &rules,
        &[],
        &mut c,
        &mut |_| {},
        &|| true,
    );
    assert_eq!((n.removed, n.stopped), (0, Some(3)), "{n:?}");
    assert_eq!(c.file("target/release/a"), Some(&b"a"[..]));
}

#[test]
fn removals_follow_the_build_while_the_local_copy_is_acolas() {
    // Scenarios "Build removes an output", "Local copy changed" and "Pattern taken out".
    let h = Host::new(&["target"]);
    h.write("target/release/sub/a", "a", 0o755);
    h.write("target/release/b", "b", 0o755);
    h.write("target/release/c", "c", 0o755);
    let rules = h.rules(r#"pull_files = ["target/release"]"#);
    let mut c = Fake::default();
    h.pull(&rules, &mut c);
    c.take_log();

    fs::remove_file(h.path("target/release/sub/a")).unwrap();
    fs::remove_file(h.path("target/release/b")).unwrap();
    // The user changed the local copy of `b`.
    c.objs.insert(
        b"target/release/b".to_vec(),
        Obj::File {
            mode: 0o755,
            mtime: 1,
            data: b"mine".to_vec(),
        },
    );
    let (n, w) = h.pull(&rules, &mut c);
    assert_eq!(
        c.take_log(),
        ["rm target/release/sub/a", "rmdir target/release/sub"]
    );
    assert_eq!((n.removed, n.left, n.unchanged), (1, 1, 1));
    assert_eq!(c.file("target/release/b"), Some(&b"mine"[..]));
    assert!(w.len() == 1 && w[0].contains("target/release/b"), "{w:?}");
    // The output directory itself stays.
    assert!(c.objs.contains_key(&b"target/release"[..]));

    // `b` is forgotten: nothing more is said about it.
    let (n, w) = h.pull(&rules, &mut c);
    assert_eq!((n.left, w.len()), (0, 0));

    // A pattern taken out leaves what it pulled.
    let none = h.rules(r#"pull_files = ["target/debug"]"#);
    fs::remove_file(h.path("target/release/c")).unwrap();
    let (n, _) = h.pull(&none, &mut c);
    assert_eq!(n.removed, 0);
    assert_eq!(c.file("target/release/c"), Some(&b"c"[..]));
}

#[test]
fn a_torn_manifest_costs_no_resend() {
    let h = Host::new(&["target"]);
    h.write("target/release/app", "elf", 0o755);
    let rules = h.rules(r#"pull_files = ["target/release/app"]"#);
    let mut c = Fake::default();
    h.pull(&rules, &mut c);
    fs::write(manifest_path(h.work.path()), "F 1 2\n").unwrap();
    let (n, w) = h.pull(&rules, &mut c);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!((n.sent, n.unchanged), (0, 1));
    assert_eq!(
        read_manifest(&manifest_path(h.work.path())).unwrap().len(),
        1
    );
}

#[test]
fn a_failed_put_is_counted_and_tried_again() {
    let h = Host::new(&["target"]);
    h.write("target/release/app", "elf", 0o755);
    let rules = h.rules(r#"pull_files = ["target/release/app"]"#);
    let mut c = Fake {
        fail_puts: true,
        ..Fake::default()
    };
    let (n, w) = h.pull(&rules, &mut c);
    assert_eq!((n.sent, n.failed), (0, 1));
    assert!(w[0].contains("target/release/app"), "{w:?}");
    c.fail_puts = false;
    let (n, _) = h.pull(&rules, &mut c);
    assert_eq!(n.sent, 1);
}

/// Files kept by file globs come back in the overlay mode (P8); a plain session, where the
/// globs do not apply, leaves their manifest entries, so no switch sends them again.
#[test]
fn glob_kept_files_come_back_in_the_mode_and_survive_plain_sessions() {
    let h = Host::new(&["target"]);
    h.write("src/a.o", "obj", 0o644);
    h.write("src/a.d", "deps", 0o644);
    h.write("target/x", "x", 0o644);
    let plain = h.rules(r#"pull_files = ["**/*.o", "target/x"]"#);
    let overlay = plain
        .clone()
        .with_globs(&["**/*.o".into(), "**/*.d".into()])
        .unwrap();
    let mut c = Fake::default();
    let (n, w) = h.pull(&overlay, &mut c);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(c.take_log(), ["put src/a.o", "put target/x"]);
    assert_eq!(n.sent, 2);
    for rules in [&plain, &overlay, &plain] {
        let (n, _) = h.pull(rules, &mut c);
        assert!(c.take_log().is_empty());
        assert_eq!((n.sent, n.bytes, n.removed), (0, 0, 0));
    }
    // Gone from the host: removed here in the mode.
    fs::remove_file(h.path("src/a.o")).unwrap();
    let (n, _) = h.pull(&overlay, &mut c);
    assert_eq!(
        (c.take_log(), n.removed),
        (vec!["rm src/a.o".to_string()], 1)
    );
    // A plain build rewrote target/x here, and the mode's start dropped the host copy: the
    // local file is the user's, with no warning.
    c.objs.insert(
        b"target/x".to_vec(),
        Obj::File {
            mode: 0o644,
            mtime: 1,
            data: b"local".to_vec(),
        },
    );
    fs::remove_file(h.path("target/x")).unwrap();
    let (n, w) = h.pull_after(&overlay, &[b"target/x".to_vec()], &mut c);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!((n.left, n.removed), (0, 0));
    assert_eq!(c.file("target/x"), Some(&b"local"[..]));
}

#[test]
fn manifest_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("pull/manifest");
    let mut m = Manifest::new();
    m.insert(
        b"a b/\n".to_vec(),
        Entry::File {
            mode: 0o755,
            size: 3,
            mtime: -1,
        },
    );
    m.insert(b"l".to_vec(), Entry::Symlink(b"../x y".to_vec()));
    write_manifest(&p, &m).unwrap();
    assert_eq!(read_manifest(&p).unwrap(), m);
}

#[test]
fn an_unreadable_directory_leaves_the_rest_and_the_manifest() {
    // Permissions do not hold for root.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let h = Host::new(&["target"]);
    h.write("target/release/a", "a", 0o755);
    h.write("target/release/sub/b", "b", 0o755);
    h.write("target/release/z", "z", 0o755);
    let rules = h.rules(r#"pull_files = ["target/release"]"#);
    let mut c = Fake::default();
    h.pull(&rules, &mut c);
    c.take_log();
    let sub = h.path("target/release/sub");
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o0)).unwrap();
    h.write("target/release/z", "zz", 0o755);
    let (n, w) = h.pull(&rules, &mut c);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(w.len() == 1 && w[0].contains("target/release/sub"), "{w:?}");
    assert_eq!(c.take_log(), ["put target/release/z"]);
    // A failure, for exit 70.
    assert_eq!((n.sent, n.removed, n.failed), (1, 0, 1));
    // `sub/b` stays acola's: removed on the host, it goes here too.
    fs::remove_file(h.path("target/release/sub/b")).unwrap();
    let (n, _) = h.pull(&rules, &mut c);
    assert_eq!(n.removed, 1);
}

/// A checkout's results (change git-source G5): `found` as the walk would give it, and the
/// client confirms them.
fn sync_checkout(dir: &Path, client: &mut Fake, files: &[&str]) -> (Counts, Vec<String>) {
    let r = sync_checkout_until(dir, client, files, &|| false);
    let _ = fs::remove_file(dir.join(".sent.log"));
    r
}

fn sync_checkout_until(
    dir: &Path,
    client: &mut Fake,
    files: &[&str],
    stop: &dyn Fn() -> bool,
) -> (Counts, Vec<String>) {
    let found = files
        .iter()
        .map(|f| {
            let m = fs::metadata(dir.join(f)).unwrap();
            let entry = Entry::File {
                mode: m.permissions().mode() & 0o7777,
                size: m.len(),
                mtime: acola_proto::wire_time(m.modified().unwrap()),
            };
            (f.as_bytes().to_vec(), entry)
        })
        .collect();
    let mut warnings = Vec::new();
    let manifest = dir.join(".sent");
    let record = Record {
        manifest: &manifest,
        log: &dir.join(".sent.log"),
    };
    let scope = Checkout { dir };
    let c = sync(
        &scope,
        record,
        found,
        &[],
        client,
        &mut |w| warnings.push(w),
        stop,
    );
    (c, warnings)
}

/// A build of a commit cut short, by a signal or a failure: what the client has from before is
/// still acola's, and the next build replaces or removes it.
#[test]
fn a_checkout_cut_short_leaves_acolas_files_its_own() {
    for signal in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let write = |f: &str, v: &str| fs::write(dir.join(f), v).unwrap();
        let mut c = Fake::default();
        for f in ["a", "b", "gone"] {
            write(f, "1");
        }
        sync_checkout(dir, &mut c, &["a", "b", "gone"]);
        write("a", "22");
        fs::remove_file(dir.join("gone")).unwrap();
        c.fail_puts = !signal;
        let (n, _) = sync_checkout_until(dir, &mut c, &["a", "b"], &|| signal);
        assert!(!n.complete());
        c.fail_puts = false;
        write("a", "333");
        write("b", "333");
        let (n, w) = sync_checkout(dir, &mut c, &["a", "b"]);
        assert!(w.is_empty(), "signal={signal}: {w:?}");
        assert_eq!((n.sent, n.aside), (2, 0), "signal={signal}");
        assert_eq!(c.file("a"), Some(&b"333"[..]));
        assert_eq!(c.file("gone"), None);
    }
}

/// The link went before the client had the results the manifest names, or after it had some the
/// manifest does not.
#[test]
fn a_checkout_not_confirmed_knows_both_versions() {
    for (got, manifest) in [(false, true), (true, false), (true, true), (false, false)] {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let mut c = Fake::default();
        let write = |v: &str| {
            fs::write(dir.join("a"), v).unwrap();
            fs::write(dir.join("gone"), v).unwrap();
        };
        write("1");
        sync_checkout(dir, &mut c, &["a", "gone"]);
        let old = (c.objs.clone(), fs::read(dir.join(".sent")).unwrap());
        write("22");
        fs::remove_file(dir.join("gone")).unwrap();
        sync_checkout_until(dir, &mut c, &["a"], &|| false);
        if !got {
            c.objs = old.0;
        }
        if !manifest {
            fs::write(dir.join(".sent"), old.1).unwrap();
        }
        fs::write(dir.join("a"), "333").unwrap();
        let (n, w) = sync_checkout(dir, &mut c, &["a"]);
        assert!(w.is_empty(), "{got} {manifest}: {w:?}");
        assert_eq!(n.aside, 0);
        assert_eq!(c.file("a"), Some(&b"333"[..]));
        assert_eq!(c.file("gone"), None);
        // The user's own change is still kept.
        c.objs.insert(
            b"a".to_vec(),
            Obj::File {
                mode: 0o644,
                mtime: 1,
                data: b"mine".to_vec(),
            },
        );
        fs::write(dir.join("a"), "4444").unwrap();
        assert_eq!(sync_checkout(dir, &mut c, &["a"]).0.aside, 1);
        assert_eq!(c.file("a"), Some(&b"mine"[..]));
    }
}

#[test]
fn checkout_results_come_back_once_and_go_when_gone() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/app"), "v1").unwrap();
    fs::write(dir.join("a.o"), "o").unwrap();
    let mut c = Fake::default();
    let (n, w) = sync_checkout(dir, &mut c, &["out/app", "a.o"]);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!((n.sent, n.unchanged), (2, 0));
    assert_eq!(c.take_log(), ["put a.o", "put out/app"]);
    // Unchanged since: nothing is sent.
    let (n, _) = sync_checkout(dir, &mut c, &["out/app", "a.o"]);
    assert_eq!((n.sent, n.unchanged), (0, 2));
    // Gone from the checkout: removed on the client, and its emptied directory too.
    fs::remove_file(dir.join("out/app")).unwrap();
    let (n, _) = sync_checkout(dir, &mut c, &["a.o"]);
    assert_eq!(n.removed, 1);
    assert_eq!(c.take_log(), ["rm out/app", "rmdir out"]);
    // Still in the checkout but no longer a result: the client's copy is the user's now.
    let (n, _) = sync_checkout(dir, &mut c, &[]);
    assert_eq!(n.removed, 0);
    assert!(c.take_log().is_empty() && c.file("a.o").is_some());
}

#[test]
fn a_result_changed_on_the_client_is_kept() {
    // Spec "A result edited locally".
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("gen.h"), "v1").unwrap();
    let mut c = Fake::default();
    sync_checkout(dir, &mut c, &["gen.h"]);
    c.objs.insert(
        b"gen.h".to_vec(),
        Obj::File {
            mode: 0o644,
            mtime: 1,
            data: b"mine".to_vec(),
        },
    );
    std::thread::sleep(std::time::Duration::from_millis(10));
    fs::write(dir.join("gen.h"), "v2").unwrap();
    let (n, w) = sync_checkout(dir, &mut c, &["gen.h"]);
    assert_eq!(c.file("gen.h"), Some(&b"mine"[..]));
    assert_eq!(c.file("gen.h.acola-build"), Some(&b"v2"[..]));
    assert_eq!(n.aside, 1);
    assert!(w[0].contains("changed here; kept"), "{w:?}");
    // The same build output again: set aside once, not at every build.
    c.take_log();
    let (n, _) = sync_checkout(dir, &mut c, &["gen.h"]);
    assert_eq!((n.sent, n.aside), (0, 0));
    assert!(c.take_log().is_empty());
    // A file of the user's where a result first lands is kept too.
    fs::write(dir.join("new.h"), "build").unwrap();
    c.objs.insert(
        b"new.h".to_vec(),
        Obj::File {
            mode: 0o644,
            mtime: 1,
            data: b"user".to_vec(),
        },
    );
    sync_checkout(dir, &mut c, &["gen.h", "new.h"]);
    assert_eq!(c.file("new.h"), Some(&b"user"[..]));
    assert_eq!(c.file("new.h.acola-build"), Some(&b"build"[..]));
}

impl Host {
    fn stream(
        &self,
        streamed: &mut Streamed,
        rules: &PullRules,
        client: &mut Fake,
        files: &[&str],
    ) -> Vec<Offer> {
        let files: Vec<_> = files.iter().map(|f| f.as_bytes().to_vec()).collect();
        (streamed.stream(rules, client, &files, &|_| false, u64::MAX, &|| false)).unwrap()
    }

    fn end(&self, streamed: &Streamed, rules: &PullRules, client: &mut Fake) -> Counts {
        let warn = &mut |w| panic!("{w}");
        pull_until(streamed, rules, &[], client, warn, &|| false)
    }
}

/// Streamed while the build runs, a file is not sent again at the end, and counts as sent.
#[test]
fn a_streamed_file_goes_once() {
    let h = Host::new(&["target"]);
    h.write("target/debug/deps/app-1", "elf", 0o755);
    fs::hard_link(
        h.path("target/debug/deps/app-1"),
        h.path("target/debug/app"),
    )
    .unwrap();
    h.write("target/debug/new", "new", 0o755);
    h.write("target/debug/app.d", "d", 0o644);
    let rules = h.rules(CARGO);
    let mut c = Fake::default();
    let mut s = Streamed::new(h.work.path());
    let files = [
        "target/debug/app",
        "target/debug/app.d",
        "target/debug/deps/app-1",
        "target/debug/none",
    ];
    let o = h.stream(&mut s, &rules, &mut c, &files);
    use Offer::{Left, Sent};
    assert_eq!(o, [Sent, Left, Left, Left]);
    assert_eq!(c.take_log(), ["put target/debug/app"]);

    let n = h.end(&s, &rules, &mut c);
    assert_eq!(c.take_log(), ["put target/debug/new"]);
    assert_eq!((n.sent, n.bytes, n.unchanged), (2, 6, 0));
    assert!(!streamed_path(h.work.path()).exists());
    // The client has it: a build that makes it again sends nothing.
    let mut s = Streamed::new(h.work.path());
    let o = h.stream(&mut s, &rules, &mut c, &["target/debug/app"]);
    assert_eq!(o, [Left]);
    assert_eq!(h.end(&s, &rules, &mut c).unchanged, 2);
}

/// What an interrupted build streamed is known to the next pull: it removes it here once the
/// build has removed it there. So is what this build streamed.
#[test]
fn a_streamed_file_the_build_removed_goes() {
    for interrupted in [false, true] {
        let h = Host::new(&["target"]);
        h.write("target/debug/app", "elf", 0o755);
        let rules = h.rules(CARGO);
        let mut c = Fake::default();
        let mut s = Streamed::new(h.work.path());
        h.stream(&mut s, &rules, &mut c, &["target/debug/app"]);
        if interrupted {
            s = Streamed::new(h.work.path());
            // A power loss tore the last line.
            let mut f = fs::File::options()
                .append(true)
                .open(streamed_path(h.work.path()))
                .unwrap();
            f.write_all(b"F 493 3").unwrap();
        }
        let known = known(&RealDisk, h.work.path());
        assert_eq!(known.unwrap().len(), 1);
        fs::remove_file(h.path("target/debug/app")).unwrap();
        let n = h.end(&s, &rules, &mut c);
        assert_eq!(n.removed, 1, "interrupted={interrupted}");
        assert_eq!(c.file("target/debug/app"), None);
    }
}

/// A file kept by a glob goes before the copy-back, which then finds its directory empty; one in
/// an output directory, one still there and one changed here wait for the pull.
#[test]
fn a_kept_file_the_build_removed_goes_before_the_copy_back() {
    let h = Host::new(&["target"]);
    let config = acola_tools::Config::parse(r#"pull_files = ["**/*.o", "target/*"]"#).unwrap();
    let rules = (PullRules::new(&h.dirs, &config.pull_files.pulls).unwrap())
        .with_globs(&["**/*.o".to_string()])
        .unwrap();
    let files = ["gen/a.o", "gen/b.o", "gen/c.o", "target/d"];
    for f in files {
        h.write(f, "x", 0o644);
    }
    let mut c = Fake::default();
    let mut s = Streamed::new(h.work.path());
    h.stream(&mut s, &rules, &mut c, &files);
    assert!(files.iter().all(|f| c.file(f).is_some()));
    for f in ["gen/a.o", "gen/c.o", "target/d"] {
        fs::remove_file(h.path(f)).unwrap();
    }
    let mine = Obj::File {
        mode: 0o644,
        mtime: 1,
        data: b"mine".to_vec(),
    };
    c.objs.insert(b"gen/c.o".to_vec(), mine);
    c.take_log();
    s.remove_gone(&rules, &mut c, &|| false);
    assert_eq!(c.take_log(), ["rm gen/a.o"]);
    let n = pull_until(&s, &rules, &[], &mut c, &mut |_| {}, &|| false);
    assert_eq!((n.removed, n.left), (2, 1));
    assert_eq!(c.file("gen/c.o"), Some(&b"mine"[..]));
}

/// Puts a symlink to `to` where the directory `dir` is, which moves there.
fn swap_for_symlink(h: &Host, dir: &str, to: &str) {
    fs::rename(h.path(dir), h.path(to)).unwrap();
    let name = Path::new(to).file_name().unwrap();
    std::os::unix::fs::symlink(name, h.path(dir)).unwrap();
}

/// A symlink takes a directory's place before or after a file in it was streamed: nothing goes
/// through it, and the client ends up with what the host has.
#[test]
fn nothing_goes_through_a_symlink_in_a_directorys_place() {
    for before in [true, false] {
        let h = Host::new(&["out"]);
        h.write("out/a/d/f", "f", 0o644);
        let rules = h.rules(r#"pull_files = ["out"]"#);
        let mut c = Fake::default();
        let mut s = Streamed::new(h.work.path());
        if before {
            swap_for_symlink(&h, "out/a/d", "out/a/e");
        }
        let o = h.stream(&mut s, &rules, &mut c, &["out/a/d/f"]);
        let sent = if before { Offer::Left } else { Offer::Sent };
        assert_eq!(o, [sent], "before={before}");
        assert_eq!(c.file("out/a/d/f").is_none(), before);
        if !before {
            swap_for_symlink(&h, "out/a/d", "out/a/e");
        }
        let n = h.end(&s, &rules, &mut c);
        assert!(n.complete(), "before={before}: {n:?}");
        assert_eq!(c.file("out/a/d/f"), None, "before={before}");
        assert_eq!(c.objs[&b"out/a/d"[..]], Obj::Link(b"e".to_vec()));
        assert_eq!(c.file("out/a/e/f"), Some(&b"f"[..]));
        let n = h.end(&Streamed::new(h.work.path()), &rules, &mut c);
        assert_eq!((n.sent, n.unchanged, n.removed), (0, 2, 0));
    }
}

/// Nor through one in the place of the output directory itself, which is said; what was pulled
/// before stays.
#[test]
fn an_output_directory_that_became_a_symlink_is_not_pulled() {
    for (dir, glob) in [("out", false), ("a/out", false), ("out", true)] {
        let h = Host::new(&[dir]);
        let f = format!("{dir}/f");
        h.write(&f, "f", 0o644);
        let mut rules = h.rules(&format!(r#"pull_files = ["{dir}"]"#));
        if glob {
            rules = rules.with_globs(&["**/*.o".into()]).unwrap();
        }
        let mut c = Fake::default();
        h.pull(&rules, &mut c);
        let top = dir.split('/').next().unwrap();
        swap_for_symlink(&h, top, "other");
        for _ in 0..2 {
            let (n, w) = h.pull(&rules, &mut c);
            assert_eq!((n.sent, n.removed, n.failed), (0, 0, 1), "{dir} {w:?}");
            assert!(w[0].contains("a symlink on the host"), "{w:?}");
            assert_eq!(c.file(&f), Some(&b"f"[..]));
        }
        let (n, _) = h.pull(&rules, &mut Fake::default());
        assert_eq!(n.sent, 0);
    }
}

/// A symlink or a file pulled before, where the build has a directory now.
#[test]
fn a_directory_replaces_a_pulled_symlink_or_file() {
    for file in [false, true] {
        let h = Host::new(&["out"]);
        h.write("out/e/f", "f", 0o644);
        match file {
            true => h.write("out/d", "d", 0o644),
            false => std::os::unix::fs::symlink("e", h.path("out/d")).unwrap(),
        }
        let rules = h.rules(r#"pull_files = ["out"]"#);
        let mut c = Fake::default();
        h.pull(&rules, &mut c);
        fs::remove_file(h.path("out/d")).unwrap();
        h.write("out/d/s/f", "new", 0o644);
        let n = h.end(&Streamed::new(h.work.path()), &rules, &mut c);
        assert_eq!((n.sent, n.removed, n.failed), (1, 1, 0), "file={file}");
        assert_eq!(c.file("out/d/s/f"), Some(&b"new"[..]));
    }
}

/// The same outside output directories, for what a file glob keeps.
#[test]
fn a_symlink_replaces_a_directory_a_glob_keeps() {
    let h = Host::new(&["out"]);
    h.write("src/gen/s/f", "f", 0o644);
    let rules = h.rules(r#"pull_files = ["**/gen", "**/made"]"#);
    let globs = ["**/gen".into(), "**/made".into()];
    let rules = rules.with_globs(&globs).unwrap();
    let mut c = Fake::default();
    assert_eq!(h.pull(&rules, &mut c).0.sent, 1);
    swap_for_symlink(&h, "src/gen", "src/made");
    let (n, w) = h.pull(&rules, &mut c);
    assert!(n.complete(), "{w:?}");
    assert_eq!(c.objs[&b"src/gen"[..]], Obj::Link(b"made".to_vec()));
    assert_eq!(c.file("src/made/s/f"), Some(&b"f"[..]));
}

/// The user removed files, and not all of their directories: these do not hold the symlink up,
/// nor does one a file changed here kept until now.
#[test]
fn a_symlink_replaces_an_emptied_directory() {
    for case in ["file", "directory", "directories", "changed"] {
        let h = Host::new(&["out"]);
        h.write("out/d/s/t/f", "f", 0o644);
        let rules = h.rules(r#"pull_files = ["out"]"#);
        let mut c = Fake::default();
        h.pull(&rules, &mut c);
        swap_for_symlink(&h, "out/d", "out/e");
        if case == "changed" {
            let Some(Obj::File { mtime, .. }) = c.objs.get_mut(&b"out/d/s/t/f"[..]) else {
                panic!()
            };
            *mtime = 1;
            assert_eq!(h.pull(&rules, &mut c).0.failed, 1);
        }
        c.objs.remove(&b"out/d/s/t/f"[..]);
        if case.starts_with("director") {
            c.objs.remove(&b"out/d/s/t"[..]);
        }
        if case == "directories" {
            c.objs.remove(&b"out/d/s"[..]);
        }
        let n = h.end(&Streamed::new(h.work.path()), &rules, &mut c);
        assert!(n.complete(), "{case}: {n:?}");
        assert_eq!(c.objs[&b"out/d"[..]], Obj::Link(b"e".to_vec()), "{case}");
    }
}

/// The user removed a pulled symlink, and a file streamed made the build's directory there:
/// nothing is left over.
#[test]
fn a_directory_streamed_where_a_symlink_was_is_no_local_change() {
    let h = Host::new(&["out"]);
    h.write("out/e/f", "f", 0o644);
    std::os::unix::fs::symlink("e", h.path("out/d")).unwrap();
    let rules = h.rules(r#"pull_files = ["out"]"#);
    let mut c = Fake::default();
    h.pull(&rules, &mut c);
    c.objs.remove(&b"out/d"[..]);
    fs::remove_file(h.path("out/d")).unwrap();
    h.write("out/d/f", "new", 0o644);
    let mut s = Streamed::new(h.work.path());
    let o = h.stream(&mut s, &rules, &mut c, &["out/d/f"]);
    assert_eq!(o, [Offer::Sent]);
    let n = h.end(&s, &rules, &mut c);
    assert_eq!((n.sent, n.left, n.failed), (1, 0, 0));
}

/// A file written again after it was streamed: sent again even at the same size and mtime, and
/// beside the local file when the client did not take the first.
#[test]
fn a_streamed_file_written_again_goes_again() {
    for refused in [false, true] {
        let h = Host::new(&["target"]);
        let app = "target/debug/app";
        h.write(app, "one", 0o755);
        let rules = h.rules(CARGO);
        let mut c = Fake::default();
        let mut s = Streamed::new(h.work.path());
        h.stream(&mut s, &rules, &mut c, &[app]);
        let mtime = fs::metadata(h.path(app)).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.write(app, "two", 0o755);
        fs::File::options()
            .write(true)
            .open(h.path(app))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        if refused {
            c.answers.insert(app.into(), None);
            let o = h.stream(&mut s, &rules, &mut c, &[app]);
            assert_eq!(o, [Offer::Again]);
            c.answers.insert(app.into(), Some(false));
            let o = h.stream(&mut s, &rules, &mut c, &[app]);
            assert_eq!(o, [Offer::Left]);
        }
        let mut said = Vec::new();
        let n = pull_until(&s, &rules, &[], &mut c, &mut |w| said.push(w), &|| false);
        assert_eq!((n.sent, n.aside), (1, refused as u64), "{n:?}");
        assert_eq!(said.len(), refused as usize, "{said:?}");
        let (here, beside) = match refused {
            true => ("one", 1),
            false => ("two", 0),
        };
        assert_eq!(c.file(app), Some(here.as_bytes()));
        let asides = c.objs.iter().filter(|(k, o)| {
            k.starts_with(b"target/debug/app.")
                && matches!(o, Obj::File { data, .. } if data == b"two")
        });
        assert_eq!(asides.count(), beside);
    }
}

/// A version logged may not have reached the client: the one it has is acola's too, for the
/// removal and for the overlay's check of kept files.
#[test]
fn an_earlier_version_on_the_client_is_known() {
    for first_streamed in [false, true] {
        let h = Host::new(&["target"]);
        let app = "target/debug/app";
        h.write(app, "one", 0o755);
        let rules = h.rules(CARGO);
        let mut c = Fake::default();
        if first_streamed {
            let mut s = Streamed::new(h.work.path());
            h.stream(&mut s, &rules, &mut c, &[app]);
        } else {
            h.end(&Streamed::new(h.work.path()), &rules, &mut c);
        }
        let Some(Attr { size, mtime, .. }) = c.stat(app.as_bytes()).unwrap() else {
            panic!("not here");
        };
        // Logged, but never sent.
        let e = Entry::File {
            mode: 0o755,
            size: 5,
            mtime: 7,
        };
        let mut line = Vec::new();
        write_line(&mut line, app.as_bytes(), &e).unwrap();
        let log = streamed_path(h.work.path());
        RealDisk.append(&log, &line).unwrap();
        let known = known(&RealDisk, h.work.path()).unwrap();
        assert!(pulled_as(&known, app.as_bytes(), size, mtime));
        assert!(pulled_as(&known, app.as_bytes(), 5, 7));

        fs::remove_file(h.path(app)).unwrap();
        let n = h.end(&Streamed::new(h.work.path()), &rules, &mut c);
        assert_eq!((n.removed, n.left), (1, 0), "{first_streamed}");
        assert_eq!(c.file(app), None);
    }
}

/// Another plain build of the tree streams while this one's pull runs: its record stays.
#[test]
fn a_log_another_session_added_to_stays() {
    let h = Host::new(&["target"]);
    h.write("target/debug/app", "one", 0o755);
    let rules = h.rules(CARGO);
    let mut c = Fake::default();
    let mut s = Streamed::new(h.work.path());
    h.stream(&mut s, &rules, &mut c, &["target/debug/app"]);
    let log = streamed_path(h.work.path());
    let other = || {
        RealDisk.append(&log, b"F 493 3 7 74\n").unwrap();
        false
    };
    pull_until(&s, &rules, &[], &mut c, &mut |w| panic!("{w}"), &other);
    assert!(
        known(&RealDisk, h.work.path())
            .unwrap()
            .contains_key(&b"t"[..])
    );
}

/// What is streamed after a power loss tore the log's last line is known all the same.
#[test]
fn a_torn_line_hides_no_later_one() {
    let h = Host::new(&["target"]);
    h.write("target/debug/app", "elf", 0o755);
    let rules = h.rules(CARGO);
    let log = streamed_path(h.work.path());
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, b"F 493 3").unwrap();
    let mut s = Streamed::new(h.work.path());
    let mut c = Fake::default();
    h.stream(&mut s, &rules, &mut c, &["target/debug/app"]);
    let known = known(&RealDisk, h.work.path()).unwrap();
    assert!(known.contains_key(&b"target/debug/app"[..]));
}

/// A whiteout of the agent's union is a removed file, not an empty one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_whiteout_is_not_pulled() {
    use std::os::fd::AsFd;
    let h = Host::new(&["target"]);
    h.write("target/gone", "", 0o644);
    h.write("target/empty", "", 0o644);
    let f = fs::File::open(h.path("target/gone")).unwrap();
    crate::xattr::set(f.as_fd(), crate::xattr::WHITEOUT, b"y").unwrap();
    let rules = h.rules(r#"pull_files = ["target/gone", "target/empty"]"#);
    let mut c = Fake::default();
    let mut s = Streamed::new(h.work.path());
    let o = h.stream(&mut s, &rules, &mut c, &["target/gone", "target/empty"]);
    assert_eq!(o, [Offer::Left, Offer::Sent]);
    h.end(&s, &rules, &mut c);
    assert_eq!(c.take_log(), ["put target/empty"]);
}
