//! Properties of the app's pure parts. Each `prop_*` is the single source
//! of truth; the bolero harnesses (L1 random inputs, L2 `mise run fuzz app
//! <name>`) only choose inputs.

use paint::Line;
#[cfg(test)]
use paint::Style;
use proto::Event;

use crate::look::Look;
use crate::transcript::Transcript;

fn look(color: bool) -> Look {
    Look::new(None, color)
}

/// What a turn shows, in order: the lines it prints.
fn lines(events: impl IntoIterator<Item = Event>, color: bool) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut t = Transcript::new(look(color));
    let mut print = |l: &Line| lines.push(l.clone());
    for e in events {
        t.event(e, None, &mut print);
    }
    t.stop(None, &mut print);
    assert_eq!(t.live().text(), "", "nothing is left over");
    lines
}

fn shown(events: impl IntoIterator<Item = Event>, color: bool) -> Vec<String> {
    let lines = lines(events, color);
    lines.iter().map(|l| l.text().to_owned()).collect()
}

/// However prose was cut on its way, it looks the same. Without colors every
/// line comes out as it went in: only blank ones at the ends are gone, and
/// those that follow another (outside of code); and carriage returns before
/// line ends and at the beginning.
pub(crate) fn prop_prose(pieces: &[String]) {
    let said = |text: &String| Event::Text { text: text.clone() };
    let text = pieces.concat();
    for color in [false, true] {
        let whole = lines([said(&text)], color);
        assert_eq!(lines(pieces.iter().map(said), color), whole, "{text:?}");
        let blank = |l: &Line| l.text().trim().is_empty();
        if color {
            continue;
        }
        // (The first sets the reply apart.)
        assert!(whole.is_empty() || blank(&whole[0]));
        let body = text.trim_start_matches(['\n', '\r']);
        let mut want = body.split('\n').map(|l| l.trim_end_matches('\r'));
        for line in whole.iter().filter(|l| !blank(l)) {
            assert_eq!(want.find(|l| !l.trim().is_empty()), Some(line.text()));
        }
        assert!(want.all(|l| l.trim().is_empty()), "{text:?}: {whole:?}");
        if !text.contains("```") && !text.contains("~~~") {
            assert!(!whole.windows(2).any(|w| blank(&w[0]) && blank(&w[1])));
        }
    }
}

