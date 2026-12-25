//! Properties of the reader, the writer and the derived codecs. Each
//! `prop_*` is the single source of truth; the bolero and Kani harnesses only
//! choose inputs.

use crate::read;
use crate::write::{base64, plain_words};

/// An escape never reads past its input.
pub(crate) fn prop_escape(s: &[u8]) {
    assert!(read::escape(s).1 <= s.len());
}

/// `\u` agrees with std's UTF-16 decoder: a pair is one character, a lone
/// surrogate is U+FFFD.
pub(crate) fn prop_escape_utf16(units: [u16; 2]) {
    const HEX: &[u8; 16] = b"0123456789aBcDeF";
    let mut s = *b"u0000\\u0000";
    for (at, unit) in [1, 7].into_iter().zip(units) {
        for k in 0..4 {
            s[at + k] = HEX[usize::from(unit >> (12 - 4 * k)) & 15];
        }
    }
    let first = char::decode_utf16(units).next();
    let want = first.map_or(char::REPLACEMENT_CHARACTER, |c| {
        c.unwrap_or(char::REPLACEMENT_CHARACTER)
    });
    let used = if want.len_utf16() == 2 { 11 } else { 5 };
    assert_eq!(read::escape(&s), (want, used));
}

/// The word-at-a-time scan finds what a byte loop finds.
pub(crate) fn prop_plain(s: &[u8]) {
    let special = |&b: &u8| b < 0x20 || b == b'"' || b == b'\\';
    assert_eq!(
        plain_words(s),
        s.iter().position(special).unwrap_or(s.len())
    );
}

/// A string literal ends just after its first quote not behind a backslash,
/// and its inside holds no control byte.
pub(crate) fn prop_string(s: &[u8]) {
    if let Some((end, any)) = read::string(s, 0) {
        assert!(s[0] == b'"' && s[end - 1] == b'"' && end >= 2);
        let (mut escaped, mut seen) = (false, false);
        for &b in &s[1..end - 1] {
            assert!(b >= 0x20 && (escaped || b != b'"'));
            escaped = b == b'\\' && !escaped;
            seen |= escaped;
        }
        assert!(!escaped);
        assert_eq!(any, seen);
    }
}

/// A number is never empty, never runs past the input and ends in a digit.
pub(crate) fn prop_number(s: &[u8]) {
    if let Some(end) = read::number(s, 0) {
        assert!((1..=s.len()).contains(&end));
        assert!(s[end - 1].is_ascii_digit());
    }
}

/// Base64 digits give the bytes back.
pub(crate) fn prop_base64(group: &[u8]) {
    let digits = base64(group);
    let (bytes, n) = read::group_of(digits).expect("its own digits");
    assert_eq!(&bytes[..n], group);
    let pad = digits.iter().rev().take_while(|d| **d == b'=').count();
    assert_eq!(pad, 3 - group.len());
}

