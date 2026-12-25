//! End-of-run checks: what the user would see, against the ground truth
//! (the script and the servers' log).

use std::fmt::Write as _;

use screen::Screen;

use crate::scenario::{Flavor, NOISE_MODES, Piece, Session, Turn};
use crate::terminal::TermStats;
use crate::tool::Call;
use crate::transport::{Exchange, ToolRun};
use crate::typist::TypistStats;

/// Everything a run produced.
#[derive(Debug)]
pub struct Outcome<'a> {
    /// The session.
    pub session: &'a Session,
    /// The app's result.
    pub exit: &'a Result<u8, String>,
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
    /// Every tool run.
    pub tools: &'a [ToolRun],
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
    let failed = (0..s.turns.len()).any(|t| {
        let last = o.exchanges.iter().rfind(|e| e.turn == t);
        last.is_none_or(|e| !e.delivered() || e.plan.script.cut)
    });
    let want = u8::from(s.flavor == Flavor::Piped && failed);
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
    for (t, turn) in s.turns.iter().enumerate() {
        exchanges(o, t, turn, &mut bad);
    }
    tools(o, &mut bad);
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

/// The requests of turn `t`: what each says, and that there is one after
/// the other for a reason.
fn exchanges(o: &Outcome<'_>, t: usize, turn: &Turn, bad: &mut Vec<String>) {
    let turns = &o.session.turns;
    let count = o.exchanges.last().map_or(0, |e| e.turn + 1);
    if t == 0 && count != turns.len() {
        bad.push(format!(
            "{count} turns for {} submitted messages",
            turns.len()
        ));
    }
    // What was said since the last `/clear`.
    let from = turns[..=t].iter().rposition(|t| t.cleared_before);
    let said = &turns[from.unwrap_or(0)..=t];
    let mut before: Option<&Exchange> = None;
    let (mut retries, mut lengths) = (0, 0);
    for e in o.exchanges.iter().filter(|e| e.turn == t) {
        let i = e.index;
        let asked = match &e.asked {
            Ok(asked) => asked,
            Err(why) => {
                bad.push(format!("exchange {i}: bad request body: {why}"));
                continue;
            }
        };
        if !asked.stream {
            bad.push(format!("exchange {i}: asks for no stream"));
        }
        let provider = if e.request.contains(crate::transport::CLAUDE) {
            "anthropic"
        } else {
            "openai"
        };
        let model = format!("{provider}/{}", asked.model);
        if model != turn.model {
            bad.push(format!(
                "exchange {i}: model {model:?}, want {:?}",
                turn.model
            ));
        }
        if asked.effort.as_deref() != turn.effort {
            bad.push(format!(
                "exchange {i}: effort {:?}, want {:?}",
                asked.effort, turn.effort
            ));
        }
        users(i, &asked.users, said, bad);
        // Why it was sent, and with what results.
        let results = &asked.results;
        match before {
            Some(b) if b.delivered() => {
                let calls = &b.plan.calls;
                let answered = calls.iter().zip(results).all(|(c, r)| c.answered_by(r));
                if b.plan.script.cut {
                    lengths += 1;
                    if lengths > agent::MAX_LENGTHS || e.note.as_deref() != Some(agent::LENGTH) {
                        bad.push(format!("exchange {i}: {:?} after {lengths} cut", e.note));
                    }
                } else if calls.is_empty() {
                    bad.push(format!("exchange {i}: nothing was left to ask"));
                } else if calls.len() != results.len() || !answered {
                    bad.push(format!("exchange {i}: results {results:?} for {calls:?}"));
                }
                if !b.plan.script.cut {
                    lengths = 0;
                }
                retries = 0;
            }
            Some(b) => {
                if !b.transient() {
                    bad.push(format!("exchange {i}: asks again after {:?}", b.end));
                }
                if !carries_on(b, e, results.is_empty()) {
                    bad.push(format!("exchange {i}: a retry asks something else"));
                }
                retries += 1;
                if retries > agent::MAX_RETRIES {
                    bad.push(format!("exchange {i}: retry {retries}"));
                }
            }
            None if !results.is_empty() => {
                bad.push(format!("exchange {i}: results {results:?} of nothing"));
            }
            None => {}
        }
        if e.end.is_none() {
            bad.push(format!("exchange {i}: still running after the app exited"));
        }
        before = Some(e);
    }
    let Some(last) = before.filter(|_| !turn.cancel) else {
        return;
    };
    let i = last.index;
    if last.delivered() && !last.plan.calls.is_empty() {
        bad.push(format!("exchange {i}: its tool calls were not answered"));
    }
    if last.delivered() && last.plan.script.cut && lengths < agent::MAX_LENGTHS {
        bad.push(format!("exchange {i}: stopped after {lengths} cut replies"));
    }
    if !last.delivered() && last.transient() && retries < agent::MAX_RETRIES {
        bad.push(format!("exchange {i}: gave up after {retries} retries"));
    }
}

