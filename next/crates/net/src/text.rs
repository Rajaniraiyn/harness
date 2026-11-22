//! Validated UTF-8 over shared bytes.

use std::{fmt, ops::Deref, str::Utf8Error};

use bytes::Bytes;

/// Validated UTF-8 over shared bytes: zero-copy text slices (SSE fields, deltas).
///
/// The invariant is UTF-8 by construction; every constructor either takes a `str` or validates.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct Text(Bytes);

impl Text {
    /// Wraps a static string without copying.
    pub fn from_static(s: &'static str) -> Self {
        Self(Bytes::from_static(s.as_bytes()))
    }

    /// The text as `&str`.
    pub fn as_str(&self) -> &str {
        // SAFETY: every constructor yields valid UTF-8 and the bytes are immutable.
        unsafe { std::str::from_utf8_unchecked(&self.0) }
    }

    /// The underlying shared bytes.
    pub fn into_bytes(self) -> Bytes {
        self.0
    }

    /// A zero-copy `Text` for `sub`, which must be a sub-slice of `self`.
    ///
    /// # Panics
    /// When `sub` does not point into `self`'s bytes (an empty `sub` is always fine).
    pub(crate) fn slice_ref(&self, sub: &str) -> Text {
        Self(self.0.slice_ref(sub.as_bytes()))
    }
}

impl TryFrom<Bytes> for Text {
    type Error = Utf8Error;

    /// # Errors
    /// The [`Utf8Error`] when `bytes` is not valid UTF-8.
    fn try_from(bytes: Bytes) -> Result<Self, Utf8Error> {
        std::str::from_utf8(&bytes)?;
        Ok(Self(bytes))
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Self(Bytes::from(s))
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
    fn slice_ref_shares_storage() {
        let t = Text::from(String::from("event: ping"));
        let sub = t.slice_ref(&t[7..]);
        assert_eq!(sub, "ping");
        assert_eq!(sub.as_ptr(), t[7..].as_ptr());
    }
}
