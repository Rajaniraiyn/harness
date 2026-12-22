//! Lower-level suites that run without the app, so a failure points at a
//! crate: `net` (client + scripted server: every byte under every split,
//! faults, native and total deadlines, backpressure, cancel) and `paint`
//! (decoder → editor → painter → screen, invariants after every step).

use std::future::poll_fn;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use edit::{Action, Editor, Outcome};
use net::{NetError, Request, TimeoutPhase};
use paint::{Painter, View};
use rt::sim::Sim;
use screen::Screen;

use crate::notify::Notify;
use crate::rng::Rng;
use crate::transport::{CLAUDE, End, ServerFaults, Shape, SimTransport};
use crate::world::{Report, panic_message};

pub(crate) fn report(
    seed: u64,
    sim: &Sim,
    failures: Vec<String>,
    transcript: Vec<String>,
) -> Report {
    let trace = sim.trace();
    Report {
        seed,
        failures,
        trace_hash: trace.hash(),
        steps: trace.steps(),
        virtual_time: sim.now().since_origin(),
        transcript,
        dump: String::new(),
        trace: trace.events().to_vec(),
        output: Vec::new(),
        session: String::new(),
        exchanges: String::new(),
        stale: false,
    }
}

/// What the client saw of one exchange.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// The body, to its end.
    Done(Vec<u8>),
    /// Status and body.
    Status(u16, String),
    /// `send` failed.
    SendErr(NetError),
    /// The body failed after this much.
    BodyErr(Vec<u8>, NetError),
    /// The consumer dropped the body after this much.
    Dropped(Vec<u8>),
}

