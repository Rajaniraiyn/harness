//! Interactive line editing for Unix terminals and Windows consoles.
//!
//! - Unix: termios raw mode, VT key decoding (lone `Esc` disambiguated by a short
//!   timeout), SIGWINCH resize, Ctrl+Z job control, bracketed paste.
//! - Windows: console input records (exact modifiers, resize events) and VT output.
//! - Both: terminal restored on panic (also with `panic = "abort"`), fatal signals
//!   and console close; multiline buffer with soft-wrap-exact painting, one write
//!   per frame, OSC 133 semantic prompts, synchronized output.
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

pub use bind::{Action, default_action};
pub use editor::{Editor, Helper};
pub use keys::{KeyCode, KeyEvent, Mods};
pub use menu::Suggestion;
