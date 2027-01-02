//! The platform layer and the applier on a real Windows volume: the temporary directory's, or
//! `ACOLA_TEST_DIR`'s (for example a ReFS Dev Drive; `ACOLA_TEST_FAT` says it is FAT).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use acola_proto::{Kind, NodeRef};

use crate::apply::{Applier, Op, OpKind};
use crate::exec::Executables;
use crate::node::{Opened, Tree};
use crate::platform::{self, AsFd, RawEntry, Stat};

const R: u64 = NodeRef::REMOTE;

fn temp() -> tempfile::TempDir {
    let base = std::env::var_os("ACOLA_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    tempfile::Builder::new()
        .prefix("acola-test-")
        .tempdir_in(base)
        .unwrap()
}

fn list(dir: &Path) -> Vec<RawEntry> {
    let d = platform::open_root(dir).unwrap();
    let mount = platform::fstat(d.as_fd()).unwrap().mount;
    platform::list(d.as_fd(), mount).unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    list(dir)
        .into_iter()
        .map(|e| String::from_utf8(e.name).unwrap())
        .collect()
}

/// Makes a junction; false on a volume that has none.
fn junction(link: &Path, target: &Path) -> bool {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([link, target])
        .output()
        .unwrap();
    let ok = made.status.success();
    assert!(
        ok || std::env::var_os("ACOLA_TEST_DIR").is_some(),
        "{made:?}"
    );
    ok
}

/// What a listing and an open must agree on.
fn same(a: &Stat, b: &Stat) -> bool {
    (a.ino, a.mount, a.kind, a.size, a.mtime) == (b.ino, b.mount, b.kind, b.size, b.mtime)
}

// ---- listings and opens ----

#[test]
fn a_listing_agrees_with_the_objects() {
    let t = temp();
    for i in 0..300 {
        fs::write(t.path().join(format!("file-{i}")), "x".repeat(i)).unwrap();
    }
    fs::create_dir(t.path().join("dir")).unwrap();
    let all = list(t.path());
    assert_eq!(all.len(), 301);
    let root = platform::open_root(t.path()).unwrap();
    for e in all {
        let st = platform::stat_at(root.as_fd(), &e.name).unwrap();
        let name = String::from_utf8_lossy(&e.name);
        assert_eq!(st.kind == Kind::Dir, name == "dir");
        if st.kind == Kind::File {
            assert!(same(&st, &e.stat), "{name}: {st:?} {:?}", e.stat);
        } else {
            assert_eq!(st.ino, e.stat.ino);
        }
    }
}

#[test]
fn an_object_keeps_its_id_across_a_rename() {
    let t = temp();
    fs::write(t.path().join("a"), "1").unwrap();
    let before = list(t.path())[0].stat.ino;
    fs::rename(t.path().join("a"), t.path().join("b")).unwrap();
    assert_eq!(list(t.path())[0].stat.ino, before);
    fs::write(t.path().join("a"), "2").unwrap();
    assert_ne!(list(t.path())[0].stat.ino, before);
}

#[test]
fn a_junction_out_of_the_tree_is_not_followed() {
    let (t, outside) = (temp(), temp());
    fs::write(outside.path().join("secret"), "s").unwrap();
    if !junction(&t.path().join("j"), outside.path()) {
        eprintln!("no junctions here");
        return;
    }
    let root = platform::open_root(t.path()).unwrap();
    let mount = platform::fstat(root.as_fd()).unwrap().mount;
    for path in [&[&b"j"[..], b"secret"][..], &[b"j"]] {
        assert!(platform::open_beneath(root.as_fd(), mount, path).is_err());
    }
    let j = &list(t.path())[0];
    assert_eq!(j.stat.kind, Kind::Dir);
    assert!(j.mount_point);
    // The build sees an empty directory.
    let tree = Tree::open(t.path()).unwrap();
    let node = tree.learn_shown(tree.root(), j).unwrap();
    assert!(matches!(tree.open_dir(node), Ok(Opened::MountPoint(_))));
}

/// windows-client 2.1: as `dir /a` lists it, over many buffers of records.
#[test]
fn a_large_listing_matches_dir() {
    let t = temp();
    for i in 0..10_000 {
        fs::write(t.path().join(format!("file-{i}.txt")), "").unwrap();
    }
    fs::create_dir(t.path().join("dir")).unwrap();
    let out = Command::new("cmd")
        .args(["/c", "dir", "/a", "/b"])
        .current_dir(t.path())
        .output()
        .unwrap();
    let mut want: Vec<_> = (String::from_utf8(out.stdout).unwrap().lines())
        .map(String::from)
        .collect();
    want.sort();
    assert_eq!(want.len(), 10_001);
    assert_eq!(names(t.path()), want);
}

// ---- names and attributes ----

#[test]
fn a_name_that_is_not_unicode_is_left_out() {
    let t = temp();
    let bad = OsString::from_wide(&[u16::from(b'x'), 0xD800]);
    fs::write(t.path().join(bad), "").unwrap();
    fs::write(t.path().join("größe"), "").unwrap();
    assert_eq!(names(t.path()), ["größe"]);
}

#[test]
fn a_script_from_git_is_executable() {
    let t = temp();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(t.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    fs::write(t.path().join("gradlew"), "#!/bin/sh\n").unwrap();
    fs::write(t.path().join("plain"), "").unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["update-index", "--chmod=+x", "gradlew"]);
    let marks = Executables::new(t.path(), None);
    let mode = |name: &str| {
        let root = platform::open_root(t.path()).unwrap();
        let mut st = platform::stat_at(root.as_fd(), name.as_bytes()).unwrap();
        marks.of(b"").mark(name.as_bytes(), &mut st);
        st.mode & 0o777
    };
    assert_eq!((mode("gradlew"), mode("plain")), (0o755, 0o644));
}

#[test]
fn symlinks_are_made_and_read() {
    let t = temp();
    fs::create_dir(t.path().join("d")).unwrap();
    let root = platform::open_root(t.path()).unwrap();
    for (target, name) in [(&b"d"[..], &b"to-dir"[..]), (b"d/none", b"to-none")] {
        // Without Developer Mode a standard user may not make one.
        if let Err(e) = platform::symlink_at(target, root.as_fd(), name) {
            eprintln!("no symlinks here: {e}");
            return;
        }
        let st = platform::stat_at(root.as_fd(), name).unwrap();
        assert_eq!(st.kind, Kind::Symlink);
        assert_eq!(platform::read_link_at(root.as_fd(), name).unwrap(), target);
    }
    assert!(fs::metadata(t.path().join("to-dir")).unwrap().is_dir());
}

#[test]
fn a_symlink_to_a_directory_is_replaced() {
    let t = temp();
    for d in ["old", "new"] {
        fs::create_dir(t.path().join(d)).unwrap();
    }
    let root = platform::open_root(t.path()).unwrap();
    let root = root.as_fd();
    for (target, name) in [(&b"old"[..], &b"current"[..]), (b"new", b"next")] {
        if let Err(e) = platform::symlink_at(target, root, name) {
            eprintln!("no symlinks here: {e}");
            return;
        }
    }
    platform::rename_at(root, b"next", root, b"current", 0).unwrap();
    assert_eq!(platform::read_link_at(root, b"current").unwrap(), b"new");
    assert_eq!(names(t.path()), ["current", "new", "old"]);
}

// ---- the applier ----

fn applier(t: &tempfile::TempDir) -> (Arc<Tree>, Applier) {
    let tree = Arc::new(Tree::open(t.path()).unwrap());
    let a = Applier::new(tree.clone());
    (tree, a)
}

/// Creates `name` with `text`, as a build does: three operations.
fn output(a: &mut Applier, seq: u64, parent: NodeRef, name: &str, text: &str) {
    let object = NodeRef(R | seq);
    a.journal(Op {
        seq,
        kind: OpKind::Create {
            parent,
            name: name.into(),
            object,
            mode: 0o644,
        },
    });
    a.journal(Op {
        seq: seq + 1,
        kind: OpKind::CloseWrite {
            object,
            content: seq,
            size: text.len() as u64,
            hash: None,
            delta: false,
        },
    });
    a.journal(set_mtime(seq + 2, object));
    a.data(seq, 0, text.as_bytes());
}

fn set_mtime(seq: u64, object: NodeRef) -> Op {
    Op {
        seq,
        kind: OpKind::SetAttr {
            object,
            mode: None,
            size: None,
            atime: None,
            mtime: Some(1_700_000_000_000_000_000),
        },
    }
}

fn rename(seq: u64, dir: NodeRef, from: &str, to: &str) -> Op {
    Op {
        seq,
        kind: OpKind::Rename {
            parent: dir,
            name: from.into(),
            new_parent: dir,
            new_name: to.into(),
            flags: 0,
        },
    }
}

#[test]
fn a_reserved_name_fails_alone() {
    let t = temp();
    let (tree, mut a) = applier(&t);
    output(&mut a, 1, tree.root(), "aux.txt", "no");
    output(&mut a, 4, tree.root(), "fine.txt", "yes");
    let failed = a.finish().to_vec();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].detail.contains("aux.txt"), "{failed:?}");
    assert_eq!(names(t.path()), ["fine.txt"]);
}

