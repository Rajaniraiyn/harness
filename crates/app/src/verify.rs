//! Properties of the app's pure parts. Each `prop_*` is the single source
//! of truth; the bolero harnesses (L1 random inputs, L2 `mise run fuzz app
//! <name>`) only choose inputs.

use std::fmt::Write as _;

use paint::Style;

use crate::command;
use crate::completion::{Event, events_split};
use crate::json::{self, Message};
use crate::mention::{mention, mention_text, mentioned_path};
use crate::transcript::{Stream, line_text};

/// Any bytes: the extractor neither panics nor invents fields from nothing
/// it could not have read (a found string is at most the input's length,
/// unescaping never grows text beyond 3 bytes per input byte).
pub(crate) fn prop_json_total(doc: &[u8]) {
    let f = json::fields(doc);
    for s in [&f.content, &f.error].into_iter().flatten() {
        assert!(
            s.len() <= doc.len() * 3,
            "{} bytes from {}",
            s.len(),
            doc.len()
        );
    }
}

/// An escape never reads past its input, and `\u` agrees with std's UTF-16
/// decoder: a pair is one character, a lone surrogate is U+FFFD.
pub(crate) fn prop_escape(s: &[u8]) {
    let (_, used) = json::escape(s);
    assert!(used <= s.len());
}

/// See [`prop_escape`]: two code units, written as `\uXXXX\uXXXX`.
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
    assert_eq!(json::escape(&s), (want, used));
}

/// A string ends at its first quote not behind a backslash, and none is
/// missed or invented.
pub(crate) fn prop_split_string(s: &[u8]) {
    let mut escaped = false;
    let end = s.iter().position(|&b| {
        let ends = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        ends
    });
    match json::split_string(s) {
        Some((inside, rest)) => {
            assert_eq!(Some(inside.len()), end);
            assert_eq!(inside.len() + 1 + rest.len(), s.len());
        }
        None => assert_eq!(end, None),
    }
}

/// The encoder's string literal reads back exactly, at both known paths.
pub(crate) fn prop_json_round_trip(s: &str) {
    let mut lit = String::new();
    json::push_str(&mut lit, s);
    let err = format!("{{\"error\":{{\"message\":{lit}}}}}");
    assert_eq!(
        json::fields(err.as_bytes()).error.as_deref(),
        Some(s),
        "error path"
    );
    let delta = format!("{{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{lit}}}}}]}}");
    assert_eq!(
        json::fields(delta.as_bytes()).content.as_deref(),
        Some(s),
        "delta path"
    );
    // The request body is well-formed for the extractor too (no panic, and
    // a message's text cannot leak out as a field).
    let body = json::request(
        s,
        &[Message {
            role: "user",
            content: s.to_owned(),
        }],
    );
    assert_eq!(json::fields(body.as_bytes()), json::Fields::default());
}

/// An SSE body of `deltas` (then `[DONE]`) decodes to exactly the
/// non-empty deltas, wherever the body is cut.
pub(crate) fn prop_sse_split(deltas: &[String], cuts: &[usize]) {
    let mut body = String::new();
    for d in deltas {
        let mut lit = String::new();
        json::push_str(&mut lit, d);
        let _ = write!(
            body,
            "data: {{\"choices\":[{{\"delta\":{{\"content\":{lit}}}}}]}}\n\n"
        );
    }
    body.push_str("data: [DONE]\n\n");
    let mut want: Vec<Result<Event, String>> = deltas
        .iter()
        .filter(|d| !d.is_empty())
        .map(|d| Ok(Event::Text(d.clone())))
        .collect();
    want.push(Ok(Event::Done));
    assert_eq!(events_split(body.as_bytes(), cuts), want);
}

/// Any body bytes: the events do not depend on where the chunks end.
pub(crate) fn prop_sse_bytes(body: &[u8], cuts: &[usize]) {
    assert_eq!(
        events_split(body, cuts),
        events_split(body, &[]),
        "split {cuts:?}"
    );
}

/// What a mention inserts reads back as the same path, and an inserted
/// folder leaves the mention open on that folder.
pub(crate) fn prop_mention_round_trip(path: &str, quoted: bool) {
    if path.is_empty() || path.contains('"') {
        return;
    }
    let quote = if quoted { "\"" } else { "" };
    let ins = mention_text(path, quote);
    assert_eq!(mentioned_path(&ins), path, "{ins:?}");
    if path.ends_with('/') && !path.contains('@') {
        let open = mention(&ins).map(|(s, q, _)| (s, q));
        assert_eq!(open, Some((0, path)), "{ins:?}");
    }
}

