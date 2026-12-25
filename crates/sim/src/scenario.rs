//! Sessions generated from a seed: what the user types, how the terminal,
//! the filesystem and the server misbehave, and what the screen must show
//! at the end.
//!
//! Every message carries a fresh nonce word as its last word, and every
//! reply starts with one, so the oracles can count occurrences on the
//! screen. Edits inside a message are net-zero by construction (a typo and
//! its backspaces, a junk word and Ctrl+W, a paste and undo, cursor trips)
//! and each is checked against `edit::Editor` at generation time, so the
//! expected text is exact.

use std::time::Duration;

use edit::{Action, Editor, Motion, Outcome};
use os::Size;
use vt::{KeyCode, KeyEvent, Mods};

use crate::fs::FsFaults;
use crate::keys::{ctrl, plain};
use crate::rng::Rng;
use crate::terminal::TermConfig;
use crate::transport::{ServerFaults, Shape, nonce};
use crate::typist::{Act, Faults, Pace, Wait};

/// Text a user's control characters must never turn into on the screen.
pub const NOISE: &str = "zz\x1b[?5h\x1b[?1049h\x07\u{9b}?1047h\x1b]0;pwn\x07\x1b[2Jzz";
/// Private modes [`NOISE`] would set if it leaked.
pub const NOISE_MODES: &[u16] = &[5, 1047, 1049];

/// One piece of a message as it should appear.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Piece {
    /// Literal text (may hold `\n`).
    Text(String),
    /// A mention of this repository path (shown however the app shows it).
    Mention(String),
}

/// What one submission should produce.
#[derive(Clone, Debug)]
#[expect(clippy::struct_excessive_bools, reason = "independent facts")]
pub struct Turn {
    /// The message, piece by piece.
    pub pieces: Vec<Piece>,
    /// Its own nonce (last word).
    pub nonce: String,
    /// The user cancels it while it streams.
    pub cancel: bool,
    /// The model its requests should name, as `provider/id`.
    pub model: String,
    /// The effort they should ask for.
    pub effort: Option<&'static str>,
    /// A `/clear` ran before it (everything above may be gone).
    pub cleared_before: bool,
    /// A resize hit while it was being typed: the painter may leave a
    /// stale copy of the prompt region above (paint abandons a region that
    /// no longer fits the screen), so it may show more than once.
    pub may_repeat: bool,
    /// So may lines of its replies: a resize hit while they were live.
    pub replies_may_repeat: bool,
}

impl Turn {
    /// The message as plain text (mentions as `@path`).
    pub fn text(&self) -> String {
        let mut s = String::new();
        for p in &self.pieces {
            match p {
                Piece::Text(t) => s.push_str(t),
                Piece::Mention(m) => {
                    s.push('@');
                    s.push_str(m);
                }
            }
        }
        s
    }
}

/// Which world the session runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Flavor {
    /// Interactive terminal, full mix.
    Interactive,
    /// stdin/stdout are not a terminal: lines in, replies out.
    Piped,
}

/// A generated session.
#[derive(Clone, Debug)]
pub struct Session {
    /// The seed it came from.
    pub seed: u64,
    /// Interactive or piped.
    pub flavor: Flavor,
    /// The terminal.
    pub term: TermConfig,
    /// Typing speed.
    pub pace: Pace,
    /// Typist faults.
    pub typist: Faults,
    /// Filesystem faults.
    pub fs: FsFaults,
    /// Server faults.
    pub server: ServerFaults,
    /// Turns whose exchanges have a fixed shape.
    pub fixed: Vec<(usize, Shape)>,
    /// Files in the generated repository (relative paths).
    pub files: usize,
    /// The script.
    pub script: Vec<Act>,
    /// The submissions that start turns, in order.
    pub turns: Vec<Turn>,
    /// The model configured at start.
    pub model: String,
    /// The repository root (and working directory).
    pub cwd: &'static str,
    /// Idle timeout the client is configured with, if any.
    pub idle_timeout: Option<Duration>,
    /// A `/clear` ran after the last message.
    pub cleared_at_end: bool,
}

