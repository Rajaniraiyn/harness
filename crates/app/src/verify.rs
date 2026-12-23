//! Properties of the app's pure parts. Each `prop_*` is the single source
//! of truth; the bolero harnesses (L1 random inputs, L2 `mise run fuzz app
//! <name>`) only choose inputs.

use proto::Event;

use crate::command;
use crate::mention::{mention, mention_text, mentioned_path};
use crate::transcript::Transcript;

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
    if let Some((start, items)) = command::suggest(text, cursor, |_| Vec::new()) {
        assert_eq!(start, 0);
        for i in items {
            assert!(i.insert.starts_with('/'), "{:?}", i.insert);
        }
    }
}

/// What a turn shows, in order: printed lines, then the live one.
fn shown(events: impl IntoIterator<Item = Event>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut t = Transcript::default();
    let mut print = |l: &[paint::Span<'_>]| lines.push(l.iter().map(|s| s.text).collect());
    for e in events {
        t.event(e, &mut print);
    }
    t.stop(&mut print);
    assert_eq!(t.live().text, "", "nothing is left over");
    lines
}

/// Prose comes out as it went in, line by line, however it was cut: only
/// the empty lines it starts with are gone, and carriage returns before
/// line ends. A line leaves in one piece unless it is huge.
pub(crate) fn prop_prose(pieces: &[String]) {
    let text = pieces.concat();
    let lines = shown(pieces.iter().cloned().map(|text| Event::Text { text }));
    let text = text.trim_start_matches(['\n', '\r']);
    let mut want: Vec<_> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_owned())
        .collect();
    if text.ends_with('\n') || text.is_empty() {
        want.pop();
    } else if let Some(last) = text.rsplit('\n').next() {
        last.clone_into(want.last_mut().expect("a line"));
    }
    assert_eq!(lines, want);
}

/// A tool's output, however it was cut: its first three lines and its last
/// three, and how many are missing (never just one: it is shown). Tools
/// running side by side show as if they ran one after the other.
pub(crate) fn prop_output(tools: &[Vec<String>], order: &[u8]) {
    let tools = &tools[..tools.len().min(4)];
    let start = |nth: usize| Event::Started {
        nth: nth as u64,
        title: format!("tool {nth}"),
    };
    let finish = |nth: usize| Event::Finished {
        nth: nth as u64,
        error: None,
    };
    let output = |nth: usize, text: &String| Event::Output {
        nth: nth as u64,
        text: text.clone(),
    };
    // Side by side: `order` picks whose turn it is.
    let mut left: Vec<_> = tools.iter().map(|t| t.iter()).collect();
    let mut events: Vec<Event> = (0..tools.len()).map(start).collect();
    let mut open: Vec<usize> = (0..tools.len()).collect();
    let mut order = order.iter();
    while !open.is_empty() {
        let at = usize::from(order.next().copied().unwrap_or(0)) % open.len();
        match left[open[at]].next() {
            Some(text) => events.push(output(open[at], text)),
            None => events.push(finish(open.remove(at))),
        }
    }
    let together = shown(events);
    // One after the other, each in one piece.
    let mut apart = Vec::new();
    for (nth, pieces) in tools.iter().enumerate() {
        if nth > 0 {
            apart.push(String::new());
        }
        let all = pieces.concat();
        let lines = shown([start(nth), output(nth, &all), finish(nth)]);
        let count = all.lines().count();
        let more = lines.iter().any(|l| l.starts_with("  \u{2026} "));
        assert_eq!(count > 7, more, "{count} lines: {lines:?}");
        if !more {
            assert_eq!(lines.len(), count + 1, "{lines:?}");
        }
        assert!(lines.len() <= 8, "{lines:?}");
        let ends = |shown: &str, said: &str| {
            let said = said.trim_end_matches('\r');
            said.len() >= 1_000 || shown.trim_start().ends_with(said.trim_start())
        };
        for (shown, said) in lines[1..].iter().zip(all.lines()).take(3) {
            assert!(ends(shown, said), "{said:?}: {lines:?}");
        }
        for (shown, said) in lines[1..].iter().rev().zip(all.lines().rev()).take(3) {
            assert!(ends(shown, said), "{said:?}: {lines:?}");
        }
        apart.extend(lines);
    }
    assert_eq!(together, apart);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character: alone, and between others.
    #[test]
    fn plain_leaves_out_controls_only() {
        for c in '\0'..='\u{2fff}' {
            for around in ["", "a\u{e9}\n"] {
                let kept = c == '\n' || c == '\t' || !c.is_control();
                let mut out = String::new();
                crate::piped::plain(&format!("{around}{c}{around}"), &mut out);
                let c = if kept { c.to_string() } else { String::new() };
                assert_eq!(out, format!("{around}{c}{around}"));
            }
        }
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
    fn prose() {
        bolero::check!()
            .with_type::<Vec<String>>()
            .for_each(|p| prop_prose(p));
        prop_prose(&["\n\na\r".into(), "\n\nb".into()]);
    }

    /// Text that is mostly line breaks.
    #[test]
    fn output() {
        const PIECES: [&str; 6] = ["\n", "a", "b c\n", "\n\n", "\r\n", "  x\n"];
        type Input = (Vec<Vec<Vec<u8>>>, Vec<u8>);
        bolero::check!()
            .with_type::<Input>()
            .for_each(|(tools, order)| {
                let piece = |p: &Vec<u8>| -> String {
                    let pieces = p.iter().map(|&i| PIECES[usize::from(i) % 6]);
                    pieces.collect()
                };
                let tools: Vec<Vec<String>> =
                    (tools.iter().map(|t| t.iter().map(piece).collect())).collect();
                prop_output(&tools, order);
            });
        // Every length around the cut, the last line finished or not.
        for n in 0..16 {
            let whole = "a line\n".repeat(n);
            prop_output(&[vec![whole.clone()], vec![whole, "end".into()]], &[0, 1]);
        }
    }

    #[test]
    fn a_huge_line_goes_out_in_pieces() {
        let word = "word ".repeat(10_000);
        let lines = shown([Event::Text { text: word.clone() }]);
        assert!(lines.len() > 1 && lines.iter().all(|l| l.len() <= 16 << 10));
        assert_eq!(lines.concat(), word);
    }
}
