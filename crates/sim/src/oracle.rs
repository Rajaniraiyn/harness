//! End-of-run checks: what the user would see, against the ground truth
//! (the script and the servers' log).

use std::fmt::Write as _;

use screen::Screen;

use crate::scenario::{Flavor, NOISE_MODES, Piece, Session, Turn};
use crate::terminal::TermStats;
use crate::transport::{End, Exchange};
use crate::typist::TypistStats;

/// Everything a run produced.
#[derive(Debug)]
pub struct Outcome<'a> {
    /// The session.
    pub session: &'a Session,
    /// The app's result.
    pub exit: &'a Result<i32, String>,
    /// The screen after the run.
    pub screen: &'a Screen,
    /// The screen just before the final Ctrl+D.
    pub snapshot: Option<&'a Screen>,
    /// Terminal counters.
    pub term: &'a TermStats,
    /// Typist progress.
    pub typist: &'a TypistStats,
    /// The servers' record.
    pub exchanges: &'a [Exchange],
    /// Tasks whose poll panicked.
    pub panicked: &'a [u64],
}

/// Whitespace runs collapsed to one space, trimmed.
pub fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalized lines of `text` (empty ones dropped): what must appear, in order.
fn needles(text: &str) -> Vec<String> {
    text.split('\n')
        .map(normalize)
        .filter(|l| !l.is_empty())
        .collect()
}

fn message_needles(t: &Turn) -> Vec<String> {
    let mut out = Vec::new();
    for p in &t.pieces {
        if let Piece::Text(s) = p {
            out.extend(needles(s));
        }
    }
    out
}

/// The transcript as one normalized string, with the transcript row of
/// each logical line's start.
struct Transcript {
    text: String,
    starts: Vec<(usize, usize)>,
}

impl Transcript {
    fn of(screen: &Screen) -> Self {
        let mut text = String::new();
        let mut starts = Vec::new();
        for l in screen.lines() {
            let n = normalize(&l.text);
            if n.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            starts.push((text.len(), l.first_row));
            text.push_str(&n);
        }
        Self { text, starts }
    }

    fn row_of(&self, pos: usize) -> usize {
        match self.starts.binary_search_by(|&(s, _)| s.cmp(&pos)) {
            Ok(i) => self.starts[i].1,
            Err(0) => 0,
            Err(i) => self.starts[i - 1].1,
        }
    }

    fn count(&self, word: &str) -> usize {
        self.text.matches(word).count()
    }

    /// Find `needles` in order from `from`; the end of the last one.
    fn find_seq(&self, from: usize, needles: &[String]) -> Result<(usize, usize), String> {
        let mut pos = from;
        let mut first = None;
        for n in needles {
            let Some(i) = self.text[pos..].find(n.as_str()) else {
                return Err(n.clone());
            };
            first.get_or_insert(pos + i);
            pos += i + n.len();
        }
        Ok((first.unwrap_or(from), pos))
    }
}

/// Check `o`; every violated property as one line.
pub fn check(o: &Outcome<'_>) -> Vec<String> {
    let mut bad = Vec::new();
    let s = o.session;
    // Piped sessions exit 1 when any reply failed (app contract); an
    // interactive session ends with Ctrl+D: 0.
    let want = i32::from(s.flavor == Flavor::Piped && o.exchanges.iter().any(|e| !delivered(e)));
    match o.exit {
        Ok(code) if *code == want => {}
        Ok(code) => bad.push(format!("exit status {code}, want {want}")),
        Err(e) => bad.push(format!("app failed: {e}")),
    }
    if !o.panicked.is_empty() {
        bad.push(format!("tasks panicked: {:?}", o.panicked));
    }
    let interactive = s.flavor == Flavor::Interactive;
    if interactive && !o.typist.notes.iter().any(|(n, _)| n == "snapshot") {
        bad.push("the app exited before the script reached its end (no snapshot)".into());
    }
    modes(o, &mut bad);
    exchanges(o, &mut bad);
    transcript(o, &mut bad);
    bad
}

