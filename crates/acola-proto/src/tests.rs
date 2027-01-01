//! Property tests over every message of the table (task 2.1).

use std::collections::BTreeSet;

use arbitrary::{Arbitrary, Unstructured};

use crate::fuzz::{Rng, check_round_trip};
use crate::*;

const CASES: usize = 4000;

/// A macro, not a generic fn: each case's message borrows from that case's input.
macro_rules! round_trips {
    ($msg:ident, $seed:expr) => {{
        let mut rng = Rng($seed);
        let mut seen = BTreeSet::new();
        let mut buf = Vec::new();
        for case in 0..CASES {
            let n = 1 + rng.below(2048);
            let input = rng.bytes(n);
            let Ok(m) = $msg::arbitrary(&mut Unstructured::new(&input)) else {
                continue;
            };
            seen.insert(m.name());
            check_round_trip(&m, &mut buf);
            let body = &buf[header_len(m.body_len())..];

            // A newer peer's tagged fields, unknown here, are skipped.
            let mut longer = body.to_vec();
            let tag = 1000 + case as u64;
            wire::put_tagged(&mut longer, tag, &rng.bytes(case % 17).as_slice());
            wire::put_tagged(&mut longer, tag + 1, &u64::MAX);
            assert_eq!($msg::decode(m.ty(), &longer), Ok(m.clone()), "case {case}");

            // Every cut inside a field is an error, not a panic. A cut before a tagged field
            // leaves a shorter valid body, which encodes to the bytes kept.
            let step = (body.len() / 64).max(1);
            for cut in (0..body.len()).step_by(step) {
                if let Ok(short) = $msg::decode(m.ty(), &body[..cut]) {
                    let mut again = Vec::new();
                    short.encode_body(&mut again);
                    assert_eq!(again, &body[..cut], "{} cut {cut}", m.name());
                }
            }

            // A compressed frame is refused until the link decompresses it.
            let z = Frame {
                ty: m.ty(),
                flags: flags::ZSTD,
                body,
            };
            assert_eq!($msg::decode_frame(z), Err(Error::Compressed(flags::ZSTD)));
        }
        let all: BTreeSet<_> = $msg::MESSAGES.iter().map(|i| i.name).collect();
        assert_eq!(seen, all, "every message was generated");
    }};
}

#[test]
fn local_messages_round_trip() {
    round_trips!(LocalMsg, 0x9e37_79b9_7f4a_7c15);
}

#[test]
fn remote_messages_round_trip() {
    round_trips!(RemoteMsg, 0xc2b2_ae3d_27d4_eb4f);
}

#[test]
fn codes_names_and_directions() {
    for (table, local) in [(LocalMsg::MESSAGES, true), (RemoteMsg::MESSAGES, false)] {
        let codes: BTreeSet<_> = table.iter().map(|m| m.code).collect();
        let names: BTreeSet<_> = table.iter().map(|m| m.name).collect();
        assert_eq!(codes.len(), table.len());
        assert_eq!(names.len(), table.len());
        for c in table.iter().flat_map(|m| m.classes) {
            assert_eq!(c.is_local_to_remote(), local);
        }
    }
}

#[test]
fn hello_tag_1_is_kept_for_more_capabilities() {
    for m in [&LocalMsg::MESSAGES[0], &RemoteMsg::MESSAGES[0]] {
        assert_eq!(m.name, "HELLO");
        assert!((m.fields)().iter().all(|f| f.tag != Some(1)));
    }
}

/// A message's code by name, so the tests follow the table.
fn code(table: &[docs::MessageInfo], name: &str) -> u8 {
    table.iter().find(|m| m.name == name).unwrap().code
}

#[test]
fn design_messages_present() {
    // design.md "Messages", both tables, and delta-copy-back's.
    let local = "HELLO RUN SIGNAL CONNECT AUTH CACHE_DELTA DIR ENTRY ATTR DATA PLAN INVAL VALID \
                 APPLIED ERR ACK PING PONG BYE SIGNATURE DELTA_END GIT CRED DELETED_TREES";
    let remote = "HELLO AUTH IO GETDIR LOOKUP GETATTR READ PROMOTE VALIDATE TOUCH HAVE DECLINE \
                  CREATE MKDIR SYMLINK LINK UNLINK RMDIR RENAME SETATTR CLOSE_WRITE WDATA EXIT \
                  PLAIN ACK PING PONG BYE DELTA CRED_NEEDED COMMIT";
    for (names, table) in [(local, LocalMsg::MESSAGES), (remote, RemoteMsg::MESSAGES)] {
        let have: BTreeSet<_> = table.iter().map(|m| m.name).collect();
        let want: BTreeSet<_> = names.split_whitespace().collect();
        assert_eq!(have, want);
    }
}