const WORDS: &[&str] = &[
    "hello",
    "please",
    "explain",
    "why",
    "the",
    "build",
    "fails",
    "on",
    "windows",
    "and",
    "fix",
    "it",
    "café",
    "日本",
    "naïve",
    "emoji🙂",
    "größe",
    "tab",
    "x",
    "y2",
    "über",
    "résumé",
    "Ω",
    "🦀",
    "quick",
    "brown",
    "fox",
    "\"quoted\"",
    "a/b",
    "path\\to",
];

/// The paths [`crate::fs::SimFs::repo`] will create for `n` files with
/// `rng` (the same draws, done twice: generation needs them early).
fn repo_paths(seed: u64, n: usize) -> Vec<String> {
    let fs = crate::fs::SimFs::new(Rng::new(0), FsFaults::default());
    let mut rng = Rng::derive(seed, "repo");
    fs.repo(std::path::Path::new("/r"), n, &mut rng)
}

fn size(rng: &mut Rng) -> Size {
    if rng.chance(1, 6) {
        Size::new(rng.range(12, 30) as u16, rng.range(3, 8) as u16)
    } else {
        Size::new(rng.range(30, 200) as u16, rng.range(6, 60) as u16)
    }
}

/// A model of one of the two providers; the first few are on offer.
fn model(rng: &mut Rng) -> String {
    let family = *rng.pick(&["anthropic/claude", "openai/gpt"]);
    format!("{family}-{}", rng.below(8))
}

/// How the user cuts a turn short.
#[derive(Clone, Copy, Debug)]
enum Cancel {
    /// While the reply streams (or its head never comes).
    Reply,
    /// While tools run.
    Tools,
}

/// Most steps an interactive session has.
const MAX_STEPS: usize = 7;

/// What to leave out of a generated session, one bit each: the first
/// `Shrink::CALM` turn a source of trouble off, the rest skip a step.
///
/// The generator applies it, so every shrunk session is a valid one (turn
/// numbers, waits and recalls agree) and any combination may be tried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shrink(pub u32);

impl Shrink {
    /// Bits that calm the world down.
    const CALM: u32 = 8;
    /// Those and one per step a session can have.
    pub const BITS: u32 = Self::CALM + MAX_STEPS as u32;

    const fn has(self, bit: u32) -> bool {
        self.0 >> bit & 1 == 1
    }

    /// The smallest session found that still `fails`: drops one thing at a
    /// time until none can go.
    pub fn minimize(mut fails: impl FnMut(Self) -> bool) -> Self {
        let mut best = Self::default();
        loop {
            let before = best;
            // Steps first: they make the most difference.
            for bit in (0..Self::BITS).rev() {
                let less = Self(best.0 | 1 << bit);
                if less != best && fails(less) {
                    best = less;
                }
            }
            if best == before {
                return best;
            }
        }
    }

    fn calm(self, s: &mut Session) {
        if self.has(0) {
            s.typist = Faults::NONE;
        }
        if self.has(1) {
            s.server = ServerFaults::NONE;
        }
        if self.has(2) {
            s.fs = FsFaults::default();
        }
        if self.has(3) {
            s.pace = Pace::Burst;
        }
        if self.has(4) {
            s.term.short_reads = 0;
            s.term.read_max = 4096;
        }
        if self.has(5) {
            s.script.retain(|a| !matches!(a, Act::Resize(_)));
        }
        if self.has(6) {
            s.idle_timeout = None;
        }
        if self.has(7) {
            s.script.retain(|a| !matches!(a, Act::Pause(_)));
        }
    }
}

/// Generate the session for `seed`.
pub fn generate(seed: u64) -> Session {
    generate_with(seed, false, Shrink::default())
}

