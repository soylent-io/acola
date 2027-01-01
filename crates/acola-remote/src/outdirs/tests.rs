use super::*;
use acola_proto::Kind;
use std::os::unix::ffi::OsStrExt;

fn dirs(upper: &Path, rels: &[&str]) -> OutDirs {
    let rels: Vec<Vec<u8>> = rels.iter().map(|r| r.as_bytes().to_vec()).collect();
    OutDirs::new(upper, &rels, Arc::default()).unwrap()
}

fn root(out: &OutDirs, parent: &str, name: &str) -> Ino {
    out.root(parent.as_bytes(), name.as_bytes()).unwrap().ino
}

#[test]
fn roots_are_found_by_their_place_in_the_tree() {
    let t = tempfile::tempdir().unwrap();
    let out = dirs(t.path(), &["target", "a/b/out", "../x", "", "a/./c"]);
    assert!(out.maybe_root(b"target") && out.maybe_root(b"out"));
    assert!(valid(b"a/b") && !valid(b"a//b") && !valid(b"/a") && !valid(b"a/.."));
    assert!(!out.maybe_root(b"x") && !out.maybe_root(b"c"));
    assert!(out.root(b"", b"target").is_some());
    assert!(out.root(b"a/b", b"out").is_some());
    assert!(out.root(b"", b"out").is_none());
    assert!(t.path().join("a/b/out").is_dir());
    assert!(!t.path().join("x").exists() && !t.path().join("a/c").exists());
    let a = out.root(b"", b"target").unwrap();
    assert!(is_host(a.ino) && a.kind == Kind::Dir);
}

#[test]
fn files_live_on_the_host_disk() {
    let t = tempfile::tempdir().unwrap();
    let out = dirs(t.path(), &["target"]);
    let r = root(&out, "", "target");
    let d = out.mkdir(r, b"debug", 0o755).unwrap();
    let (f, fh) = out.create(d.ino, b"app", 0o644, 0).unwrap();
    assert!(is_host(f.ino) && is_host(fh));
    assert_eq!(out.write(f.ino, fh, 0, b"hello").unwrap(), 5);
    assert_eq!(out.write(f.ino, fh, 5, b" world").unwrap(), 6);
    out.release(fh);
    assert_eq!(
        std::fs::read(t.path().join("target/debug/app")).unwrap(),
        b"hello world"
    );
    let fh = out.open(f.ino, libc::O_RDONLY).unwrap();
    assert_eq!(out.read(f.ino, fh, 6, 100).unwrap(), b"world");
    // Handle 0: opened for the one request.
    assert_eq!(out.read(f.ino, 0, 0, 5).unwrap(), b"hello");
    out.release(fh);
    let a = out.lookup(d.ino, b"app").unwrap().unwrap();
    assert_eq!((a.ino, a.size, a.kind), (f.ino, 11, Kind::File));
    assert_eq!(out.lookup(d.ino, b"none").unwrap(), None);
    let l = out.symlink(d.ino, b"link", b"app").unwrap();
    assert_eq!(out.readlink(l.ino).unwrap(), b"app");
    let h = out.link(f.ino, r, b"hard").unwrap();
    assert_eq!(out.getattr(h.ino, None).unwrap().nlink, 2);
}

#[test]
fn renames_and_unlinks_follow_the_names() {
    let t = tempfile::tempdir().unwrap();
    let out = dirs(t.path(), &["target", "build"]);
    let (r, b) = (root(&out, "", "target"), root(&out, "", "build"));
    let d = out.mkdir(r, b"d", 0o755).unwrap();
    let (f, fh) = out.create(r, b"tmp", 0o644, 0).unwrap();
    out.write(f.ino, fh, 0, b"x").unwrap();
    out.rename(r, b"tmp", d.ino, b"final", 0).unwrap();
    assert_eq!(out.getattr(f.ino, None).unwrap().size, 1);
    assert!(t.path().join("target/d/final").is_file());
    assert_eq!(out.lookup(d.ino, b"final").unwrap().unwrap().ino, f.ino);
    // Across output directories, as across mounts.
    assert_eq!(out.rename(d.ino, b"final", b, b"f", 0), Err(libc::EXDEV));
    assert_eq!(out.link(f.ino, b, b"f").map(|_| ()), Err(libc::EXDEV));
    assert_eq!(
        out.rename(r, b"d", r, b"e", rename_flags::EXCHANGE),
        Err(libc::EINVAL)
    );
    // A replaced name no longer reaches its old node.
    let (g, gh) = out.create(r, b"g", 0o644, 0).unwrap();
    out.release(gh);
    out.rename(d.ino, b"final", r, b"g", 0).unwrap();
    assert_eq!(out.getattr(g.ino, None), Err(libc::ENOENT));
    assert_eq!(out.lookup(r, b"g").unwrap().unwrap().ino, f.ino);
    // An unlinked file stays readable through its handle.
    out.unlink(r, b"g", false).unwrap();
    assert_eq!(out.getattr(f.ino, None), Err(libc::ENOENT));
    assert_eq!(out.getattr(f.ino, Some(fh)).unwrap().size, 1);
    assert_eq!(out.read(f.ino, fh, 0, 10).unwrap(), b"x");
    out.release(fh);
    out.unlink(r, b"d", true).unwrap();
    assert!(!t.path().join("target/d").exists());
}

