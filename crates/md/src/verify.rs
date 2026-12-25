//! What must hold of every text. Lines are taken whole, so no cut of a
//! stream can matter; what is left is that nothing is lost, and that a line
//! in the making looks like the one it becomes.

use std::fmt::Write as _;

use super::{Look, Markdown, Tone};

/// The pieces of `text`, line by line: text alone.
fn plain(text: &str) -> String {
    let (mut md, mut out) = (Markdown::default(), String::new());
    for line in text.split('\n') {
        md.line(line, &mut |s, _| out.push_str(s));
        out.push('\n');
    }
    out
}

/// The same, with how each piece looks: `{b:bold}`.
fn styled(text: &str, open: bool) -> String {
    let (mut md, mut lines) = (Markdown::default(), Vec::new());
    let count = text.split('\n').count();
    for (i, line) in text.split('\n').enumerate() {
        let mut pieces: Vec<(String, Look)> = Vec::new();
        let out = &mut |s: &str, look| match pieces.last_mut() {
            _ if s.is_empty() => {}
            Some((text, l)) if *l == look => text.push_str(s),
            _ => pieces.push((s.to_owned(), look)),
        };
        if open && i + 1 == count {
            md.peek(line, out);
        } else {
            md.line(line, out);
        }
        let mut all = String::new();
        for (text, look) in pieces {
            let mut name = String::new();
            for (is, c) in [(look.strong, 'b'), (look.emph, 'i')] {
                if is {
                    name.push(c);
                }
            }
            name.push_str(match look.tone {
                Tone::Plain => "",
                Tone::Quiet => "q",
                Tone::Code => "c",
                Tone::Link => "l",
                Tone::String => "s",
                Tone::Number => "n",
                Tone::Added => "+",
                Tone::Removed => "-",
            });
            let _ = if name.is_empty() {
                write!(all, "{text}")
            } else {
                write!(all, "{{{name}:{text}}}")
            };
        }
        lines.push(all);
    }
    lines.join("\n")
}

