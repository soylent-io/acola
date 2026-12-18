use super::*;
use std::collections::BTreeMap;

/// A host's directories: `d` a directory the user cannot write, `w` one it can, `f` a file,
/// `l TARGET` a symlink.
struct Fake(BTreeMap<PathBuf, String>);

fn fake(entries: &[(&str, &str)]) -> Fake {
    let mut m: BTreeMap<PathBuf, String> = entries
        .iter()
        .map(|(p, k)| (PathBuf::from(p), k.to_string()))
        .collect();
    m.entry("/".into()).or_insert_with(|| "d".into());
    Fake(m)
}

impl Fake {
    fn get(&self, p: &Path) -> Option<&str> {
        self.0.get(p).map(String::as_str)
    }

    /// `p` with every symlink on the way followed.
    fn resolve(&self, p: &Path, depth: u32) -> Option<PathBuf> {
        let mut cur = PathBuf::from("/");
        for c in p.components().skip(1) {
            cur.push(c);
            if let Some(t) = self.get(&cur).and_then(|k| k.strip_prefix("l ")) {
                if depth > 8 {
                    return None;
                }
                cur = self.resolve(Path::new(t), depth + 1)?;
            }
        }
        Some(cur)
    }
}

impl Host for Fake {
    fn kind(&self, p: &Path) -> Kind {
        let real = p
            .parent()
            .and_then(|d| self.resolve(d, 0))
            .map(|d| d.join(p.file_name().unwrap()));
        match real.as_deref().and_then(|r| self.get(r)) {
            Some("d" | "w") => Kind::Dir,
            None => Kind::Missing,
            _ => Kind::Other,
        }
    }

    fn dir_target(&self, p: &Path) -> Option<PathBuf> {
        let t = self.resolve(p, 0)?;
        matches!(self.get(&t), Some("d" | "w")).then_some(t)
    }

    fn writable(&self, p: &Path) -> bool {
        self.get(p) == Some("w")
    }
}

fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

fn dir(host: Option<&str>, name: &str, child: Node) -> Node {
    Node::Dir {
        host: host.map(p),
        name: name.into(),
        child: Box::new(child),
    }
}

/// An Ubuntu-like host: `/home/alice` is the user's home, `/home/bob` another user's.
fn ubuntu() -> Fake {
    fake(&[
        ("/home", "d"),
        ("/home/alice", "w"),
        ("/home/alice/work", "w"),
        ("/home/bob", "d"),
        ("/usr", "d"),
        ("/bin", "l usr/bin"),
    ])
}

#[test]
fn a_macos_path_gets_a_root_view() {
    let plan = plan(&ubuntu(), Path::new("/Users/alice/work/proj")).unwrap();
    let want = dir(
        Some("/"),
        "Users",
        dir(
            None,
            "alice",
            dir(None, "work", dir(None, "proj", Node::Leaf)),
        ),
    );
    assert_eq!(plan, Plan::Root(want));
    assert!(created(&plan).is_empty());
}

#[test]
fn missing_parents_under_the_home_are_made_on_the_host() {
    let plan = plan(&ubuntu(), Path::new("/home/alice/work/x/proj")).unwrap();
    assert_eq!(
        plan,
        Plan::Direct {
            create: vec![p("/home/alice/work/x"), p("/home/alice/work/x/proj")]
        }
    );
    assert_eq!(created(&plan).len(), 2);
}

#[test]
fn an_existing_path_is_mounted_over() {
    let plan = plan(&ubuntu(), Path::new("/home/alice/work")).unwrap();
    assert_eq!(plan, Plan::Direct { create: vec![] });
}

