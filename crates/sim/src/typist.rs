//! The scripted user: turns a list of [`Act`]s into terminal input with
//! seeded timing — human-speed typing, bursts, escape sequences split just
//! under the decoder's deadlines, bracketed pastes in pieces, resizes at
//! any input or output byte, job control — and waits on what the world
//! shows (a turn ending, a menu appearing) with virtual-time limits.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use os::Size;
use vt::{KeyCode, KeyEvent, Mods};

use crate::keys;
use crate::rng::Rng;
use crate::terminal::TermHandle;
use crate::transport::ServerLog;

/// Something the user does.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Act {
    /// Type text, one key per character (`\n` = a newline key).
    Type(String),
    /// Press one key.
    Key(KeyEvent),
    /// Paste text (bracketed when the terminal has it on; typed otherwise).
    Paste(String),
    /// Paste text and undo it at once — only with bracketed paste on
    /// (control characters a user pasted must never reach the screen).
    Noise(String),
    /// The window changes size.
    Resize(Size),
    /// Do nothing for a while.
    Pause(Duration),
    /// Wait for something, at most `max`.
    Wait(Wait, Duration),
    /// Wait (at most `max`) for a menu row showing `shown`, then press
    /// `key`; if it never shows, press Tab instead (Enter would submit).
    Accept {
        /// Text of the suggestion row.
        shown: String,
        /// The accepting key.
        key: KeyEvent,
        /// How long to wait for the menu.
        max: Duration,
    },
    /// Ctrl+Z, then `fg` after a while.
    Suspend,
    /// The process is stopped and continued from outside (SIGTSTP/SIGCONT).
    StopContinue,
    /// The terminal goes away (end of input).
    Close,
    /// A note in the simulation trace.
    Note(String),
}

/// What [`Act::Wait`] waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Wait {
    /// The first `n` turns ran to their end.
    Ended(usize),
    /// Turn `n` (0-based) was answered something.
    Streaming(usize),
    /// Turn `n` (0-based) runs a tool, or is over.
    Tool(usize),
    /// No exchange is under way.
    Idle,
    /// A screen row below the cursor's (where menus show) contains the text.
    Shown(String),
    /// No output for this long.
    Quiet(Duration),
    /// The app returned.
    Exit,
}

/// How fast the user types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pace {
    /// 0–3 ms between keys: everything arrives in bursts.
    Burst,
    /// 30–250 ms between keys with occasional pauses.
    Human,
    /// Either, switching now and then.
    Mixed,
}

/// Fault knobs of the typist (per 1000).
#[derive(Clone, Copy, Debug)]
pub struct Faults {
    /// A multi-byte key is sent in pieces.
    pub split_keys: u64,
    /// A gap inside a split key is within 3 ms of the deadline.
    pub near_deadline: u64,
    /// A resize is injected in the middle of a key's bytes.
    pub resize_inside_key: u64,
    /// A resize lands inside the app's next output write.
    pub resize_inside_output: u64,
}

impl Faults {
    /// No faults.
    pub const NONE: Self = Self {
        split_keys: 0,
        near_deadline: 0,
        resize_inside_key: 0,
        resize_inside_output: 0,
    };
    /// The default mix.
    pub const SOME: Self = Self {
        split_keys: 250,
        near_deadline: 300,
        resize_inside_key: 30,
        resize_inside_output: 150,
    };
}

/// What the typist can observe.
#[derive(Clone, Debug)]
pub struct Observe {
    /// The terminal.
    pub term: TermHandle,
    /// The scripted servers, if any.
    pub server: Option<ServerLog>,
    /// Set when the app returned.
    pub exited: Arc<AtomicBool>,
    /// The typist's progress (shared: the typist may be aborted).
    pub stats: Arc<Mutex<TypistStats>>,
}

/// Statistics of one typist run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypistStats {
    /// Keys sent.
    pub keys: u64,
    /// Keys split into pieces.
    pub split: u64,
    /// Keys this terminal cannot send (skipped).
    pub unsendable: u64,
    /// Waits that hit their limit.
    pub timed_out_waits: Vec<String>,
    /// Notes reached, with their virtual time.
    pub notes: Vec<(String, Duration)>,
    /// Every act was performed.
    pub finished: bool,
}

/// Run `script` against the world (progress in `obs.stats`).
pub async fn run(script: Vec<Act>, obs: Observe, mut rng: Rng, pace: Pace, faults: Faults) {
    let mut t = Typist {
        obs,
        pace,
        faults,
        burst_left: 0,
    };
    for act in script {
        if t.obs.exited.load(Ordering::Acquire) {
            return;
        }
        t.act(act, &mut rng).await;
    }
    t.obs.term.flush_resize();
    t.stats().finished = true;
}