#[test]
fn push_and_reply_classes() {
    let data = |req| {
        LocalMsg::Data(Data {
            req,
            node: NodeRef(1),
            version: 2,
            offset: 0,
            eof: true,
            raw: false,
            bytes: b"x",
        })
    };
    assert_eq!(data(Some(1)).priority(), Class::C2);
    assert_eq!(data(None).priority(), Class::C4);
    let dir = |req| {
        LocalMsg::Dir(Dir {
            req,
            dir: NodeRef(1),
            version: 2,
            page: 0,
            last: true,
            entries: vec![],
        })
    };
    assert_eq!(dir(Some(1)).priority(), Class::C1);
    assert_eq!(dir(None).priority(), Class::C3);
    assert_eq!(
        RemoteMsg::Touch(Touch { items: vec![] }).priority(),
        Class::U2
    );
}

#[test]
fn malformed_bodies_are_errors() {
    assert_eq!(
        LocalMsg::decode(0xee, &[]),
        Err(Error::UnknownType {
            direction: "local → remote",
            ty: 0xee
        })
    );
    // SIGNAL with an undefined signal number.
    assert_eq!(
        LocalMsg::decode(code(LocalMsg::MESSAGES, "SIGNAL"), &[3]),
        Err(Error::InvalidValue {
            what: "SigNum",
            value: 3
        })
    );
    // An option tag of 2 in GETDIR's `cached`.
    assert_eq!(
        RemoteMsg::decode(code(RemoteMsg::MESSAGES, "GETDIR"), &[1, 1, 2]),
        Err(Error::InvalidValue {
            what: "option tag",
            value: 2
        })
    );
    // DIR with an entry count far above the bytes left.
    assert_eq!(
        LocalMsg::decode(
            code(LocalMsg::MESSAGES, "DIR"),
            &[0, 1, 1, 0, 1, 0xff, 0x7f]
        ),
        Err(Error::Truncated)
    );
}

#[test]
fn names_borrow_from_the_buffer() {
    let mut buf = Vec::new();
    RemoteMsg::Lookup(Lookup {
        req: 1,
        dir: NodeRef(2),
        name: b"stdio.h",
    })
    .encode_frame(&mut buf)
    .unwrap();
    let (f, _) = Frame::split(&buf).unwrap().unwrap();
    let RemoteMsg::Lookup(l) = RemoteMsg::decode_frame(f).unwrap() else {
        panic!()
    };
    let range = buf.as_ptr_range();
    assert!(range.contains(&l.name.as_ptr()));
}

#[test]
fn fuzz_body_on_random_streams() {
    let mut rng = Rng(7);
    for _ in 0..20_000 {
        let n = rng.below(256);
        let input = rng.bytes(n);
        fuzz::decode_stream(&input);
    }
}

#[test]
fn run_carries_the_umask_when_set() {
    let run = |umask| {
        LocalMsg::Run(Run {
            argv: vec![b"make"],
            cwd: NodeRef(1),
            env: vec![],
            umask,
            log_waits: None,
            git_index: None,
            same_path: None,
            same_path_explicit: None,
            host_overlay: None,
            overlay_explicit: None,
            outputs: None,
            pull_files: None,
            overlay: None,
            output_globs: None,
        })
    };
    let body = |m: &LocalMsg| {
        let mut b = Vec::new();
        m.encode_body(&mut b);
        b
    };
    let (old, new) = (run(None), run(Some(0o022)));
    // Without it, RUN is protocol 1's body; with it, tag 1 follows.
    assert_eq!(body(&old), [1, 4, b'm', b'a', b'k', b'e', 1, 0]);
    assert_eq!(body(&new), [&body(&old)[..], &[1, 1, 0o022]].concat());
    for m in [old, new] {
        assert_eq!(LocalMsg::decode(m.ty(), &body(&m)), Ok(m));
    }
}

#[test]
fn run_carries_the_client_path_and_an_older_agent_skips_it() {
    let m = LocalMsg::Run(Run {
        argv: vec![b"make"],
        cwd: NodeRef(1),
        env: vec![],
        umask: None,
        log_waits: None,
        git_index: None,
        same_path: Some(b"/Users/a/proj"),
        same_path_explicit: Some(true),
        host_overlay: Some(true),
        overlay_explicit: Some(true),
        overlay: None,
        outputs: None,
        output_globs: None,
        pull_files: None,
    });
    let mut b = Vec::new();
    m.encode_body(&mut b);
    assert_eq!(LocalMsg::decode(m.ty(), &b), Ok(m));
    // Protocol 1's body, then tags 8 and 9: a decoder that knows neither skips both.
    assert_eq!(&b[..8], [1, 4, b'm', b'a', b'k', b'e', 1, 0]);
    assert_eq!(b[8], 8);
}