/// Generate the session for `seed` without what `shrink` leaves out; with
/// `search`, messages are often recalled with Ctrl+R.
pub fn generate_with(seed: u64, search: bool, shrink: Shrink) -> Session {
    let mut rng = Rng::derive(seed, "scenario");
    let flavor = if rng.chance(1, 12) {
        Flavor::Piped
    } else {
        Flavor::Interactive
    };
    let mut term = TermConfig::new(size(&mut rng));
    term.interactive = flavor == Flavor::Interactive;
    term.kitty = rng.chance(3, 4);
    term.bracketed_paste = rng.chance(5, 6);
    term.reflow = true;
    term.short_reads = *rng.pick(&[0, 50, 300]);
    term.read_max = *rng.pick(&[1, 16, 4096, 4096]);
    let pace = *rng.pick(&[Pace::Burst, Pace::Human, Pace::Mixed, Pace::Mixed]);
    let typist = if rng.chance(1, 5) {
        Faults::NONE
    } else {
        Faults::SOME
    };
    let fs = FsFaults {
        read_errors: *rng.pick(&[0, 0, 100]),
        slow: *rng.pick(&[0, 200]),
        slow_max: rng.ms(1, 400),
        write_errors: *rng.pick(&[0, 100]),
    };
    let server = if rng.chance(1, 3) {
        ServerFaults::NONE
    } else {
        ServerFaults::SOME
    };
    let files = *rng.pick(&[0, 5, 40, 300]);
    let idle_timeout = rng.chance(1, 3).then(|| rng.ms(500, 5000));
    let model = model(&mut rng);
    let mut g = Gen {
        rng,
        script: Vec::new(),
        turns: Vec::new(),
        fixed: Vec::new(),
        model: model.clone(),
        effort: None,
        files: repo_paths(seed, files),
        last_message: None,
        cleared: false,
        interactive: term.interactive,
        key_resizes: typist.resize_inside_key > 0,
        sent: search.then(Vec::new),
        shrink,
    };
    if flavor == Flavor::Piped {
        g.piped();
    } else {
        g.interactive();
    }
    let cleared_at_end = g.cleared;
    let mut session = Session {
        seed,
        flavor,
        term,
        pace,
        typist,
        fs,
        server,
        fixed: g.fixed,
        files,
        script: g.script,
        turns: g.turns,
        model,
        cwd: "/home/sim/repo",
        idle_timeout,
        cleared_at_end,
    };
    shrink.calm(&mut session);
    session
}

#[derive(Clone)]
struct Gen {
    key_resizes: bool,
    /// Every message sent, when they are recalled with Ctrl+R too.
    sent: Option<Vec<Vec<Piece>>>,
    shrink: Shrink,
    rng: Rng,
    script: Vec<Act>,
    turns: Vec<Turn>,
    fixed: Vec<(usize, Shape)>,
    model: String,
    effort: Option<&'static str>,
    files: Vec<String>,
    /// The previous submission, when it was a message (for recall).
    last_message: Option<Vec<Piece>>,
    cleared: bool,
    interactive: bool,
}

impl Gen {
    /// Wait for turn `i` to end, or end it.
    fn wait_turn(&mut self, i: usize, cancel: Option<Cancel>) {
        if let Some(cancel) = cancel {
            let begun = match cancel {
                Cancel::Reply => Act::Wait(Wait::Streaming(i), Duration::from_secs(20)),
                Cancel::Tools => Act::Wait(Wait::Tool(i), Duration::from_mins(15)),
            };
            self.script.push(begun);
            let d = self.rng.ms(0, 400);
            self.script.push(Act::Pause(d));
            let k = if self.rng.chance(1, 4) {
                ctrl('c')
            } else {
                plain(KeyCode::Esc)
            };
            self.script.push(Act::Key(k));
            // Give the key time to be told from an escape sequence.
            self.script.push(Act::Pause(Duration::from_millis(200)));
            self.script
                .push(Act::Wait(Wait::Idle, Duration::from_secs(5)));
        } else {
            self.script
                .push(Act::Wait(Wait::Ended(i + 1), Duration::from_hours(2)));
        }
        self.script.push(Act::Wait(
            Wait::Quiet(Duration::from_millis(40)),
            Duration::from_secs(2),
        ));
    }