/// A tool's output, however it was cut: its first two lines and its last
/// three, and how many are missing (never just one: it is shown). Tools
/// running side by side show as if they ran one after the other.
pub(crate) fn prop_output(tools: &[Vec<String>], order: &[u8]) {
    let tools = &tools[..tools.len().min(4)];
    let start = |nth: usize| Event::Started {
        nth: nth as u64,
        title: format!("$ tool {nth}"),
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
    let together = shown(events, true);
    // One after the other, each in one piece.
    let mut apart = Vec::new();
    for (nth, pieces) in tools.iter().enumerate() {
        let all = pieces.concat();
        let lines = shown([start(nth), output(nth, &all), finish(nth)], true);
        assert_eq!(lines[0], "", "it is set apart");
        assert_eq!(lines[1], format!("\u{2713} $ tool {nth}"));
        apart.extend_from_slice(&lines[usize::from(nth > 0)..]);
        let lines = &lines[2..];
        // (Without the blank ones at its ends.)
        let mut said: Vec<&str> = all.lines().skip_while(|l| l.trim().is_empty()).collect();
        while said.last().is_some_and(|l| l.trim().is_empty()) {
            said.pop();
        }
        let mut want: Vec<String> = said.iter().map(|l| format!("  {l}")).collect();
        if said.len() > 6 {
            let more = format!("  \u{2026} {} more lines", said.len() - 5);
            want.splice(2..said.len() - 3, [more]);
        }
        assert_eq!(lines, want, "{all:?}");
    }
    assert_eq!(together, apart);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
    fn prose() {
        bolero::check!()
            .with_type::<Vec<String>>()
            .for_each(|p| prop_prose(p));
        prop_prose(&["\n\na\r".into(), "\n\nb".into()]);
        prop_prose(&["\r\0".into()]);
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
        let lines = shown([Event::Text { text: word.clone() }], false);
        assert!(lines.len() > 2 && lines.iter().all(|l| l.len() <= 16 << 10));
        assert_eq!(lines.concat(), word);
    }

    /// Of a call that ran, and what it printed.
    fn call(title: &str, output: &str, error: Option<&str>) -> Vec<String> {
        let title = title.to_owned();
        let text = output.to_owned();
        let error = error.map(str::to_owned);
        let mut lines = shown(
            [
                Event::Started { nth: 0, title },
                Event::Output { nth: 0, text },
                Event::Finished { nth: 0, error },
            ],
            true,
        );
        lines.remove(0);
        lines
    }

    #[test]
    fn a_failure_is_in_the_row() {
        let failed = call("$ make", "a\n\n[exit code: 2]\n", Some("a"));
        assert_eq!(failed, ["\u{2717} $ make  exit code: 2", "  a"]);
        let failed = call("$ make", "", Some("no such tool"));
        assert_eq!(failed, ["\u{2717} $ make  no such tool"]);
        assert_eq!(call("$ make", "a", Some("a")), ["\u{2717} $ make", "  a"]);
    }

    #[test]
    fn a_diff_is_counted() {
        let edit = call("edit a.rs", "@@ -1,2 +1,2 @@\n a\n-b\n+c\n+d\n", None);
        assert_eq!(edit[0], "\u{2713} edit a.rs  +2 -1");
        assert_eq!(
            edit[1..],
            ["  @@ -1,2 +1,2 @@", "   a", "  -b", "  +c", "  +d"]
        );
        assert_eq!(
            call("edit a.rs", "-b\n+c", None)[0],
            "\u{2713} edit a.rs  +1 -1"
        );
        let git = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-b\n+c\n\
                   diff --git a/y b/y\n--- a/y\n+++ b/y\n@@ -1 +0,0 @@\n-b\n";
        assert_eq!(
            call("$ git diff", git, None)[0],
            "\u{2713} $ git diff  +1 -2"
        );
        for (title, text) in [("$ ls -l a", "-rw-r--r-- a"), ("$ x", "total\n+a\n")] {
            assert_eq!(call(title, text, None)[0], format!("\u{2713} {title}"));
        }
        let long = "+a line\n".repeat(40);
        let long = call("edit a.rs", &long, None);
        assert_eq!((long.len(), &*long[13]), (26, "  \u{2026} 16 more lines"));
    }

    /// What the edit tool prints: all at once, no headers, several places.
    #[test]
    fn an_edit_shows_its_diff() {
        let diff = "@@ -3,3 +3,3 @@\n a\n--- old\n+-- new\n \n@@ -15,1 +15,2 @@\n-b\n+c\n+d\n";
        let events = [
            Event::Started {
                nth: 0,
                title: "edit a.sql".into(),
            },
            Event::Output {
                nth: 0,
                text: diff.into(),
            },
            Event::Finished {
                nth: 0,
                error: None,
            },
        ];
        let is = |text: &str, style| Line::new("  ", Style::PLAIN).with(text, style);
        let (bad, good) = (crate::look::BAD, crate::look::GOOD);
        let lines = lines(events, true);
        assert_eq!(lines[1].text(), "\u{2713} edit a.sql  +3 -2");
        assert_eq!(lines[4..6], [is("--- old", bad), is("+-- new", good)]);
        assert_eq!(lines.len(), 11);
    }

    /// The Linux console has few signs; what they say is the same.
    #[test]
    fn the_console_shows_what_its_font_has() {
        for (error, sign) in [(None, "\u{221a} "), (Some("no".to_owned()), "x ")] {
            let mut t = Transcript::new(Look::new(Some("linux"), true));
            let mut lines = Vec::new();
            let mut print = |l: &Line| lines.push(l.text().to_owned());
            let title = "$ make".to_owned();
            t.event(Event::Started { nth: 0, title }, None, &mut print);
            assert_eq!(t.notes()[0].text(), "* $ make");
            t.event(Event::Finished { nth: 0, error }, None, &mut print);
            assert!(lines[1].starts_with(&format!("{sign}$ make")), "{lines:?}");
        }
    }

    /// What runs is above the input; once it is over it is printed, in the
    /// order of the calls.
    #[test]
    fn running_calls_are_notes() {
        let mut t = Transcript::new(look(true));
        let mut lines = Vec::new();
        let mut print = |l: &Line| lines.push(l.text().to_owned());
        let sec = Duration::from_secs;
        for nth in 0..6 {
            let title = format!("$ {nth}");
            t.event(Event::Started { nth, title }, Some(sec(1)), &mut print);
        }
        let text = "one\ntwo\nthr".to_owned();
        t.event(Event::Output { nth: 0, text }, None, &mut print);
        t.event(
            Event::Finished {
                nth: 1,
                error: None,
            },
            Some(sec(3)),
            &mut print,
        );
        let notes = |t: &Transcript| -> Vec<String> {
            t.notes().iter().map(|l| l.text().to_owned()).collect()
        };
        assert_eq!(
            notes(&t),
            [
                "\u{25cf} $ 0",
                "  thr",
                "\u{2713} $ 1  2.0s",
                "\u{25cf} $ 2",
                "\u{25cf} $ 3",
                "  \u{2026} 2 more"
            ]
        );
        t.event(
            Event::Finished {
                nth: 0,
                error: None,
            },
            Some(sec(76)),
            &mut print,
        );
        t.stop(Some(sec(78)), &mut print);
        assert_eq!(notes(&t), ["\u{25cf} waiting"]);
        let printed: Vec<_> = lines.iter().filter(|l| l.contains('$')).collect();
        assert_eq!(printed[..2], ["\u{2713} $ 0  1m 15s", "\u{2713} $ 1  2.0s"]);
        assert_eq!(printed[2], "\u{2717} $ 2  1m 17s  stopped");
        assert_eq!(printed.len(), 6);
    }
}
