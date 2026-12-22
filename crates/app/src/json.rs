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

#[derive(Clone, Debug, PartialEq, Eq)]
enum Seg {
    Key(String),
    Idx(usize),
}

/// A path pattern element.
#[derive(Clone, Copy)]
enum Pat {
    K(&'static str),
    I(usize),
}

const DELTA: &[Pat] = &[
    Pat::K("choices"),
    Pat::I(0),
    Pat::K("delta"),
    Pat::K("content"),
];
const MESSAGE: &[Pat] = &[
    Pat::K("choices"),
    Pat::I(0),
    Pat::K("message"),
    Pat::K("content"),
];
const ERROR: &[Pat] = &[Pat::K("error"), Pat::K("message")];
const ERROR_STR: &[Pat] = &[Pat::K("error")];

fn at(path: &[Seg], pat: &[Pat]) -> bool {
    path.len() == pat.len()
        && path.iter().zip(pat).all(|(s, p)| match (s, p) {
            (Seg::Key(k), Pat::K(want)) => k == want,
            (Seg::Idx(i), Pat::I(want)) => i == want,
            _ => false,
        })
}

/// The known strings in `doc`.
pub(crate) fn fields(doc: &[u8]) -> Fields {
    let mut p = Parser {
        s: doc,
        i: 0,
        path: Vec::new(),
        out: Fields::default(),
    };
    let _ = p.value(0);
    p.out
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    path: Vec<Seg>,
    out: Fields,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, b: u8) -> Option<()> {
        self.ws();
        (self.peek()? == b).then(|| self.i += 1)
    }

    /// One value; `None` on malformed input or too deep.
    fn value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.ws();
        match self.peek()? {
            b'{' => {
                self.i += 1;
                self.ws();
                if self.peek()? == b'}' {
                    self.i += 1;
                    return Some(());
                }
                loop {
                    self.ws();
                    if self.peek()? != b'"' {
                        return None;
                    }
                    let key = self.string()?;
                    self.eat(b':')?;
                    self.path.push(Seg::Key(key));
                    self.value(depth + 1)?;
                    self.path.pop();
                    self.ws();
                    match self.peek()? {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.i += 1;
                self.ws();
                if self.peek()? == b']' {
                    self.i += 1;
                    return Some(());
                }
                let mut n = 0;
                loop {
                    self.path.push(Seg::Idx(n));
                    self.value(depth + 1)?;
                    self.path.pop();
                    n += 1;
                    self.ws();
                    match self.peek()? {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => {
                let s = self.string()?;
                self.leaf(s);
                Some(())
            }
            _ => {
                let start = self.i;
                while self.peek().is_some_and(|b| {
                    !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                }) {
                    self.i += 1;
                }
                (self.i > start).then_some(())
            }
        }
    }

    fn leaf(&mut self, s: String) {
        let p = &self.path;
        if self.out.content.is_none() && (at(p, DELTA) || at(p, MESSAGE)) {
            self.out.content = Some(s);
        } else if self.out.error.is_none() && (at(p, ERROR) || at(p, ERROR_STR)) {
            self.out.error = Some(s);
        }
    }

    /// A string literal at `self.i` (which is `"`), unescaped. Invalid
    /// escapes and lone surrogates become U+FFFD; invalid UTF-8 is repaired.
    fn string(&mut self) -> Option<String> {
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = self.peek()?;
            self.i += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode()?,
                        _ => char::REPLACEMENT_CHARACTER,
                    };
                    let mut buf = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                b => out.push(b),
            }
        }
        Some(match String::from_utf8(out) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        })
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.i..self.i + 4)?;
        let mut n = 0;
        for &d in digits {
            n = n * 16 + char::from(d).to_digit(16)?;
        }
        self.i += 4;
        Some(n)
    }

    /// After `\u`: one code point, joining a surrogate pair.
    fn unicode(&mut self) -> Option<char> {
        let hi = self.hex4()?;
        if (0xd800..0xdc00).contains(&hi) {
            if self.s.get(self.i..self.i + 2) == Some(b"\\u") {
                let save = self.i;
                self.i += 2;
                if let Some(lo) = self.hex4()
                    && (0xdc00..0xe000).contains(&lo)
                {
                    let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                    return Some(char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
                self.i = save;
            }
            return Some(char::REPLACEMENT_CHARACTER);
        }
        Some(char::from_u32(hi).unwrap_or(char::REPLACEMENT_CHARACTER))
    }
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
