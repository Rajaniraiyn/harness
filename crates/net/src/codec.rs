//! The body codec seam and the zero-copy UTF-8 body type.
//!
//! [`Format`] is the one place a wire format plugs in: JSON, CBOR, … are
//! implemented by the consumer (this crate depends on serde's traits only,
//! never on a parser). The same format value encodes request bodies
//! ([`crate::Request::encoded`]) and decodes response bodies
//! ([`crate::Response::decode`]) and WebSocket messages
//! ([`crate::WsMessage::decode`]). [`Text`] is validated UTF-8 that keeps
//! the [`Bytes`] it was received in.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::ops::Deref;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::NetError;

/// A consumer-owned wire format.
///
/// `Send + Sync`, so one format value can be shared by tasks encoding on
/// other threads. `&F` is a format too: pass a format by value or by
/// reference wherever one is taken.
pub trait Format: Send + Sync {
    /// MIME type sent as `Content-Type` with an encoded request body.
    fn content_type(&self) -> Option<&'static str>;

    /// Serialize `value`.
    ///
    /// # Errors
    /// The format's serialization error.
    fn encode<T: Serialize + ?Sized>(&self, value: &T) -> Result<Bytes, NetError>;

    /// Deserialize an owned buffer. The default borrows it for
    /// [`decode_slice`](Self::decode_slice); override when owning the buffer
    /// saves a copy (e.g. a format that keeps `Bytes` slices).
    ///
    /// # Errors
    /// The format's decode error.
    fn decode<T: DeserializeOwned>(&self, bytes: Bytes) -> Result<T, NetError> {
        self.decode_slice(&bytes)
    }

    /// Deserialize a value that may borrow from `slice`.
    ///
    /// # Errors
    /// The format's decode error.
    fn decode_slice<'de, T: Deserialize<'de>>(&self, slice: &'de [u8]) -> Result<T, NetError>;
}

impl<F: Format + ?Sized> Format for &F {
    #[inline]
    fn content_type(&self) -> Option<&'static str> {
        (**self).content_type()
    }

    #[inline]
    fn encode<T: Serialize + ?Sized>(&self, value: &T) -> Result<Bytes, NetError> {
        (**self).encode(value)
    }

    #[inline]
    fn decode<T: DeserializeOwned>(&self, bytes: Bytes) -> Result<T, NetError> {
        (**self).decode(bytes)
    }

    #[inline]
    fn decode_slice<'de, T: Deserialize<'de>>(&self, slice: &'de [u8]) -> Result<T, NetError> {
        (**self).decode_slice(slice)
    }
}

/// UTF-8 text that keeps the [`Bytes`] it came in (validating never copies).
///
/// Invariant: the bytes are valid UTF-8. Every constructor checks or
/// inherits it (`&str`, `String`, [`TryFrom<Bytes>`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Text {
    bytes: Bytes,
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

    /// The underlying bytes.
    #[inline]
    pub fn into_bytes(self) -> Bytes {
        self.bytes
    }

    /// A `String`, reusing the buffer when this is its only owner.
    #[inline]
    pub fn into_string(self) -> String {
        // SAFETY: the type's invariant: the bytes are valid UTF-8.
        unsafe { String::from_utf8_unchecked(Vec::from(self.bytes)) }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_roundtrip_zero_copy() {
        let raw = Bytes::from_static(b"hello");
        let text = Text::try_from(raw.clone()).unwrap();
        assert_eq!(text.as_str(), "hello");
        assert!(text.as_bytes() == &raw);
        assert_eq!(&*text, "hello");
        assert!(text.clone().into_bytes() == raw);
        assert_eq!(text.into_string(), "hello");
        assert!(Text::try_from(Bytes::from_static(b"\xff")).is_err());
    }

    /// `&F` forwards every method, the owned-buffer override included.
    #[test]
    fn format_by_reference_forwards_decode() {
        struct Owned;
        impl Format for Owned {
            fn content_type(&self) -> Option<&'static str> {
                None
            }
            fn encode<T: Serialize + ?Sized>(&self, _: &T) -> Result<Bytes, NetError> {
                Ok(Bytes::new())
            }
            fn decode<T: DeserializeOwned>(&self, _: Bytes) -> Result<T, NetError> {
                Err(NetError::Protocol("owned path".into()))
            }
            fn decode_slice<'de, T: Deserialize<'de>>(&self, _: &'de [u8]) -> Result<T, NetError> {
                Err(NetError::Protocol("slice path".into()))
            }
        }
        let r: Result<(), _> = Format::decode(&&Owned, Bytes::new());
        assert!(matches!(r, Err(NetError::Protocol(m)) if m == "owned path"));
    }
}
