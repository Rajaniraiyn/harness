//! Cross-platform interactive line editing that cooperates with the terminal host
//! (OSC 133 click-to-move, bracketed paste) and uses OS-default keybindings.
//!
//! Display width and cursor motion follow what hosts actually paint: grapheme
//! clusters (emoji ZWJ, combining marks) and Unicode terminal columns (CJK/emoji).
//!
//! Dependencies stay in the lean utility band (`memchr`, `anstyle`, unicode-*) —
//! no terminal frameworks. Host/OS shims stay in-tree.
//!
//! ```no_run
//! use input::Editor;
//! let mut ed = Editor::new();
//! if let Some(line) = ed.readline("> ").unwrap() {
//!     println!("{line}");
//! }
//! ```

#![forbid(unsafe_op_in_unsafe_fn)]

mod bind;
pub mod buffer;
mod byte_search;
mod display;
mod editor;
mod host;
mod keys;
mod paint;
mod platform;

use std::io::{self, BufRead, IsTerminal, Write};

pub use editor::{Completer, Editor};
pub use paint::{DEFAULT_MAX_HEIGHT, MAX_HEIGHT_LIMIT};

/// One-shot read (no history). Prefer [`Editor`] for a REPL.
pub fn read_line(prompt: impl AsRef<str>) -> io::Result<Option<String>> {
    let prompt = prompt.as_ref();
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        Editor::new().readline(prompt)
    } else {
        canonical_line(prompt)
    }
}

pub(crate) fn canonical_line(prompt: &str) -> io::Result<Option<String>> {
    {
        let mut out = io::stdout().lock();
        write!(out, "{prompt}")?;
        out.flush()?;
    }
    let mut buf = String::new();
    let n = io::stdin().lock().read_line(&mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(buf.trim_end_matches(['\r', '\n']).to_string()))
}
