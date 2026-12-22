//! The HTTP vocabulary (RFC 9110): method, status, version, header fields.
//! Plain validated values, small enough to prove things about: a name is a
//! lowercase token, a value has no control bytes, a map is a list in wire
//! order (a head has tens of fields; hashing them costs more than it saves).
//!
//! `verify.rs` checks them against the `http` crate (a dev-dependency).

use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU16;

/// A value that is not what its type promises, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed(pub(crate) &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Malformed {}

/// An RFC 9110 token character.
pub(crate) const fn tchar(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'!' | b'#' | b'$' | b'%' | b'&'
        | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

/// A request method: a case-sensitive token.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Method(Cow<'static, str>);

impl Method {
    /// `GET`.
    pub const GET: Self = Self(Cow::Borrowed("GET"));
    /// `HEAD`.
    pub const HEAD: Self = Self(Cow::Borrowed("HEAD"));
    /// `POST`.
    pub const POST: Self = Self(Cow::Borrowed("POST"));
    /// `PUT`.
    pub const PUT: Self = Self(Cow::Borrowed("PUT"));
    /// `DELETE`.
    pub const DELETE: Self = Self(Cow::Borrowed("DELETE"));
    /// `PATCH`.
    pub const PATCH: Self = Self(Cow::Borrowed("PATCH"));
    /// `OPTIONS`.
    pub const OPTIONS: Self = Self(Cow::Borrowed("OPTIONS"));

    /// Any other method.
    ///
    /// # Errors
    /// `name` is not a token.
    pub fn new(name: &str) -> Result<Self, Malformed> {
        if name.is_empty() || !name.bytes().all(tchar) {
            return Err(Malformed("not a method token"));
        }
        Ok(Self(Cow::Owned(name.to_owned())))
    }

    /// The method as sent.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The protocol a response came over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Version {
    /// HTTP/1.0.
    Http10,
    /// HTTP/1.1.
    Http11,
    /// HTTP/2.
    Http2,
    /// HTTP/3.
    Http3,
}

/// A response status, `100..=999`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StatusCode(NonZeroU16);

impl StatusCode {
    /// `200 OK`.
    pub const OK: Self = Self::constant(200);
    /// `101 Switching Protocols`.
    pub const SWITCHING_PROTOCOLS: Self = Self::constant(101);
    /// `204 No Content`.
    pub const NO_CONTENT: Self = Self::constant(204);
    /// `304 Not Modified`.
    pub const NOT_MODIFIED: Self = Self::constant(304);
    /// `401 Unauthorized`.
    pub const UNAUTHORIZED: Self = Self::constant(401);
    /// `500 Internal Server Error`.
    pub const INTERNAL_SERVER_ERROR: Self = Self::constant(500);

    const fn constant(code: u16) -> Self {
        match Self::from_u16(code) {
            Ok(s) => s,
            Err(_) => panic!("a valid constant"),
        }
    }

    /// `code` when it has three digits.
    ///
    /// # Errors
    /// It does not.
    pub const fn from_u16(code: u16) -> Result<Self, Malformed> {
        match NonZeroU16::new(code) {
            Some(n) if code >= 100 && code <= 999 => Ok(Self(n)),
            _ => Err(Malformed("not a three-digit status")),
        }
    }

    /// The number.
    pub const fn as_u16(self) -> u16 {
        self.0.get()
    }

    /// 2xx.
    pub const fn is_success(self) -> bool {
        self.as_u16() / 100 == 2
    }

    /// The registered reason phrase, if there is one (HTTP/2 and 3 send none).
    pub const fn reason(self) -> Option<&'static str> {
        Some(match self.as_u16() {
            100 => "Continue",
            101 => "Switching Protocols",
            102 => "Processing",
            103 => "Early Hints",
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            203 => "Non Authoritative Information",
            204 => "No Content",
            205 => "Reset Content",
            206 => "Partial Content",
            207 => "Multi-Status",
            208 => "Already Reported",
            226 => "IM Used",
            300 => "Multiple Choices",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            304 => "Not Modified",
            305 => "Use Proxy",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            402 => "Payment Required",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            407 => "Proxy Authentication Required",
            408 => "Request Timeout",
            409 => "Conflict",
            410 => "Gone",
            411 => "Length Required",
            412 => "Precondition Failed",
            413 => "Payload Too Large",
            414 => "URI Too Long",
            415 => "Unsupported Media Type",
            416 => "Range Not Satisfiable",
            417 => "Expectation Failed",
            418 => "I'm a teapot",
            421 => "Misdirected Request",
            422 => "Unprocessable Entity",
            423 => "Locked",
            424 => "Failed Dependency",
            425 => "Too Early",
            426 => "Upgrade Required",
            428 => "Precondition Required",
            429 => "Too Many Requests",
            431 => "Request Header Fields Too Large",
            451 => "Unavailable For Legal Reasons",
            500 => "Internal Server Error",
            501 => "Not Implemented",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            505 => "HTTP Version Not Supported",
            506 => "Variant Also Negotiates",
            507 => "Insufficient Storage",
            508 => "Loop Detected",
            510 => "Not Extended",
            511 => "Network Authentication Required",
            _ => return None,
        })
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            self.0,
            self.reason().unwrap_or("<unknown status code>")
        )
    }
}