#[test]
fn another_users_home_gets_a_view_of_home() {
    let plan = plan(&ubuntu(), Path::new("/home/carol/proj")).unwrap();
    let want = dir(
        Some("/"),
        "home",
        dir(Some("/home"), "carol", dir(None, "proj", Node::Leaf)),
    );
    assert_eq!(plan, Plan::Root(want));
    // An existing home of another user the host user cannot write: a view of it.
    let plan = plan_of("/home/bob/proj");
    let want = dir(
        Some("/"),
        "home",
        dir(
            Some("/home"),
            "bob",
            dir(Some("/home/bob"), "proj", Node::Leaf),
        ),
    );
    assert_eq!(plan, Plan::Root(want));
}

fn plan_of(s: &str) -> Plan {
    plan(&ubuntu(), Path::new(s)).unwrap()
}

#[test]
fn a_symlinked_home_keeps_the_users_home_writable() {
    // `/home -> var/home`, as on some distributions: getcwd would name `/var/home/...`, so the
    // view replaces the link with a bind of its target, where the home stays writable.
    let h = fake(&[
        ("/home", "l /var/home"),
        ("/var", "d"),
        ("/var/home", "d"),
        ("/var/home/alice", "w"),
        ("/var/home/alice/proj", "w"),
    ]);
    let bind = |create: &[&str]| {
        Plan::Root(dir(
            Some("/"),
            "home",
            Node::Bind {
                host: p("/var/home"),
                create: create.iter().map(|c| p(c)).collect(),
            },
        ))
    };
    let made = ["/var/home/alice/work", "/var/home/alice/work/proj"];
    let plan = plan(&h, Path::new("/home/alice/work/proj")).unwrap();
    assert_eq!(plan, bind(&made));
    assert_eq!(created(&plan), made.map(p));
    assert_eq!(
        super::plan(&h, Path::new("/home/alice/proj")),
        Ok(bind(&[]))
    );
    // Another user's home below the link: a view of its target.
    assert_eq!(
        super::plan(&h, Path::new("/home/carol/proj")),
        Ok(Plan::Root(dir(
            Some("/"),
            "home",
            dir(Some("/var/home"), "carol", dir(None, "proj", Node::Leaf)),
        )))
    );
}

#[test]
fn a_link_or_file_in_a_writable_directory_is_refused() {
    let h = fake(&[
        ("/home", "d"),
        ("/home/alice", "w"),
        ("/home/alice/work", "l /data/work"),
        ("/data", "d"),
        ("/data/work", "w"),
        ("/home/alice/file", "f"),
    ]);
    let e = plan(&h, Path::new("/home/alice/work/proj")).unwrap_err();
    assert!(e.contains("/home/alice/work"), "{e}");
    assert!(plan(&h, Path::new("/home/alice/file/proj")).is_err());
}

#[test]
fn a_file_in_a_directory_the_user_cannot_write_is_replaced() {
    let h = fake(&[("/srv", "d"), ("/srv/x", "f")]);
    let plan = plan(&h, Path::new("/srv/x/proj")).unwrap();
    let want = dir(
        Some("/"),
        "srv",
        dir(Some("/srv"), "x", dir(None, "proj", Node::Leaf)),
    );
    assert_eq!(plan, Plan::Root(want));
}

#[test]
fn refused_paths() {
    let home = p("/home/alice");
    let exe = p("/home/alice/.acola/bin/acola");
    let prot = [home.as_path(), exe.as_path()];
    for bad in [
        "/",
        "/home",
        "/home/alice",
        "/home/alice/.acola",
        "/usr",
        "/var",
        "/lib",
        "/proc/1",
        "/sys/x",
        "/dev/shm/x",
        "relative/x",
        "/a/../b",
        "/a/./b",
        "/a/b/",
        "/a\nb",
    ] {
        assert!(
            refused(Path::new(bad), &prot).is_some(),
            "{bad:?} not refused"
        );
    }
    for good in [
        "/Users/alice/work/proj",
        "/home/bob/proj",
        "/home/alice/work/proj",
        "/usr/src/linux",
        "/tmp/x",
        "/Volumes/Disk/proj",
    ] {
        assert_eq!(refused(Path::new(good), &prot), None, "{good:?}");
    }
    let why = refused(Path::new("/home"), &prot).unwrap();
    assert!(why.contains("would hide /home/alice"), "{why}");
}

