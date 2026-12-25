use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::codec::Decode;
use crate::write::plain;

/// Containers nested deeper than this are refused (no unbounded recursion on
/// hostile input).
pub const MAX_DEPTH: usize = 64;

/// Why some text is not what was expected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// The byte where reading stopped.
    pub at: usize,
    /// What is wrong there.
    pub what: &'static str,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.what, self.at)
    }
}

impl core::error::Error for Error {}

type Result<T> = core::result::Result<T, Error>;

/// A place in some JSON text. Values are taken from it one after another.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
    /// The innermost container was just opened: no comma yet.
    fresh: bool,
}

impl<'a> Reader<'a> {
    /// At the start of `text`.
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            at: 0,
            depth: 0,
            fresh: false,
        }
    }

    /// An error here.
    ///
    /// # Errors
    /// Always.
    #[cold]
    pub fn fail<T>(&self, what: &'static str) -> Result<T> {
        Err(Error { at: self.at, what })
    }

    /// The next byte after white space.
    fn peek(&mut self) -> Option<u8> {
        self.at = space(self.text.as_bytes(), self.at);
        self.text.as_bytes().get(self.at).copied()
    }

    /// Take `want` if it is next.
    fn eat(&mut self, want: u8) -> bool {
        let next = self.peek() == Some(want);
        self.at += usize::from(next);
        next
    }

    /// Go to `end` if there is one, giving the text passed over.
    fn to(&mut self, end: Option<usize>, what: &'static str) -> Result<&'a str> {
        let Some(text) = end.and_then(|end| self.text.get(self.at..end)) else {
            return self.fail(what);
        };
        self.at += text.len();
        Ok(text)
    }

    /// Enter a container: `{` or `[`.
    ///
    /// # Errors
    /// Something else is next, or it is nested too deep.
    pub fn open(&mut self, bracket: u8) -> Result<()> {
        if !self.eat(bracket) {
            return self.fail(if bracket == b'{' {
                "expected an object"
            } else {
                "expected an array"
            });
        }
        if self.depth > MAX_DEPTH {
            return self.fail("nested too deep");
        }
        self.depth += 1;
        self.fresh = true;
        Ok(())
    }

    /// Whether another entry follows in the open container; leaves it if not.
    fn more(&mut self, close: u8) -> Result<bool> {
        let fresh = core::mem::take(&mut self.fresh);
        if self.eat(close) {
            self.depth -= 1;
            return Ok(false);
        }
        if !fresh && !self.eat(b',') {
            return self.fail("expected a comma");
        }
        Ok(true)
    }

    /// The next member's key in the open object; its value is next. `None`
    /// at the end of the object.
    ///
    /// # Errors
    /// Malformed text.
    #[inline(never)] // (One for all, as `string`.)
    pub fn key(&mut self) -> Result<Option<Cow<'a, str>>> {
        if !self.more(b'}')? {
            return Ok(None);
        }
        let key = self.string()?;
        if !self.eat(b':') {
            return self.fail("expected a colon");
        }
        Ok(Some(key))
    }

    /// Which of `names` the next member's key is; its value is next. Members
    /// of other names are checked and passed over. `None` at the end of the
    /// object.
    ///
    /// # Errors
    /// Malformed text.
    pub fn field(&mut self, names: &[&str]) -> Result<Option<usize>> {
        while let Some(key) = self.key()? {
            let known = names.iter().position(|&n| n == key);
            if known.is_some() {
                return Ok(known);
            }
            self.skip()?;
        }
        Ok(None)
    }

    /// Pass over the object that is next. Where its members of these `names`
    /// are goes to `places`, for [`may`](Self::may) and [`must`](Self::must);
    /// of two with one name, the last is.
    ///
    /// # Errors
    /// Malformed text, or no object.
    pub fn object(&mut self, names: &[&str], places: &mut [usize]) -> Result<()> {
        self.open(b'{')?;
        self.places(names, places)
    }

    /// [`object`](Self::object), whose string member `key` says which of
    /// `known` it is, and so its names. `None`: no such; it is still open.
    ///
    /// # Errors
    /// The same.
    pub fn variant(
        &mut self,
        key: &str,
        known: &[(&str, &[&str])],
        places: &mut [usize],
    ) -> Result<Option<usize>> {
        let tag = self.open_tagged(key)?;
        let found = known.iter().position(|(name, _)| *name == tag);
        if let Some(at) = found {
            self.places(known[at].1, places)?;
        }
        Ok(found)
    }

    // (Members are found first and read then. That passes over them twice,
    // and spares each type a loop and a place for what it has so far.)
    fn places(&mut self, names: &[&str], places: &mut [usize]) -> Result<()> {
        while let Some(at) = self.field(names)? {
            self.peek();
            places[at] = self.at;
            self.skip()?;
        }
        Ok(())
    }

    /// The member at `place` of the object just passed over; `None` if there
    /// is none (0), or `null`.
    ///
    /// # Errors
    /// It is no `T`.
    pub fn may<T: Decode<'a>>(&self, place: usize) -> Result<Option<T>> {
        if place == 0 {
            return Ok(None);
        }
        Option::decode(&mut self.member(place))
    }

    /// The same, where there has to be one: else it is `missing`.
    ///
    /// # Errors
    /// The same.
    pub fn must<T: Decode<'a>>(&self, place: usize, missing: &'static str) -> Result<T> {
        if place == 0 {
            return self.fail(missing);
        }
        T::decode(&mut self.member(place))
    }

    fn member(&self, place: usize) -> Self {
        Self {
            at: place,
            depth: self.depth + 1,
            ..*self
        }
    }

    /// Whether the open array has another item, which is next.
    ///
    /// # Errors
    /// Malformed text.
    pub fn item(&mut self) -> Result<bool> {
        self.more(b']')
    }

    /// A string. A lone surrogate reads as U+FFFD.
    ///
    /// # Errors
    /// Something else is next.
    #[inline(never)]
    pub fn string(&mut self) -> Result<Cow<'a, str>> {
        self.peek();
        let found = string(self.text.as_bytes(), self.at);
        let s = self.to(found.map(|f| f.0), "expected a string")?;
        let inside = &s[1..s.len() - 1];
        Ok(if found.is_some_and(|f| f.1) {
            Cow::Owned(unescape(inside))
        } else {
            Cow::Borrowed(inside)
        })
    }

    /// Take `word` (`null`, `true`) if it is next.
    pub(crate) fn word(&mut self, word: &str) -> bool {
        self.peek();
        let next = self.text.as_bytes()[self.at..].starts_with(word.as_bytes());
        if next {
            self.at += word.len();
        }
        next
    }

    /// A number's text.
    pub(crate) fn number(&mut self) -> Result<&'a str> {
        self.peek();
        let end = number(self.text.as_bytes(), self.at);
        self.to(end, "expected a number")
    }

    /// Check a value and pass over it, giving its text.
    ///
    /// # Errors
    /// Malformed text, or nested too deep.
    pub fn skip(&mut self) -> Result<&'a str> {
        self.peek();
        let end = value(self.text.as_bytes(), self.at, self.depth);
        self.to(end, "malformed JSON")
    }

    /// Enter the object that is next and give its string member `key` (empty
    /// if there is none). The other members are still to come: usually `key`
    /// is the first and is behind us; if not, all of them come again.
    ///
    /// # Errors
    /// Malformed text before it, or no object.
    pub fn open_tagged(&mut self, key: &str) -> Result<Cow<'a, str>> {
        self.open(b'{')?;
        let start = *self;
        let mut first = true;
        while let Some(k) = self.key()? {
            if k == key {
                let tag = self.string()?;
                if !first {
                    *self = start;
                }
                return Ok(tag);
            }
            self.skip()?;
            first = false;
        }
        *self = start;
        Ok(Cow::Borrowed(""))
    }

    /// What is left.
    pub fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// Nothing but white space is left.
    ///
    /// # Errors
    /// There is more.
    pub fn end(mut self) -> Result<()> {
        match self.peek() {
            None => Ok(()),
            Some(_) => self.fail("text after the value"),
        }
    }
}

