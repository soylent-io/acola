//! `docs/protocol.md`, generated from the message table (task 2.4).

use std::fmt::Write;

use crate::hello::{self, CAPABILITIES, CPU_FEATURES};
use crate::messages::{ENUMS, LocalMsg, RECORDS, RemoteMsg};
use crate::{Class, MAX_FRAME, Message, flags};

pub struct EnumInfo {
    pub name: &'static str,
    pub doc: &'static str,
    pub values: &'static [(u8, &'static str, &'static str)],
}

pub struct RecordInfo {
    pub name: &'static str,
    pub doc: &'static str,
    pub fields: fn() -> Vec<FieldInfo>,
}

pub struct FieldInfo {
    /// The tag of a tagged field; none for a fixed field.
    pub tag: Option<u64>,
    pub name: &'static str,
    pub ty: String,
    pub doc: &'static str,
}

/// One row of a direction's message table.
pub struct MessageInfo {
    pub code: u8,
    pub name: &'static str,
    /// The body record's name.
    pub body: &'static str,
    pub body_doc: &'static str,
    pub fields: fn() -> Vec<FieldInfo>,
    pub classes: &'static [Class],
    /// Every peer must decode it (D5); an optional one goes only to a peer that lists it.
    pub required: bool,
    pub doc: &'static str,
}

impl MessageInfo {
    pub fn class_names(&self) -> String {
        let names: Vec<_> = self.classes.iter().map(|c| c.name()).collect();
        names.join(" or ")
    }
}

pub(crate) fn type_link(name: &str) -> String {
    format!("[`{name}`](#{})", name.to_lowercase())
}

