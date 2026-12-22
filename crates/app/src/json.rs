//! The little JSON the agent needs: an encoder for the request body and a
//! field extractor for chat-completion chunks (no serde in the binary).
//!
//! The extractor walks one document and keeps the strings at the paths it
//! knows; anything else is skipped. It is total: malformed input stops the
//! walk and keeps what was found before the error; nesting deeper than
//! [`MAX_DEPTH`] stops it too (no unbounded recursion on hostile input).

/// Containers deeper than this end the walk.
pub(crate) const MAX_DEPTH: usize = 64;

/// Strings found in one chat-completion document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fields {
    /// `choices[0].delta.content` (streaming) or `choices[0].message.content`.
    pub(crate) content: Option<String>,
    /// `error.message`, or `error` when it is a plain string.
    pub(crate) error: Option<String>,
}

/// Append `s` as a JSON string literal (quotes included).
pub(crate) fn push_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let n = u32::from(c) as usize;
                out.push_str("\\u00");
                out.push(char::from(HEX[n >> 4]));
                out.push(char::from(HEX[n & 15]));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// One chat message of the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    /// `user` or `assistant`.
    pub(crate) role: &'static str,
    /// The text.
    pub(crate) content: String,
}

/// The `/v1/chat/completions` request body (streaming).
pub(crate) fn request(model: &str, messages: &[Message]) -> String {
    let mut out =
        String::with_capacity(64 + messages.iter().map(|m| m.content.len() + 32).sum::<usize>());
    out.push_str("{\"model\":");
    push_str(&mut out, model);
    out.push_str(",\"stream\":true,\"messages\":[");
    for (i, m) in messages.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"role\":");
        push_str(&mut out, m.role);
        out.push_str(",\"content\":");
        push_str(&mut out, &m.content);
        out.push('}');
    }
    out.push_str("]}");
    out
}

/// Where the walk is: only the way to a wanted string matters, all else is
/// `Other`, so no path is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Root,
    /// `choices`
    Choices,
    /// `choices[0]`
    First,
    /// `choices[0].delta` or `.message`
    Turn,
    /// `choices[0].delta.content` or `.message.content`
    Content,
    /// `error`: wanted itself if it is a string
    Error,
    /// `error.message`
    ErrorMessage,
    Other,
}

impl Place {
    fn key(self, key: &[u8]) -> Self {
        match (self, key) {
            (Self::Root, b"choices") => Self::Choices,
            (Self::First, b"delta" | b"message") => Self::Turn,
            (Self::Turn, b"content") => Self::Content,
            (Self::Root, b"error") => Self::Error,
            (Self::Error, b"message") => Self::ErrorMessage,
            _ => Self::Other,
        }
    }

    fn index(self, i: usize) -> Self {
        if self == Self::Choices && i == 0 {
            Self::First
        } else {
            Self::Other
        }
    }
}

/// The known strings in `doc`.
pub(crate) fn fields(doc: &[u8]) -> Fields {
    let mut p = Parser {
        rest: doc,
        out: Fields::default(),
    };
    let _ = p.value(Place::Root, 0);
    p.out
}

struct Parser<'a> {
    rest: &'a [u8],
    out: Fields,
}

impl<'a> Parser<'a> {
    /// The next byte after white space.
    fn peek(&mut self) -> Option<u8> {
        while let [b' ' | b'\t' | b'\r' | b'\n', rest @ ..] = self.rest {
            self.rest = rest;
        }
        self.rest.first().copied()
    }

    /// Take `want` if it is next.
    fn eat(&mut self, want: u8) -> bool {
        let next = self.peek() == Some(want);
        if next {
            self.rest = &self.rest[1..];
        }
        next
    }

    /// One value; `None` on malformed input or too deep.
    fn value(&mut self, at: Place, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            b'{' => self.items(b'}', |p, _| {
                let key = p.string()?;
                let at = if key.contains(&b'\\') {
                    at.key(unescape(key).as_bytes())
                } else {
                    at.key(key)
                };
                p.eat(b':').then_some(())?;
                p.value(at, depth + 1)
            }),
            b'[' => self.items(b']', |p, i| p.value(at.index(i), depth + 1)),
            b'"' => {
                let raw = self.string()?;
                let slot = match at {
                    Place::Content => &mut self.out.content,
                    Place::Error | Place::ErrorMessage => &mut self.out.error,
                    _ => return Some(()),
                };
                slot.get_or_insert_with(|| unescape(raw));
                Some(())
            }
            // A number or a word, not looked into.
            _ => {
                let end = self
                    .rest
                    .iter()
                    .position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'))
                    .unwrap_or(self.rest.len());
                self.rest = &self.rest[end..];
                (end > 0).then_some(())
            }
        }
    }

    /// The items of a container, between its opening byte (next) and `close`.
    fn items(
        &mut self,
        close: u8,
        mut item: impl FnMut(&mut Self, usize) -> Option<()>,
    ) -> Option<()> {
        self.rest = &self.rest[1..];
        if self.eat(close) {
            return Some(());
        }
        for i in 0.. {
            item(self, i)?;
            if !self.eat(b',') {
                break;
            }
        }
        self.eat(close).then_some(())
    }

    /// A string literal, still escaped, without its quotes.
    fn string(&mut self) -> Option<&'a [u8]> {
        if !self.eat(b'"') {
            return None;
        }
        let (inside, rest) = split_string(self.rest)?;
        self.rest = rest;
        Some(inside)
    }
}

