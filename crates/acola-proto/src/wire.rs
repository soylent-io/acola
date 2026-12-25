//! Field encodings: LEB128 varints (zigzag for signed), fixed byte arrays, length-prefixed bytes,
//! optional values, lists and tagged fields.

use crate::error::{Error, Result};

/// A cursor over a received body. Decoded byte fields borrow from its buffer.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    /// A cursor at the start of `buf`.
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf }
    }

    /// Bytes not yet read.
    pub fn remaining(&self) -> usize {
        self.buf.len()
    }

    /// The next `n` bytes, borrowed from the buffer, and advances past them; `Truncated` if fewer
    /// remain, with the position unchanged.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.buf.len() {
            return Err(Error::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }

    /// The next byte; `Truncated` if none remain.
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// An unsigned LEB128 varint of at most 10 bytes (signed types apply zigzag in their `Wire`
    /// impls). `VarintOverflow` if it does not fit in 64 bits, `Truncated` if the buffer ends
    /// first; the bytes read before an error stay consumed. Non-minimal encodings are accepted.
    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for i in 0..10 {
            let b = self.byte()?;
            let bits = u64::from(b & 0x7f);
            if i == 9 && bits > 1 {
                return Err(Error::VarintOverflow);
            }
            value |= bits << (7 * i);
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Error::VarintOverflow)
    }
}

/// Calls `f` with each tagged field's tag and value, to the end of `r`. Tags rise strictly from 1.
pub fn for_each_tagged<'a>(
    r: &mut Reader<'a>,
    mut f: impl FnMut(u64, Reader<'a>) -> Result<()>,
) -> Result<()> {
    let mut last = 0;
    while r.remaining() > 0 {
        let tag = r.varint()?;
        if tag <= last {
            return Err(Error::TagOrder { tag, after: last });
        }
        last = tag;
        let value = <&'a [u8]>::decode(r)?;
        f(tag, Reader::new(value))?;
    }
    Ok(())
}

/// Appends a tagged field: `tag varint | len varint | value`.
pub fn put_tagged<'a, T: Wire<'a>>(out: &mut Vec<u8>, tag: u64, v: &T) {
    put_varint(out, tag);
    put_varint(out, v.encoded_len() as u64);
    v.encode(out);
}

/// Bytes of a tagged field.
pub fn tagged_len<'a, T: Wire<'a>>(tag: u64, v: &T) -> usize {
    let n = v.encoded_len();
    varint_len(tag) + varint_len(n as u64) + n
}

/// Decodes a known tagged field's value, which must fill its length.
pub fn tagged_value<'a, T: Wire<'a>>(tag: u64, mut r: Reader<'a>) -> Result<T> {
    let v = T::decode(&mut r)?;
    if r.remaining() != 0 {
        return Err(Error::TaggedLength(tag));
    }
    Ok(v)
}

/// Appends `v` as a LEB128 varint.
pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The length in bytes of `v` as a varint.
pub const fn varint_len(v: u64) -> usize {
    if v == 0 {
        1
    } else {
        (64 - v.leading_zeros() as usize).div_ceil(7)
    }
}

const fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

const fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// A field type: how it is encoded and decoded.
pub trait Wire<'a>: Sized {
    fn encode(&self, out: &mut Vec<u8>);
    fn encoded_len(&self) -> usize;
    fn decode(r: &mut Reader<'a>) -> Result<Self>;
}

/// A message body (D5): fixed fields, then tagged fields to the end of the body.
pub trait Body<'a>: Sized {
    fn body_len(&self) -> usize;
    fn encode_body(&self, out: &mut Vec<u8>);
    /// Tagged fields this build does not know are skipped.
    fn decode_body(r: &mut Reader<'a>) -> Result<Self>;
}

/// How a field type is named in `protocol.md`.
pub trait WireDoc {
    fn describe() -> String;
}

