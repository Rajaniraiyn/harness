//! Non-interactive mode: lines in, plain replies out (no escapes at all).

use std::future::poll_fn;
use std::io;

use agent::{Event, Outcome};
use os::{TermEvent, Terminal};

use crate::chat::Chat;
use crate::command::{self, COMMANDS, Command};
use crate::transcript::verdict;
use crate::{Caps, Config};

/// Status when any turn failed.
const FAILED: i32 = 1;

/// Read lines until EOF, answering each. With a first message, answer only
/// that and stop (stdin is not read).
pub(crate) async fn run(caps: Caps, config: Config) -> io::Result<i32> {
    let Caps {
        mut term,
        net,
        tools,
        ..
    } = caps;
    let mut chat = Chat::new(&config, net, tools);
    if let Some(msg) = config
        .first_message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        let ok = line(&mut *term, &mut chat, msg).await?.unwrap_or(true);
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
            match handle(&mut *term, &mut chat, &raw).await? {
                Some(ok) => failed |= !ok,
                None => return Ok(if failed { FAILED } else { 0 }),
            }
        }
        if closed {
            if !buf.is_empty() {
                let raw = std::mem::take(&mut buf);
                if let Some(ok) = handle(&mut *term, &mut chat, &raw).await? {
                    failed |= !ok;
                }
            }
            return Ok(if failed { FAILED } else { 0 });
        }
    }
}

async fn handle(term: &mut dyn Terminal, chat: &mut Chat, raw: &[u8]) -> io::Result<Option<bool>> {
    let text = String::from_utf8_lossy(raw);
    line(term, chat, text.trim()).await
}

/// Answer one line. `Ok(None)`: the line asked to exit; `Ok(Some(ok))`.
async fn line(term: &mut dyn Terminal, chat: &mut Chat, line: &str) -> io::Result<Option<bool>> {
    if line.is_empty() {
        return Ok(Some(true));
    }
    let mut ok = true;
    let mut say = |text: &str| {
        let mut clean = String::with_capacity(text.len() + 1);
        plain(text, &mut clean);
        clean.push('\n');
        term.write(clean.as_bytes())
    };
    match command::parse(line) {
        Some(Command::Exit) => return Ok(None),
        Some(Command::Help) => {
            for c in COMMANDS {
                say(&format!("{} - {}", c.usage(), c.help))?;
            }
        }
        Some(Command::Clear) => chat.clear(),
        Some(Command::Model(None)) => {
            say(&format!("model: {}", chat.model()))?;
            chat.discover();
            let errors = poll_fn(|cx| chat.poll_offers(cx)).await;
            for (id, _) in chat.offers() {
                say(&id)?;
            }
            for e in &errors {
                say(&format!("error: {e}"))?;
            }
            ok = errors.is_empty();
        }
        Some(Command::Model(Some(name))) => {
            ok = chat.select(name);
            say(&format!("model: {}", chat.model()))?;
        }
        Some(Command::Unknown(w)) => {
            ok = false;
            say(&format!("error: unknown command /{w}"))?;
        }
        None if !chat.start(line) => {
            ok = false;
            say(&format!("error: {}", chat.model()))?;
        }
        None => ok = answer(term, chat).await?,
    }
    Ok(Some(ok))
}

/// Write the reply as it comes: what the model says to the user, not its
/// reasoning or what its tools do.
async fn answer(term: &mut dyn Terminal, chat: &mut Chat) -> io::Result<bool> {
    let mut clean = String::new();
    let mut open = false;
    loop {
        clean.clear();
        let event = poll_fn(|cx| chat.poll_event(cx)).await;
        let end = !matches!(event, Event::Text(_) | Event::Thinking(_));
        if end && std::mem::take(&mut open) {
            clean.push('\n');
        }
        let mut done = None;
        match event {
            Event::Text(text) => {
                plain(&text, &mut clean);
                open = clean.chars().last().map_or(open, |c| c != '\n');
            }
            Event::Done(outcome) => {
                if let Some((line, _)) = verdict(&outcome) {
                    plain(&line, &mut clean);
                    clean.push('\n');
                }
                done = Some(outcome == Outcome::Finished);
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
    out.extend(
        s.chars()
            .filter(|&c| c == '\n' || c == '\t' || !c.is_control()),
    );
}
