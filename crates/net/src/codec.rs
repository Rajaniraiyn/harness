//! Pluggable body / frame codecs — traits + generics, no wire format baked in.
//!
//! - **[`Format`]** — consumer-supplied wire codec (`Send + Sync` so encode/decode
//!   can run on worker threads). JSON/CBOR/… live in *your* crate.
//! - **[`serde`]** traits only — no parser in this crate.
//! - **[`Raw`] / [`Text`]** — zero-copy opaque / UTF-8 helpers.
//! - **[`FrameDecoder`]** — incremental streaming (SSE, NDJSON, …).

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::ops::Deref;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::NetError;

/// Consumer-owned wire format. Implement once; plug into every request/WS call.
///
/// Bound `Send + Sync` so callers can share a format across threads (e.g. parallel
/// encode of many messages) without wrapping.
pub trait Format: Send + Sync {
    /// MIME type sent as `Content-Type`, if any.
    fn content_type(&self) -> Option<&'static str>;

    /// Serialize `value`.
    ///
    /// # Errors
    /// The format's serialization error.
    fn to_bytes<T: Serialize + ?Sized>(&self, value: &T) -> Result<Bytes, NetError>;

    /// Decode from an owned buffer (default: [`from_slice`](Self::from_slice)).
    ///
    /// # Errors
    /// The format's decode error.
    #[expect(
        clippy::wrong_self_convention,
        reason = "serde-style Format API, not a constructor"
    )]
    fn from_bytes<T: DeserializeOwned>(&self, bytes: Bytes) -> Result<T, NetError> {
        self.from_slice(&bytes)
    }

    /// Prefer for zero-copy when `T` can borrow from `slice`.
    ///
    /// # Errors
    /// The format's decode error.
    #[expect(
        clippy::wrong_self_convention,
        reason = "serde-style Format API, not a constructor"
    )]
    fn from_slice<'de, T: Deserialize<'de>>(&self, slice: &'de [u8]) -> Result<T, NetError>;
}

impl<F: Format + ?Sized> Format for &F {
    #[inline]
    fn content_type(&self) -> Option<&'static str> {
        (**self).content_type()
    }

    #[inline]
    fn to_bytes<T: Serialize + ?Sized>(&self, value: &T) -> Result<Bytes, NetError> {
        (**self).to_bytes(value)
    }

    #[inline]
    fn from_slice<'de, T: Deserialize<'de>>(&self, slice: &'de [u8]) -> Result<T, NetError> {
        (**self).from_slice(slice)
    }
}

/// Pair a value with a format for one-shot encode (request bodies, WS frames).
#[derive(Debug, Clone, Copy)]
pub struct Encoded<'a, T: ?Sized, F> {
    /// Value to encode.
    pub value: &'a T,
    /// Wire format.
    pub format: F,
}

impl<'a, T: Serialize + ?Sized, F: Format> Encoded<'a, T, F> {
    /// Pair `value` with `format`.
    #[inline]
    pub const fn new(value: &'a T, format: F) -> Self {
        Self { value, format }
    }

    /// The format's `Content-Type`.
    #[inline]
    pub fn content_type(&self) -> Option<&'static str> {
        self.format.content_type()
    }

    /// Serialize the value.
    ///
    /// # Errors
    /// The format's serialization error.
    #[inline]
    pub fn encode(&self) -> Result<Bytes, NetError> {
        self.format.to_bytes(self.value)
    }
}

/// Anything that can become an HTTP body + optional content-type.
pub trait IntoBody {
    /// Body bytes and optional `Content-Type`.
    ///
    /// # Errors
    /// Encoding failure.
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError>;
}

impl IntoBody for Bytes {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((self, None))
    }
}

impl IntoBody for Vec<u8> {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((Bytes::from(self), None))
    }
}

impl IntoBody for &'static [u8] {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((Bytes::from_static(self), None))
    }
}

impl IntoBody for Raw {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((self.0, Some("application/octet-stream")))
    }
}

impl IntoBody for Text {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((self.bytes, Some(Self::CONTENT_TYPE)))
    }
}

impl<T: Serialize + ?Sized, F: Format> IntoBody for Encoded<'_, T, F> {
    #[inline]
    fn into_body(self) -> Result<(Bytes, Option<&'static str>), NetError> {
        Ok((self.encode()?, self.content_type()))
    }
}

/// Pull a typed value out of body bytes with a format.
pub trait FromBody: Sized {
    /// Convert the collected body.
    ///
    /// # Errors
    /// The bytes are not a valid `Self`.
    fn from_body(bytes: Bytes) -> Result<Self, NetError>;
}

impl FromBody for Bytes {
    #[inline]
    fn from_body(bytes: Bytes) -> Result<Self, NetError> {
        Ok(bytes)
    }
}

impl FromBody for Text {
    #[inline]
    fn from_body(bytes: Bytes) -> Result<Self, NetError> {
        Text::decode(bytes)
    }
}