/// Four bytes are read as Base64 only if they are what is written for that.
pub(crate) fn prop_base64_strict(digits: [u8; 4]) {
    if let Some((bytes, n)) = read::group_of(digits) {
        assert_eq!(base64(&bytes[..n]), digits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decode, Encode, Raw, Schema, With, Writer, decode, encode};
    use std::borrow::Cow;

    /// One of everything the derives support.
    #[derive(Clone, Debug, PartialEq, Encode, Decode, bolero::TypeGenerator)]
    #[json(tag = "kind", name = "all")]
    struct All {
        first: Option<u64>,
        #[json(name = "se\"cond")]
        second: Option<String>,
        third: String,
        flag: bool,
        list: Vec<Tagged>,
        last: Option<Word>,
    }

    #[derive(Clone, Debug, PartialEq, Encode, Decode, bolero::TypeGenerator)]
    #[json(tag = "type")]
    enum Tagged {
        Unit,
        OneField {
            a: Option<bool>,
        },
        #[json(name = "x.y")]
        Named {
            r#type2: u64,
            b: Vec<String>,
        },
    }

    #[derive(Clone, Debug, PartialEq, Encode, Decode, Schema, bolero::TypeGenerator)]
    enum Word {
        First,
        SecondOne,
    }

    /// Everything reads back as it was written, through the generated code
    /// and as unchecked text.
    #[test]
    fn round_trip() {
        let check = bolero::check!();
        // Its lists of lists can take Miri many minutes otherwise.
        #[cfg(miri)]
        let check = check.with_max_len(1024);
        check.with_type::<All>().for_each(|v| {
            let text = encode(v);
            assert_eq!(decode::<All>(&text).as_ref(), Ok(v), "{text}");
            assert_eq!(decode::<Raw<'_>>(&text).map(Raw::text), Ok(&*text));
        });
    }

    /// Any text, any type: no panic; what one type accepts is JSON; and what
    /// was read, written and read again is the same.
    #[test]
    fn total() {
        const T: [&str; 32] = [
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"type\"",
            "\"kind\"",
            "\"third\"",
            "\"x.y\"",
            "\"unit\"",
            "\"flag\"",
            "\"list\"",
            "\"\\n\"",
            "1",
            "-0.5e+3",
            "true",
            "null",
            " ",
            "\"",
            "\\",
            "01",
            "\"first\"",
            "\"b\"",
            "\"type2\"",
            "\"one_field\"",
            "\"a\"",
            "{\"type\":\"unit\"}",
            "\"\\u0074ype\"",
            "false",
            "\u{e9}",
            "\"last\"",
        ];
        bolero::check!()
            .with_type::<(bool, Vec<u8>)>()
            .for_each(|(tokens, b)| {
                let doc: String = if *tokens {
                    b.iter().map(|b| T[usize::from(b & 31)]).collect()
                } else {
                    String::from_utf8_lossy(b).into_owned()
                };
                let raw = decode::<Raw<'_>>(&doc);
                assert!(raw.is_err_and(|e| e.at <= doc.len()) || raw.is_ok());
                if let Ok(v) = decode::<Tagged>(&doc) {
                    assert!(raw.is_ok());
                    assert_eq!(decode::<Tagged>(&encode(&v)), Ok(v));
                }
                if let Ok(v) = decode::<Vec<Option<Cow<'_, str>>>>(&doc) {
                    assert!(raw.is_ok());
                    assert_eq!(decode(&encode(&v)), Ok(v));
                }
            });
    }

    #[test]
    fn scanners() {
        bolero::check!()
            .with_type::<(Vec<u8>, [u16; 2], [u8; 3])>()
            .for_each(|(s, units, b)| {
                prop_escape(s);
                prop_escape_utf16(*units);
                prop_plain(s);
                prop_string(&[b"\"", s.as_slice()].concat());
                prop_number(s);
                (1..=3).for_each(|n| prop_base64(&b[..n]));
                let mut w = Writer::default();
                w.base64("", s);
                let text = w.finish();
                let digits = &text[1..text.len() - 1];
                assert_eq!(crate::from_base64(digits).as_ref(), Some(s));
            });
    }

    #[test]
    fn base64_strict() {
        const D: &[u8; 10] = b"AQgwz9+/=-";
        for n in 0..10_000 {
            prop_base64_strict([1000, 100, 10, 1].map(|p| D[n / p % 10]));
        }
    }

    #[test]
    fn strict() {
        for good in [
            "0",
            "-0",
            "1.5e-7",
            "\"\\ud83d\\ude00\"",
            " [ ] ",
            "{\"a\":[1,{}]}",
            "[1 , 2]",
        ] {
            assert!(decode::<Raw<'_>>(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "01",
            "1.",
            "+1",
            ".5",
            "1e",
            "tru",
            "[1,]",
            "{,}",
            "{\"a\"}",
            "{a:1}",
            "[1 2]",
            "\"\n\"",
            "\"\\x\"",
            "\"\\u12g4\"",
            "1 2",
            "{\"a\":1",
            "nan",
            "\u{a0}1",
        ] {
            assert!(decode::<Raw<'_>>(bad).is_err(), "{bad}");
        }
        let nest = |n: usize| ["[".repeat(n), "]".repeat(n)].concat();
        assert!(decode::<Raw<'_>>(&nest(read::MAX_DEPTH + 1)).is_ok());
        assert!(decode::<Raw<'_>>(&nest(read::MAX_DEPTH + 2)).is_err());
        assert!(decode::<Raw<'_>>(&"[".repeat(1 << 20)).is_err());
        assert!(decode::<Vec<u64>>("[1,2,]").is_err());
        assert!(decode::<Vec<u64>>("[,1]").is_err());
    }

    #[test]
    fn leniency_where_asked() {
        #[derive(Debug, PartialEq, Decode)]
        struct Lenient<'a> {
            #[json(default)]
            n: u64,
            #[json(default)]
            text: Cow<'a, str>,
            must: bool,
        }
        let read = |s| decode::<Lenient<'_>>(s);
        let got = read(r#"{"n":null,"x":[{}],"\u006dust":true,"text":"a\/\ud800"}"#);
        assert_eq!(
            got,
            Ok(Lenient {
                n: 0,
                text: "a/\u{fffd}".into(),
                must: true
            })
        );
        let e = read(r#"{"n":1}"#).expect_err("incomplete");
        assert_eq!(e.to_string(), "missing `must` at byte 7");
        assert_eq!(
            read(r#"{"n":-1}"#).map_err(|e| e.what),
            Err("expected a whole number")
        );
        assert_eq!(
            decode::<Word>("\"x\"").map_err(|e| e.what),
            Err("expected one of: first, second_one")
        );
        // Members may come in any order, and what is malformed behind those
        // that are wanted still counts. Of two, the last is taken.
        let any = |order: [&str; 4]| format!("[{{{}}},{{\"must\":false}}]", order.join(","));
        let (n, text, must) = (r#""n":5"#, r#""text":"a""#, r#""must":true"#);
        for text in [
            any([n, text, must, r#""x":1"#]),
            any([must, r#""x":[{"n":7}]"#, text, n]),
            any([text, r#""n":7"#, must, n]),
            any([r#""must":7"#, must, n, text]),
        ] {
            let got = decode::<Vec<Lenient<'_>>>(&text).expect("all of it is there");
            assert_eq!((got[0].n, &*got[0].text, got[0].must), (5, "a", true));
            assert_eq!((got.len(), got[1].must), (2, false), "{text}");
        }
        assert!(read(r#"{"n":1,"text":"","must":true,"x":}"#).is_err());
        assert!(read(r#"{"n":1,"text":"","must":true"#).is_err());
        // The tag may come last.
        let got = decode::<Tagged>(r#"{"type2":7,"b":[],"type":"x.y"}"#);
        assert_eq!(
            got,
            Ok(Tagged::Named {
                type2: 7,
                b: vec![]
            })
        );
    }

    #[test]
    fn schemas() {
        /// Not part of it.
        #[derive(Decode, Schema)]
        #[expect(dead_code, reason = "only its schema matters")]
        struct Input {
            /// What to "run",
            /// exactly.
            command: String,
            n: Option<u32x>,
            words: Vec<Word>,
        }
        #[expect(non_camel_case_types, reason = "an alias in a field")]
        type u32x = u64;
        let want = r#"{"type":"object","properties":{"command":{"description":"What to \"run\", exactly.","type":"string"},"n":{"type":"integer","minimum":0},"words":{"type":"array","items":{"type":"string","enum":["first","second_one"]}}},"required":["command","words"],"additionalProperties":false}"#;
        assert_eq!(Input::SCHEMA, want);
        assert!(decode::<Raw<'_>>(Input::SCHEMA).is_ok());
    }

    #[test]
    fn writers() {
        #[derive(Encode)]
        struct S<T> {
            list: T,
            pic: With<fn(&mut Writer)>,
        }
        let list = With(|w: &mut Writer| {
            w.lit("[");
            for n in 0..3u64 {
                n.encode(w);
            }
            w.lit("]");
        });
        let pic = With((|w| w.base64("data:,", b"hi\xff!")) as fn(&mut Writer));
        assert_eq!(
            encode(&S { list, pic }),
            r#"{"list":[0,1,2],"pic":"data:,aGn/IQ=="}"#
        );
        assert_eq!(
            encode("\u{1}\u{1f}\"\\\n\r\t\u{7f}\u{e9}"),
            "\"\\u0001\\u001f\\\"\\\\\\n\\r\\t\u{7f}\u{e9}\""
        );
        assert_eq!(encode(&[u64::MAX, 10][..]), "[18446744073709551615,10]");
        for bad in ["aGk", "aGk=aGk=", "aG=k", "a===", "aGl=", "aG k", "aGk=\n"] {
            assert_eq!(crate::from_base64(bad), None, "{bad}");
        }
    }
}

#[cfg(kani)]
mod proofs {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use super::*;
    use crate::write::special;

    fn any_slice<const N: usize>(buf: &[u8; N]) -> &[u8] {
        // From a byte, so the solver knows the upper bits are zero.
        let n: u8 = kani::any();
        let n = usize::from(n);
        kani::assume(n <= N);
        &buf[..n]
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn escape_stays_inside() {
        prop_escape(any_slice(&kani::any::<[u8; 12]>()));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn escape_is_utf16() {
        prop_escape_utf16(kani::any());
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn plain_is_the_byte_loop() {
        prop_plain(any_slice(&kani::any::<[u8; 17]>()));
    }

    /// `read::hex4` for proofs that do not use the number: whether four hex
    /// digits are at `at`, without the loop.
    fn hex4(s: &[u8], at: usize) -> Option<u32> {
        let four = at + 4 <= s.len()
            && s[at].is_ascii_hexdigit()
            && s[at + 1].is_ascii_hexdigit()
            && s[at + 2].is_ascii_hexdigit()
            && s[at + 3].is_ascii_hexdigit();
        four.then(kani::any)
    }

    /// The two agree, wherever `at` is.
    #[kani::proof]
    #[kani::unwind(6)]
    fn hex4_is_four_digits() {
        let buf: [u8; 6] = kani::any();
        let (s, at) = (any_slice(&buf), usize::from(kani::any::<u8>()));
        assert_eq!(read::hex4(s, at).is_some(), hex4(s, at).is_some());
    }

    /// For each place in the text of [`strings_end_where_they_should`], where
    /// the next byte is that does not stand for itself.
    static NEXT: [AtomicUsize; 11] = [const { AtomicUsize::new(0) }; 11];

    /// `plain` of the rest of that text, looked up. A loop inside the
    /// literal's own is unrolled for each of its rounds: this and [`hex4`]
    /// make the proof six times faster.
    fn plain(rest: &[u8]) -> usize {
        let at = NEXT[10].load(Relaxed) - rest.len();
        let n = NEXT[at].load(Relaxed) - at;
        assert!(n == rest.len() || special(rest[n]), "the rest of that text");
        n
    }

    #[kani::proof]
    #[kani::stub(crate::read::hex4, hex4)]
    #[kani::stub(crate::write::plain, plain)]
    #[kani::unwind(12)]
    fn strings_end_where_they_should() {
        let buf: [u8; 10] = kani::any();
        let s = any_slice(&buf);
        // The last entry is the text's length.
        let mut next = s.len();
        NEXT[10].store(next, Relaxed);
        for at in (0..10).rev() {
            if at < s.len() && special(buf[at]) {
                next = at;
            }
            NEXT[at].store(next, Relaxed);
        }
        prop_string(s);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn numbers_stay_inside() {
        prop_number(any_slice(&kani::any::<[u8; 8]>()));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn base64_is_invertible() {
        let b: [u8; 3] = kani::any();
        let n: usize = kani::any_where(|n| (1..=3).contains(n));
        prop_base64(&b[..n]);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn base64_is_strict() {
        prop_base64_strict(kani::any());
    }
}
