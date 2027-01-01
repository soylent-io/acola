//! Text for a Windows console, tested everywhere.

/// The build's output as UTF-16 for a Windows console (change windows-client W8): a character cut
/// between two writes waits for its rest, and what is not UTF-8 is replaced.
#[derive(Default)]
pub(crate) struct Utf16Output {
    /// The start of a character, at most 3 bytes.
    cut: Vec<u8>,
}

impl Utf16Output {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u16> {
        self.cut.extend_from_slice(bytes);
        let mut bytes = std::mem::take(&mut self.cut);
        let last = bytes.utf8_chunks().last().map_or(&b""[..], |c| c.invalid());
        if std::str::from_utf8(last).is_err_and(|e| e.error_len().is_none()) {
            self.cut = bytes.split_off(bytes.len() - last.len());
        }
        String::from_utf8_lossy(&bytes).encode_utf16().collect()
    }

    /// What a cut character leaves at the end.
    pub(crate) fn finish(&mut self) -> Vec<u16> {
        let cut = std::mem::take(&mut self.cut);
        String::from_utf8_lossy(&cut).encode_utf16().collect()
    }
}

/// The start of `text`, at most `max` units, not ending within a character.
pub(crate) fn piece(text: &[u16], max: usize) -> &[u16] {
    match text.get(..max) {
        Some([start @ .., 0xD800..0xDC00]) if text.len() > max => start,
        Some(p) => p,
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(parts: &[&[u8]]) -> String {
        let mut o = Utf16Output::default();
        let mut all: Vec<u16> = parts.iter().flat_map(|p| o.push(p)).collect();
        all.extend(o.finish());
        String::from_utf16(&all).unwrap()
    }

    #[test]
    fn characters_survive_any_cut() {
        let text = "größe ✓ 😀 ende";
        for at in 0..=text.len() {
            let (a, b) = text.as_bytes().split_at(at);
            assert_eq!(shown(&[a, b]), text, "{at}");
        }
        let bytes: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        assert_eq!(shown(&bytes), text);
    }

    #[test]
    fn bytes_that_are_not_utf8_are_replaced() {
        assert_eq!(shown(&[b"a\xffb"]), "a\u{fffd}b");
        assert_eq!(shown(&[b"a\xe2\x9c", b"b"]), "a\u{fffd}b");
        assert_eq!(shown(&[b"a\xe2\x9c"]), "a\u{fffd}");
        assert_eq!(shown(&[b"\x80\x80\x80\x80\x80"]), "\u{fffd}".repeat(5));
        // What comes before a cut character is not held back.
        assert_eq!(Utf16Output::default().push(b"ok\xe2").len(), 2);
    }

    #[test]
    fn a_piece_keeps_surrogates_together() {
        let text: Vec<u16> = "ab😀cd".encode_utf16().collect();
        let shown = |max| String::from_utf16(piece(&text, max)).unwrap();
        assert_eq!((shown(3), shown(4)), ("ab".into(), "ab😀".into()));
        assert_eq!((shown(6), shown(9)), ("ab😀cd".into(), "ab😀cd".into()));
        assert!(piece(&[], 3).is_empty());
    }
}