impl FromBody for Raw {
    #[inline]
    fn from_body(bytes: Bytes) -> Result<Self, NetError> {
        Ok(Raw(bytes))
    }
}

impl FromBody for Vec<u8> {
    /// Reuses the allocation when the body is uniquely owned.
    #[inline]
    fn from_body(bytes: Bytes) -> Result<Self, NetError> {
        Ok(Self::from(bytes))
    }
}

impl FromBody for String {
    #[inline]
    fn from_body(bytes: Bytes) -> Result<Self, NetError> {
        Self::from_utf8(Vec::from(bytes))
            .map_err(|e| NetError::Protocol(format!("utf-8 body: {}", e.utf8_error())))
    }
}

// —— Opaque helpers ————————————————————————————————————————————————

/// Pass-through bytes (refcount clone only).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Raw(pub Bytes);

impl Raw {
    /// Wrap bytes.
    #[inline]
    pub fn new(bytes: impl Into<Bytes>) -> Self {
        Self(bytes.into())
    }

    /// Wrap static bytes.
    #[inline]
    pub fn from_static(bytes: &'static [u8]) -> Self {
        Self(Bytes::from_static(bytes))
    }

    /// The bytes (refcount clone).
    #[inline]
    pub fn encode(&self) -> Bytes {
        self.0.clone()
    }

    /// Wrap bytes (infallible).
    #[inline]
    pub fn decode(bytes: Bytes) -> Self {
        Self(bytes)
    }
}

impl AsRef<[u8]> for Raw {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Deref for Raw {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<Bytes> for Raw {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self(bytes)
    }
}

impl From<Raw> for Bytes {
    #[inline]
    fn from(raw: Raw) -> Self {
        raw.0
    }
}

/// UTF-8 text keeping the underlying [`Bytes`] (zero-copy decode).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Text {
    bytes: Bytes,
}

impl Text {
    pub(crate) const CONTENT_TYPE: &str = "text/plain; charset=utf-8";

    /// Static text.
    #[inline]
    pub fn from_static(s: &'static str) -> Self {
        Self {
            bytes: Bytes::from_static(s.as_bytes()),
        }
    }

    /// Borrow as `&str`.
    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: constructed only from validated UTF-8 / `&str` / `String`.
        unsafe { std::str::from_utf8_unchecked(&self.bytes) }
    }

    /// Underlying bytes.
    #[inline]
    pub fn into_bytes(self) -> Bytes {
        self.bytes
    }

    /// Copy into a `String`.
    #[inline]
    pub fn into_string(self) -> String {
        self.as_str().to_owned()
    }

    /// Borrow the bytes.
    #[inline]
    pub fn as_bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// Validate UTF-8 without copying.
    ///
    /// # Errors
    /// [`NetError::Protocol`] for invalid UTF-8.
    pub fn decode(bytes: Bytes) -> Result<Self, NetError> {
        let _ = std::str::from_utf8(&bytes)
            .map_err(|e| NetError::Protocol(format!("utf-8 body: {e}")))?;
        Ok(Self { bytes })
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

    /// The bytes (refcount clone).
    #[inline]
    pub fn encode(&self) -> Bytes {
        self.bytes.clone()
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

/// Incremental streaming frames (SSE, NDJSON, …).
pub trait FrameDecoder {
    /// Decoded item.
    type Frame;

    /// Decode `chunk` into a fresh `Vec`.
    ///
    /// # Errors
    /// Malformed or oversized input.
    fn push(&mut self, chunk: Bytes) -> Result<Vec<Self::Frame>, NetError> {
        let mut out = Vec::new();
        self.push_into(chunk, &mut out)?;
        Ok(out)
    }

    /// Append decoded frames into `out` (avoids an intermediate `Vec` when the
    /// caller already owns a buffer — e.g. draining on a worker thread).
    ///
    /// # Errors
    /// Malformed or oversized input.
    fn push_into(&mut self, chunk: Bytes, out: &mut Vec<Self::Frame>) -> Result<(), NetError>;

    /// End of input: flush or discard a partial frame.
    ///
    /// # Errors
    /// The decoder rejects the trailing input.
    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError> {
        Ok(None)
    }
}

// Unit/MIRI only — Text decode thrash under Kani UTF-8 validation.
#[cfg(test)]
mod checks {
    use super::*;

    pub(super) fn text_roundtrip_zero_copy() {
        let raw = Bytes::from_static(b"hello");
        let text = Text::decode(raw.clone()).unwrap();
        assert_eq!(text.as_str(), "hello");
        assert!(text.as_bytes() == &raw);
        assert!(text.encode() == raw);
        assert_eq!(&*text, "hello");
    }

    pub(super) fn into_body_text() {
        let (bytes, ct) = Text::from_static("x").into_body().unwrap();
        assert!(bytes.as_ref() == b"x");
        assert_eq!(ct, Some("text/plain; charset=utf-8"));
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn text_roundtrip_zero_copy() {
        checks::text_roundtrip_zero_copy();
    }

    #[test]
    fn into_body_text() {
        checks::into_body_text();
    }
}