fn modes(o: &Outcome<'_>, bad: &mut Vec<String>) {
    let m = o.screen.modes();
    if m.bracketed_paste {
        bad.push("bracketed paste left on".into());
    }
    if m.kitty_flags() != 0 {
        bad.push(format!(
            "kitty keyboard flags left {} (stack {:?})",
            m.kitty_flags(),
            m.kitty
        ));
    }
    if m.sync {
        bad.push("synchronized output left on".into());
    }
    if !m.cursor_visible {
        bad.push("cursor left hidden".into());
    }
    if m.focus {
        bad.push("focus reporting left on".into());
    }
    for &n in NOISE_MODES {
        if m.other_mode(n) == Some(true) {
            bad.push(format!(
                "user text leaked as an escape: private mode {n} set"
            ));
        }
    }
    if o.session.flavor == Flavor::Piped {
        if !o.screen.marks().is_empty() || o.term.raw_enters != 0 {
            bad.push("piped session wrote terminal escapes (marks or raw mode)".into());
        }
        if o.screen.unknown_count() != 0 {
            bad.push(format!(
                "piped session wrote unknown escapes: {:?}",
                o.screen.unknown()
            ));
        }
    }
}

fn exchanges(o: &Outcome<'_>, bad: &mut Vec<String>) {
    let turns = &o.session.turns;
    if o.exchanges.len() != turns.len() {
        bad.push(format!(
            "{} exchanges for {} submitted messages",
            o.exchanges.len(),
            turns.len()
        ));
    }
    for (t, e) in turns.iter().zip(o.exchanges) {
        let i = e.index;
        if let Some(b) = &e.bad_body {
            bad.push(format!("exchange {i}: bad request body: {b}"));
        }
        if e.stream != Some(true) {
            bad.push(format!("exchange {i}: stream = {:?}", e.stream));
        }
        if let Some(m) = &e.model
            && *m != t.model
        {
            bad.push(format!("exchange {i}: model {m:?}, want {:?}", t.model));
        }
        if let Some(user) = &e.user {
            let hay = normalize(user);
            let mut pos = 0;
            for n in message_needles(t) {
                let Some(k) = hay[pos..].find(n.as_str()) else {
                    bad.push(format!("exchange {i}: request lacks {n:?} (sent {user:?})"));
                    break;
                };
                pos += k + n.len();
            }
        }
        if e.end.is_none() {
            bad.push(format!("exchange {i}: still running after the app exited"));
        }
    }
}

/// The server delivered the whole reply: it closed, or the reader stopped
/// at `[DONE]` and dropped the body before the close (at most the final
/// line ending unsent).
pub fn delivered(e: &Exchange) -> bool {
    e.status == Some(200)
        && match e.end {
            Some(End::Complete) => true,
            Some(End::Cancelled | End::Gone) => e.planned - e.pushed <= 1,
            _ => false,
        }
}

fn reply_complete(t: &Turn, e: Option<&Exchange>) -> bool {
    !t.cancel && e.is_some_and(delivered)
}

/// Collects transcript findings; with stale frames on the screen (a size
/// the app had not heard of yet — real terminals have the same race), rows
/// may be erased or misplaced, so only "shown too often" counts.
struct Sink<'a> {
    bad: &'a mut Vec<String>,
    strict: bool,
}

impl Sink<'_> {
    /// Something expected is missing or misplaced.
    fn missing(&mut self, m: String) {
        if self.strict {
            self.bad.push(m);
        }
    }

    /// Something shows that must not (always a failure).
    fn extra(&mut self, m: String) {
        self.bad.push(m);
    }
}

/// Row (in `tr`'s coordinates) where the last expected item of `checked`
/// starts: the snapshot is compared in its own rows (a later resize
/// reflows the final screen and shifts every row).
fn last_row_in(tr: &Transcript, checked: &[Turn], o: &Outcome<'_>, piped: bool) -> usize {
    let (mut last, mut pos) = (0, 0);
    for t in checked {
        if !piped {
            match tr.find_seq(pos, &message_needles(t)) {
                Ok((start, end)) => {
                    last = last.max(tr.row_of(start));
                    pos = end;
                }
                Err(_) => continue,
            }
        }
        let Some(e) = o.exchanges.get(t.exchange) else {
            continue;
        };
        if reply_complete(t, Some(e))
            && let Ok((start, end)) = tr.find_seq(pos, &needles(&e.plan.reply))
        {
            last = last.max(tr.row_of(start));
            pos = end;
        }
    }
    last
}

