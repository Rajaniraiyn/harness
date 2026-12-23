//! Non-interactive mode: lines in, plain replies out (no escapes at all).

use std::future::poll_fn;
use std::io;

use os::{TermEvent, Terminal};
use paint::Span;
use proto::{Ask, Event, Tell};

use crate::Caps;
use crate::command::{self, Id, Then};
use crate::core::Core;
use crate::transcript::{self, Print};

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
    core.leave(true).await;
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
async fn line(term: &mut dyn Terminal, core: &mut Core, line: &str) -> io::Result<Option<bool>> {
    if line.is_empty() {
        return Ok(Some(true));
    }
    let mut out = String::new();
    let mut print = |line: &[Span<'_>]| {
        for span in line {
            plain(span.text, &mut out);
        }
        out.push('\n');
    };
    let mut ok = true;
    let mut fail = |print: Print<'_>, why: &str| {
        print(&[Span::plain("error: "), Span::plain(why)]);
        ok = false;
    };
    let Some(command) = command::parse(line) else {
        core.say(line, true);
        return answer(term, core).await.map(Some);
    };
    match command::run(&command, core, &mut print) {
        Then::Exit(_) => return Ok(None),
        Then::Keys => {}
        Then::Failed(why) => fail(&mut print, &why),
        Then::Wait => loop {
            match core.next().await? {
                Tell::Answer { error: Some(why) } => fail(&mut print, &why),
                Tell::Answer { error: None } => {
                    let model = crate::core::title(&core.model);
                    print(&[Span::plain("model: "), Span::plain(&model)]);
                }
                // Nobody is there to ask.
                Tell::Sure { to, .. } => {
                    core.request(&Ask::Change { to, sure: true });
                    continue;
                }
                Tell::Event {
                    event: Event::Compacted { from, to, .. },
                } => print(&[Span::plain(&transcript::compacted(from, to))]),
                Tell::Event {
                    event: Event::Done { error, .. },
                } => fail(&mut print, &error.unwrap_or_default()),
                Tell::Usage { context, usage } => {
                    print(&[Span::plain(&transcript::usage(context, usage))]);
                }
                Tell::Event {
                    event: Event::Rewound { text, .. },
                } => print(&[Span::plain(&transcript::rewound(&text))]),
                Tell::Event {
                    event: Event::Cleared,
                }
                | Tell::Opened { .. } => {}
                _ => continue,
            }
            break;
        },
        Then::Pick(id) => {
            // (Asked for already, unless they are known.)
            while id == Id::Model && core.offers.is_empty() {
                if let Tell::Offers { errors, .. } = core.next().await? {
                    for e in &errors {
                        fail(&mut print, e);
                    }
                    break;
                }
            }
            if matches!(id, Id::Resume | Id::Rewind) {
                fail(&mut print, "it takes a number, or a terminal to choose in");
            }
            command::state(id, core, &mut print);
        }
    }
    term.write(out.as_bytes())?;
    Ok(Some(ok))
}

/// Write the reply as it comes: what the model says to the user, not its
/// reasoning or what its tools do.
async fn answer(term: &mut dyn Terminal, core: &mut Core) -> io::Result<bool> {
    let mut clean = String::new();
    let mut open = false;
    // (Before that, an idle conversation may be summed up.)
    let mut heard = false;
    loop {
        clean.clear();
        let Tell::Event { event } = core.next().await? else {
            continue;
        };
        let end = !matches!(event, Event::Text { .. } | Event::Thinking { .. });
        if end && std::mem::take(&mut open) {
            clean.push('\n');
        }
        let mut done = None;
        match event {
            Event::Text { text } => {
                plain(&text, &mut clean);
                open = clean.chars().last().map_or(open, |c| c != '\n');
            }
            Event::Said { .. } => heard = true,
            Event::Done { error, .. } if heard => {
                if let Some(line) = &error {
                    plain(line, &mut clean);
                    clean.push('\n');
                }
                done = Some(error.is_none());
            }
            _ => {}
        }
        if !clean.is_empty() {
            term.write(clean.as_bytes())?;
        }
        if let Some(ok) = done {
            return Ok(ok);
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
