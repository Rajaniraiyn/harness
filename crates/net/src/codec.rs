//! The body codec seam and the zero-copy UTF-8 body type.
//!
//! A wire format plugs in through two small traits: [`Encode<T>`] turns a
//! `T` into body bytes, [`Decode<T>`] turns body bytes into a `T`. The type
//! parameter is on the trait, so each codec states its own bound (a serde
//! JSON codec is `impl<T: Serialize> Encode<T> for Json`). This crate
//! depends on no serialization framework. One codec value encodes request
//! bodies ([`crate::Request::encoded`]) and decodes response bodies
//! ([`crate::Response::decode`]) and WebSocket messages
//! ([`crate::WsMessage::decode`]).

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
    fn content_type(&self) -> Option<&'static str> {
        (**self).content_type()
    }

    fn encode(&self, value: &T) -> Result<Bytes, NetError> {
        (**self).encode(value)
    }
}

impl<T, C: Decode<T> + ?Sized> Decode<T> for &C {
    fn decode(&self, bytes: Bytes) -> Result<T, NetError> {
        (**self).decode(bytes)
    }
}

/// UTF-8 text that keeps the [`Bytes`] it came in (validating never copies).
///
/// Invariant: the bytes are valid UTF-8; every constructor checks or
/// inherits it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Text {
    bytes: Bytes,
}

/// As `str`, which [`Borrow<str>`] requires (`Bytes` hashes as `[u8]`).
impl std::hash::Hash for Text {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Text {
    pub(crate) const CONTENT_TYPE: &'static str = "text/plain; charset=utf-8";

    /// Static text (no allocation).
    pub const fn from_static(s: &'static str) -> Self {
        Self {
            bytes: Bytes::from_static(s.as_bytes()),
        }
    }

    /// Borrow as `&str`.
    pub fn as_str(&self) -> &str {
        // SAFETY: the type's invariant: every constructor validated the
        // bytes as UTF-8 (or took them from a `str`), and they are immutable.
        unsafe { std::str::from_utf8_unchecked(&self.bytes) }
    }

    /// Borrow the bytes.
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

    /// Lossy-decoded copy of `part`.
    pub(crate) fn lossy_copy(part: &[u8]) -> Self {
        match String::from_utf8_lossy(part) {
            Cow::Borrowed(s) => s.into(),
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
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for Text {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for Text {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Self {
            bytes: Bytes::copy_from_slice(s.as_bytes()),
        }
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Self {
            bytes: Bytes::from(s),
        }
    }
}

impl From<Cow<'_, str>> for Text {
    fn from(s: Cow<'_, str>) -> Self {
        match s {
            Cow::Borrowed(s) => s.into(),
            Cow::Owned(s) => s.into(),
        }
    }
}

impl From<Text> for Bytes {
    fn from(t: Text) -> Self {
        t.bytes
    }
}

impl From<Text> for String {
    /// Reuses the buffer when it is uniquely owned.
    fn from(t: Text) -> Self {
        let v = Vec::from(t.bytes);
        // SAFETY: the bytes are valid UTF-8 (the type's invariant).
        unsafe { Self::from_utf8_unchecked(v) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_keys_borrow_as_str() {
        let mut map = std::collections::BTreeMap::new();
        map.insert(Text::from("k"), 1);
        assert_eq!(map.get("k"), Some(&1));
        let a = Text::from("x");
        let b = Text::from_static("x");
        let h = |t: &Text| {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one(t)
        };
        let s = |t: &str| {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one(t)
        };
        assert_eq!(h(&a), h(&b));
        assert_eq!(h(&a), s("x"), "hashes as str");
    }

    #[test]
    fn text_roundtrip_zero_copy() {
        let b = Bytes::from_static("héllo".as_bytes());
        let t = Text::try_from(b.clone()).unwrap();
        assert_eq!(t.as_bytes().as_ptr(), b.as_ptr());
        assert_eq!(&*t, "héllo");
        assert_eq!(format!("{t:?}"), "\"héllo\"");
        assert!(Text::try_from(Bytes::from_static(b"\xff")).is_err());
        assert_eq!(String::from(t), "héllo");
        let src = Bytes::from_static(b"ab\xffcd");
        assert_eq!(
            Text::lossy(&src, &src[..2]).as_bytes().as_ptr(),
            src.as_ptr()
        );
        assert_eq!(&*Text::lossy(&src, &src[..]), "ab\u{fffd}cd");
    }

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
        fn enc<C: Encode<str>>(c: C) -> Bytes {
            c.encode("abc").unwrap()
        }
        fn dec<C: Decode<usize>>(c: C) -> usize {
            c.decode(Bytes::from_static(b"12")).unwrap()
        }
        assert_eq!(enc(&Len), "3");
        assert_eq!(dec(&Len), 2);
    }
}
