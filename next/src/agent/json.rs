//! Validated JSON text and the seed of the own lexer (§4.7).

use std::fmt;

use net::Text;

use crate::agent::Error;

/// Deepest allowed nesting of arrays and objects.
const MAX_DEPTH: u32 = 128;

/// Validated JSON text: exactly one RFC 8259 value, with optional surrounding whitespace.
///
/// The JSON implementation behind it is private; only the text is exposed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawJson(Text);

impl RawJson {
    /// The JSON text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Wraps a literal, validating it in every build.
    ///
    /// # Panics
    ///
    /// If `s` is not exactly one valid JSON value.
    #[must_use]
    pub fn from_static(s: &'static str) -> Self {
        assert!(
            validate(s),
            "RawJson::from_static: the literal is not exactly one valid JSON value"
        );
        Self(Text::from_static(s))
    }
}

impl TryFrom<Text> for RawJson {
    type Error = Error;

    /// # Errors
    ///
    /// [`Error::Decode`] if the text is not exactly one valid JSON value.
    fn try_from(text: Text) -> Result<Self, Error> {
        if validate(&text) {
            Ok(Self(text))
        } else {
            Err(Error::Decode("invalid json"))
        }
    }
}

impl TryFrom<String> for RawJson {
    type Error = Error;

    /// # Errors
    ///
    /// [`Error::Decode`] if the text is not exactly one valid JSON value.
    fn try_from(text: String) -> Result<Self, Error> {
        if validate(&text) {
            Ok(Self(Text::from(text)))
        } else {
            Err(Error::Decode("invalid json"))
        }
    }
}

impl fmt::Display for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Writes one JSON value as text, tracking separators so callers only name the shape.
///
/// Open a container with [`Writer::object`] or [`Writer::array`], name object members with
/// [`Writer::key`], add scalars, and close with [`Writer::end`]; [`Writer::finish`] returns the
/// text. Calls out of order (a value without a key inside an object, an unclosed container)
/// produce text that is not valid JSON: the writer serves the providers' fixed shapes, whose
/// tests validate them.
#[derive(Debug, Default)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the providers (U15) write their request bodies with it"
    )
)]
pub(crate) struct Writer {
    out: String,
    /// The closing byte of every open container, innermost last.
    open: Vec<u8>,
    /// Whether the next value or key needs a comma before it.
    comma: bool,
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the providers (U15) write their request bodies with it"
    )
)]
impl Writer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The comma owed before a new value or key.
    fn sep(&mut self) {
        if self.comma {
            self.out.push(',');
        }
    }

    fn begin(&mut self, open: char, close: u8) -> &mut Self {
        self.sep();
        self.out.push(open);
        self.open.push(close);
        self.comma = false;
        self
    }

    /// Opens an object.
    pub(crate) fn object(&mut self) -> &mut Self {
        self.begin('{', b'}')
    }

    /// Opens an array.
    pub(crate) fn array(&mut self) -> &mut Self {
        self.begin('[', b']')
    }

    /// Closes the innermost container.
    pub(crate) fn end(&mut self) -> &mut Self {
        if let Some(close) = self.open.pop() {
            self.out.push(char::from(close));
        }
        self.comma = true;
        self
    }

    /// Names the next member of the open object.
    pub(crate) fn key(&mut self, name: &str) -> &mut Self {
        self.sep();
        write_str(&mut self.out, name);
        self.out.push(':');
        self.comma = false;
        self
    }

    fn scalar(&mut self, text: &str) -> &mut Self {
        self.sep();
        self.out.push_str(text);
        self.comma = true;
        self
    }

    /// A string value.
    pub(crate) fn str(&mut self, value: &str) -> &mut Self {
        self.sep();
        write_str(&mut self.out, value);
        self.comma = true;
        self
    }

    /// An unsigned integer value.
    pub(crate) fn uint(&mut self, value: u64) -> &mut Self {
        self.scalar(&value.to_string())
    }

    /// The `null` value.
    pub(crate) fn null(&mut self) -> &mut Self {
        self.scalar("null")
    }

    /// An already validated value, spliced in as written.
    pub(crate) fn raw(&mut self, value: &RawJson) -> &mut Self {
        self.scalar(value.as_str())
    }

    /// The text written so far.
    pub(crate) fn finish(self) -> String {
        self.out
    }
}

/// Appends `s` to `out` as a quoted JSON string, escaping what RFC 8259 requires.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "only the writer calls it, and the providers (U15) use that"
    )
)]
pub(crate) fn write_str(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\0'..='\u{1f}' => {
                let n = c as usize;
                out.push_str("\\u00");
                out.push(char::from(HEX[n >> 4]));
                out.push(char::from(HEX[n & 15]));
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}