    fn piped(&mut self) {
        let n = self.rng.urange(1, 4);
        for t in 0..n {
            let nonce = nonce(&mut self.rng, 'm', t);
            let mut words: Vec<String> = (0..self.rng.urange(1, 6))
                .map(|_| (*self.rng.pick(WORDS)).to_owned())
                .collect();
            words.push(nonce.clone());
            let line = words.join(" ");
            self.script.push(Act::Type(format!("{line}\n")));
            self.turns.push(Turn {
                pieces: vec![Piece::Text(line)],
                nonce,
                cancel: false,
                model: self.model.clone(),
                effort: self.effort,
                cleared_before: false,
                may_repeat: false,
                replies_may_repeat: false,
            });
        }
        self.script.push(Act::Close);
        self.script
            .push(Act::Wait(Wait::Exit, Duration::from_secs(600)));
    }

    fn interactive(&mut self) {
        self.script.push(Act::Wait(
            Wait::Quiet(Duration::from_millis(20)),
            Duration::from_secs(2),
        ));
        let steps = self.rng.urange(1, MAX_STEPS);
        let mut t = 0;
        for step in 0..steps {
            let without = self
                .shrink
                .has(Shrink::CALM + step as u32)
                .then(|| self.clone());
            self.maybe_disturb();
            match self.rng.below(20) {
                0 => self.command_help(),
                1 => self.command_model(),
                2 if self.rng.chance(1, 3) => self.command_clear(),
                3 => self.abandoned_line(),
                4 if self.interactive => self.script.push(Act::Suspend),
                _ => {
                    self.message(t);
                    t += 1;
                }
            }
            if let Some(without) = without {
                // The draws stay made: later steps are the same ones.
                *self = Self {
                    rng: self.rng.clone(),
                    ..without
                };
            }
        }
        if self.turns.is_empty() {
            self.message(t);
        }
        self.maybe_disturb();
        self.script.push(Act::Wait(
            Wait::Quiet(Duration::from_millis(60)),
            Duration::from_secs(3),
        ));
        self.script.push(Act::Note("snapshot".into()));
        self.script.push(Act::Key(ctrl('d')));
        self.script
            .push(Act::Wait(Wait::Exit, Duration::from_secs(5)));
        self.script.push(Act::Close);
        self.script
            .push(Act::Wait(Wait::Exit, Duration::from_secs(600)));
    }

    fn maybe_disturb(&mut self) {
        if self.rng.chance(1, 3) {
            let s = size(&mut self.rng);
            self.script.push(Act::Resize(s));
        }
        if self.rng.chance(1, 25) {
            self.script.push(Act::StopContinue);
        }
    }

    fn command(&mut self, text: &str) {
        self.script.push(Act::Type(text.to_owned()));
        // Close the menu (Enter would accept a suggestion instead of submitting).
        self.script.push(Act::Key(plain(KeyCode::Esc)));
        self.script.push(Act::Key(plain(KeyCode::Enter)));
        self.script.push(Act::Wait(
            Wait::Quiet(Duration::from_millis(40)),
            Duration::from_secs(2),
        ));
        self.last_message = None;
    }

    fn command_help(&mut self) {
        self.command("/help");
        // (No draw of its own: known seeds keep their sessions.)
        let (level, effort) = [
            ("low", Some("low")),
            ("max", Some("max")),
            ("default", None),
        ][self.script.len() % 3];
        self.command(&format!("/effort {level}"));
        self.effort = effort;
    }