/// Split after an opening quote: the string's inside, still escaped, and
/// what follows its closing quote.
pub(crate) fn split_string(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut i = 0;
    while *s.get(i)? != b'"' {
        i += if s[i] == b'\\' { 2 } else { 1 };
    }
    Some((&s[..i], &s[i + 1..]))
}

/// The text of a string literal's inside. Invalid escapes and lone
/// surrogates become U+FFFD; invalid UTF-8 is repaired.
fn unescape(mut raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    while let Some((&b, rest)) = raw.split_first() {
        raw = rest;
        if b == b'\\' {
            let (c, used) = escape(raw);
            raw = &raw[used..];
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The character an escape stands for (`s` starts after the backslash) and
/// how many bytes of `s` it takes.
pub(crate) fn escape(s: &[u8]) -> (char, usize) {
    let Some(&e) = s.first() else {
        return (char::REPLACEMENT_CHARACTER, 0);
    };
    let c = match e {
        b'"' | b'\\' | b'/' => char::from(e),
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            let Some(hi) = hex4(&s[1..]) else {
                return (char::REPLACEMENT_CHARACTER, 1);
            };
            if (0xd800..0xdc00).contains(&hi)
                && s.get(5..7) == Some(b"\\u")
                && let Some(lo @ 0xdc00..0xe000) = hex4(&s[7..])
            {
                let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                return (char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER), 11);
            }
            return (char::from_u32(hi).unwrap_or(char::REPLACEMENT_CHARACTER), 5);
        }
        _ => char::REPLACEMENT_CHARACTER,
    };
    (c, 1)
}

fn hex4(s: &[u8]) -> Option<u32> {
    s.get(..4)?
        .iter()
        .try_fold(0, |n, &d| Some(n * 16 + char::from(d).to_digit(16)?))
}

#[cfg(test)]
mod tests {
    use super::{Fields, Message, fields, push_str, request};

    #[test]
    fn delta_content_and_errors() {
        let f = fields(br#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi \"you\"\n\u00e9\ud83d\ude00"}}]}"#);
        assert_eq!(f.content.as_deref(), Some("Hi \"you\"\n\u{e9}\u{1f600}"));
        assert_eq!(f.error, None);
        let f = fields(br#"{"error":{"message":"bad key","type":"auth"}}"#);
        assert_eq!(f.error.as_deref(), Some("bad key"));
        let f = fields(br#"{"error":"plain"}"#);
        assert_eq!(f.error.as_deref(), Some("plain"));
        let f = fields(br#"{"choices":[{"message":{"content":"whole"}}]}"#);
        assert_eq!(f.content.as_deref(), Some("whole"));
        // Second choice and nested look-alikes are not the content.
        let f = fields(br#"{"choices":[{"delta":{}},{"delta":{"content":"no"}}],"x":{"choices":[{"delta":{"content":"no"}}]}}"#);
        assert_eq!(f, Fields::default());
    }

    #[test]
    fn malformed_keeps_what_came_before() {
        let f = fields(br#"{"choices":[{"delta":{"content":"ok"}}], oops"#);
        assert_eq!(f.content.as_deref(), Some("ok"));
        assert_eq!(fields(b""), Fields::default());
        assert_eq!(
            fields(b"[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[["),
            Fields::default()
        );
        let f = fields(br#"{"error":{"message":"\ud800 lone \q"}}"#);
        assert_eq!(f.error.as_deref(), Some("\u{fffd} lone \u{fffd}"));
    }

    #[test]
    fn request_body() {
        let body = request(
            "m\"1",
            &[
                Message {
                    role: "user",
                    content: "a\u{1}b".into(),
                },
                Message {
                    role: "assistant",
                    content: "c".into(),
                },
            ],
        );
        assert_eq!(
            body,
            r#"{"model":"m\"1","stream":true,"messages":[{"role":"user","content":"a\u0001b"},{"role":"assistant","content":"c"}]}"#
        );
        let mut s = String::new();
        push_str(&mut s, "\t\r\\/");
        assert_eq!(s, r#""\t\r\\/""#);
    }
}
