//! Ordered HTTP header fields.

use std::{fmt, ptr, slice};

use crate::error::{Error, Kind};

/// Ordered, repeated fields preserved; names lower-cased and validated; values validated.
///
/// Names are RFC 9110 tokens. Values may contain visible ASCII, space, tab and non-ASCII
/// text (always UTF-8, since values are exposed as `&str`), but no control characters.
#[derive(Clone, Default)]
pub struct Headers {
    entries: Vec<Entry>,
}

#[derive(Clone)]
struct Entry {
    name: Box<str>,
    value: Box<str>,
    sensitive: bool,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if self.sensitive {
            // SAFETY: writing NUL (ASCII) bytes keeps the string valid UTF-8, and it is dropped next.
            let bytes = unsafe { self.value.as_bytes_mut() };
            for b in bytes {
                // SAFETY: `b` is a valid, aligned, exclusive reference; volatile keeps the wipe from being elided.
                unsafe { ptr::write_volatile(b, 0) };
            }
        }
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value: &dyn fmt::Debug = if self.sensitive {
            &Redacted
        } else {
            &self.value
        };
        f.debug_tuple("").field(&self.name).field(value).finish()
    }
}

struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.entries).finish()
    }
}

/// The iterator over a [`Headers`]' `(name, value)` pairs in insertion order.
#[derive(Clone, Debug)]
pub struct Iter<'a>(slice::Iter<'a, Entry>);

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|e| (&*e.name, &*e.value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for Iter<'_> {}

const fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

impl Headers {
    /// An empty header list.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// The first value for `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .map(|e| &*e.value)
    }

    /// Every value for `name` (case-insensitive), in order.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries
            .iter()
            .filter(move |e| e.name.eq_ignore_ascii_case(name))
            .map(|e| &*e.value)
    }

    /// Sets `name` to `value`, replacing every existing field of that name.
    ///
    /// # Errors
    /// [`Kind::Invalid`] when the name is not a token or the value has control characters.
    pub fn insert(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let entry = Entry::new(name, value, false)?;
        self.remove(name);
        self.entries.push(entry);
        Ok(())
    }

    /// Adds a field after the existing ones, keeping repeats.
    ///
    /// # Errors
    /// [`Kind::Invalid`] when the name is not a token or the value has control characters.
    pub fn append(&mut self, name: &str, value: &str) -> Result<(), Error> {
        self.entries.push(Entry::new(name, value, false)?);
        Ok(())
    }

    /// Removes every field named `name` (case-insensitive).
    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|e| !e.name.eq_ignore_ascii_case(name));
    }

    /// Like [`insert`](Self::insert) for a credential-bearing value: zeroized on drop and
    /// printed as `<redacted>` by `Debug`.
    ///
    /// # Errors
    /// [`Kind::Invalid`] when the name is not a token or the value has control characters.
    pub fn insert_sensitive(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let entry = Entry::new(name, value, true)?;
        self.remove(name);
        self.entries.push(entry);
        Ok(())
    }

    /// The `(name, value)` pairs in insertion order; names are lower-case.
    pub fn iter(&self) -> Iter<'_> {
        Iter(self.entries.iter())
    }

    /// Like [`iter`](Self::iter), with whether each value is marked sensitive.
    #[cfg(any(feature = "http", feature = "winsock"))]
    pub(crate) fn fields(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        (self.entries.iter()).map(|e| (&*e.name, &*e.value, e.sensitive))
    }

    /// Appends a field whose value is marked sensitive (kept beside any of the same name).
    #[cfg(feature = "http")]
    pub(crate) fn append_sensitive(&mut self, name: &str, value: &str) -> Result<(), Error> {
        self.entries.push(Entry::new(name, value, true)?);
        Ok(())
    }

    /// Removes the credentials a redirect must not carry to another origin: the names in
    /// [`CREDENTIALS`] and every field whose name has a value marked sensitive.
    pub(crate) fn strip_credentials(&mut self) {
        let marked: Vec<Box<str>> = (self.entries.iter())
            .filter(|e| e.sensitive)
            .map(|e| e.name.clone())
            .collect();
        self.entries.retain(|e| !strips(&e.name, &marked));
    }

    /// The `Content-Length`, the one rule every stack frames and checks bodies by (RFC 9110
    /// §8.6): comma lists and repeated fields must agree, each element is digits trimmed of
    /// optional whitespace (space and tab only). `Err` for an invalid or disagreeing value.
    pub(crate) fn content_length(&self) -> Result<Option<u64>, ()> {
        let mut len = None;
        for part in self.get_all("content-length").flat_map(|v| v.split(',')) {
            let digits = part.trim_matches([' ', '\t']);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            let n: u64 = digits.parse().map_err(|_| ())?;
            if len.is_some_and(|known| known != n) {
                return Err(());
            }
            len = Some(n);
        }
        Ok(len)
    }
}