    fn command_model(&mut self) {
        if self.rng.chance(1, 4) {
            // It asks which: leave that, now or after a look around.
            self.command("/model");
            if self.script.len().is_multiple_of(2) {
                self.script.push(Act::Type("no such".into()));
            }
            self.script.push(Act::Key(plain(KeyCode::Esc)));
            self.script.push(Act::Wait(
                Wait::Quiet(Duration::from_millis(40)),
                Duration::from_secs(2),
            ));
            return;
        }
        let model = model(&mut self.rng);
        // The name alone says enough: only one provider has such models.
        let name = if self.rng.chance(1, 2) {
            model.split_once('/').map_or(&*model, |(_, id)| id)
        } else {
            &model
        };
        self.command(&format!("/model {name}"));
        // Only a model known to take it keeps the effort.
        if !["gpt-5", "gpt-6", "gpt-7"]
            .iter()
            .any(|m| model.ends_with(m))
            || (model.ends_with("gpt-5") && self.effort == Some("max"))
        {
            self.effort = None;
        }
        self.model = model;
    }

    fn command_clear(&mut self) {
        self.command("/clear");
        self.cleared = true;
    }

    fn abandoned_line(&mut self) {
        let words: Vec<&str> = (0..self.rng.urange(1, 4))
            .map(|_| *self.rng.pick(&["junk", "nope", "draft"]))
            .collect();
        self.script.push(Act::Type(words.join(" ")));
        self.script.push(Act::Key(ctrl('c')));
        self.last_message = None;
    }

    /// One message submission and its turn.
    fn message(&mut self, t: usize) {
        let nonce = nonce(&mut self.rng, 'm', t);
        let mut pieces: Vec<Piece> = Vec::new();
        let mut keys: Vec<Act> = Vec::new();
        if let Some(sent) = self.recall(&mut keys) {
            pieces = sent;
        } else {
            pieces.push(Piece::Text(self.words(&mut keys)));
        }
        if !self.files.is_empty() && self.rng.chance(1, 2) {
            let path = self.rng.pick(&self.files).clone();
            let base = path.rsplit('/').next().unwrap_or(&path).to_owned();
            keys.push(Act::Type(" @".into()));
            keys.push(Act::Type(path.clone()));
            // Tab or Enter accept a file suggestion (Enter never submits
            // while the menu is open).
            let key = if self.rng.chance(1, 3) {
                KeyCode::Enter
            } else {
                KeyCode::Tab
            };
            keys.push(Act::Accept {
                shown: base,
                key: plain(key),
                max: Duration::from_secs(3),
            });
            pieces.push(Piece::Text(" ".into()));
            pieces.push(Piece::Mention(path));
        }
        keys.push(Act::Type(format!(" {nonce}")));
        pieces.push(Piece::Text(format!(" {nonce}")));
        let pieces = merge(pieces);
        self.script.extend(keys);
        let resized = self.rng.chance(1, 4);
        if resized {
            let s = size(&mut self.rng);
            self.script.push(Act::Resize(s));
        }
        self.script.push(Act::Key(plain(KeyCode::Enter)));
        let i = self.turns.len();
        let (cancel, shape) = match self.rng.below(24) {
            0..=2 => (Some(Cancel::Reply), Some(Shape::Slow)),
            3 => (Some(Cancel::Reply), Some(Shape::Hang)),
            // Between two attempts, most likely.
            4 => (Some(Cancel::Reply), Some(Shape::Status(503))),
            5..=6 => (Some(Cancel::Tools), Some(Shape::Tools)),
            // Every attempt fails.
            7 => (None, Some(Shape::Refused)),
            _ => (None, None),
        };
        if let Some(shape) = shape {
            self.fixed.push((i, shape));
        }
        let resized_live = self.rng.chance(1, 4);
        if resized_live {
            // Resize while the reply streams.
            self.script
                .push(Act::Wait(Wait::Streaming(i), Duration::from_secs(10)));
            let s = size(&mut self.rng);
            self.script.push(Act::Resize(s));
        }
        self.turns.push(Turn {
            pieces: pieces.clone(),
            nonce,
            cancel: cancel.is_some(),
            model: self.model.clone(),
            effort: self.effort,
            cleared_before: std::mem::take(&mut self.cleared),
            may_repeat: resized || self.key_resizes,
            replies_may_repeat: resized_live || self.key_resizes,
        });
        self.wait_turn(i, cancel);
        if let Some(sent) = &mut self.sent {
            sent.push(pieces.clone());
        }
        self.last_message = Some(pieces);
    }