#[test]
fn names_that_differ_in_case_collide() {
    let t = temp();
    let (tree, mut a) = applier(&t);
    output(&mut a, 1, tree.root(), "Out.txt", "first");
    output(&mut a, 4, tree.root(), "out.txt", "second");
    let failed = a.finish().to_vec();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(names(t.path()), ["Out.txt"]);
    assert_eq!(fs::read(t.path().join("Out.txt")).unwrap(), b"first");
}

#[test]
fn an_output_held_open_is_replaced() {
    let t = temp();
    let out = t.path().join("out");
    fs::write(&out, "old").unwrap();
    // An editor that shares everything, delete included: POSIX semantics replace its file.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(&out)
        .unwrap();
    let (tree, mut a) = applier(&t);
    // The build saw it.
    tree.learn_shown(tree.root(), &list(t.path())[0]).unwrap();
    output(&mut a, 1, tree.root(), "out.tmp", "new");
    a.journal(rename(4, tree.root(), "out.tmp", "out"));
    let failed = a.finish().to_vec();
    if std::env::var_os("ACOLA_TEST_FAT").is_some() {
        // No POSIX semantics: an error, and both files stay.
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].detail.starts_with("out: "), "{failed:?}");
        assert_eq!(fs::read(&out).unwrap(), b"old");
        assert_eq!(names(t.path()), ["out", "out.tmp"]);
        return;
    }
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(fs::read(&out).unwrap(), b"new");
    assert_eq!(names(t.path()), ["out"]);
    drop(held);
}

