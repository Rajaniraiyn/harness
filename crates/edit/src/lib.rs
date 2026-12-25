//! Line editor model: buffer, atomic tokens, undo, history, menu, key bindings (pure).
//!
//! * [`Buffer`]: text (never `\r`), cursor on a grapheme boundary outside
//!   tokens, atomic [`Token`]s, a revision counter and dirty-row tracking
//!   ([`Unchanged`]) for the painter's layout cache.
//! * [`Editor`]: applies [`Action`]s (from [`default_action`]) to the buffer
//!   with grouped undo / redo, a kill ring, [`History`] recall and reverse
//!   search, and the suggestion [`Menu`]; reports an [`Outcome`].
//! * [`History::to_bytes`] / [`History::from_bytes`]: pure persistence (the
//!   app reads and writes the file through its `Fs` capability).
//!
//! Nothing here reads a clock, a file or the terminal.
#![forbid(unsafe_code)]
#![cfg_attr(not(any(test, kani)), no_std)]

extern crate alloc;

/// `assert!` for invariants. Under Kani the formatted message is dropped:
/// `Debug` of a `str` pulls the Unicode printable tables into the model and
/// exhausts CBMC's memory.
macro_rules! ck {
    ($c:expr, $($m:tt)+) => {{
        #[cfg(not(kani))]
        {
            assert!($c, $($m)+);
        }
        #[cfg(kani)]
        {
            assert!($c);
        }
    }};
}

mod buffer;
mod editor;
mod history;
mod keymap;
mod kill;
mod menu;
mod seg;
mod undo;

#[cfg(any(test, kani))]
mod verify;

pub use buffer::{
    Buffer, Motion, Token, Unchanged, line_end, line_start, next_word, prev_word, row_ranges,
    shell_continuation,
};
pub use editor::{BufferRows, Editor, Outcome, Rows, SuggestKey};
pub use history::{
    HEADER as HISTORY_HEADER, History, MAX_BYTES as HISTORY_MAX_BYTES,
    MAX_ENTRIES as HISTORY_MAX_ENTRIES, Search,
};
pub use keymap::{Action, default_action};
pub use kill::{MAX_KILL_BYTES, MAX_KILLS};
pub use menu::{MAX_ROWS as MENU_MAX_ROWS, Menu, Suggestion};
pub use undo::{MAX_BYTES as UNDO_MAX_BYTES, MAX_GROUPS as UNDO_MAX_GROUPS};
pub use vt::{KeyCode, KeyEvent, Mods};