/// Whether `e` is the failed `b` once more. What was said is not asked for
/// again: it goes on from there.
fn carries_on(b: &Exchange, e: &Exchange, no_results: bool) -> bool {
    if b.said() {
        e.note.as_deref() == Some(agent::CUT) && no_results
    } else {
        (&b.asked, &b.note) == (&e.asked, &e.note)
    }
}

/// Exchange `i` sends every message of `said`, each once.
fn users(i: usize, users: &[String], said: &[Turn], bad: &mut Vec<String>) {
    if users.len() != said.len() {
        bad.push(format!(
            "exchange {i}: {} user messages, want {}",
            users.len(),
            said.len()
        ));
    }
    for (user, turn) in users.iter().zip(said) {
        let hay = normalize(user);
        let mut pos = 0;
        for n in message_needles(turn) {
            let Some(k) = hay[pos..].find(n.as_str()) else {
                bad.push(format!("exchange {i}: request lacks {n:?} (sent {user:?})"));
                break;
            };
            pos += k + n.len();
        }
    }
}

/// Every call ran once (if the user let it), nothing else did, and nothing
/// runs any longer.
fn tools(o: &Outcome<'_>, bad: &mut Vec<String>) {
    let calls = || o.exchanges.iter().flat_map(|e| &e.plan.calls);
    for run in o.tools {
        if !calls().any(|c| matches!(c, Call::Run(i) if i.id == run.id)) {
            bad.push(format!("tool {} ran uncalled", run.id));
        }
    }
    for run in o.tools.iter().filter(|r| !r.over) {
        bad.push(format!("tool {} still runs after the app exited", run.id));
    }
    for e in o.exchanges {
        for call in &e.plan.calls {
            let Call::Run(input) = call else { continue };
            let runs = o.tools.iter().filter(|r| r.id == input.id).count();
            let cancelled = o.session.turns.get(e.turn).is_none_or(|t| t.cancel);
            let want = usize::from(e.delivered());
            if runs > want || runs < want && !cancelled {
                bad.push(format!("tool {} ran {runs} times, want {want}", input.id));
            }
        }
    }
}

/// Something the app shows of a reply: a word found nowhere else, and the
/// lines it comes in.
struct Item {
    word: String,
    lines: Vec<String>,
}

/// What `e` shows: reasoning, prose, then its tools in order.
fn shown(e: &Exchange, piped: bool) -> Vec<Item> {
    let script = &e.plan.script;
    let mut items = Vec::new();
    let mut prose = |pieces: &[String]| {
        let lines = needles(&pieces.concat());
        if let Some(word) = lines.first().and_then(|l| l.split(' ').next()) {
            items.push(Item {
                word: word.to_owned(),
                lines,
            });
        }
    };
    if !piped {
        prose(&script.thinking);
    }
    prose(&script.text);
    for call in &e.plan.calls {
        if let Call::Run(input) = call
            && !piped
        {
            items.push(Item {
                word: input.title(),
                lines: input.shown(),
            });
        }
    }
    items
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

/// Everything the replies of a turn show, and whether it must show whole.
fn replies<'a>(
    o: &'a Outcome<'_>,
    turn: &'a Turn,
    piped: bool,
) -> impl Iterator<Item = (Item, bool)> + 'a {
    let t = o.session.turns.iter().position(|t| t.nonce == turn.nonce);
    let of = o.exchanges.iter().filter(move |e| Some(e.turn) == t);
    of.flat_map(move |e| {
        let whole = !turn.cancel && e.delivered();
        shown(e, piped).into_iter().map(move |i| (i, whole))
    })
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
        for (item, _) in replies(o, t, piped).filter(|(_, whole)| *whole) {
            if let Ok((start, end)) = tr.find_seq(pos, &item.lines) {
                last = last.max(tr.row_of(start));
                pos = end;
            }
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
        for (item, whole) in replies(o, t, piped) {
            let Item { word, lines } = item;
            let got = tr.count(&word);
            if got > 1 && !t.replies_may_repeat {
                bad.extra(format!("{word} shown {got} times, want 1"));
            }
            if !whole {
                continue;
            }
            match tr.find_seq(pos, &lines) {
                Ok((_, end)) => pos = end,
                Err(n) => bad.missing(format!(
                    "{word} not shown in order after its message: missing {n:?}"
                )),
            }
        }
    }
    for t in &turns[..first] {
        let holders = turns.iter().filter(|u| u.text().contains(t.nonce.as_str()));
        let want = holders.clone().count();
        let repeats = holders.clone().any(|u| u.may_repeat);
        if tr.count(&t.nonce) > want && !repeats && bad.strict {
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