fn words(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Whether an address may be its own text, which is shown once.
fn has_own_address(text: &str) -> bool {
    text.match_indices("](").any(|(at, _)| {
        let name = text[..at].rsplit('[').next();
        name.is_some_and(|name| !name.is_empty() && text[at + 2..].starts_with(name))
    })
}

/// Every letter and digit is shown, in order: only marks go.
fn prop_nothing_is_lost(text: &str) {
    if has_own_address(text) {
        return;
    }
    let shown = plain(text);
    assert_eq!(words(&shown), words(text), "{text:?} is {shown:?}");
    assert_eq!(shown.matches('\n').count(), text.split('\n').count());
}

/// A line in the making shows a beginning of what was written, and nothing
/// that will not be there: at most marks change when it is finished.
fn prop_peek_is_a_beginning(text: &str) {
    let (before, last) = text.rsplit_once('\n').unwrap_or(("", text));
    let mut md = Markdown::default();
    for line in before.split('\n') {
        md.line(line, &mut |_, _| {});
    }
    for (end, _) in last.char_indices() {
        let mut shown = String::new();
        let same = md;
        md.peek(&last[..end], &mut |s, _| shown.push_str(s));
        assert_eq!(md, same);
        if has_own_address(&last[..end]) {
            continue;
        }
        assert_eq!(words(&shown), words(&last[..end]), "{:?}", &last[..end]);
    }
}

const PIECES: [&str; 32] = [
    "*", "**", "_", "`", "```", "~~~", "|", "[", "](", ")", "a", "word", " ", "  ", "\n", "\n\n",
    "# ", "- ", "> ", "1. ", "\\", "/", ".", "é", "東", "\"", "'", "//", "42", "---", "|-", ":",
];

#[test]
fn any_text() {
    prop_peek_is_a_beginning("[word](word)");
    bolero::check!().with_type::<Vec<u8>>().for_each(|pieces| {
        let pieces = pieces
            .iter()
            .map(|&i| PIECES[usize::from(i) % PIECES.len()]);
        let text: String = pieces.collect();
        prop_nothing_is_lost(&text);
        prop_peek_is_a_beginning(&text);
    });
    bolero::check!().with_type::<String>().for_each(|text| {
        prop_nothing_is_lost(text);
        prop_peek_is_a_beginning(text);
    });
}

#[test]
fn marks_within_a_line() {
    for (text, want) in [
        ("a **b** c", "a {b:b} c"),
        ("*a* _b_ ***c***", "{i:a} {i:b} {bi:c}"),
        ("**a *b* c**", "{b:a }{bi:b}{b: c}"),
        ("**a `*b*` c**.", "{b:a }{bc:*b*}{b: c}."),
        ("**重要**文字", "{b:重要}文字"),
        ("`a b` ``c`d``", "{c:a b} {c:c`d}"),
        ("## The **big** `one`", "{b:The big }{bc:one}"),
        (r"\*a\* \d", r"*a* \d"),
        ("[the `x`](src/x.rs:3)", "{l:the }{c:x}{q: (src/x.rs:3)}"),
        ("see [a](b.c/d_(e)).", "see {l:a}{q: (b.c/d_(e))}."),
        ("[https://x.y](https://x.y)", "{l:https://x.y}"),
    ] {
        assert_eq!(styled(text, false), want, "{text}");
    }
}

/// What is no mark, or has no other to close it, stays as it came.
#[test]
fn what_is_no_mark() {
    for text in [
        "a * b * c",
        "2 ** 3 ** 4",
        "src/**/*.rs and lib/**/*.rs",
        "(**/*.rs, **/*.toml)",
        "*.rs and *.toml",
        "char *p, *q",
        "snake_case_name and __init__",
        "src/_a_/b",
        "**not closed",
        "*nor this",
        "`nor this",
        "list[0](x)",
        "[1] and [ ]",
        "[a](b.c",
        r"C:\dir\file",
        "#hashtag",
        "1. one",
        "",
    ] {
        assert_eq!(styled(text, false), text);
    }
}

#[test]
fn blocks() {
    for (text, want) in [
        ("- a\n  * b\n+ c", "{q:• }a\n  {q:• }b\n{q:• }c"),
        ("> a\n> > b", "{q:│ }a\n{q:│ │ }b"),
        ("---\n* * *", "{q:────────}\n{q:────────}"),
        (
            "```rust\nlet a = 1; // *b*\n\n```\n*c*",
            "{q:── rust}\nlet a = {n:1}; {q:// *b*}\n\n{q:──}\n{i:c}",
        ),
        ("````\n```\n````\na", "{q:──}\n```\n{q:──}\na"),
        (
            "~~~diff\n+a\n-b\n c\n~~~",
            "{q:── diff}\n{+:+a}\n{-:-b}\n c\n{q:──}",
        ),
    ] {
        assert_eq!(styled(text, false), want, "{text}");
    }
}

#[test]
fn code_has_strings_numbers_and_comments() {
    for (code, want) in [
        (
            r#"f("a\"b", 'c', x2, 0xff, 1.5..2)"#,
            r#"f({s:"a\"b"}, {s:'c'}, x2, {n:0xff}, {n:1.5}..{n:2})"#,
        ),
        ("don't 'a str, &'a str", "don't 'a str, &'a str"),
        ("curl https://x # why", "curl https://x {q:# why}"),
        ("#include <a>", "#include <a>"),
        ("say \"no", "say \"no"),
    ] {
        assert_eq!(
            styled(&format!("```\n{code}"), false),
            format!("{{q:──}}\n{want}")
        );
    }
    assert!(styled("```py\na // b", false).ends_with("\na // b"));
}

#[test]
fn tables_line_up_as_far_as_they_are_known() {
    let table = "| Name | `Size` | |\n|---|---:|-|\n| a \\| `b\\|` | **12** | x |\n\
        | longer name | 3 |\n| c | 4 |";
    let want = "{b:Name}    {q: │ }{bc:Size}    {q: │ }\n\
        {q:─────────┼──────────┼─────────}\n\
        a | {c:b|}  {q: │ }{b:12}      {q: │ }x\n\
        longer name{q: │ }3\n\
        c          {q: │ }4";
    assert_eq!(styled(table, false), want);
}

#[test]
fn a_line_in_the_making() {
    for (text, want) in [
        ("a **bo", "a {b:bo}"),
        ("a **bold*", "a {b:bold}"),
        ("a *b", "a *b"),
        ("a `co", "a {c:co}"),
        ("a `", "a "),
        ("*", ""),
        ("##", ""),
        ("-", ""),
        ("``", ""),
        ("```ru", "{q:── ru}"),
        ("[a](b", "{l:a}{q: (b)}"),
        ("```\n``", "{q:──}\n"),
        ("```\n\"a", "{q:──}\n{s:\"a}"),
        ("| a |\n|--", "{b:a}\n"),
        ("| a | b", "{b:a}       {q: │ }{b:b}"),
    ] {
        assert_eq!(styled(text, true), want, "{text}");
    }
}

/// Long lines of marks that nothing closes are read once, not once a mark.
#[test]
fn no_line_takes_long() {
    for piece in ["*a ", "`a ``", "**a ", "[a](", "_a *b ", "[", "| ", "`"] {
        let line = piece.repeat((16 << 10) / piece.len());
        let mut md = Markdown::default();
        let mut pieces = 0;
        md.peek(&line, &mut |_, _| pieces += 1);
        md.line(&line, &mut |_, _| pieces += 1);
        assert!(pieces < 100_000, "{piece}");
    }
}