async fn consume(client: &net::Client, drop_after: Option<usize>, slow: Option<Duration>) -> Seen {
    let req = Request::post(format!("{CLAUDE}/v1/messages"))
        .body(r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#);
    let resp = match client.send(req).await {
        Ok(r) => r,
        Err(e) => return Seen::SendErr(e),
    };
    let status = resp.status.as_u16();
    if status != 200 {
        return match resp.bytes().await {
            Ok(b) => Seen::Status(status, String::from_utf8_lossy(&b).into_owned()),
            Err(e) => Seen::BodyErr(Vec::new(), e),
        };
    }
    let mut body = resp.body;
    let mut got = Vec::new();
    let mut n = 0;
    while let Some(chunk) = poll_fn(|cx| body.poll_chunk(cx)).await {
        match chunk {
            Ok(chunk) => got.extend_from_slice(&chunk),
            Err(e) => return Seen::BodyErr(got, e),
        }
        n += 1;
        if drop_after.is_some_and(|k| n >= k) {
            return Seen::Dropped(got);
        }
        if let Some(d) = slow {
            rt::sleep(d).await;
        }
    }
    Seen::Done(got)
}

/// The `net` suite for one seed.
#[expect(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
pub fn net(seed: u64) -> Report {
    let mut rng = Rng::derive(seed, "net-suite");
    let sim = Sim::new(seed)
        .record(false)
        .time_limit(Duration::from_hours(48));
    let notify = Notify::new();
    let faults = ServerFaults {
        stall_max: Duration::from_secs(20),
        ..ServerFaults::SOME
    };
    let server = SimTransport::new(Rng::derive(seed, "net-server"), faults, notify);
    let idle = rng.chance(1, 2).then(|| rng.ms(200, 6000));
    let total = rng.chance(1, 3).then(|| rng.ms(500, 30_000));
    let client = server.client(|mut o| {
        if let Some(d) = idle {
            o = o.idle_timeout(d);
        }
        if let Some(d) = total {
            o = o.timeout(d);
        }
        o
    });
    let n = rng.urange(1, 8);
    let plans: Vec<(Option<usize>, Option<Duration>)> = (0..n)
        .map(|_| {
            let drop_after = rng.chance(1, 6).then(|| rng.urange(1, 10));
            let slow = rng.chance(1, 4).then(|| rng.ms(1, 200));
            (drop_after, slow)
        })
        .collect();
    if rng.chance(1, 4) {
        server.log().fix(0, Shape::Hang);
    }
    let log = server.log();
    let mut failures = Vec::new();
    let res = panic::catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            let mut results = Vec::new();
            let mut times = Vec::new();
            for (drop_after, slow) in &plans {
                let t0 = rt::now();
                let s = if total.is_none() && idle.is_none() {
                    // A hung head without deadlines: the caller gives up.
                    match rt::timeout(
                        Duration::from_hours(1),
                        consume(&client, *drop_after, *slow),
                    )
                    .await
                    {
                        Ok(s) => s,
                        Err(_) => Seen::SendErr(NetError::Cancelled),
                    }
                } else {
                    consume(&client, *drop_after, *slow).await
                };
                times.push(rt::now().saturating_duration_since(t0));
                results.push(s);
            }
            rt::sleep(Duration::from_millis(50)).await;
            (results, times)
        })
    }));
    let (outcomes, times) = match res {
        Ok(x) => x,
        Err(p) => {
            failures.push(format!("panic: {}", panic_message(&*p)));
            return report(seed, &sim, failures, Vec::new());
        }
    };
    let ex = log.exchanges();
    if ex.len() != outcomes.len() {
        failures.push(format!(
            "{} exchanges for {} requests",
            ex.len(),
            outcomes.len()
        ));
    }
    for (((e, s), took), (_, slow)) in ex.iter().zip(&outcomes).zip(&times).zip(&plans) {
        let i = e.index;
        if e.end.is_none() {
            failures.push(format!("exchange {i}: never ended ({s:?})"));
        }
        let timed_out = |phase| matches!(s, Seen::SendErr(NetError::Timeout { phase: p }) | Seen::BodyErr(_, NetError::Timeout { phase: p }) if *p == phase);
        // A slow reader still gets the frames queued before the deadline,
        // one sleep each, so only a prompt reader is bounded by it.
        if let Some(t) = total
            && slow.is_none()
            && *took > t + Duration::from_millis(1)
            && !matches!(s, Seen::Done(_) | Seen::Status(..) | Seen::Dropped(_))
        {
            failures.push(format!(
                "exchange {i}: took {took:?} past the total deadline {t:?}: {s:?}"
            ));
        }
        if timed_out(TimeoutPhase::Total)
            && total.is_none_or(|t| *took + Duration::from_millis(1) < t)
        {
            failures.push(format!(
                "exchange {i}: total timeout after {took:?} (limit {total:?})"
            ));
        }
        if timed_out(TimeoutPhase::Idle) && idle.is_none() {
            failures.push(format!("exchange {i}: idle timeout without an idle limit"));
        }
        match (&e.end, s) {
            (Some(End::Complete), Seen::Done(got)) => {
                if got[..] != e.body[..] {
                    failures.push(format!(
                        "exchange {i}: got {} bytes, sent {}",
                        got.len(),
                        e.body.len()
                    ));
                }
            }
            (_, Seen::Done(got)) => failures.push(format!(
                "exchange {i}: client done ({} bytes) but server {:?}",
                got.len(),
                e.end
            )),
            (_, Seen::Status(code, body)) => {
                if Some(*code) != e.status || !body.contains("\"error\"") {
                    failures.push(format!(
                        "exchange {i}: status {code} {body:?}, server {:?}",
                        e.status
                    ));
                }
            }
            (_, Seen::BodyErr(got, _) | Seen::Dropped(got)) => {
                if !e.body.starts_with(got) {
                    failures.push(format!(
                        "exchange {i}: the {} bytes got are not the first sent",
                        got.len()
                    ));
                }
            }
            (_, Seen::SendErr(_)) => {}
        }
        if matches!(s, Seen::Dropped(_))
            && !matches!(
                e.end,
                Some(End::Cancelled | End::Gone | End::Complete | End::Failed(_))
            )
        {
            failures.push(format!(
                "exchange {i}: drop not observed by the server: {:?}",
                e.end
            ));
        }
    }
    // Backpressure: a body far over the window with a slow consumer pauses
    // the server and still arrives whole.
    failures.extend(backpressure(seed));
    report(seed, &sim, failures, Vec::new())
}

/// A large streamed body read slowly: the core must pause the server, the
/// server must honour it, and every byte must arrive.
fn backpressure(seed: u64) -> Vec<String> {
    let sim = Sim::new(seed ^ 0x5eed);
    let notify = Notify::new();
    let server = SimTransport::new(
        Rng::derive(seed, "bp-server"),
        ServerFaults::NONE,
        Arc::clone(&notify),
    );
    server
        .log()
        .fix(0, Shape::Bulk(net::transport::HIGH_WATER * 3));
    let client = server.client(|o| o);
    let log = server.log();
    let got = sim.block_on(async {
        let resp = client.send(Request::get(CLAUDE)).await.expect("head");
        let mut body = resp.body;
        let mut n = 0usize;
        let mut rng = Rng::derive(seed, "bp");
        while let Some(chunk) = poll_fn(|cx| body.poll_chunk(cx)).await {
            n += chunk.map_or(0, |c| c.len());
            if rng.chance(1, 8) {
                rt::sleep(rng.ms(1, 30)).await;
            }
        }
        n
    });
    let e = &log.exchanges()[0];
    let mut bad = Vec::new();
    if got != e.body.len() {
        bad.push(format!("backpressure: got {got} of {} bytes", e.body.len()));
    }
    if e.pauses == 0 {
        bad.push("backpressure: the server was never paused".into());
    }
    if e.end != Some(End::Complete) {
        bad.push(format!("backpressure: ended {:?}", e.end));
    }
    bad
}