#[test]
fn requests_round_trip() {
    for r in [
        Request {
            explicit: true,
            path: Ok(p("/Users/a b/x\u{e9}")),
        },
        Request {
            explicit: false,
            path: Err(NOT_ASKED.into()),
        },
    ] {
        assert_eq!(Request::decode(&r.encode()), Some(r));
    }
    assert_eq!(Request::decode(b"on\nmaybe\n/x"), None);
    assert_eq!(Request::decode(b"on"), None);
}

#[test]
fn records_hold_the_last_path() {
    let t = tempfile::tempdir().unwrap();
    assert_eq!(recorded(t.path()), None);
    record(t.path(), Path::new("/a")).unwrap();
    assert_eq!(recorded(t.path()), Some(p("/a")));
}

#[test]
fn off_builds_at_the_host_path_and_reports_why() {
    for explicit in [true, false] {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        let got = off(t.path(), &src, explicit, "no namespace", None).unwrap();
        assert_eq!(got, src);
        assert_eq!(outcome(t.path()).as_deref(), Some("off: no namespace"));
        assert_eq!(recorded(t.path()), Some(src));
    }
}

#[test]
fn release_removes_only_empty_unneeded_directories() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    let (a, b) = (work.join("a".repeat(32)), work.join("b".repeat(32)));
    let host = root.path().join("host");
    let made = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| host.join(n)).collect() };
    for d in [&a, &b] {
        fs::create_dir_all(d).unwrap();
    }
    fs::create_dir_all(host.join("x/y/z")).unwrap();
    fs::create_dir_all(host.join("busy/q")).unwrap();
    fs::write(host.join("busy/file"), b"").unwrap();
    fs::create_dir_all(host.join("shared/p")).unwrap();
    note_made(
        &a,
        &made(&["x", "x/y", "x/y/z", "busy", "busy/q", "shared", "shared/p"]),
    )
    .unwrap();
    // Tree b's build sees a path under `shared`.
    fs::write(b.join(RECORD), host.join("shared/p").as_os_str().as_bytes()).unwrap();
    release(&a);
    assert!(!host.join("x").exists());
    assert!(host.join("busy/file").exists());
    assert!(!host.join("busy/q").exists());
    assert!(host.join("shared/p").exists());
}

#[test]
fn every_tree_asks_for_the_client_path() {
    let asked = || Some(p("/Users/u/proj"));
    assert_eq!(Request::new(asked(), false).path, Ok(p("/Users/u/proj")));
    assert!(Request::new(None, false).path.is_err());
    let odd = PathBuf::from(OsString::from_vec(b"/Users/u/\xff".to_vec()));
    assert!(Request::new(Some(odd), true).path.is_err());
}

/// A tree built before same-path takes the client's path at its next session, and the switch
/// is reported against the host path its builds saw.
#[test]
fn a_tree_from_before_switches_to_the_client_path() {
    let w = tempfile::tempdir().unwrap();
    let src = w.path().join(crate::platform::SRC_DIR);
    // A new tree: nothing recorded until its build says where it ran.
    begin(w.path()).unwrap();
    assert_eq!(recorded(w.path()), None);
    // Host state from an agent before same-path: `src` and its request file, no record.
    fs::create_dir(&src).unwrap();
    fs::write(w.path().join(OLD_REQUEST), "off\ndefault\nx").unwrap();
    begin(w.path()).unwrap();
    assert_eq!(recorded(w.path()), Some(src.clone()));
    assert!(!w.path().join(OLD_REQUEST).exists());
    // The next session's build at the client's path records that one; begin keeps it.
    record(w.path(), Path::new("/Users/u/proj")).unwrap();
    begin(w.path()).unwrap();
    assert_eq!(recorded(w.path()), Some(p("/Users/u/proj")));
}