struct Typist {
    obs: Observe,
    pace: Pace,
    faults: Faults,
    burst_left: u32,
}

impl Typist {
    fn stats(&self) -> std::sync::MutexGuard<'_, TypistStats> {
        self.obs
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn act(&mut self, act: Act, rng: &mut Rng) {
        match act {
            Act::Type(text) => {
                for c in text.chars() {
                    let key = if c == '\n' {
                        self.newline_key(rng)
                    } else {
                        keys::plain(KeyCode::Char(c))
                    };
                    self.key(key, rng).await;
                }
            }
            Act::Key(k) => self.key(k, rng).await,
            Act::Paste(text) => self.paste(&text, rng).await,
            Act::Noise(text) => {
                if self.obs.term.bracketed() {
                    self.paste(&text, rng).await;
                    self.key(keys::ctrl('_'), rng).await;
                }
            }
            Act::Resize(size) => {
                self.gap(rng).await;
                self.resize(size, rng).await;
            }
            Act::Pause(d) => rt::sleep(d).await,
            Act::Wait(w, max) => {
                self.wait(w, max).await;
            }
            Act::Accept { shown, key, max } => {
                let key = if self.wait(Wait::Shown(shown), max).await {
                    key
                } else {
                    keys::plain(KeyCode::Tab)
                };
                self.key(key, rng).await;
            }
            Act::Suspend => {
                self.key(keys::ctrl('z'), rng).await;
                let term = self.obs.term.clone();
                let n = Arc::clone(self.obs.term.notify());
                if n.until(Duration::from_secs(2), || term.is_suspended())
                    .await
                {
                    rt::sleep(rng.ms(1, 3000)).await;
                    self.obs.term.resume();
                } else {
                    self.stats().timed_out_waits.push("suspend".into());
                }
            }
            Act::StopContinue => {
                self.gap(rng).await;
                self.obs.term.stop_and_continue(rng.chance(1, 2));
            }
            Act::Close => {
                self.gap(rng).await;
                self.obs.term.flush_resize();
                self.obs.term.close();
            }
            Act::Note(s) => {
                rt::sim::trace(s.clone());
                if s == "snapshot" {
                    self.obs.term.take_snapshot();
                }
                let at = rt::now().since_origin();
                self.stats().notes.push((s, at));
            }
        }
    }

    /// Shift+Enter where the terminal can say so, else Ctrl+J.
    fn newline_key(&self, rng: &mut Rng) -> KeyEvent {
        if self.obs.term.kitty_keys() && rng.chance(2, 3) {
            KeyEvent::new(KeyCode::Enter, Mods::SHIFT)
        } else {
            keys::ctrl('j')
        }
    }

    /// The pause before the next key.
    async fn gap(&mut self, rng: &mut Rng) {
        let d = match self.pace {
            Pace::Burst => rng.ms(0, 3),
            Pace::Human => human(rng),
            Pace::Mixed => {
                if self.burst_left > 0 {
                    self.burst_left -= 1;
                    rng.ms(0, 2)
                } else if rng.chance(1, 12) {
                    self.burst_left = rng.range(2, 40) as u32;
                    Duration::ZERO
                } else {
                    human(rng)
                }
            }
        };
        if !d.is_zero() {
            rt::sleep(d).await;
        }
    }

    async fn key(&mut self, key: KeyEvent, rng: &mut Rng) {
        self.gap(rng).await;
        let kitty = self.obs.term.kitty_keys();
        let Some(bytes) = keys::encode(key, kitty) else {
            self.stats().unsendable += 1;
            return;
        };
        self.stats().keys += 1;
        let points = keys::split_points(&bytes);
        if points.is_empty() || !rng.chance(self.faults.split_keys, 1000) {
            self.obs.term.send_piece(&bytes, true);
        } else {
            self.stats().split += 1;
            let mut cuts: Vec<(usize, Duration)> =
                points.into_iter().filter(|_| rng.chance(1, 2)).collect();
            if cuts.is_empty() {
                cuts.push(keys::split_points(&bytes)[0]);
            }
            let mut from = 0;
            for (at, max) in cuts {
                self.obs.term.send_piece(&bytes[from..at], false);
                from = at;
                if rng.chance(self.faults.resize_inside_key, 1000) {
                    let s = self.random_size(rng);
                    self.obs.term.resize(s, None);
                }
                let gap = if rng.chance(self.faults.near_deadline, 1000) {
                    max.saturating_sub(rng.ms(0, 3))
                } else {
                    rng.ms(0, max.as_millis() as u64)
                };
                rt::sleep(gap).await;
            }
            self.obs.term.send_piece(&bytes[from..], true);
        }
        if bytes == [0x1b] {
            // A legacy lone Esc: leave the decoder's 30 ms (plus slack for an
            // app that reads late) before anything else. The decoder's clock
            // starts when the app reads the byte, so wait for that first: an
            // app still starting up would see Esc+Enter typed ahead as
            // Alt+Enter — the same ambiguity a real legacy terminal has.
            let term = self.obs.term.clone();
            let n = Arc::clone(self.obs.term.notify());
            n.until(Duration::from_secs(30), || term.unread() == 0)
                .await;
            rt::sleep(rng.ms(120, 300)).await;
        }
    }

