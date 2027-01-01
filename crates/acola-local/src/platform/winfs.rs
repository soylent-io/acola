//! What Windows' files look like to a Linux build, as pure functions tested on every platform
//! (change windows-client W2–W5): names, file ids, times, modes, listing and reparse buffers,
//! error codes and retries. `windows.rs` makes the system calls.

use std::io;
use std::time::Duration;

use acola_proto::{Kind, NAME_MAX, NodeRef};

use super::{RawEntry, Stat};

/// Win32 error codes for the errnos the crate tells apart; [`normal`] maps their variants to
/// these.
pub mod errno {
    pub const ENOENT: i32 = 2;
    pub const EACCES: i32 = 5;
    pub const EXDEV: i32 = 17;
    pub const EOPNOTSUPP: i32 = 50;
    pub const EINVAL: i32 = 87;
    pub const EEXIST: i32 = 183;
    /// ERROR_DIRECTORY.
    pub const ENOTDIR: i32 = 267;
    /// ERROR_DIRECTORY_NOT_SUPPORTED.
    pub const EISDIR: i32 = 336;
    /// ERROR_ARITHMETIC_OVERFLOW.
    pub const EOVERFLOW: i32 = 534;
    /// ERROR_FILE_INVALID.
    pub const ESTALE: i32 = 1006;
    /// ERROR_IO_DEVICE.
    pub const EIO: i32 = 1117;
    /// ERROR_RETRY.
    pub const EAGAIN: i32 = 1237;
}

const SHARING_VIOLATION: i32 = 32;
const LOCK_VIOLATION: i32 = 33;
const USER_MAPPED_FILE: i32 = 1224;

/// One code for each group of Win32 codes the crate treats alike.
pub fn normal(code: u32) -> i32 {
    match code {
        // ERROR_PATH_NOT_FOUND, ERROR_INVALID_NAME, ERROR_BAD_PATHNAME, ERROR_DELETE_PENDING.
        3 | 123 | 161 | 303 => errno::ENOENT,
        // ERROR_FILE_EXISTS.
        80 => errno::EEXIST,
        // ERROR_INVALID_FUNCTION: the file system lacks the call.
        1 => errno::EOPNOTSUPP,
        c => c as i32,
    }
}

/// A Windows name as it travels; `None` for one a Linux build cannot be shown: an unpaired
/// surrogate, or more bytes than a name may have.
pub fn name_to_wire(name: &[u16]) -> Option<Vec<u8>> {
    let s = String::from_utf16(name).ok()?;
    (s.len() <= NAME_MAX).then(|| s.into_bytes())
}

fn forbidden(c: char) -> bool {
    c < ' ' || r#"<>:"/\|?*"#.contains(c)
}

/// The UTF-16 name to look `name` up by; `None` when no Windows file can have it. This also keeps
/// `\` (a path separator) and `:` (a stream) out of every open.
pub fn name_to_find(name: &[u8]) -> Option<Vec<u16>> {
    let s = std::str::from_utf8(name).ok()?;
    (super::valid_name(name) && !s.contains(forbidden)).then(|| s.encode_utf16().collect())
}

/// Why Windows cannot hold a new file called `name`; `None` when it can.
pub fn refusal(name: &[u8]) -> Option<String> {
    let Ok(s) = std::str::from_utf8(name) else {
        return Some("Windows cannot hold this name: it is not UTF-8".into());
    };
    if let Some(c) = s.chars().find(|&c| forbidden(c)) {
        return Some(format!("Windows cannot hold a name with {c:?}"));
    }
    if s.ends_with(['.', ' ']) {
        return Some("Windows cannot hold a name that ends with a dot or a space".into());
    }
    if reserved(s) {
        return Some("Windows reserves this name for a device".into());
    }
    None
}

/// Whether `name`, with or without an extension, is a device's.
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ').to_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    // Windows takes the superscripts ¹, ² and ³ for digits here.
    port.is_some_and(|n| {
        let mut c = n.chars();
        matches!(c.next(), Some('1'..='9' | '¹' | '²' | '³')) && c.next().is_none()
    })
}