/// Collapses a doc comment's lines into one paragraph.
fn text(doc: &str) -> String {
    doc.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Writes a doc comment as a paragraph, if there is one.
fn para(out: &mut String, doc: &str) {
    let t = text(doc);
    if !t.is_empty() {
        let _ = writeln!(out, "{t}\n");
    }
}

pub(crate) fn field_table(out: &mut String, fields: fn() -> Vec<FieldInfo>) {
    let (fixed, tagged): (Vec<_>, Vec<_>) = fields().into_iter().partition(|f| f.tag.is_none());
    if fixed.is_empty() {
        out.push_str(if tagged.is_empty() {
            "Empty body.\n\n"
        } else {
            "No fixed fields.\n\n"
        });
    } else {
        out.push_str("| Field | Encoding | Notes |\n|---|---|---|\n");
        for f in fixed {
            let _ = writeln!(out, "| `{}` | {} | {} |", f.name, f.ty, text(f.doc));
        }
        out.push('\n');
    }
    if !tagged.is_empty() {
        out.push_str("Tagged fields:\n\n| Tag | Field | Encoding | Notes |\n|---|---|---|---|\n");
        for f in tagged {
            let tag = f.tag.unwrap_or_default();
            let _ = writeln!(out, "| {tag} | `{}` | {} | {} |", f.name, f.ty, text(f.doc));
        }
        out.push('\n');
    }
}

macro_rules! INTRO {
    () => {
        "\
# acola wire protocol

Generated from the message table in `crates/acola-proto/src/messages.rs`; do not edit.
`cargo test -p acola-proto` fails when this file is stale, and
`ACOLA_BLESS=1 cargo test -p acola-proto` rewrites it (and fails once, to say so). The reasons behind the format are in
`openspec/changes/native-protocol/design.md` (D5 framing and compatibility, D7 priority classes).

## Frames

Each lane and direction is a stream of frames:

```text
len varint | type u8 | flags u8 | body
```

- `len` counts the type, flags and body bytes, so it is at least 2. A `len` above
  {max_frame} bytes ({max_mib} MiB) is an error as soon as it is read.
- `type` is the message code from the tables below; codes are per direction. An unknown code
  is an error, so a new code is sent only when the peer has agreed to it (see Compatibility).
- `flags` bits: `{zstd:#04x}` the body is a flush of the lane's zstd stream, `{fast:#04x}` the body is
  compressed with the fast codec (D6). At most one of them; other bits are reserved and must be
  zero until the peer has agreed to a new one. Messages are decoded from uncompressed bodies
  only: the link decompresses first, and a decompressed body above {max_frame} bytes is an error
  too.
- `body` is the message's fixed fields, in table order, with no tags or padding, then its
  tagged fields, if any, to the end of the body.

## Field encodings

- Unsigned integers are LEB128 varints (at most 10 bytes); a value too large for its field is an
  error.
- Signed integers are zigzag-encoded, then LEB128.
- `bool` is one byte, 0 or 1. Enums are one byte; values not listed are errors.
- Tokens, keys, nonces and hashes are fixed byte arrays with no length.
- Bytes and names are a varint length, then the bytes. Names are raw file-name bytes, not
  UTF-8. Decoders borrow them from the receive buffer.
- An optional value is one byte 0 (absent), or 1 followed by the value.
- A list is a varint count, then each element. A count above the bytes left is an error.
- A tagged field is `tag varint | len varint | value`. Tags start at 1 and rise strictly within a
  body. A known field's value is encoded as its type says and fills `len` exactly; a field whose
  tag the decoder does not know is skipped.
- NodeRef is a varint: the local file id, or a remote id with the top bit set (D3).
- Times are nanoseconds since the Unix epoch. Errno values are Linux's numbers.

Malformed input gives an error, never a panic; the decoder is fuzzed (`tests/fuzz/`).

## Compatibility

A release works with every peer release within the support window, older or newer, in both
directions: an older client with a newer agent, and a newer client with an older agent (D5). The
format changes only in these ways:

- Fixed fields never change: not in messages, not in records, not in `HelloHead`. A message's
  layout is fixed by its code.
- A message gains fields only as tagged fields, for data that is optional or rarely sent, whose
  few bytes do not matter when it is. An older peer skips them, so a field that is unsafe to
  ignore is sent only under a capability both HELLOs offered. HELLO's tagged fields go out
  before anything is agreed, so they must be safe to ignore. A newer peer reads a tagged field
  that is absent as its old default.
- Data that most messages of a hot path would carry, or a changed layout or meaning, is a new
  message with its own code and fixed fields, named with a version suffix (`DIR_V2`). It is sent
  only to a peer that decodes it; to other peers the newer side keeps sending the old message,
  which retires only once no release in the support window needs it.
- Both HELLOs list the message codes their sender decodes (`decodes`, tag 2); a peer that sends
  no list decodes protocol 1's codes. Each message is required or optional (the tables'
  Required column). At HELLO each side checks that the peer's list holds every required message
  it sends, and ends the session naming the missing ones and the peer's release otherwise. A
  message some release in the support window lacks is optional (a test checks it). A side
  never sends a code the peer's list lacks (before the peer's HELLO, protocol 1's): an optional
  message, or a `_V2`, goes only to a peer that lists it.
- Records inside other records or lists never change; a message carries new data about them in
  a tagged field, such as a list parallel to theirs.
- A new frame flag or enum value is sent only under a capability both HELLOs offered, or a
  protocol version both speak.
- A peer ignores capability bits it does not know. Once the 64 bits run out, tag 1 of both
  HELLOs carries the next ones.
- The agent's command line (`acola-agent session [--read-only]`) is part of the same contract
  and never changes; new session options go in the client's HELLO.

"
    };
}