    async fn paste(&mut self, text: &str, rng: &mut Rng) {
        self.gap(rng).await;
        if !self.obs.term.bracketed() {
            Box::pin(self.act(Act::Type(text.to_owned()), rng)).await;
            return;
        }
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(vt::PASTE_END);
        let mut from = 0;
        while from < bytes.len() {
            let n = if rng.chance(1, 3) {
                bytes.len() - from
            } else {
                rng.urange(1, (bytes.len() - from).min(64))
            };
            let to = from + n;
            self.obs
                .term
                .send_piece(&bytes[from..to], to == bytes.len());
            from = to;
            if from < bytes.len() {
                let max = if from < 6 { 29 } else { 150 };
                rt::sleep(rng.ms(0, max)).await;
            }
        }
    }

    async fn resize(&mut self, size: Size, rng: &mut Rng) {
        if rng.chance(self.faults.resize_inside_output, 1000) {
            let at = rng.urange(0, 400);
            self.obs.term.resize(size, Some(at));
            // If the app writes nothing for a while, it lands anyway.
            rt::sleep(rng.ms(0, 20)).await;
            self.obs.term.flush_resize();
        } else {
            self.obs.term.resize(size, None);
        }
    }

    fn random_size(&self, rng: &mut Rng) -> Size {
        let base = self.obs.term.size();
        Size {
            cols: (i32::from(base.cols) + rng.range(0, 20) as i32 - 10).clamp(10, 300) as u16,
            rows: (i32::from(base.rows) + rng.range(0, 6) as i32 - 3).clamp(3, 100) as u16,
        }
    }

    async fn wait(&mut self, w: Wait, max: Duration) -> bool {
        let n = Arc::clone(self.obs.term.notify());
        let ok = match &w {
            Wait::Ended(k) => {
                let Some(log) = self.obs.server.clone() else {
                    return false;
                };
                n.until(max, || log.over(*k)).await
            }
            Wait::Tool(i) => {
                let Some(log) = self.obs.server.clone() else {
                    return false;
                };
                n.until(max, || log.ran_tool(*i)).await
            }
            Wait::Idle => {
                let Some(log) = self.obs.server.clone() else {
                    return false;
                };
                n.until(max, || log.idle()).await
            }
            Wait::Streaming(i) => {
                let Some(log) = self.obs.server.clone() else {
                    return false;
                };
                n.until(max, || log.streamed(*i)).await
            }
            Wait::Shown(text) => {
                let term = self.obs.term.clone();
                n.until(max, || {
                    term.with_screen(|s| {
                        let cur = s.cursor().row;
                        (cur + 1..s.size().1).any(|r| s.row_text(r).contains(text.as_str()))
                    })
                })
                .await
            }
            Wait::Quiet(d) => {
                let deadline = rt::now() + max;
                let mut ok = false;
                while rt::now() < deadline {
                    let before = self.obs.term.stats().bytes_out;
                    rt::sleep(*d).await;
                    if self.obs.term.stats().bytes_out == before {
                        ok = true;
                        break;
                    }
                }
                ok
            }
            Wait::Exit => {
                let exited = Arc::clone(&self.obs.exited);
                n.until(max, || exited.load(Ordering::Acquire)).await
            }
        };
        if !ok {
            self.stats().timed_out_waits.push(format!("{w:?}"));
        }
        ok
    }
}

fn human(rng: &mut Rng) -> Duration {
    if rng.chance(1, 25) {
        rng.ms(300, 1500)
    } else {
        rng.ms(30, 250)
    }
}