/// A symlink's target as a Linux build reads it.
pub fn target_to_wire(target: &[u16]) -> Option<Vec<u8>> {
    let s = String::from_utf16(target).ok()?;
    let s = s.strip_prefix(r"\??\").unwrap_or(&s);
    Some(s.replace('\\', "/").into_bytes())
}

/// A target from the build as Windows follows it.
pub fn target_to_windows(target: &[u8]) -> Option<String> {
    Some(std::str::from_utf8(target).ok()?.replace('/', "\\"))
}

/// 1601-01-01 to 1970-01-01 in FILETIME's 100 ns units.
const EPOCH: i64 = 116_444_736_000_000_000;

/// A FILETIME as nanoseconds since 1970.
pub fn time_to_wire(t: i64) -> i64 {
    t.saturating_sub(EPOCH).saturating_mul(100)
}

/// The two top bits of a NodeRef mark remote ids and mount points.
const ID_MASK: u64 = NodeRef::MOUNT - 1;

/// The NodeRef number for a 128-bit file id. An NTFS id has 48 bits of record number, unique
/// among live files, below a 16-bit count of its reuses: that count loses its top two bits, and
/// the birth time still tells a reused record apart. ReFS uses all 128 bits: they are hashed.
pub fn node_id(id: u128) -> u64 {
    match u64::try_from(id) {
        Ok(ntfs) => ntfs & ID_MASK,
        Err(_) => {
            let h = blake3::hash(&id.to_le_bytes());
            u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes")) & ID_MASK
        }
    }
}

pub const READONLY: u32 = 0x1;
pub const DIRECTORY: u32 = 0x10;
pub const REPARSE_POINT: u32 = 0x400;
pub const TAG_SYMLINK: u32 = 0xA000_000C;

/// What Windows says of one file, from a handle or a listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    pub attributes: u32,
    /// Of a reparse point; of any other file it says nothing.
    pub tag: u32,
    pub id: u128,
    pub size: i64,
    pub links: u32,
    pub created: i64,
    pub written: i64,
    /// 0 on a volume that does not record it.
    pub changed: i64,
}

/// The kind of a file with these attributes, and whether it shows as a mount point: any reparse
/// point but a symlink.
pub fn kind(attributes: u32, tag: u32) -> (Kind, bool) {
    match attributes {
        a if a & REPARSE_POINT != 0 && tag == TAG_SYMLINK => (Kind::Symlink, false),
        a if a & REPARSE_POINT != 0 => (Kind::Dir, true),
        a if a & DIRECTORY != 0 => (Kind::Dir, false),
        _ => (Kind::File, false),
    }
}

impl Info {
    /// The file's attributes as the build sees them (W4), and whether it is a mount point.
    pub fn stat(&self, mount: u64) -> (Stat, bool) {
        let (kind, mount_point) = kind(self.attributes, self.tag);
        let mode = match kind {
            Kind::Symlink => 0o777,
            Kind::Dir if mount_point => 0o555,
            Kind::Dir => 0o755,
            _ if self.attributes & READONLY != 0 => 0o444,
            _ => 0o644,
        };
        let changed = match self.changed {
            0 => self.written,
            t => t,
        };
        let stat = Stat {
            ino: node_id(self.id),
            mount,
            kind,
            mode,
            size: if kind == Kind::Dir {
                0
            } else {
                self.size.max(0) as u64
            },
            mtime: time_to_wire(self.written),
            ctime: time_to_wire(changed),
            nlink: self.links.max(1),
            birth: Some(time_to_wire(self.created)),
        };
        (stat, mount_point)
    }
}

/// `attributes` for a file given `mode`: read-only without any write bit.
pub fn attributes_for(attributes: u32, mode: u32) -> u32 {
    const NORMAL: u32 = 0x80;
    let rest = attributes & !(READONLY | NORMAL);
    match rest | if mode & 0o222 == 0 { READONLY } else { 0 } {
        // 0 would leave them as they are.
        0 => NORMAL,
        a => a,
    }
}

/// The layout of a listing's records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listing {
    /// `FILE_ID_EXTD_DIR_INFO`.
    Extended,
    /// `FILE_ID_BOTH_DIR_INFO`, for volumes without the other.
    Both,
}

/// A record of a listing: the name in UTF-16, and the file.
pub type Record = (Vec<u16>, Info);

fn bytes<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    bytes(b, at).map(|b| usize::from(u16::from_le_bytes(b)))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_le_bytes)
}

fn i64_at(b: &[u8], at: usize) -> Option<i64> {
    bytes(b, at).map(i64::from_le_bytes)
}

fn wide_at(b: &[u8], at: usize, len: usize) -> Option<Vec<u16>> {
    let b = b.get(at..at.checked_add(len)?)?;
    Some(
        b.as_chunks()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect(),
    )
}