    /// Plain words with verified edits, and their text.
    fn words(&mut self, keys: &mut Vec<Act>) -> String {
        let mut text = String::new();
        let mut model = Editor::new();
        let n = self.rng.urange(1, 8);
        for i in 0..n {
            if i > 0 {
                if self.rng.chance(1, 6) {
                    keys.push(Act::Type("\n".into()));
                    apply(&mut model, &[Action::Newline]);
                    text.push('\n');
                } else {
                    keys.push(Act::Type(" ".into()));
                    apply(&mut model, &[Action::Insert(' ')]);
                    text.push(' ');
                }
            }
            let w = *self.rng.pick(WORDS);
            keys.push(Act::Type(w.to_owned()));
            apply(
                &mut model,
                &w.chars().map(Action::Insert).collect::<Vec<_>>(),
            );
            text.push_str(w);
            if self.rng.chance(1, 4) {
                self.edit(&mut model, &text, keys);
            }
        }
        if self.rng.chance(1, 5) {
            let p = format!(" pasted {}\nsecond line", self.rng.pick(WORDS));
            keys.push(Act::Paste(p.clone()));
            text.push_str(&p);
        }
        text
    }

    /// Sometimes start from a message sent before: Up, or Ctrl+R.
    fn recall(&mut self, keys: &mut Vec<Act>) -> Option<Vec<Piece>> {
        if self.sent.is_some() {
            if self.rng.chance(1, 5) {
                // Looked for something and gave up: nothing changes.
                keys.push(Act::Key(ctrl('r')));
                keys.push(Act::Type((*self.rng.pick(WORDS)).to_owned()));
                keys.push(Act::Key(plain(KeyCode::Esc)));
            }
            if self.rng.chance(2, 3)
                && let Some(hit) = self.find(keys)
            {
                return Some(hit);
            }
        }
        let prev = self
            .last_message
            .clone()
            .filter(|_| self.rng.chance(1, 4))?;
        keys.push(Act::Key(plain(KeyCode::Up)));
        keys.push(Act::Key(KeyEvent::new(KeyCode::End, Mods::CTRL)));
        Some(prev)
    }

    /// Ctrl+R for a message sent before, by its nonce; Tab takes the hit.
    fn find(&mut self, keys: &mut Vec<Act>) -> Option<Vec<Piece>> {
        let sent = self.sent.clone()?;
        let i = self.rng.urange(0, sent.len().checked_sub(1)?);
        let query = match sent[i].last()? {
            Piece::Text(t) => t.rsplit(' ').next()?.to_owned(),
            Piece::Mention(_) => return None,
        };
        if self.rng.chance(1, 3) {
            keys.push(Act::Type("draft".into())); // replaced by the hit
        }
        keys.push(Act::Key(ctrl('r')));
        if self.rng.chance(1, 3) {
            keys.push(Act::Type(format!("{query}#")));
            keys.push(Act::Key(plain(KeyCode::Backspace)));
        } else {
            keys.push(Act::Type(query.clone()));
        }
        keys.push(Act::Key(plain(KeyCode::Tab)));
        keys.push(Act::Key(KeyEvent::new(KeyCode::End, Mods::CTRL)));
        // Later messages may quote it: the newest match is found first.
        sent.into_iter().rev().find(|m| {
            m.iter()
                .any(|p| matches!(p, Piece::Text(t) if t.contains(&query)))
        })
    }