#[test]
fn run_carries_the_pull_rules() {
    let m = LocalMsg::Run(Run {
        argv: vec![b"make"],
        cwd: NodeRef(1),
        env: vec![],
        umask: None,
        log_waits: None,
        git_index: None,
        same_path: None,
        same_path_explicit: None,
        host_overlay: None,
        overlay_explicit: None,
        overlay: None,
        outputs: Some(vec![b"target", b"bin"]),
        output_globs: None,
        pull_files: Some(vec![
            PullFile {
                pattern: b"target/*/*",
                kind: PullKind::Executable,
            },
            PullFile {
                pattern: b"!target/*/deps",
                kind: PullKind::Any,
            },
        ]),
    });
    let mut b = Vec::new();
    m.encode_body(&mut b);
    assert_eq!(LocalMsg::decode(m.ty(), &b), Ok(m));
}

#[test]
fn run_carries_the_overlay_fields_after_protocol_1s_body() {
    let run = |overlay, outputs: Option<Vec<&'static [u8]>>, output_globs| {
        LocalMsg::Run(Run {
            argv: vec![b"make"],
            cwd: NodeRef(1),
            env: vec![],
            umask: None,
            log_waits: None,
            git_index: None,
            overlay,
            outputs,
            output_globs,
            pull_files: None,
            same_path: None,
            same_path_explicit: None,
            host_overlay: None,
            overlay_explicit: None,
        })
    };
    let body = |m: &LocalMsg| {
        let mut b = Vec::new();
        m.encode_body(&mut b);
        b
    };
    let old = run(None, None, None);
    let new = run(Some(true), Some(vec![b"target"]), Some(vec![b"**/*.o"]));
    // An older agent reads protocol 1's body and skips tags 3 to 5 (overlay-mode V13).
    assert!(body(&new).starts_with(&body(&old)));
    assert_eq!(LocalMsg::decode(new.ty(), &body(&new)), Ok(new.clone()));
    // An older client sends no overlay field: the agent keeps no host state for the mode.
    let old_body = body(&old);
    let LocalMsg::Run(r) = LocalMsg::decode(old.ty(), &old_body).unwrap() else {
        unreachable!()
    };
    assert_eq!(r.overlay, None);
}

/// The git messages are optional: an agent or a client from before them is accepted, and it
/// lists none of them, so they go only to a peer that agreed on GIT (git-source G6).
#[test]
fn git_messages_are_optional_both_ways() {
    let head = HelloHead {
        version: 1,
        min_version: 1,
        release: b"26.12.6",
        capabilities: hello::OFFER & !hello::caps::GIT,
    };
    let old_agent = hello::check_peer::<LocalMsg>(&head, Some(hello::PROTOCOL_1_LOCAL.0)).unwrap();
    let old_client =
        hello::check_peer::<RemoteMsg>(&head, Some(hello::PROTOCOL_1_REMOTE.0)).unwrap();
    for (codes, table, names) in [
        (old_agent, LocalMsg::MESSAGES, ["GIT", "CRED"]),
        (old_client, RemoteMsg::MESSAGES, ["CRED_NEEDED", "COMMIT"]),
    ] {
        for n in names {
            assert!(!codes.has(code(table, n)), "{n}");
        }
    }
    let agreed = hello::negotiate(&HelloHead::ours(hello::OFFER), &head).unwrap();
    assert!(!agreed.has(hello::caps::GIT));
    // An agent that knows GIT decodes it.
    let git = LocalMsg::Git(GitSource {
        url: b"https://example.com/r",
        rev: b"main",
    });
    let mut body = Vec::new();
    git.encode_body(&mut body);
    assert_eq!(LocalMsg::decode(git.ty(), &body), Ok(git));
}

#[test]
fn a_cred_never_prints_its_secret() {
    let m = LocalMsg::Cred(Cred {
        server: b"example.com",
        login: Some(Login {
            user: b"u",
            secret: SecretBytes(b"tok-MARKER-123"),
        }),
    });
    let shown = format!("{m:?}");
    assert!(!shown.contains("MARKER"), "{shown}");
    assert!(shown.contains("SecretBytes(<14 bytes>)"), "{shown}");
}
