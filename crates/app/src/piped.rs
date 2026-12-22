//! Non-interactive mode: lines in, plain replies out (no escapes at all).

use std::fmt::Write as _;
use std::future::poll_fn;
use std::io;

use os::{TermEvent, Terminal};

use crate::agent::{Agent, Next};
use crate::command::{self, COMMANDS, Command};
use crate::{Caps, Config};

/// Status when any turn failed.
const FAILED: i32 = 1;

/// Read lines until EOF, answering each. With a first message, answer only
/// that and stop (stdin is not read).
pub(crate) async fn run(caps: Caps, config: Config) -> io::Result<i32> {
    let Caps { mut term, net, .. } = caps;
    let mut agent = Agent::new(config.agent, net);
    if let Some(msg) = config
        .first_message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        let ok = line(&mut *term, &mut agent, msg).await?.unwrap_or(true);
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
            match handle(&mut *term, &mut agent, &raw).await? {
                Some(ok) => failed |= !ok,
                None => return Ok(if failed { FAILED } else { 0 }),
            }
        }
        if closed {
            if !buf.is_empty() {
                let raw = std::mem::take(&mut buf);
                if let Some(ok) = handle(&mut *term, &mut agent, &raw).await? {
                    failed |= !ok;
                }
            }
            return Ok(if failed { FAILED } else { 0 });
        }
    }
}

async fn handle(
    term: &mut dyn Terminal,
    agent: &mut Agent,
    raw: &[u8],
) -> io::Result<Option<bool>> {
    let text = String::from_utf8_lossy(raw);
    line(term, agent, text.trim()).await
}

/// Answer one line. `Ok(None)`: the line asked to exit; `Ok(Some(ok))`.
async fn line(term: &mut dyn Terminal, agent: &mut Agent, line: &str) -> io::Result<Option<bool>> {
    if line.is_empty() {
        return Ok(Some(true));
    }
    match command::parse(line) {
        Some(Command::Exit) => return Ok(None),
        Some(Command::Help) => {
            let mut s = String::new();
            for c in COMMANDS {
                let args = if c.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", c.args)
                };
                let _ = writeln!(s, "/{}{args} - {}", c.name, c.help);
            }
            term.write(s.as_bytes())?;
            return Ok(Some(true));
        }
        Some(Command::Clear) => {
            agent.clear();
            return Ok(Some(true));
        }
        Some(Command::Model(None)) => {
            term.write(format!("model: {}\n", agent.model()).as_bytes())?;
            return Ok(Some(true));
        }
        Some(Command::Model(Some(name))) => {
            let ok = agent.set_model(name);
            let msg = if ok {
                format!("model: {name}\n")
            } else {
                "error: the echo agent has no models\n".to_owned()
            };
            term.write(msg.as_bytes())?;
            return Ok(Some(ok));
        }
        Some(Command::Unknown(w)) => {
            term.write(format!("error: unknown command /{w}\n").as_bytes())?;
            return Ok(Some(false));
        }
        None => {}
    }
    let mut turn = agent.start(line);
    let mut reply = String::new();
    let mut clean = String::new();
    loop {
        match poll_fn(|cx| turn.poll_next(cx)).await {
            Next::Text(t) => {
                reply.push_str(&t);
                clean.clear();
                plain(&t, &mut clean);
                term.write(clean.as_bytes())?;
            }
            Next::Done(r) => {
                let ok = r.is_ok();
                let mut tail = String::new();
                if !reply.is_empty() && !reply.ends_with('\n') {
                    tail.push('\n');
                }
                if let Err(e) = r {
                    tail.push_str("error: ");
                    plain(&e, &mut tail);
                    tail.push('\n');
                }
                term.write(tail.as_bytes())?;
                agent.finish(reply, ok);
                return Ok(Some(ok));
            }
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