    /// A net-zero edit at the end of `text`, kept only if the editor model
    /// agrees that it is.
    fn edit(&mut self, model: &mut Editor, text: &str, keys: &mut Vec<Act>) {
        let kind = self.rng.below(6);
        let (acts, actions): (Vec<Act>, Vec<Action>) = match kind {
            0 => {
                let typo: String = (0..self.rng.urange(1, 4))
                    .map(|_| (b'a' + self.rng.below(26) as u8) as char)
                    .collect();
                let n = typo.chars().count();
                let mut a = vec![Act::Type(typo.clone())];
                let mut x: Vec<Action> = typo.chars().map(Action::Insert).collect();
                for _ in 0..n {
                    a.push(Act::Key(plain(KeyCode::Backspace)));
                    x.push(Action::DeleteLeft);
                }
                (a, x)
            }
            1 => {
                let n = self.rng.urange(1, 5);
                let mut a = Vec::new();
                let mut x = Vec::new();
                for _ in 0..n {
                    a.push(Act::Key(plain(KeyCode::Left)));
                    x.push(Action::Move(Motion::Left));
                }
                a.push(Act::Key(KeyEvent::new(KeyCode::End, Mods::CTRL)));
                x.push(Action::Move(Motion::BufEnd));
                (a, x)
            }
            2 => (
                vec![Act::Key(ctrl('a')), Act::Key(ctrl('e'))],
                vec![
                    Action::Move(Motion::LineStart),
                    Action::Move(Motion::LineEnd),
                ],
            ),
            3 => {
                let junk = *self.rng.pick(&["junk", "zzz", "oops"]);
                (
                    vec![Act::Type(format!(" {junk}")), Act::Key(ctrl('w'))],
                    junk_then(' ', junk, Action::Kill(Motion::WordLeft)),
                )
            }
            4 => (
                vec![Act::Type(" oops".into()), Act::Key(ctrl('_'))],
                junk_then(' ', "oops", Action::Undo),
            ),
            _ => (
                vec![Act::Noise(NOISE.into())],
                vec![Action::InsertText(NOISE.into()), Action::Undo],
            ),
        };
        let mut trial = model.clone();
        apply(&mut trial, &actions);
        if trial.text() == text && trial.cursor() == text.len() {
            *model = trial;
            keys.extend(acts);
        }
    }
}

fn junk_then(sep: char, junk: &str, then: Action) -> Vec<Action> {
    let mut v = vec![Action::Insert(sep)];
    v.extend(junk.chars().map(Action::Insert));
    v.push(then);
    v
}

fn apply(e: &mut Editor, actions: &[Action]) {
    for a in actions {
        let out = e.apply(a.clone());
        debug_assert!(!matches!(out, Outcome::Submit(_)), "model submitted");
    }
}

fn merge(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for p in pieces {
        match (out.last_mut(), p) {
            (Some(Piece::Text(a)), Piece::Text(b)) => a.push_str(&b),
            (_, p) => out.push(p),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimize_keeps_what_the_failure_needs() {
        // Fails while step 2 runs and the server misbehaves.
        let needs = |s: Shrink| !s.has(Shrink::CALM + 2) && !s.has(1);
        let mut runs = 0;
        let got = Shrink::minimize(|s| {
            runs += 1;
            needs(s)
        });
        let all = (1 << Shrink::BITS) - 1;
        assert_eq!(got, Shrink(all & !(1 << (Shrink::CALM + 2)) & !(1 << 1)));
        assert!(runs <= 2 * Shrink::BITS, "{runs}");
    }

    #[test]
    fn generation_is_deterministic() {
        for seed in 0..50 {
            let a = generate(seed);
            let b = generate(seed);
            assert_eq!(format!("{:?}", a.script), format!("{:?}", b.script));
            assert!(!a.turns.is_empty());
        }
    }
}