macro_rules! unsigned {
    ($($t:ty),*) => {$(
        impl Wire<'_> for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                put_varint(out, u64::from(*self));
            }
            fn encoded_len(&self) -> usize {
                varint_len(u64::from(*self))
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self> {
                let v = r.varint()?;
                <$t>::try_from(v).map_err(|_| Error::IntOverflow { what: stringify!($t), value: v })
            }
        }
        impl WireDoc for $t {
            fn describe() -> String {
                stringify!($t).into()
            }
        }
    )*};
}
unsigned!(u32, u64);

macro_rules! signed {
    ($($t:ty),*) => {$(
        impl Wire<'_> for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                put_varint(out, zigzag(i64::from(*self)));
            }
            fn encoded_len(&self) -> usize {
                varint_len(zigzag(i64::from(*self)))
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self> {
                let v = r.varint()?;
                <$t>::try_from(unzigzag(v))
                    .map_err(|_| Error::IntOverflow { what: stringify!($t), value: v })
            }
        }
        impl WireDoc for $t {
            fn describe() -> String {
                concat!(stringify!($t), " zigzag").into()
            }
        }
    )*};
}
signed!(i32, i64);

impl Wire<'_> for bool {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn encoded_len(&self) -> usize {
        1
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        match r.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(Error::InvalidValue {
                what: "bool",
                value: v.into(),
            }),
        }
    }
}

impl WireDoc for bool {
    fn describe() -> String {
        "bool".into()
    }
}

impl<'a> Wire<'a> for &'a [u8] {
    fn encode(&self, out: &mut Vec<u8>) {
        put_varint(out, self.len() as u64);
        out.extend_from_slice(self);
    }
    fn encoded_len(&self) -> usize {
        varint_len(self.len() as u64) + self.len()
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self> {
        let n = r.varint()?;
        let n = usize::try_from(n).map_err(|_| Error::Truncated)?;
        r.take(n)
    }
}

impl WireDoc for &[u8] {
    fn describe() -> String {
        "bytes".into()
    }
}

impl<const N: usize> Wire<'_> for [u8; N] {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self);
    }
    fn encoded_len(&self) -> usize {
        N
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(r.take(N)?.try_into().expect("take returned N bytes"))
    }
}

impl<const N: usize> WireDoc for [u8; N] {
    fn describe() -> String {
        format!("[u8; {N}]")
    }
}

/// `N` secret bytes: a token or a key. On the wire it is the same as `[u8; N]`; it differs in
/// `Debug`, which never prints the bytes, so a logged message or error cannot leak one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Secret<const N: usize>(pub [u8; N]);

impl<const N: usize> Default for Secret<N> {
    fn default() -> Self {
        Secret([0; N])
    }
}

impl<const N: usize> std::fmt::Debug for Secret<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(<{N} bytes>)")
    }
}

impl<const N: usize> Wire<'_> for Secret<N> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn encoded_len(&self) -> usize {
        self.0.encoded_len()
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        <[u8; N]>::decode(r).map(Secret)
    }
}

impl<const N: usize> WireDoc for Secret<N> {
    fn describe() -> String {
        <[u8; N]>::describe()
    }
}

#[cfg(any(test, feature = "arbitrary"))]
impl<'a, const N: usize> arbitrary::Arbitrary<'a> for Secret<N> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        u.arbitrary().map(Secret)
    }
}

/// Secret bytes of any length: a credential. On the wire it is the same as bytes; its `Debug`
/// never prints them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SecretBytes<'a>(pub &'a [u8]);

impl std::fmt::Debug for SecretBytes<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBytes(<{} bytes>)", self.0.len())
    }
}

impl<'a> Wire<'a> for SecretBytes<'a> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn encoded_len(&self) -> usize {
        self.0.encoded_len()
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self> {
        <&[u8]>::decode(r).map(SecretBytes)
    }
}

impl WireDoc for SecretBytes<'_> {
    fn describe() -> String {
        "secret bytes".into()
    }
}