fn space(s: &[u8], mut i: usize) -> usize {
    while let Some(b' ' | b'\t' | b'\r' | b'\n') = s.get(i) {
        i += 1;
    }
    i
}

/// The end of the value starting at `i`; `None` if there is none.
fn value(s: &[u8], i: usize, depth: usize) -> Option<usize> {
    if depth > MAX_DEPTH {
        return None;
    }
    let (object, close) = match *s.get(i)? {
        b'"' => return string(s, i).map(|f| f.0),
        b'{' => (true, b'}'),
        b'[' => (false, b']'),
        b't' => return word(s, i, b"true"),
        b'f' => return word(s, i, b"false"),
        b'n' => return word(s, i, b"null"),
        _ => return number(s, i),
    };
    let mut i = space(s, i + 1);
    if s.get(i) == Some(&close) {
        return Some(i + 1);
    }
    loop {
        if object {
            i = space(s, string(s, i)?.0);
            if s.get(i) != Some(&b':') {
                return None;
            }
            i = space(s, i + 1);
        }
        i = space(s, value(s, i, depth + 1)?);
        match *s.get(i)? {
            b',' => i = space(s, i + 1),
            b if b == close => return Some(i + 1),
            _ => return None,
        }
    }
}

/// The end of the string literal starting at `i`, and whether anything in it
/// is escaped.
pub(crate) fn string(s: &[u8], i: usize) -> Option<(usize, bool)> {
    if s.get(i) != Some(&b'"') {
        return None;
    }
    let mut i = i + 1;
    let mut escaped = false;
    loop {
        i += plain(&s[i..]);
        match *s.get(i)? {
            b'"' => return Some((i + 1, escaped)),
            b'\\' => {
                escaped = true;
                i += match *s.get(i + 1)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 2,
                    b'u' => {
                        hex4(s, i + 2)?;
                        6
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
}

fn word(s: &[u8], i: usize, word: &[u8]) -> Option<usize> {
    s[i..].starts_with(word).then_some(i + word.len())
}

/// The end of the number starting at `i`.
pub(crate) fn number(s: &[u8], i: usize) -> Option<usize> {
    let digits = |from: usize| {
        let mut i = from;
        while s.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        (i > from).then_some(i)
    };
    let int = i + usize::from(s.get(i) == Some(&b'-'));
    let mut i = if s.get(int) == Some(&b'0') {
        int + 1
    } else {
        digits(int)?
    };
    if s.get(i) == Some(&b'.') {
        i = digits(i + 1)?;
    }
    if let Some(b'e' | b'E') = s.get(i) {
        let sign = matches!(s.get(i + 1), Some(b'+' | b'-'));
        i = digits(i + 1 + usize::from(sign))?;
    }
    Some(i)
}

/// The text of a checked string literal's inside.
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let s = s.as_bytes();
    let mut i = 0;
    while let Some(&b) = s.get(i) {
        if b == b'\\' {
            let (c, used) = escape(&s[i + 1..]);
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            i += 1 + used;
        } else {
            let run = plain(&s[i..]).max(1);
            out.extend_from_slice(&s[i..i + run]);
            i += run;
        }
    }
    String::from_utf8_lossy_owned(out)
}

/// The character an escape stands for (`s` starts after the backslash) and
/// how many bytes of `s` it takes.
pub(crate) fn escape(s: &[u8]) -> (char, usize) {
    const BAD: char = char::REPLACEMENT_CHARACTER;
    let Some(&e) = s.first() else {
        return (BAD, 0);
    };
    let c = match e {
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            let Some(hi) = hex4(s, 1) else {
                return (BAD, 1);
            };
            if (0xd800..0xdc00).contains(&hi)
                && s.get(5..7) == Some(b"\\u")
                && let Some(lo @ 0xdc00..0xe000) = hex4(s, 7)
            {
                let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                return (char::from_u32(c).unwrap_or(BAD), 11);
            }
            return (char::from_u32(hi).unwrap_or(BAD), 5);
        }
        // `"`, `\` and `/` stand for themselves.
        e if e.is_ascii() => char::from(e),
        _ => BAD,
    };
    (c, 1)
}

pub(crate) fn hex4(s: &[u8], at: usize) -> Option<u32> {
    s.get(at..at + 4)?
        .iter()
        .try_fold(0, |n, &d| Some(n * 16 + char::from(d).to_digit(16)?))
}

/// The bytes [`Writer::base64`](crate::Writer::base64) wrote (without its
/// prefix); `None` if it did not write this.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let (groups, rest) = text.as_bytes().as_chunks::<4>();
    let mut out = Vec::with_capacity(groups.len() * 3);
    for (i, group) in groups.iter().enumerate() {
        let (bytes, n) = group_of(*group)?;
        if n < 3 && i + 1 < groups.len() {
            return None;
        }
        out.extend_from_slice(&bytes[..n]);
    }
    rest.is_empty().then_some(out)
}

/// The bytes of four Base64 digits, and how many they are.
pub(crate) fn group_of(digits: [u8; 4]) -> Option<([u8; 3], usize)> {
    let n = match digits {
        [_, _, b'=', b'='] => 1,
        [.., b'='] => 2,
        _ => 3,
    };
    let mut bits = 0;
    for (i, d) in digits.into_iter().enumerate() {
        let value = match d {
            _ if i > n => 0,
            b'A'..=b'Z' => d - b'A',
            b'a'..=b'z' => d - b'a' + 26,
            b'0'..=b'9' => d - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
    }
    let [_, a, b, c] = bits.to_be_bytes();
    let bytes = [a, b, c];
    // (What the padding leaves over is zero.)
    bytes[n..].iter().all(|&b| b == 0).then_some((bytes, n))
}
