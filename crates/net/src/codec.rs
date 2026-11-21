//! The body codec seam and the zero-copy UTF-8 body type.
//!
//! A wire format plugs in through two small traits: [`Encode<T>`] turns a
//! `T` into body bytes, [`Decode<T>`] turns body bytes into a `T`. The type
//! parameter is on the trait, so each codec states its own bound: a serde
//! JSON codec is `impl<T: Serialize> Encode<T> for Json`, an in-house one
//! `impl<T: ToJson> Encode<T> for Json`. This crate depends on no
//! serialization framework. One codec value encodes request bodies
//! ([`crate::Request::encoded`]) and decodes response bodies
//! ([`crate::Response::decode`]) and WebSocket messages
//! ([`crate::WsMessage::decode`]). Turning a stream into frames (SSE
//! events, lines) is a separate step from decoding one frame.
//!
//! [`Text`] is validated UTF-8 that keeps the [`Bytes`] it was received in.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::ops::Deref;

use bytes::Bytes;

use crate::error::NetError;

/// A codec that writes `T` as a body.
pub trait Encode<T: ?Sized> {
    /// MIME type sent as `Content-Type` with an encoded request body.
    fn content_type(&self) -> Option<&'static str>;

    /// Encode `value`.
    ///
    /// # Errors
    /// The codec's encoding error.
    fn encode(&self, value: &T) -> Result<Bytes, NetError>;
}

/// A codec that reads a `T` from a body.
pub trait Decode<T> {
    /// Decode `bytes` (owned: a codec may keep slices of it).
    ///
    /// # Errors
    /// The codec's decode error.
    fn decode(&self, bytes: Bytes) -> Result<T, NetError>;
}

impl<T: ?Sized, C: Encode<T> + ?Sized> Encode<T> for &C {
    #[inline]
    fn content_type(&self) -> Option<&'static str> {
        (**self).content_type()
    }

    #[inline]
    fn encode(&self, value: &T) -> Result<Bytes, NetError> {
        (**self).encode(value)
    }
}

impl<T, C: Decode<T> + ?Sized> Decode<T> for &C {
    #[inline]
    fn decode(&self, bytes: Bytes) -> Result<T, NetError> {
        (**self).decode(bytes)
    }
}

/// UTF-8 text that keeps the [`Bytes`] it came in (validating never copies).
///
/// Invariant: the bytes are valid UTF-8. Every constructor checks or
/// inherits it (`&str`, `String`, [`TryFrom<Bytes>`]).
#[derive(Clone, PartialEq, Eq)]
pub struct Text {
    bytes: Bytes,
}

/// As `str`, which [`Borrow<str>`] requires: `Bytes` hashes as `[u8]`, so a
/// derived impl made `map.get("key")` miss an equal `Text` key.
impl std::hash::Hash for Text {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

/// As a string (`"…"`), not a byte list.
impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Text {
    pub(crate) const CONTENT_TYPE: &str = "text/plain; charset=utf-8";

    /// Static text (no allocation).
    #[inline]
    pub const fn from_static(s: &'static str) -> Self {
        Self {
            bytes: Bytes::from_static(s.as_bytes()),
        }
    }

    /// Borrow as `&str`.
    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: the type's invariant: the bytes are valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&self.bytes) }
    }

    /// Borrow the bytes.
    #[inline]
    pub fn as_bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// `part` (a subslice of `src`) as text: a zero-copy slice when valid
    /// UTF-8, else a lossy-decoded copy.
    pub(crate) fn lossy(src: &Bytes, part: &[u8]) -> Self {
        match String::from_utf8_lossy(part) {
            Cow::Borrowed(_) => Self {
                bytes: src.slice_ref(part),
            },
            Cow::Owned(s) => s.into(),
        }
    }
}

impl TryFrom<Bytes> for Text {
    type Error = NetError;

    /// Validate UTF-8 without copying.
    ///
    /// # Errors
    /// [`NetError::Protocol`] for invalid UTF-8.
    fn try_from(bytes: Bytes) -> Result<Self, NetError> {
        std::str::from_utf8(&bytes).map_err(|e| NetError::Protocol(format!("utf-8 body: {e}")))?;
        Ok(Self { bytes })
    }
}

impl AsRef<str> for Text {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for Text {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Deref for Text {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl Borrow<str> for Text {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Text {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for Text {
    #[inline]
    fn from(s: &str) -> Self {
        Self {
            bytes: Bytes::copy_from_slice(s.as_bytes()),
        }
    }
}

impl From<String> for Text {
    #[inline]
    fn from(s: String) -> Self {
        Self {
            bytes: Bytes::from(s),
        }
    }
}

impl From<Cow<'_, str>> for Text {
    #[inline]
    fn from(s: Cow<'_, str>) -> Self {
        match s {
            Cow::Borrowed(b) => b.into(),
            Cow::Owned(o) => o.into(),
        }
    }
}

impl From<Text> for Bytes {
    #[inline]
    fn from(t: Text) -> Self {
        t.bytes
    }
}

/// Reuses the buffer when the text is its only owner.
impl From<Text> for String {
    #[inline]
    fn from(t: Text) -> Self {
        // SAFETY: the type's invariant: the bytes are valid UTF-8.
        unsafe { Self::from_utf8_unchecked(Vec::from(t.bytes)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Borrow<str>` lookups find `Text` keys, and `Debug` reads as text.
    #[test]
    fn text_keys_borrow_as_str() {
        let mut map = std::collections::HashMap::new();
        map.insert(Text::from("event"), 1);
        assert_eq!(map.get("event"), Some(&1));
        assert_eq!(format!("{:?}", Text::from("a\"b")), r#""a\"b""#);
    }

    #[test]
    fn text_roundtrip_zero_copy() {
        let raw = Bytes::from_static(b"hello");
        let text = Text::try_from(raw.clone()).unwrap();
        assert_eq!(text.as_str(), "hello");
        assert!(text.as_bytes() == &raw);
        assert_eq!(&*text, "hello");
        assert!(Bytes::from(text.clone()) == raw);
        assert_eq!(String::from(text), "hello");
        assert!(Text::try_from(Bytes::from_static(b"\xff")).is_err());
    }

    /// A codec for one type plugs in by reference too.
    #[test]
    fn codec_by_reference() {
        struct Len;
        impl Encode<str> for Len {
            fn content_type(&self) -> Option<&'static str> {
                Some("text/x-len")
            }
            fn encode(&self, value: &str) -> Result<Bytes, NetError> {
                Ok(Bytes::from(value.len().to_string()))
            }
        }
        impl Decode<usize> for Len {
            fn decode(&self, bytes: Bytes) -> Result<usize, NetError> {
                Ok(bytes.len())
            }
        }
        let by_ref = &Len;
        assert_eq!(Encode::<str>::content_type(&by_ref), Some("text/x-len"));
        assert_eq!(by_ref.encode("abc").unwrap(), "3");
        assert_eq!(
            Decode::<usize>::decode(&by_ref, Bytes::from_static(b"xy")).unwrap(),
            2
        );
    }
}