#[cfg(any(test, feature = "arbitrary"))]
impl<'a> arbitrary::Arbitrary<'a> for SecretBytes<'a> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        u.arbitrary().map(SecretBytes)
    }
}

impl<'a, T: Wire<'a>> Wire<'a> for Option<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            None => out.push(0),
            Some(v) => {
                out.push(1);
                v.encode(out);
            }
        }
    }
    fn encoded_len(&self) -> usize {
        1 + self.as_ref().map_or(0, Wire::encoded_len)
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self> {
        match r.byte()? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(r)?)),
            v => Err(Error::InvalidValue {
                what: "option tag",
                value: v.into(),
            }),
        }
    }
}

impl<T: WireDoc> WireDoc for Option<T> {
    fn describe() -> String {
        format!("option of {}", T::describe())
    }
}

impl<'a, T: Wire<'a>> Wire<'a> for Vec<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        put_varint(out, self.len() as u64);
        for v in self {
            v.encode(out);
        }
    }
    fn encoded_len(&self) -> usize {
        varint_len(self.len() as u64) + self.iter().map(Wire::encoded_len).sum::<usize>()
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self> {
        let n = r.varint()?;
        // Every element takes at least one byte, so a count above the bytes left is malformed;
        // this also bounds the allocation by the input's size.
        if n > r.remaining() as u64 {
            return Err(Error::Truncated);
        }
        // A small first reservation: a malformed count must not reserve
        // `remaining × size_of::<T>()` before failing.
        let mut v = Vec::with_capacity((n as usize).min(64));
        for _ in 0..n {
            v.push(T::decode(r)?);
        }
        Ok(v)
    }
}

impl<T: WireDoc> WireDoc for Vec<T> {
    fn describe() -> String {
        format!("list of {}", T::describe())
    }
}

/// A local object's id (D3): the file id on the local side, or a remote id with the top bit set
/// for objects the build created that the local side has not applied yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NodeRef(pub u64);

impl NodeRef {
    pub const REMOTE: u64 = 1 << 63;
    /// A mount point inside the tree, shown as an empty read-only directory (D3).
    pub const MOUNT: u64 = 1 << 62;

    /// The id of a local file, or `None` when its top two bits are set, which would read as a
    /// remote or mount id.
    pub const fn local(ino: u64) -> Option<NodeRef> {
        if ino & (Self::REMOTE | Self::MOUNT) != 0 {
            None
        } else {
            Some(NodeRef(ino))
        }
    }

    /// The `n`th remote id; `n` must leave the top two bits clear.
    pub const fn remote(n: u64) -> NodeRef {
        debug_assert!(n & (Self::REMOTE | Self::MOUNT) == 0);
        NodeRef(Self::REMOTE | n)
    }

    /// The `n`th mount point id; `n` must leave the top two bits clear.
    pub const fn mount(n: u64) -> NodeRef {
        debug_assert!(n & (Self::REMOTE | Self::MOUNT) == 0);
        NodeRef(Self::MOUNT | n)
    }

    pub fn is_remote(self) -> bool {
        self.0 & Self::REMOTE != 0
    }

    pub fn is_mount_point(self) -> bool {
        self.0 & Self::MOUNT != 0 && !self.is_remote()
    }
}

impl Wire<'_> for NodeRef {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn encoded_len(&self) -> usize {
        self.0.encoded_len()
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(NodeRef(u64::decode(r)?))
    }
}

impl WireDoc for NodeRef {
    fn describe() -> String {
        "NodeRef".into()
    }
}