/// Command parsing and the command menu are total; the menu replaces from
/// the line start and only offers commands.
pub(crate) fn prop_commands(text: &str, cursor: usize) {
    let _ = command::parse(text.trim());
    let cursor = cursor.min(text.len());
    if let Some((start, items)) = command::suggest(text, cursor) {
        assert_eq!(start, 0);
        for i in items {
            assert!(i.insert.starts_with('/'), "{:?}", i.insert);
        }
    }
}

/// ASCII streamed in any pieces wraps to the same lines as in one piece,
/// and no line is wider than the row.
pub(crate) fn prop_transcript(pieces: &[String], width: u8) {
    let width = usize::from(width % 40) + 1;
    let pieces: Vec<String> = pieces
        .iter()
        .map(|p| {
            p.chars()
                .filter(|c| c.is_ascii_graphic() || *c == ' ' || *c == '\n')
                .collect()
        })
        .collect();
    let run = |ps: &[String]| {
        let mut s = Stream::default();
        let mut out = Vec::new();
        for p in ps {
            s.push(p, width, Style::PLAIN, &mut out);
        }
        s.flush(Style::PLAIN, &mut out);
        out.iter().map(line_text).collect::<Vec<_>>()
    };
    let lines = run(&pieces);
    for l in &lines {
        assert!(l.len() <= width && !l.contains('\n'), "{l:?} in {width}");
    }
    assert_eq!(lines, run(&[pieces.concat()]), "pieces {pieces:?}");
}

#[cfg(test)]
mod harness {
    use super::*;

    #[test]
    fn json_total() {
        bolero::check!().for_each(prop_json_total);
    }

    #[test]
    fn json_escapes() {
        bolero::check!()
            .with_type::<(Vec<u8>, [u16; 2])>()
            .for_each(|(s, units)| {
                prop_escape(s);
                prop_split_string(s);
                prop_escape_utf16(*units);
            });
        for pair in [
            [0xd83d, 0xde00],
            [0xd800, 0x41],
            [0xdc00, 0xd800],
            [0xdbff, 0xdfff],
        ] {
            prop_escape_utf16(pair);
        }
    }

    #[test]
    fn json_round_trip() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|s| prop_json_round_trip(s));
    }

    #[test]
    fn sse_split() {
        bolero::check!()
            .with_type::<(Vec<String>, Vec<usize>)>()
            .for_each(|(d, c)| prop_sse_split(d, c));
    }

    #[test]
    fn sse_bytes() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<usize>)>()
            .for_each(|(b, c)| prop_sse_bytes(b, c));
    }

    #[test]
    fn mention_round_trip() {
        bolero::check!()
            .with_type::<(String, bool)>()
            .for_each(|(p, q)| prop_mention_round_trip(p, *q));
        for path in [
            "src/a.rs",
            "@notes.md",
            "my dir/a b.rs",
            "my dir/",
            "src/",
            "a ",
        ] {
            prop_mention_round_trip(path, false);
            prop_mention_round_trip(path, true);
        }
    }

    #[test]
    fn commands() {
        bolero::check!()
            .with_type::<(String, usize)>()
            .for_each(|(t, c)| prop_commands(t, *c));
    }

    #[test]
    fn transcript() {
        bolero::check!()
            .with_type::<(Vec<String>, u8)>()
            .for_each(|(p, w)| prop_transcript(p, *w));
        prop_transcript(&["abcde ".into(), "  x".into()], 4);
    }
}

/// The parts that read bytes. The walk over whole documents (recursion and
/// allocation, too much for CBMC) is left to `json_total`.
#[cfg(kani)]
mod proofs {
    use super::{prop_escape, prop_escape_utf16, prop_split_string};

    /// Every input of up to 12 bytes: longer than any escape.
    #[kani::proof]
    #[kani::unwind(6)]
    fn escape_stays_inside() {
        let s: [u8; 12] = kani::any();
        let n: usize = kani::any_where(|&n| n <= s.len());
        prop_escape(&s[..n]);
    }

    /// Every pair of UTF-16 code units.
    #[kani::proof]
    #[kani::unwind(6)]
    fn escape_is_utf16() {
        prop_escape_utf16(kani::any());
    }

    /// Every input of up to 12 bytes.
    #[kani::proof]
    #[kani::unwind(14)]
    fn strings_end_where_they_should() {
        let s: [u8; 12] = kani::any();
        let n: usize = kani::any_where(|&n| n <= s.len());
        prop_split_string(&s[..n]);
    }
}