/// The records of a listing buffer, without `.` and `..`; `None` if it is malformed.
pub fn records(buf: &[u8], layout: Listing) -> Option<Vec<Record>> {
    let mut out = Vec::new();
    let mut b = buf;
    loop {
        let next = u32_at(b, 0)? as usize;
        let attributes = u32_at(b, 56)?;
        let (tag, id, name_at) = match layout {
            Listing::Extended => (u32_at(b, 68)?, u128::from_le_bytes(bytes(b, 72)?), 88),
            Listing::Both => (
                u32_at(b, 64)?,
                u128::from(u64::from_le_bytes(bytes(b, 96)?)),
                104,
            ),
        };
        let name = wide_at(b, name_at, u32_at(b, 60)? as usize)?;
        let dot = u16::from(b'.');
        if name != [dot] && name != [dot, dot] {
            let info = Info {
                attributes,
                tag,
                id,
                size: i64_at(b, 40)?,
                // A listing does not say.
                links: 1,
                created: i64_at(b, 8)?,
                written: i64_at(b, 24)?,
                changed: i64_at(b, 32)?,
            };
            out.push((name, info));
        }
        if next == 0 {
            return Some(out);
        }
        b = b.get(next..)?;
    }
}

/// A record as an entry; `None` for a name that is left out.
pub fn entry((name, info): &Record, mount: u64) -> Option<RawEntry> {
    let (stat, mount_point) = info.stat(mount);
    Some(RawEntry {
        name: name_to_wire(name)?,
        stat,
        mount_point,
    })
}

/// The target in a symlink's reparse buffer: the name to print, else the one followed.
pub fn symlink_target(buf: &[u8]) -> Option<Vec<u16>> {
    if u32_at(buf, 0)? != TAG_SYMLINK {
        return None;
    }
    let name = |at| wide_at(buf, 20 + u16_at(buf, at)?, u16_at(buf, at + 2)?);
    match name(12)? {
        print if print.is_empty() => name(8),
        print => Some(print),
    }
}

/// How long a replace or a removal another process is in the way of is tried again.
pub const PATIENCE: Duration = Duration::from_secs(2);

/// Whether `e` may pass once another process closes the file. `denied`: also an access denied,
/// which a volume without POSIX renames gives for an open file, and any for a directory with
/// open files in it.
pub fn in_the_way(e: &io::Error, denied: bool) -> bool {
    match e.raw_os_error() {
        Some(SHARING_VIOLATION | LOCK_VIOLATION | USER_MAPPED_FILE) => true,
        Some(errno::EACCES) => denied,
        _ => false,
    }
}