/// The header names that carry credentials, as every stack sends them: the HTTP ones and the
/// API-key names model providers use (`x-api-key`: Anthropic, `api-key`: Azure,
/// `x-goog-api-key`: Google).
pub(crate) const CREDENTIALS: [&str; 6] = [
    "authorization",
    "cookie",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
];

/// Whether a redirect to another origin drops a field named `name`: it is one of
/// [`CREDENTIALS`], or `marked` (the names carrying a sensitive value) has it.
pub(crate) fn strips<N: AsRef<str>>(name: &str, marked: &[N]) -> bool {
    CREDENTIALS.contains(&name) || marked.iter().any(|m| m.as_ref() == name)
}

impl Entry {
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "private; both callers name the flag"
    )]
    fn new(name: &str, value: &str, sensitive: bool) -> Result<Self, Error> {
        if name.is_empty() || !name.bytes().all(is_token) {
            return Err(Error::new(Kind::Invalid, "header name"));
        }
        if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(Error::new(Kind::Invalid, "header value"));
        }
        Ok(Self {
            name: name.to_ascii_lowercase().into(),
            value: value.into(),
            sensitive,
        })
    }
}

impl<'a> IntoIterator for &'a Headers {
    type Item = (&'a str, &'a str);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

impl<'a, 'b> TryFrom<&'b [(&'a str, &'a str)]> for Headers {
    type Error = Error;

    /// Appends every pair in order.
    ///
    /// # Errors
    /// [`Kind::Invalid`] on the first invalid name or value.
    fn try_from(pairs: &'b [(&'a str, &'a str)]) -> Result<Self, Error> {
        let mut h = Self::new();
        for (name, value) in pairs {
            h.append(name, value)?;
        }
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_case_insensitive_and_ordered() {
        let mut h = Headers::new();
        h.append("Set-Cookie", "a=1").unwrap();
        h.append("X-Other", "o").unwrap();
        h.append("set-cookie", "b=2").unwrap();
        assert_eq!(h.get("SET-COOKIE"), Some("a=1"));
        assert_eq!(h.get_all("set-cookie").collect::<Vec<_>>(), ["a=1", "b=2"]);
        assert_eq!(h.iter().len(), 3);
        assert_eq!(h.iter().next(), Some(("set-cookie", "a=1")));
        assert_eq!(
            (&h).into_iter().map(|(n, _)| n).collect::<Vec<_>>(),
            ["set-cookie", "x-other", "set-cookie"]
        );
    }

    #[test]
    fn insert_replaces_and_remove_removes() {
        let mut h = Headers::new();
        h.append("a", "1").unwrap();
        h.append("b", "2").unwrap();
        h.append("A", "3").unwrap();
        h.insert("a", "4").unwrap();
        assert_eq!(h.iter().collect::<Vec<_>>(), [("b", "2"), ("a", "4")]);
        h.remove("B");
        assert_eq!(h.get("b"), None);
        assert_eq!(h.iter().len(), 1);
    }

    #[test]
    fn validation() {
        let mut h = Headers::new();
        for bad in ["", "a b", "a:b", "a\n", "é"] {
            assert_eq!(
                h.append(bad, "v").unwrap_err().kind,
                Kind::Invalid,
                "{bad:?}"
            );
        }
        for bad in ["a\r\nb: c", "a\0", "a\x7f"] {
            assert_eq!(
                h.append("n", bad).unwrap_err().kind,
                Kind::Invalid,
                "{bad:?}"
            );
        }
        assert!(h.append("x-y_z.1", "tab\tand ünïcode").is_ok());
        let h = Headers::try_from(&[("A", "1"), ("b", "2")][..]).unwrap();
        assert_eq!(h.iter().len(), 2);
        assert!(Headers::try_from(&[("a b", "1")][..]).is_err());
    }

    #[test]
    fn sensitive_values_are_redacted() {
        let mut h = Headers::new();
        h.insert_sensitive("Authorization", "Bearer s3cret")
            .unwrap();
        h.append("accept", "*/*").unwrap();
        let dbg = format!("{h:?}");
        assert!(
            !dbg.contains("s3cret") && dbg.contains("<redacted>") && dbg.contains("*/*"),
            "{dbg}"
        );
        assert_eq!(h.get("authorization"), Some("Bearer s3cret"));
        assert_eq!(format!("{:?}", h.clone()), dbg);
    }

    #[test]
    fn strip_credentials_keeps_the_rest() {
        let mut h = Headers::new();
        h.append("Authorization", "a").unwrap();
        h.append("cookie", "c").unwrap();
        h.append("x-api-key", "k").unwrap();
        h.append("x-keep", "1").unwrap();
        h.append("x-custom", "visible").unwrap();
        h.insert_sensitive("x-custom", "secret").unwrap();
        h.append("accept", "*/*").unwrap();
        h.strip_credentials();
        let names: Vec<_> = h.iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["x-keep", "accept"]);
    }

    #[test]
    fn is_const_constructible() {
        const H: Headers = Headers::new();
        assert_eq!(H.iter().len(), 0);
    }
}
