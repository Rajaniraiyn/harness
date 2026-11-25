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

/// Bytes a [`Text`] holds inline: what still fits in a [`Bytes`]-sized value beside the length
/// and the word that tells the two representations apart (22 on 64-bit targets).
const INLINE: usize = 3 * size_of::<usize>() - 2;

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

    /// The longest prefix of `bytes` that is valid UTF-8, sharing its storage.
    pub(crate) fn valid_prefix(bytes: &Bytes) -> Text {
        let valid = match std::str::from_utf8(bytes) {
            Ok(_) => bytes.len(),
            Err(error) => error.valid_up_to(),
        };
        Self(Repr::Shared(bytes.slice(..valid)))
    }

    /// `self[range]`: copied inline when short, else a zero-copy slice of `self`.
    ///
    /// # Panics
    /// When `range` is out of bounds or does not start and end on a character boundary.
    #[expect(
        clippy::inline_always,
        reason = "measured: behind a call the Text is built in a stack temporary and copied out, a store-forwarding stall (a 100k-event decode: 885 vs 755 thread cycles per event)"
    )]
    #[inline(always)]
    pub(crate) fn substr(&self, range: Range<usize>) -> Text {
        let text = self.as_str();
        let sub = &text[range.clone()];
        if let Ok(len) = u8::try_from(sub.len())
            && sub.len() <= INLINE
        {
            // A fixed-size copy beats a variable one; the bytes past `len` are never read.
            if let Some(window) = text.as_bytes()[range.start..].first_chunk() {
                return Self(Repr::Inline {
                    len,
                    bytes: *window,
                });
            }
            let mut bytes = [0; INLINE];
            bytes[..sub.len()].copy_from_slice(sub.as_bytes());
            return Self(Repr::Inline { len, bytes });
        }
        match &self.0 {
            Repr::Shared(bytes) => Self(Repr::Shared(bytes.slice(range))),
            // An inline text is never longer than `INLINE`, so it never gets here.
            Repr::Inline { .. } => Self(Repr::Shared(Bytes::copy_from_slice(sub.as_bytes()))),
        }
    }
}

impl Text {
    /// The same text owning its storage: a shared value is copied, so keeping the result pins
    /// only its own bytes, not the allocation it was sliced from.
    pub(crate) fn detached(self) -> Text {
        match self.0 {
            Repr::Shared(bytes) => Self(Repr::Shared(Bytes::copy_from_slice(&bytes))),
            Repr::Inline { .. } => self,
        }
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
    fn substr_copies_short_text_and_shares_long() {
        let long = Text::try_from(Bytes::from_static(
            b"event: ping, and a payload past the inline size",
        ))
        .expect("ascii");
        let short = long.substr(7..11);
        assert_eq!(short, "ping");
        assert!(!long.as_bytes().as_ptr_range().contains(&short.as_ptr()));
        let rest = long.substr(7..long.len());
        assert_eq!(rest, "ping, and a payload past the inline size");
        assert_eq!(rest.as_ptr(), long[7..].as_ptr());
        // A part of an inline text, and one at the very end of its source.
        assert_eq!(short.substr(1..3), "in");
        assert_eq!(long.substr(long.len() - 4..long.len()), "size");
        let accented = Text::try_from(Bytes::from_static("héllo".as_bytes())).expect("utf-8");
        assert_eq!(accented.substr(0..3), "hé");
    }

    #[test]
    #[should_panic(expected = "byte index")]
    fn substr_must_not_split_a_character() {
        let accented = Text::try_from(Bytes::from_static("héllo".as_bytes())).expect("utf-8");
        let _ = accented.substr(0..2);
    }

    #[test]
    fn valid_prefix_stops_before_the_first_bad_byte() {
        let cut = Bytes::from_static("héllo".as_bytes().split_at(2).0);
        assert_eq!(Text::valid_prefix(&cut), "h");
        let bad = Bytes::from_static(b"ab\xffcd");
        assert_eq!(Text::valid_prefix(&bad), "ab");
        let good = Bytes::from_static(b"abc");
        assert_eq!(Text::valid_prefix(&good), "abc");
        assert_eq!(Text::valid_prefix(&Bytes::new()), "");
    }
}