/// Runs `f` until it succeeds, fails with nothing [`in_the_way`] or [`PATIENCE`] has been slept.
pub fn patiently<T>(
    mut sleep: impl FnMut(Duration),
    denied: bool,
    mut f: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let (mut slept, mut pause) = (Duration::ZERO, Duration::from_millis(5));
    loop {
        match f() {
            Err(e) if in_the_way(&e, denied) && slept < PATIENCE => {
                let t = pause.min(PATIENCE - slept);
                sleep(t);
                slept += t;
                pause = (pause * 2).min(Duration::from_millis(200));
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn names_travel_as_utf8() {
        assert_eq!(name_to_wire(&wide("größe ✓ 😀")), Some("größe ✓ 😀".into()));
        assert_eq!(name_to_wire(&[0x61, 0xD83D]), None, "unpaired surrogate");
        assert_eq!(name_to_wire(&[0xDE00, 0x61]), None);
        assert_eq!(name_to_wire(&wide(&"é".repeat(127))).unwrap().len(), 254);
        assert_eq!(name_to_wire(&wide(&"é".repeat(128))), None, "256 bytes");
        assert_eq!(name_to_find("größe 😀".as_bytes()), Some(wide("größe 😀")));
    }

    #[test]
    fn a_lookup_never_leaves_the_directory() {
        for n in [
            &b"a\\b"[..],
            b"..\\x",
            b"a:b",
            b"a/b",
            b"..",
            b".",
            b"",
            b"a\0",
            b"\xff",
        ] {
            assert_eq!(name_to_find(n), None, "{n:?}");
        }
        // Another system may have put a reserved name there.
        assert_eq!(name_to_find(b"aux"), Some(wide("aux")));
    }

    #[test]
    fn names_windows_cannot_hold() {
        for n in [
            "aux.txt",
            "AUX",
            "con",
            "Nul.tar.gz",
            "prn ",
            "com1",
            "LPT9.log",
            "COM¹",
            "nul .txt",
            "a.",
            "a ",
            "...",
            "a<b",
            "a>b",
            "a:b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\\b",
            "a\nb",
        ] {
            assert!(refusal(n.as_bytes()).is_some(), "{n:?}");
        }
        assert!(refusal(b"\xff").is_some());
        for n in [
            "out.txt",
            ".gitignore",
            "auxiliary",
            "com",
            "com0",
            "com10",
            "lpt",
            "a.aux",
            "a b",
            "größe",
            "console.log",
            "nul-1",
        ] {
            assert_eq!(refusal(n.as_bytes()), None, "{n:?}");
        }
    }

    #[test]
    fn targets_change_their_slashes() {
        assert_eq!(target_to_wire(&wide(r"..\a\b")), Some(b"../a/b".to_vec()));
        assert_eq!(target_to_wire(&wide(r"\??\C:\x")), Some(b"C:/x".to_vec()));
        assert_eq!(target_to_wire(&[0xD800]), None);
        assert_eq!(target_to_windows(b"../a/b").as_deref(), Some(r"..\a\b"));
        assert_eq!(target_to_windows(b"\xff"), None);
    }

    #[test]
    fn times() {
        assert_eq!(time_to_wire(EPOCH), 0);
        assert_eq!(time_to_wire(EPOCH - 2), -200);
        assert_eq!(time_to_wire(i64::MIN), i64::MIN);
    }

    #[test]
    fn ids_fit_a_node_ref() {
        use acola_proto::NodeRef;
        assert_eq!(node_id(0x0005_0000_0000_1234), 0x0005_0000_0000_1234);
        let reused = node_id(0xFFFF_0000_0000_1234);
        assert_eq!(reused, 0x3FFF_0000_0000_1234);
        let refs = [(7 << 64) | 1, (7 << 64) | 2, 7 << 64, u128::MAX].map(node_id);
        for (i, r) in refs.iter().enumerate() {
            assert!(NodeRef::local(*r).is_some());
            assert!(!refs[..i].contains(r));
        }
        assert!(NodeRef::local(reused).is_some());
    }

    #[test]
    fn what_the_build_sees() {
        let see = |attributes, tag| {
            let i = Info {
                attributes,
                tag,
                size: 9,
                ..Info::default()
            };
            let (s, mount) = i.stat(1);
            (s.kind, s.mode, s.size, mount)
        };
        const HIDDEN_SYSTEM: u32 = 0x6;
        const JUNCTION: u32 = 0xA000_0003;
        assert_eq!(see(0x20, 0), (Kind::File, 0o644, 9, false));
        assert_eq!(see(HIDDEN_SYSTEM, 0), (Kind::File, 0o644, 9, false));
        assert_eq!(see(READONLY, 0), (Kind::File, 0o444, 9, false));
        assert_eq!(see(DIRECTORY | READONLY, 0), (Kind::Dir, 0o755, 0, false));
        let link = REPARSE_POINT | DIRECTORY;
        assert_eq!(see(link, TAG_SYMLINK), (Kind::Symlink, 0o777, 9, false));
        assert_eq!(see(link, JUNCTION), (Kind::Dir, 0o555, 0, true));
        assert_eq!(see(REPARSE_POINT, 1), (Kind::Dir, 0o555, 0, true));
    }

    /// The version is the change time, or the write time where there is none.
    #[test]
    fn versions() {
        let mut i = Info {
            written: EPOCH + 1,
            changed: EPOCH + 2,
            ..Info::default()
        };
        assert_eq!(i.stat(0).0.ctime, 200);
        i.changed = 0;
        assert_eq!(i.stat(0).0.ctime, 100);
    }

    #[test]
    fn a_mode_sets_only_the_read_only_attribute() {
        assert_eq!(attributes_for(0x20, 0o444), 0x21);
        assert_eq!(attributes_for(0x21, 0o755), 0x20);
        assert_eq!(attributes_for(0x80, 0o644), 0x80);
        assert_eq!(attributes_for(0x1, 0o644), 0x80);
        assert_eq!(attributes_for(0x80, 0o555), 0x1);
    }

    /// A record as Windows lays it out, `next` bytes before the one after it.
    fn record(layout: Listing, name: &[u16], i: &Info, last: bool) -> Vec<u8> {
        let (tag_at, id_at, name_at) = match layout {
            Listing::Extended => (68, 72, 88),
            Listing::Both => (64, 96, 104),
        };
        let mut b = vec![0; name_at];
        let mut put = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
        put(8, &i.created.to_le_bytes());
        put(24, &i.written.to_le_bytes());
        put(32, &i.changed.to_le_bytes());
        put(40, &i.size.to_le_bytes());
        put(56, &i.attributes.to_le_bytes());
        put(60, &(2 * name.len() as u32).to_le_bytes());
        put(tag_at, &i.tag.to_le_bytes());
        match layout {
            Listing::Extended => put(id_at, &i.id.to_le_bytes()),
            Listing::Both => put(id_at, &(i.id as u64).to_le_bytes()),
        }
        b.extend(name.iter().flat_map(|c| c.to_le_bytes()));
        b.resize(b.len().next_multiple_of(8), 0);
        if !last {
            let len = b.len() as u32;
            b[..4].copy_from_slice(&len.to_le_bytes());
        }
        b
    }

    #[test]
    fn listings() {
        let info = |id, attributes, tag| Info {
            attributes,
            tag,
            id,
            size: 5,
            links: 1,
            created: EPOCH,
            written: EPOCH + 1,
            changed: EPOCH + 2,
        };
        for layout in [Listing::Extended, Listing::Both] {
            let files = [
                (wide("a.txt"), info(7, 0x20, 0)),
                (vec![0x62, 0xD800], info(8, 0x20, 0)),
                (wide("link"), info(9, REPARSE_POINT, TAG_SYMLINK)),
            ];
            let dir = info(1, DIRECTORY, 0);
            let mut buf = record(layout, &wide("."), &dir, false);
            buf.extend(record(layout, &wide(".."), &dir, false));
            for (i, (n, f)) in files.iter().enumerate() {
                buf.extend(record(layout, n, f, i == 2));
            }
            let got = records(&buf, layout).unwrap();
            assert_eq!(got, files);
            let shown: Vec<_> = got.iter().map(|r| entry(r, 3)).collect();
            let a = shown[0].as_ref().unwrap();
            assert_eq!(
                (&a.name[..], a.stat.ino, a.stat.mount),
                (&b"a.txt"[..], 7, 3)
            );
            assert!(shown[1].is_none(), "left out");
            assert_eq!(shown[2].as_ref().unwrap().stat.kind, Kind::Symlink);
            for cut in 0..buf.len() - 8 {
                let _ = records(&buf[..cut], layout);
            }
            assert_eq!(records(&buf[..buf.len() - 9], layout), None);
        }
        assert_eq!(records(&[], Listing::Both), None);
    }

    #[test]
    fn symlink_buffers() {
        let buffer = |subst: &str, print: &str| {
            let (s, p) = (wide(subst), wide(print));
            let mut b = TAG_SYMLINK.to_le_bytes().to_vec();
            b.extend([0; 4]);
            let (sl, pl) = (2 * s.len() as u16, 2 * p.len() as u16);
            for v in [0, sl, sl, pl] {
                b.extend(v.to_le_bytes());
            }
            b.extend(1u32.to_le_bytes());
            b.extend(s.iter().chain(&p).flat_map(|c| c.to_le_bytes()));
            b
        };
        let b = buffer(r"\??\C:\x", r"C:\x");
        assert_eq!(symlink_target(&b), Some(wide(r"C:\x")));
        assert_eq!(symlink_target(&buffer(r"..\y", "")), Some(wide(r"..\y")));
        assert_eq!(symlink_target(&b[..b.len() - 1]), None);
        assert_eq!(symlink_target(&[3, 0, 0, 0xA0]), None, "a junction");
    }

    #[test]
    fn codes_meet() {
        assert_eq!(normal(3), errno::ENOENT);
        assert_eq!(normal(80), errno::EEXIST);
        assert_eq!(normal(1), errno::EOPNOTSUPP);
        assert_eq!(normal(112), 112);
    }

    #[test]
    fn a_file_in_use_is_tried_for_two_seconds() {
        let fail = |code| move || -> io::Result<()> { Err(io::Error::from_raw_os_error(code)) };
        let wait = |code, denied| {
            let mut slept = Duration::ZERO;
            let r = patiently(|t| slept += t, denied, fail(code));
            assert_eq!(r.unwrap_err().raw_os_error(), Some(code));
            slept
        };
        assert_eq!(wait(SHARING_VIOLATION, false), PATIENCE);
        assert_eq!(wait(errno::EACCES, true), PATIENCE);
        assert_eq!(wait(errno::EACCES, false), Duration::ZERO);
        assert_eq!(wait(errno::ENOENT, true), Duration::ZERO);
        let mut left = 3;
        let r = patiently(
            |_| {},
            false,
            || {
                left -= 1;
                match left {
                    0 => Ok(7),
                    _ => Err(io::Error::from_raw_os_error(SHARING_VIOLATION)),
                }
            },
        );
        assert_eq!((r.unwrap(), left), (7, 0));
    }
}