impl fmt::Debug for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl PartialEq<u16> for StatusCode {
    fn eq(&self, code: &u16) -> bool {
        self.as_u16() == *code
    }
}

/// A field name: a token, kept in lowercase.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HeaderName(Cow<'static, str>);

impl HeaderName {
    /// A constant name.
    ///
    /// # Panics
    /// `name` is not a lowercase token (a compile error in a `const`).
    pub const fn from_static(name: &'static str) -> Self {
        let b = name.as_bytes();
        assert!(!b.is_empty(), "empty header name");
        let mut i = 0;
        while i < b.len() {
            assert!(
                tchar(b[i]) && !b[i].is_ascii_uppercase(),
                "not a lowercase token"
            );
            i += 1;
        }
        Self(Cow::Borrowed(name))
    }

    /// `name` in lowercase.
    ///
    /// # Errors
    /// Not a token.
    pub fn from_bytes(name: &[u8]) -> Result<Self, Malformed> {
        std::str::from_utf8(name).map_or(Err(Malformed("not a token")), Self::try_from)
    }

    /// The name, in lowercase.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for HeaderName {
    type Error = Malformed;

    fn try_from(name: &str) -> Result<Self, Malformed> {
        if name.is_empty() || !name.bytes().all(tchar) {
            return Err(Malformed("not a token"));
        }
        Ok(Self(Cow::Owned(name.to_ascii_lowercase())))
    }
}

impl TryFrom<String> for HeaderName {
    type Error = Malformed;

    fn try_from(name: String) -> Result<Self, Malformed> {
        Self::try_from(name.as_str())
    }
}

impl AsRef<str> for HeaderName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A field value: visible ASCII, spaces, tabs, and (received only) opaque
/// bytes above ASCII. Never CR, LF or NUL.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HeaderValue {
    bytes: Cow<'static, [u8]>,
    sensitive: bool,
}

/// A byte a value may carry; `>= 0x80` only where `opaque`.
const fn value_byte(b: u8, opaque: bool) -> bool {
    b == b'\t' || (b >= b' ' && b < 0x7f) || (opaque && b >= 0x80)
}

impl HeaderValue {
    /// A constant value.
    ///
    /// # Panics
    /// `value` is not visible ASCII (a compile error in a `const`).
    pub const fn from_static(value: &'static str) -> Self {
        let b = value.as_bytes();
        let mut i = 0;
        while i < b.len() {
            assert!(value_byte(b[i], false), "not visible ASCII");
            i += 1;
        }
        Self {
            bytes: Cow::Borrowed(b),
            sensitive: false,
        }
    }

    /// A received value (bytes above ASCII allowed).
    ///
    /// # Errors
    /// A control byte.
    pub fn from_bytes(value: &[u8]) -> Result<Self, Malformed> {
        Self::checked(value, true)
    }

    fn checked(value: &[u8], opaque: bool) -> Result<Self, Malformed> {
        if !value.iter().all(|&b| value_byte(b, opaque)) {
            return Err(Malformed("a byte no header value may carry"));
        }
        Ok(Self {
            bytes: Cow::Owned(value.to_vec()),
            sensitive: false,
        })
    }

    /// The raw bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The value as text, when it is ASCII.
    pub fn to_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes)
            .ok()
            .filter(|s| s.is_ascii())
    }

    /// Mark as a secret: hidden from `Debug`, dropped on a cross-origin
    /// redirect.
    pub fn set_sensitive(&mut self, sensitive: bool) {
        self.sensitive = sensitive;
    }

    /// Marked as a secret.
    pub const fn is_sensitive(&self) -> bool {
        self.sensitive
    }
}