#[test]
fn a_file_shared_without_delete_is_waited_for() {
    let t = temp();
    fs::write(t.path().join("a"), "new").unwrap();
    fs::write(t.path().join("b"), "old").unwrap();
    // FILE_SHARE_READ only.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(t.path().join("b"))
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(held);
    });
    let root = platform::open_root(t.path()).unwrap();
    platform::rename_at(root.as_fd(), b"a", root.as_fd(), b"b", 0).unwrap();
    release.join().unwrap();
    assert_eq!(fs::read(t.path().join("b")).unwrap(), b"new");
}

#[test]
fn a_directory_is_renamed_while_a_file_in_it_is_uploaded() {
    let t = temp();
    fs::create_dir(t.path().join("d")).unwrap();
    let (tree, mut a) = applier(&t);
    let d = tree.learn_shown(tree.root(), &list(t.path())[0]).unwrap();
    a.journal(Op {
        seq: 1,
        kind: OpKind::Create {
            parent: d,
            name: b"f".to_vec(),
            object: NodeRef(R | 1),
            mode: 0o644,
        },
    });
    a.data(1, 0, b"ab");
    a.journal(rename(2, tree.root(), "d", "e"));
    a.journal(Op {
        seq: 3,
        kind: OpKind::CloseWrite {
            object: NodeRef(R | 1),
            content: 1,
            size: 3,
            hash: None,
            delta: false,
        },
    });
    a.journal(set_mtime(4, NodeRef(R | 1)));
    a.data(1, 2, b"c");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(t.path().join("e").join("f")).unwrap(), b"abc");
}