#[expect(clippy::too_many_lines, reason = "the transcript checks, in order")]
fn transcript(o: &Outcome<'_>, bad: &mut Vec<String>) {
    let mut bad = Sink {
        bad,
        strict: o.term.stale_writes == 0,
    };
    let tr = Transcript::of(o.screen);
    let turns = &o.session.turns;
    let first = if o.session.cleared_at_end {
        turns.len()
    } else {
        turns.iter().rposition(|t| t.cleared_before).unwrap_or(0)
    };
    let checked = &turns[first..];
    // Expected count of each nonce among the checked turns.
    let mut pos = 0;
    let piped = o.session.flavor == Flavor::Piped;
    for t in checked {
        let msg = message_needles(t);
        if piped {
            // Nothing echoes piped input; only the replies show.
        } else {
            let holders = checked
                .iter()
                .filter(|u| u.text().contains(t.nonce.as_str()));
            let want = holders.clone().count();
            let repeats = holders.clone().any(|u| u.may_repeat);
            let got = tr.count(&t.nonce);
            if got < want {
                bad.missing(format!(
                    "message nonce {} shown {got} times, want {want}",
                    t.nonce
                ));
            } else if got > want && !repeats && bad.strict {
                bad.extra(format!(
                    "message nonce {} shown {got} times, want {want}",
                    t.nonce
                ));
            }
            match tr.find_seq(pos, &msg) {
                Ok((_, end)) => pos = end,
                Err(n) => {
                    bad.missing(format!(
                        "message {} not shown in order: missing {n:?}",
                        t.nonce
                    ));
                    continue;
                }
            }
        }
        let e = o.exchanges.get(t.exchange);
        let Some(e) = e else { continue };
        let reply = needles(&e.plan.reply);
        let rn = reply
            .first()
            .and_then(|l| l.split(' ').next())
            .unwrap_or("");
        let got = if rn.is_empty() { 0 } else { tr.count(rn) };
        if reply_complete(t, Some(e)) {
            if got == 0 {
                bad.missing(format!("reply {rn} shown 0 times, want 1"));
            } else if got > 1 {
                bad.extra(format!("reply {rn} shown {got} times, want 1"));
            }
            match tr.find_seq(pos, &reply) {
                Ok((_, end)) => pos = end,
                Err(n) => bad.missing(format!(
                    "reply {rn} not shown in order after its message: missing {n:?}"
                )),
            }
        } else if got > 1 {
            bad.extra(format!("partial reply {rn} shown {got} times"));
        }
    }
    for t in &turns[..first] {
        let want = turns
            .iter()
            .filter(|u| u.text().contains(t.nonce.as_str()))
            .count();
        if tr.count(&t.nonce) > want && !t.may_repeat && bad.strict {
            bad.extra(format!(
                "message {} (before /clear) shown too often",
                t.nonce
            ));
        }
    }
    if let Some(snap) = o.snapshot {
        let last_row = last_row_in(&Transcript::of(snap), checked, o, piped);
        let rows = snap.size().1;
        let cur = snap.cursor_abs_row();
        // The prompt's OSC 133 `A`, unless a command is still marked running.
        let prompt = snap
            .marks()
            .iter()
            .rev()
            .find(|m| matches!(m.kind, 'A' | 'C'))
            .filter(|m| m.kind == 'A');
        if let Some(a) = prompt {
            if cur < a.row || cur >= a.row + rows {
                bad.missing(format!(
                    "before exit the cursor (row {cur}) is outside the prompt region starting at row {}",
                    a.row
                ));
            }
            if !checked.is_empty() && last_row >= a.row {
                bad.missing(format!(
                    "transcript reaches row {last_row}, not above the final prompt at row {}",
                    a.row
                ));
            }
        } else if !checked.is_empty() && last_row > cur {
            bad.missing(format!(
                "transcript reaches row {last_row}, below the cursor at row {cur} before exit"
            ));
        }
        if !snap.cursor().visible {
            bad.extra("before exit the cursor is hidden".into());
        }
    }
}

/// A readable dump of a screen (scrollback, rows, cursor, modes).
pub fn dump(screen: &Screen) -> String {
    let mut out = String::new();
    let (cols, rows) = screen.size();
    let _ = writeln!(
        out,
        "── screen {cols}x{rows}, scrollback {} ──",
        screen.scrollback().len()
    );
    for (i, l) in screen.scrollback_lines().iter().enumerate() {
        let _ = writeln!(out, "s{i:>4} │{l}");
    }
    let c = screen.cursor();
    for r in 0..rows {
        let mark = if r == c.row { '>' } else { ' ' };
        let _ = writeln!(out, "{mark}{r:>4} │{}", screen.row_text(r));
    }
    let _ = writeln!(
        out,
        "cursor {}:{} visible={} modes={:?}",
        c.row,
        c.col,
        c.visible,
        screen.modes()
    );
    let marks: Vec<String> = screen
        .marks()
        .iter()
        .map(|m| format!("{}@{}:{}", m.kind, m.row, m.col))
        .collect();
    let _ = writeln!(out, "marks {}", marks.join(" "));
    out
}