#[test]
fn symlinks_never_lead_out() {
    let t = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let out = dirs(t.path(), &["target"]);
    let r = root(&out, "", "target");
    let l = out
        .symlink(r, b"esc", outside.path().as_os_str().as_bytes())
        .unwrap();
    assert_eq!(l.kind, Kind::Symlink);
    assert!(out.mkdir(l.ino, b"x", 0o755).is_err());
    assert!(out.create(l.ino, b"y", 0o644, 0).is_err());
    assert!(out.lookup(l.ino, b"z").is_err());
    assert!(out.open(l.ino, libc::O_RDONLY).is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn listings_and_attributes() {
    let t = tempfile::tempdir().unwrap();
    let out = dirs(t.path(), &["target"]);
    let r = root(&out, "", "target");
    let (f, fh) = out.create(r, b"f", 0o644, 0).unwrap();
    out.write(f.ino, fh, 0, b"12345").unwrap();
    out.mkdir(r, b"sub", 0o755).unwrap();
    let dh = out.opendir(r).unwrap();
    let mut names: Vec<_> = out
        .readdir(dh)
        .unwrap()
        .iter()
        .map(|i| (i.name.to_vec(), i.attr.kind))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        names,
        [
            (b".".to_vec(), Kind::Dir),
            (b"..".to_vec(), Kind::Dir),
            (b"f".to_vec(), Kind::File),
            (b"sub".to_vec(), Kind::Dir)
        ]
    );
    out.releasedir(dh);
    assert!(out.readdir(dh).is_none());
    let set = SetAttrs {
        mode: Some(0o600),
        size: Some(2),
        atime: None,
        mtime: Some(1_000_000_000_123),
    };
    let a = out.setattr(f.ino, Some(fh), &set).unwrap();
    assert_eq!((a.mode, a.size), (0o600, 2));
    assert_eq!(a.mtime / 1000, 1_000_000_000);
    let set = SetAttrs {
        mode: Some(0o700),
        ..SetAttrs::default()
    };
    assert_eq!(out.setattr(r, None, &set).unwrap().mode, 0o700);
    out.release(fh);
    assert_eq!(out.disk_of(f.ino), Some(t.path().join("target").as_path()));
}

#[test]
fn the_feed_hears_of_files_closed_or_moved() {
    use crate::feed::Fed;
    use crate::stream::Watcher;
    let t = tempfile::tempdir().unwrap();
    let feed = Arc::new(Feed::open());
    let dirs = [b"target".to_vec(), b"a/out".to_vec()];
    let out = OutDirs::new(t.path(), &dirs, feed.clone()).unwrap();
    let mut w = Fed::new(feed, t.path().into(), t.path().into()).unwrap();
    let file = |p: &str| Event::File(p.into());
    let (r, o) = (root(&out, "", "target"), root(&out, "a", "out"));

    let (f, fh) = out.create(r, b"tmp", 0o644, 0).unwrap();
    out.write(f.ino, fh, 0, b"x").unwrap();
    assert!(w.events().is_empty() && w.open(b"target/tmp"));
    out.release(fh);
    assert_eq!(w.events(), [file("target/tmp")]);
    assert!(!w.open(b"target/tmp"));
    let fh = out.open(f.ino, libc::O_RDONLY).unwrap();
    out.release(fh);
    assert!(w.events().is_empty());

    let d = out.mkdir(r, b"d", 0o755).unwrap();
    out.rename(r, b"tmp", d.ino, b"app", 0).unwrap();
    out.link(f.ino, r, b"app").unwrap();
    out.rename(r, b"d", r, b"e", 0).unwrap();
    let want = [
        file("target/d/app"),
        file("target/app"),
        Event::Dir(b"target/e".to_vec()),
    ];
    assert_eq!(w.events(), want);

    let (g, fh) = out.create(o, b"g", 0o644, 0).unwrap();
    out.release(fh);
    let fh = out.open(g.ino, libc::O_RDWR).unwrap();
    out.unlink(o, b"g", false).unwrap();
    out.release(fh);
    assert_eq!(w.events(), [file("a/out/g")]);
}