/// The whole of `protocol.md`.
pub fn protocol_md() -> String {
    let mut out = format!(
        INTRO!(),
        max_frame = MAX_FRAME,
        max_mib = MAX_FRAME >> 20,
        zstd = flags::ZSTD,
        fast = flags::FAST,
    );

    out.push_str("## Versions and capabilities\n\n");
    out.push_str(
        "Both HELLOs start with `HelloHead` (`version`, `min_version`, `release`, `capabilities`), \
         whose layout never changes, so `HelloHead::peek` reads it alone. Two peers are \
         compatible when each one's `version` is at least the other's `min_version`; the \
         session then speaks the lower `version` and uses the capabilities both offered, so \
         the newer side speaks the older side's protocol. Otherwise the session ends before the \
         command starts, with an error naming both releases and versions and the side to \
         update.\n\n\
         Support window: a release accepts the protocol versions of every release from the 12 \
         months before it, and at least the two versions before its own; its `min_version` \
         rises only past both.\n\n",
    );
    writeln!(
        out,
        "This build: protocol {}, accepting peers from {}.\n",
        hello::PROTOCOL_VERSION,
        hello::MIN_PEER_VERSION
    )
    .unwrap();
    out.push_str("| Capability bit | Name | Meaning |\n|---|---|---|\n");
    for (bit, name, what) in CAPABILITIES {
        let _ = writeln!(out, "| `{bit:#x}` | {name} | {what} |");
    }
    out.push_str("\n| CPU bit | Name | Meaning |\n|---|---|---|\n");
    for (bit, name, what) in CPU_FEATURES {
        let _ = writeln!(out, "| `{bit:#x}` | {name} | {what} |");
    }
    out.push('\n');

    out.push_str("## Priority classes\n\n");
    out.push_str(
        "Strictly ordered within a direction. The control classes C0 and U0 are first in, \
         first out; within the others: shortest remaining first, then oldest, round-robin across \
         files (D7). Bulk classes are paced by the bulk window and \
         may use extra lanes.\n\n| Class | Bulk | Messages | Purpose |\n|---|---|---|---|\n",
    );
    for &c in Class::ALL {
        let table = if c.is_local_to_remote() {
            LocalMsg::MESSAGES
        } else {
            RemoteMsg::MESSAGES
        };
        let names: Vec<_> = table
            .iter()
            .filter(|m| m.classes.contains(&c))
            .map(|m| m.name)
            .collect();
        let bulk = if c.is_bulk() { "yes" } else { "" };
        writeln!(
            out,
            "| {} | {bulk} | {} | {} |",
            c.name(),
            names.join(", "),
            c.description()
        )
        .unwrap();
    }
    out.push('\n');

    let mut bodies = Vec::new();
    for (title, table) in [
        (LocalMsg::DIRECTION, LocalMsg::MESSAGES),
        (RemoteMsg::DIRECTION, RemoteMsg::MESSAGES),
    ] {
        writeln!(out, "## Messages, {title}\n").unwrap();
        out.push_str("| Code | Message | Class | Body | Required |\n|---|---|---|---|---|\n");
        for m in table {
            let _ = writeln!(
                out,
                "| `{:#04x}` | {} | {} | `{}` | {} |",
                m.code,
                m.name,
                m.class_names(),
                m.body,
                if m.required { "yes" } else { "no" }
            );
        }
        out.push('\n');
        for m in table {
            bodies.push(m.body);
            let _ = writeln!(out, "### {:#04x} {}\n", m.code, m.name);
            para(&mut out, &format!("{} {}", m.body_doc, m.doc));
            let _ = writeln!(out, "Class {}, body `{}`.\n", m.class_names(), m.body);
            field_table(&mut out, m.fields);
        }
    }

    out.push_str("## Records\n\nRecords appear inside messages, encoded field by field.\n\n");
    for r in RECORDS.iter().filter(|r| !bodies.contains(&r.name)) {
        let _ = writeln!(out, "### {}\n", r.name);
        para(&mut out, r.doc);
        field_table(&mut out, r.fields);
    }

    out.push_str("## Enums\n\nOne byte each.\n\n");
    for e in ENUMS {
        let _ = writeln!(out, "### {}\n", e.name);
        para(&mut out, e.doc);
        out.push_str("| Value | Name | Notes |\n|---|---|---|\n");
        for (v, name, doc) in e.values {
            writeln!(out, "| {v} | {name} | {} |", text(doc)).unwrap();
        }
        out.push('\n');
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/protocol.md")
    }

    #[test]
    fn protocol_md_is_current() {
        let want = protocol_md();
        let have = std::fs::read_to_string(path()).unwrap_or_default();
        if std::env::var_os("ACOLA_BLESS").is_some() && have != want {
            std::fs::create_dir_all(path().parent().unwrap()).unwrap();
            std::fs::write(path(), &want).unwrap();
            panic!("rewrote docs/protocol.md; rerun without ACOLA_BLESS");
        }
        for table in [LocalMsg::MESSAGES, RemoteMsg::MESSAGES] {
            for m in table {
                let heading = format!("### {:#04x} {}\n", m.code, m.name);
                assert!(
                    have.contains(&heading),
                    "protocol.md lacks message {}",
                    m.name
                );
            }
        }
        assert!(
            have == want,
            "docs/protocol.md is stale; run ACOLA_BLESS=1 cargo test -p acola-proto"
        );
    }
}