#[cfg(any(test, feature = "arbitrary"))]
impl<'a> arbitrary::Arbitrary<'a> for NodeRef {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(NodeRef(u.arbitrary()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_is_a_byte_array_on_the_wire_and_hidden_in_debug() {
        let s = Secret([0xab; 32]);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        s.encode(&mut a);
        [0xabu8; 32].encode(&mut b);
        assert_eq!(a, b);
        assert_eq!(s.encoded_len(), 32);
        assert_eq!(Secret::<32>::decode(&mut Reader::new(&a)).unwrap(), s);
        assert_eq!(Secret::<32>::describe(), <[u8; 32]>::describe());
        let shown = format!("{s:?} {:?}", Some(s));
        assert_eq!(shown, "Secret(<32 bytes>) Some(Secret(<32 bytes>))");
        assert_eq!(Secret::<32>::default().0, [0; 32]);
    }

    #[test]
    fn secret_bytes_are_bytes_that_never_print() {
        let s = SecretBytes(b"hunter2");
        let (mut a, mut b) = (Vec::new(), Vec::new());
        s.encode(&mut a);
        b"hunter2".as_slice().encode(&mut b);
        assert_eq!(a, b);
        assert_eq!(s.encoded_len(), b.len());
        assert_eq!(SecretBytes::decode(&mut Reader::new(&a)).unwrap(), s);
        assert_eq!(
            format!("{s:?} {:?}", Some(s)),
            "SecretBytes(<7 bytes>) Some(SecretBytes(<7 bytes>))"
        );
    }

    #[test]
    fn node_ref_constructors() {
        assert_eq!(NodeRef::local(1), Some(NodeRef(1)));
        assert_eq!(NodeRef::local((1 << 62) - 1), Some(NodeRef((1 << 62) - 1)));
        assert_eq!(NodeRef::local(1 << 62), None);
        assert_eq!(NodeRef::local(1 << 63), None);
        assert!(NodeRef::remote(1).is_remote());
        assert!(!NodeRef::remote(1).is_mount_point());
        assert!(NodeRef::mount(1).is_mount_point() && !NodeRef::mount(1).is_remote());
        assert!(!NodeRef::local(5).unwrap().is_remote());
        let (mut a, mut b) = (Vec::new(), Vec::new());
        NodeRef::remote(1).encode(&mut a);
        (1u64 << 63 | 1).encode(&mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn varint_edges() {
        for v in [
            0,
            1,
            127,
            128,
            16383,
            16384,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ] {
            let mut out = Vec::new();
            put_varint(&mut out, v);
            assert_eq!(out.len(), varint_len(v), "{v}");
            assert_eq!(Reader::new(&out).varint(), Ok(v));
        }
        let mut max = Vec::new();
        put_varint(&mut max, u64::MAX);
        assert_eq!(max.len(), 10);
        assert_eq!(*max.last().unwrap(), 1);
    }

    #[test]
    fn varint_overflow() {
        let mut too_big = vec![0xff; 9];
        too_big.push(0x02);
        assert_eq!(Reader::new(&too_big).varint(), Err(Error::VarintOverflow));
        assert_eq!(
            Reader::new(&[0x80; 11]).varint(),
            Err(Error::VarintOverflow)
        );
        assert_eq!(Reader::new(&[0x80]).varint(), Err(Error::Truncated));
    }

    #[test]
    fn zigzag_edges() {
        for v in [0i64, -1, 1, -2, i64::MIN, i64::MAX] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
        assert_eq!(zigzag(-1), 1);
        assert_eq!(zigzag(1), 2);
    }

    #[test]
    fn narrow_int_overflow() {
        let mut out = Vec::new();
        put_varint(&mut out, u64::from(u32::MAX) + 1);
        assert!(matches!(
            u32::decode(&mut Reader::new(&out)),
            Err(Error::IntOverflow { .. })
        ));
        out.clear();
        put_varint(&mut out, zigzag(i64::from(i32::MIN) - 1));
        assert!(matches!(
            i32::decode(&mut Reader::new(&out)),
            Err(Error::IntOverflow { .. })
        ));
    }

    #[test]
    fn list_count_bounded_by_input() {
        let mut out = Vec::new();
        put_varint(&mut out, u64::MAX);
        assert_eq!(
            Vec::<u64>::decode(&mut Reader::new(&out)),
            Err(Error::Truncated)
        );
    }
}
