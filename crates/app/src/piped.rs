//! Non-interactive mode: lines in, plain replies out (no escapes at all).

use std::future::poll_fn;
use std::io;

use os::{TermEvent, Terminal};
use proto::{Ask, Choice, Event, Tell, words};

use crate::Caps;
use crate::core::Core;

/// Status when any turn failed.
const FAILED: u8 = 1;

/// Read lines until EOF, answering each. With a first message, answer only
/// that and stop (stdin is not read).
pub(crate) async fn run(caps: Caps, first: Option<&str>) -> io::Result<u8> {
    let Caps {
        mut term,
        hub,
        open,
        ..
    } = caps;
    let mut core = Core::open(hub, open).await?;
    let status = answer_all(&mut *term, &mut core, first).await;
    if status.is_ok() {
        core.ask(&Ask::Leave);
        // (It is not there any more if the last line said to leave.)
        while !matches!(core.next().await, Ok(Tell::Bye { .. }) | Err(_)) {}
        core.gone().await;
    }
    status
}

async fn answer_all(
    term: &mut dyn Terminal,
    core: &mut Core,
    first: Option<&str>,
) -> io::Result<u8> {
    if let Some(msg) = first {
        let ok = line(term, core, msg).await?.unwrap_or(true);
        return Ok(if ok { 0 } else { FAILED });
    }
    let mut failed = false;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let ev = poll_fn(|cx| term.poll_event(cx)).await?;
        let closed = match ev {
            TermEvent::Bytes(b) => {
                buf.extend_from_slice(&b);
                false
            }
            TermEvent::Inputs(inputs) => {
                for i in inputs {
                    match i {
                        vt::Input::Key(k) => match k.code {
                            vt::KeyCode::Char(c) => {
                                buf.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                            }
                            vt::KeyCode::Enter => buf.push(b'\n'),
                            _ => {}
                        },
                        vt::Input::Paste(t) => buf.extend_from_slice(t.as_bytes()),
                        _ => {}
                    }
                }
                false
            }
            TermEvent::Closed => true,
            _ => false,
        };
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = buf.drain(..=nl).collect();
            match handle(term, core, &raw).await? {
                Some(ok) => failed |= !ok,
                None => return Ok(if failed { FAILED } else { 0 }),
            }
        }
        if closed {
            if !buf.is_empty() {
                let raw = std::mem::take(&mut buf);
                if let Some(ok) = handle(term, core, &raw).await? {
                    failed |= !ok;
                }
            }
            return Ok(if failed { FAILED } else { 0 });
        }
    }
}

async fn handle(term: &mut dyn Terminal, core: &mut Core, raw: &[u8]) -> io::Result<Option<bool>> {
    let text = String::from_utf8_lossy(raw);
    line(term, core, text.trim()).await
}

/// Answer one line. `Ok(None)`: the line asked to exit; `Ok(Some(ok))`.
///
/// Of a reply, what the model says to the user is written as it comes, not
/// its reasoning or what its tools do.
async fn line(term: &mut dyn Terminal, core: &mut Core, line: &str) -> io::Result<Option<bool>> {
    if line.is_empty() {
        return Ok(Some(true));
    }
    core.enter(line.to_owned(), true);
    let mut out = String::new();
    // A question is open, and more is to be heard of it.
    let mut asked = false;
    // A line of the reply is not finished.
    let mut open = false;
    // An idle conversation is summed up: nobody asked for that.
    let mut idle = false;
    let mut ok = true;
    loop {
        out.clear();
        let tell = core.next().await?;
        let goes_on = match &tell {
            Tell::Event { event } => matches!(event, Event::Text { .. } | Event::Thinking { .. }),
            Tell::State { .. } | Tell::Model { .. } => true,
            _ => false,
        };
        if !goes_on && std::mem::take(&mut open) {
            out.push('\n');
        }
        let mut over = false;
        let mut say = |pieces: &[&str]| {
            for piece in pieces {
                plain(piece, &mut out);
            }
            out.push('\n');
        };
        match tell {
            Tell::State { .. } => over = !asked && !core.is_busy() && !core.owes(),
            Tell::Bye { .. } => return Ok(None),
            Tell::Note { text, failed: true } => {
                say(&["error: ", &text]);
                ok = false;
            }
            Tell::Note { text, .. } => say(&[&text]),
            Tell::Help { commands } => {
                for Choice { label, detail, .. } in &commands {
                    say(&["  ", label, "  ", detail]);
                }
            }
            Tell::Usage { context, usage } => say(&[&words::usage(context, usage)]),
            Tell::Question { nth, question } => {
                asked = question.more;
                let mut answer = None;
                if question.about == proto::SURE {
                    // Nobody is there to ask.
                    answer = question.choices.into_iter().next().map(|c| c.value);
                } else if !asked {
                    say(&[&question.prompt, &question.now]);
                    for c in &question.choices {
                        let label = if c.label == c.value { "" } else { "  " };
                        let text = if label.is_empty() { "" } else { &c.label };
                        let gap = if c.detail.is_empty() { "" } else { "  " };
                        say(&["  ", &c.value, label, text, gap, &c.detail]);
                    }
                }
                if !asked {
                    core.answer(nth, answer);
                }
            }
            Tell::Event { event } => match event {
                Event::Text { text } => {
                    plain(&text, &mut out);
                    open = out.chars().last().map_or(open, |c| c != '\n');
                }
                Event::Compacting { idle: by_itself } => idle = by_itself,
                Event::Compacted { .. } | Event::Done { .. } if std::mem::take(&mut idle) => {}
                Event::Compacted { from, to, .. } => say(&[&words::compacted(from, to)]),
                Event::Rewound { text, .. } => say(&[&words::rewound(&text)]),
                Event::Done {
                    error: Some(why), ..
                } => {
                    say(&[&why]);
                    ok = false;
                }
                _ => {}
            },
            _ => {}
        }
        if !out.is_empty() {
            term.write(out.as_bytes())?;
        }
        if over {
            return Ok(Some(ok));
        }
    }
}

/// `s` without control characters other than line feed and tab.
pub(crate) fn plain(s: &str, out: &mut String) {
    // Whole replies come through here, nearly always without any. (What
    // starts with C2 is U+0080 to U+00BF, the first half of it controls.)
    let suspect = |b| matches!(b, 0..=8 | 11..=31 | 0x7f | 0xc2);
    if !s.bytes().any(suspect) {
        return out.push_str(s);
    }
    let control = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
    for run in s.split(control) {
        out.push_str(run);
    }
}
