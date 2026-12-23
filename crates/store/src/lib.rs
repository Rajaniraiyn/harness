//! Conversations on disk.
//!
//! A session is a file that only ever grows: a line about the session, then
//! one line of JSON for each [`Entry`]. An entry names the one before it, so
//! the file holds a tree: go back, say something else, and both ways on are
//! there. The conversation is the way from the last line to the first.
//!
//! ```text
//! <state dir>/sessions/home-u-app-1f3c…/019b4aa6bd10-9f3c2a7b.jsonl
//!
//! {"type":"session","version":1,"id":"019b4aa6bd10-9f3c2a7b","cwd":"/home/u/app","at":1766484000016}
//! {"type":"title","id":1,"parent":0,"at":1766484000016,"title":"fix the build"}
//! {"type":"message","id":2,"parent":1,"at":1766484000016,"message":{"role":"user",…}}
//! ```
//!
//! That way it is read from its end, and no further than the caller wants:
//! to go on with a long session takes as long as with the part of it the
//! model still sees. Nothing is kept in memory but the last entry's number.
//!
//! What cannot be read is passed over: a kind of entry a later version adds,
//! a line the disk lost. Only what a crash left unfinished at the very end is
//! cut off, by the next one to [open](Store::open) the session, which nobody
//! else can meanwhile.
//!
//! ```no_run
//! use std::{ops::ControlFlow, path::Path, sync::Arc, time::Duration};
//! use store::{Body, Os, Store};
//!
//! # fn main() -> std::io::Result<()> {
//! let store = Store::new(Arc::new(Os::new(Path::new("/home/u/.local/state/harness"))));
//! let now = Duration::from_millis(1_766_484_000_016);
//! let mut session = store.create(now, 7, "/home/u/app", None)?;
//! session.append(now, &Body::Title("fix the build".into()))?;
//! session.append(now, &Body::Message(&"any JSON"))?;
//! session.sync()()?; // may take a while: on a thread that can wait
//!
//! // The newest first; a real caller stops at the first summary.
//! let mut messages = Vec::new();
//! store.read(session.id(), None, &mut |_, entry| {
//!     if let Some(Body::Message(message)) = entry.body {
//!         messages.push(message.text().to_owned());
//!     }
//!     ControlFlow::Continue(())
//! })?;
//! messages.reverse();
//! assert_eq!(messages, ["\"any JSON\""]);
//! # Ok(())
//! # }
//! ```

mod back;
mod disk;
mod line;
mod os;
mod session;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify;

pub use disk::{Access, Disk, File};
pub use line::{Body, Entry, Id, Origin};
pub use os::Os;
pub use session::{Saved, Session, Store};