/// Whether `s` is exactly one JSON value (allocation-free, depth-bounded).
fn validate(s: &str) -> bool {
    let mut p = Parser {
        bytes: s.as_bytes(),
        at: 0,
    };
    p.space();
    p.value(0) && {
        p.space();
        p.at == p.bytes.len()
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn eat(&mut self, b: u8) -> bool {
        let hit = self.peek() == Some(b);
        self.at += usize::from(hit);
        hit
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &[u8]) -> bool {
        let hit = self.bytes[self.at..].starts_with(word);
        if hit {
            self.at += word.len();
        }
        hit
    }

    fn value(&mut self, depth: u32) -> bool {
        match self.peek() {
            Some(b'{') => self.container(depth, b'}', true),
            Some(b'[') => self.container(depth, b']', false),
            Some(b'"') => self.string(),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            _ => false,
        }
    }

    /// An array or object; the opening bracket is the current byte.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "private; objects are keyed, arrays not"
    )]
    fn container(&mut self, depth: u32, close: u8, keyed: bool) -> bool {
        if depth >= MAX_DEPTH {
            return false;
        }
        self.at += 1;
        self.space();
        if self.eat(close) {
            return true;
        }
        loop {
            self.space();
            if keyed {
                if !self.string() {
                    return false;
                }
                self.space();
                if !self.eat(b':') {
                    return false;
                }
                self.space();
            }
            if !self.value(depth + 1) {
                return false;
            }
            self.space();
            if self.eat(b',') {
                continue;
            }
            return self.eat(close);
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.bytes.get(self.at..self.at + 4)?;
        let mut n = 0;
        for &d in digits {
            n = n << 4 | char::from(d).to_digit(16)?;
        }
        self.at += 4;
        Some(n)
    }

    /// A string; the opening quote is the current byte.
    fn string(&mut self) -> bool {
        if !self.eat(b'"') {
            return false;
        }
        loop {
            let Some(b) = self.peek() else { return false };
            self.at += 1;
            match b {
                b'"' => return true,
                0..=0x1f => return false,
                b'\\' => {
                    let Some(e) = self.peek() else { return false };
                    self.at += 1;
                    let ok = match e {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => true,
                        b'u' => self.unicode(),
                        _ => false,
                    };
                    if !ok {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }

    /// The part of a `\u` escape after the `u`: a scalar or a high/low surrogate pair.
    fn unicode(&mut self) -> bool {
        match self.hex4() {
            Some(0xD800..=0xDBFF) => {
                self.literal(b"\\u") && matches!(self.hex4(), Some(0xDC00..=0xDFFF))
            }
            Some(0xDC00..=0xDFFF) | None => false,
            Some(_) => true,
        }
    }

    fn digits(&mut self) -> bool {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at > start
    }

    fn number(&mut self) -> bool {
        self.eat(b'-');
        if !(self.eat(b'0') || self.digits()) {
            return false;
        }
        if self.eat(b'.') && !self.digits() {
            return false;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            return self.digits();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_values() {
        for s in [
            "null",
            "true",
            "false",
            "0",
            "-0",
            "12",
            "-1.5e+10",
            "1E3",
            "0.25",
            "\"\"",
            "\"a\\n\\u00e9\\\"\\/\"",
            "\"\\ud83d\\ude00\"",
            "\"héllo 😀\"",
            "[]",
            "{}",
            " [ 1 , 2 ] ",
            "{\"a\":[1,{\"b\":null}],\"c\":\"d\"}",
            "\t\r\n{ }\n",
        ] {
            assert!(validate(s), "{s}");
        }
    }

    #[test]
    fn rejects_invalid_values() {
        for s in [
            "",
            " ",
            "nul",
            "truee",
            "01",
            "1.",
            ".5",
            "-",
            "1e",
            "1e+",
            "+1",
            "[1,]",
            "[,1]",
            "{\"a\"}",
            "{\"a\":}",
            "{a:1}",
            "{\"a\":1,}",
            "[1 2]",
            "\"abc",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\u12g4\"",
            "\"a\nb\"",
            "[1] 2",
            "{} {}",
            "'a'",
            "[",
            "]",
            "NaN",
        ] {
            assert!(!validate(s), "{s:?}");
        }
    }

    #[test]
    fn surrogates_must_pair() {
        assert!(validate("\"\\uD834\\uDD1E\""));
        assert!(!validate("\"\\uD834\""));
        assert!(!validate("\"\\uD834x\""));
        assert!(!validate("\"\\uD834\\u0041\""));
        assert!(!validate("\"\\uDD1E\""));
        assert!(!validate("\"\\uDD1E\\uD834\""));
    }

    #[test]
    fn depth_is_bounded() {
        let nest = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(validate(&nest(128)));
        assert!(!validate(&nest(129)));
        let objects = format!("{}1{}", "{\"a\":".repeat(129), "}".repeat(129));
        assert!(!validate(&objects));
    }

    #[test]
    fn conversions() {
        let json = RawJson::try_from(String::from(" {\"a\":1} ")).expect("valid");
        assert_eq!(json.as_str(), " {\"a\":1} ");
        assert_eq!(json.to_string(), " {\"a\":1} ");
        assert!(matches!(
            RawJson::try_from(Text::from_static("{")),
            Err(Error::Decode("invalid json"))
        ));
        assert_eq!(RawJson::from_static("[1]").as_str(), "[1]");
    }

    #[test]
    fn write_str_escapes_and_roundtrips() {
        let mut out = String::new();
        write_str(&mut out, "a\"b\\c\n\r\t\u{8}\u{c}\u{1}é😀/");
        assert_eq!(out, "\"a\\\"b\\\\c\\n\\r\\t\\b\\f\\u0001é😀/\"");
        assert!(validate(&out));
    }

    #[test]
    fn writer_places_separators() {
        let mut w = Writer::new();
        w.object()
            .key("model")
            .str("m\"1")
            .key("max_tokens")
            .uint(8192)
            .key("tools")
            .array()
            .object()
            .key("input")
            .raw(&RawJson::from_static("{\"a\": [1]}"))
            .end()
            .object()
            .end()
            .end()
            .key("stream")
            .raw(&RawJson::from_static("true"))
            .key("stop")
            .null()
            .key("list")
            .array()
            .str("a")
            .uint(2)
            .end()
            .end();
        let text = w.finish();
        assert_eq!(
            text,
            "{\"model\":\"m\\\"1\",\"max_tokens\":8192,\"tools\":[{\"input\":{\"a\": [1]}},{}],\"stream\":true,\"stop\":null,\"list\":[\"a\",2]}"
        );
        assert!(validate(&text));
    }
}