impl TryFrom<&str> for HeaderValue {
    type Error = Malformed;

    fn try_from(value: &str) -> Result<Self, Malformed> {
        Self::checked(value.as_bytes(), false)
    }
}

impl TryFrom<String> for HeaderValue {
    type Error = Malformed;

    fn try_from(value: String) -> Result<Self, Malformed> {
        Self::try_from(value.as_str())
    }
}

impl fmt::Debug for HeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.sensitive {
            f.write_str("<redacted>")
        } else {
            write!(f, "\"{}\"", self.bytes.escape_ascii())
        }
    }
}

impl PartialEq<str> for HeaderValue {
    fn eq(&self, s: &str) -> bool {
        *self.bytes == *s.as_bytes()
    }
}

impl PartialEq<&str> for HeaderValue {
    fn eq(&self, s: &&str) -> bool {
        *self == **s
    }
}

/// Header fields in the order they were added. Lookups take a
/// [`HeaderName`] or a string in any case.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HeaderMap(Vec<(HeaderName, HeaderValue)>);

impl HeaderMap {
    /// No fields.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Fields, repeats included.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// No field.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every field.
    pub fn iter(&self) -> std::slice::Iter<'_, (HeaderName, HeaderValue)> {
        self.0.iter()
    }

    /// Remove every field.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The first value of `name`.
    pub fn get(&self, name: impl AsRef<str>) -> Option<&HeaderValue> {
        self.position(name.as_ref()).map(|i| &self.0[i].1)
    }

    /// Every value of `name`, in order.
    pub fn get_all<N: AsRef<str>>(&self, name: N) -> impl Iterator<Item = &HeaderValue> {
        self.0
            .iter()
            .filter(move |(n, _)| n.0.eq_ignore_ascii_case(name.as_ref()))
            .map(|(_, v)| v)
    }

    /// `name` has a value.
    pub fn contains_key(&self, name: impl AsRef<str>) -> bool {
        self.position(name.as_ref()).is_some()
    }

    /// Each name once, in order of first appearance.
    pub fn keys(&self) -> impl Iterator<Item = &HeaderName> {
        self.0
            .iter()
            .enumerate()
            .filter(|&(i, (n, _))| self.position(&n.0) == Some(i))
            .map(|(_, (n, _))| n)
    }

    /// Set `name` to `value` alone.
    pub fn insert(&mut self, name: HeaderName, value: HeaderValue) {
        self.remove(&name);
        self.append(name, value);
    }

    /// Add a value, keeping the ones there.
    pub fn append(&mut self, name: HeaderName, value: HeaderValue) {
        self.0.push((name, value));
    }

    /// Remove every value of `name`; whether there was one.
    pub fn remove(&mut self, name: impl AsRef<str>) -> bool {
        let (name, before) = (name.as_ref(), self.0.len());
        self.0.retain(|(n, _)| !n.0.eq_ignore_ascii_case(name));
        self.0.len() < before
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.0
            .iter()
            .position(|(n, _)| n.0.eq_ignore_ascii_case(name))
    }
}

impl<'a> IntoIterator for &'a HeaderMap {
    type Item = &'a (HeaderName, HeaderValue);
    type IntoIter = std::slice::Iter<'a, (HeaderName, HeaderValue)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Secrets hidden, by name and by mark.
impl fmt::Debug for HeaderMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self {
            if crate::policy::is_credential(name, value) {
                map.entry(name, &format_args!("<redacted>"));
            } else {
                map.entry(name, value);
            }
        }
        map.finish()
    }
}

/// The field names this crate knows.
pub mod header {
    use super::HeaderName;

    macro_rules! names {
        ($($id:ident $name:literal)*) => {
            $(#[doc = concat!("`", $name, "`.")]
            pub const $id: HeaderName = HeaderName::from_static($name);)*
        };
    }

    names! {
        ACCEPT "accept"
        ACCEPT_ENCODING "accept-encoding"
        ALT_SVC "alt-svc"
        AUTHORIZATION "authorization"
        CONNECTION "connection"
        CONTENT_ENCODING "content-encoding"
        CONTENT_LANGUAGE "content-language"
        CONTENT_LENGTH "content-length"
        CONTENT_LOCATION "content-location"
        CONTENT_TYPE "content-type"
        COOKIE "cookie"
        EXPECT "expect"
        LOCATION "location"
        PROXY_AUTHORIZATION "proxy-authorization"
        TRANSFER_ENCODING "transfer-encoding"
        USER_AGENT "user-agent"
    }
}
