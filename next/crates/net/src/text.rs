//! Validated UTF-8 over shared bytes.

use std::{
    fmt,
    ops::{Deref, Range},
    str::Utf8Error,
};

use bytes::Bytes;

/// Validated UTF-8: small values inline, larger ones shared bytes (zero-copy SSE fields,
/// deltas).
///
/// The invariant is UTF-8 by construction; every constructor either takes a `str` or validates.
/// A short value lives in the `Text` itself, so cloning and dropping it costs no reference
/// count; a longer one is a [`Bytes`] handle.
#[derive(Clone, Default)]
pub struct Text(Repr);

/// Bytes a [`Text`] holds inline: what still fits beside the tag in a [`Bytes`]-sized value.
const INLINE: usize = 22;

#[derive(Clone)]
enum Repr {
    Inline { len: u8, bytes: [u8; INLINE] },
    Shared(Bytes),
}

impl Default for Repr {
    fn default() -> Self {
        Self::Inline {
            len: 0,
            bytes: [0; INLINE],
        }
    }
}

const _: () = assert!(
    size_of::<Text>() == size_of::<Bytes>(),
    "an inline Text must not outgrow a Bytes"
);

impl Text {
    /// Wraps a static string without copying.
    pub fn from_static(s: &'static str) -> Self {
        Self(Repr::Shared(Bytes::from_static(s.as_bytes())))
    }

    /// The text as `&str`.
    pub fn as_str(&self) -> &str {
        let bytes = match &self.0 {
            Repr::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Repr::Shared(bytes) => bytes,
        };
        // SAFETY: every constructor yields valid UTF-8 and the bytes are immutable.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    /// The underlying shared bytes (copied when the text is stored inline).
    pub fn into_bytes(self) -> Bytes {
        match self.0 {
            Repr::Inline { len, bytes } => Bytes::copy_from_slice(&bytes[..usize::from(len)]),
            Repr::Shared(bytes) => bytes,
        }
    }

    /// `src[range]` as text: copied inline when short, else a zero-copy slice of `src`.
    ///
    /// # Errors
    /// The [`Utf8Error`] when the bytes are not valid UTF-8.
    ///
    /// # Panics
    /// When `range` is out of bounds.
    pub(crate) fn slice(src: &Bytes, range: Range<usize>) -> Result<Text, Utf8Error> {
        let sub = &src[range.clone()];
        if !sub.is_ascii() {
            std::str::from_utf8(sub)?;
        }
        Ok(Self(match u8::try_from(sub.len()) {
            Ok(len) if sub.len() <= INLINE => Repr::Inline {
                len,
                // A fixed-size copy beats a variable one; the bytes past `len` are never read.
                bytes: src[range.start..]
                    .first_chunk()
                    .copied()
                    .unwrap_or_else(|| {
                        let mut bytes = [0; INLINE];
                        bytes[..sub.len()].copy_from_slice(sub);
                        bytes
                    }),
            },
            _ => Repr::Shared(src.slice(range)),
        }))
    }
}

impl TryFrom<Bytes> for Text {
    type Error = Utf8Error;

    /// # Errors
    /// The [`Utf8Error`] when `bytes` is not valid UTF-8.
    fn try_from(bytes: Bytes) -> Result<Self, Utf8Error> {
        std::str::from_utf8(&bytes)?;
        Ok(Self(Repr::Shared(bytes)))
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Self(Repr::Shared(Bytes::from(s)))
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Text {}

impl std::hash::Hash for Text {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Text").field(&self.as_str()).finish()
    }
}

impl From<&'static str> for Text {
    fn from(s: &'static str) -> Self {
        Self::from_static(s)
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_converts() {
        assert!(Text::try_from(Bytes::from_static(&[0xff, 0xfe])).is_err());
        let t = Text::try_from(Bytes::from_static("héllo".as_bytes())).unwrap();
        assert_eq!(t, "héllo");
        assert_eq!(t.len(), 6);
        assert_eq!(Text::from(String::from("x")).to_string(), "x");
        assert_eq!(
            Text::from_static("a").into_bytes(),
            Bytes::from_static(b"a")
        );
        assert_eq!(Text::default(), *"");
    }

    #[test]
    fn slice_copies_short_text_and_shares_long() {
        let bytes = Bytes::from_static(b"event: ping, and a payload past the inline size");
        let short = Text::slice(&bytes, 7..11).expect("ascii");
        assert_eq!(short, "ping");
        assert!(!bytes.as_ptr_range().contains(&short.as_ptr()));
        let long = Text::slice(&bytes, 7..bytes.len()).expect("ascii");
        assert_eq!(long, "ping, and a payload past the inline size");
        assert_eq!(long.as_ptr(), bytes[7..].as_ptr());
        // Near the end of the source, where a fixed-size copy would overrun.
        assert_eq!(
            Text::slice(&bytes, bytes.len() - 4..bytes.len()).expect("ascii"),
            "size"
        );
        assert!(Text::slice(&Bytes::from_static(b"\xff"), 0..1).is_err());
        let accented = Bytes::from_static("héllo".as_bytes());
        assert_eq!(Text::slice(&accented, 0..6).expect("utf-8"), "héllo");
    }
}
