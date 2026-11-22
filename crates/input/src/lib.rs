//! Interactive line editing for Unix terminals and Windows consoles.
//!
//! - Unix: termios raw mode, VT key decoding (lone `Esc` disambiguated by a short
//!   timeout), SIGWINCH resize, Ctrl+Z job control, bracketed paste; readiness
//!   from the runtime's reactor.
//! - Windows: console input records (exact modifiers, resize events), or VT
//!   input (win32-input-mode where the host confirms it), and VT output.
//! - Both: terminal restored on panic (also with `panic = "abort"`), on
//!   SIGTERM / SIGHUP / SIGINT / SIGQUIT left at their default, and on console
//!   close; multiline buffer with soft-wrap-exact painting, one frame per
//!   burst of keys (written whole, retried on short writes), OSC 133 semantic
//!   prompts, synchronized output.
//!
//! Without a terminal on both stdin and stdout ([`Editor::is_interactive`])
//! lines are read plainly, with no escapes.
//!
//! Display width and cursor motion follow what hosts paint: grapheme clusters
//! (emoji ZWJ, combining marks) and Unicode terminal columns (CJK/emoji).
//!
//! Customize keys and live suggestions (`@` mentions) through [`Helper`]:
//!
//! ```no_run
//! use input::{Action, Editor, Helper, KeyCode, KeyEvent, Mods, default_action};
//!
//! struct Mine;
//! impl Helper for Mine {
//!     fn action(&mut self, key: KeyEvent) -> Action {
//!         match (&key.code, key.mods) {
//!             (KeyCode::Enter, Mods::NONE) => Action::Newline,
//!             (KeyCode::Enter, Mods::CTRL) => Action::Accept,
//!             _ => default_action(key),
//!         }
//!     }
//! }
//!
//! let mut ed = Editor::with_helper(Mine);
//! rt::run(async {
//!     while let Some(line) = ed.read_line("> ").await.unwrap() {
//!         println!("{line}");
//!     }
//! });
//! ```

mod bind;
mod buffer;
mod display;
mod editor;
mod grapheme;
mod history;
mod keys;
mod menu;
mod paint;
mod platform;
mod vt;

/// Entry points for the fuzz targets (`fuzz/`, built by cargo-fuzz).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzz {
    use super::vt::{Decoded, Pending};

    /// Decode `data` as terminal input arriving in reads whose sizes the
    /// first byte picks, a deadline passing whenever a key stalls on one:
    /// no input panics, and each key is decoded from bytes that are there.
    pub fn decode(data: &[u8]) {
        let Some((&seed, data)) = data.split_first() else {
            return;
        };
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let mut p = Pending::default();
        let step = usize::from(seed % 64) + 1;
        for chunk in data.chunks(step) {
            p.extend(chunk);
            loop {
                match p.next_key() {
                    Ok(Decoded::NeedMore) if p.deadline().is_some() => p.expire(later),
                    Ok(Decoded::NeedMore) | Err(_) => break,
                    Ok(other) => drop(std::hint::black_box(other)),
                }
            }
        }
    }
}

pub use bind::{Action, default_action};
pub use editor::{Editor, Helper};
pub use keys::{KeyCode, KeyEvent, Mods};
pub use menu::Suggestion;