/// The `paint` suite for one seed: random keys through the decoder (bytes
/// split anywhere, deadlines on virtual time), the editor and the painter,
/// onto a screen, with resizes; invariants after every step.
pub fn paint(seed: u64) -> Report {
    let mut rng = Rng::derive(seed, "paint-suite");
    let sim = Sim::new(seed);
    let mut failures = Vec::new();
    let res = panic::catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            let (mut cols, mut rows) = (rng.urange(8, 120), rng.urange(3, 40));
            let mut screen = Screen::new(cols, rows);
            screen.set_reflow(true);
            let mut painter = Painter::new(if rng.chance(1, 2) {
                paint::Caps::ALL
            } else {
                paint::Caps::PLAIN
            });
            let mut ed = Editor::new();
            let mut out = Vec::new();
            let mut submitted: Vec<String> = Vec::new();
            let steps = rng.urange(10, 300);
            for _ in 0..steps {
                let action = random_action(&mut rng);
                if rng.chance(1, 20) {
                    cols = rng.urange(4, 160);
                    rows = rng.urange(2, 50);
                    screen.resize(cols, rows);
                }
                match ed.apply(action) {
                    Outcome::Submit(line) => {
                        frame(&mut painter, &ed, (cols, rows), &mut out, true);
                        submitted.push(line);
                        ed.new_line();
                    }
                    Outcome::Interrupt => {
                        painter.leave(&mut out);
                        ed.new_line();
                    }
                    _ => {}
                }
                ed.check();
                frame(&mut painter, &ed, (cols, rows), &mut out, false);
                painter.check();
                // Split the frame anywhere, as a pty may.
                let mut rest = &out[..];
                while !rest.is_empty() {
                    let n = rng.urange(1, rest.len());
                    screen.feed(&rest[..n]);
                    rest = &rest[n..];
                }
                out.clear();
                screen.check();
                let (_, pc) = painter.cursor();
                if painter.has_region() && screen.cursor().col != pc.min(cols - 1) {
                    return Err(format!(
                        "cursor column {} on screen, painter says {pc} ({cols}x{rows})",
                        screen.cursor().col
                    ));
                }
                rt::sleep(rng.ms(0, 50)).await;
            }
            Ok((screen.transcript(), submitted))
        })
    }));
    match res {
        Ok(Ok((t, _))) => report(seed, &sim, failures, t),
        Ok(Err(e)) => {
            failures.push(e);
            report(seed, &sim, failures, Vec::new())
        }
        Err(p) => {
            failures.push(format!("panic: {}", panic_message(&*p)));
            report(seed, &sim, failures, Vec::new())
        }
    }
}

fn frame(
    p: &mut Painter,
    ed: &Editor,
    (cols, rows): (usize, usize),
    out: &mut Vec<u8>,
    finish: bool,
) {
    let tokens: Vec<paint::Token<'_>> = ed
        .tokens()
        .iter()
        .map(|t| paint::Token {
            range: t.range(),
            label: t.label(),
        })
        .collect();
    let view = View {
        prompt: "› ",
        text: ed.text(),
        cursor: ed.cursor(),
        tokens: &tokens,
        placeholder: "message",
        ..View::default()
    };
    let size = paint::Size::new(cols as u16, rows as u16);
    if finish {
        p.finish(&view, size, out);
    } else {
        p.frame(&view, size, out);
    }
}

fn random_action(rng: &mut Rng) -> Action {
    const TEXT: &[&str] = &["a", "b", " ", "é", "日", "🙂", "e\u{301}", "\t", "x"];
    match rng.below(30) {
        0..=11 => {
            let s = rng.pick(TEXT);
            let mut c = s.chars();
            match (c.next(), c.next()) {
                (Some(ch), None) => Action::Insert(ch),
                _ => Action::InsertText((*s).to_owned()),
            }
        }
        12 => Action::Newline,
        13 => Action::DeleteLeft,
        14 => Action::DeleteRight,
        15 => Action::MoveLeft,
        16 => Action::MoveRight,
        17 => Action::MoveUp,
        18 => Action::MoveDown,
        19 => Action::MoveLineStart,
        20 => Action::MoveLineEnd,
        21 => Action::KillWordLeft,
        22 => Action::Yank,
        23 => Action::Undo,
        24 => Action::Redo,
        25 => Action::Transpose,
        26 if rng.chance(1, 4) => Action::Accept,
        27 => Action::InsertText(
            "long pasted text that wraps around the screen ".repeat(rng.urange(1, 4)),
        ),
        28 if rng.chance(1, 6) => Action::Interrupt,
        _ => Action::MoveBufEnd,
    }
}
