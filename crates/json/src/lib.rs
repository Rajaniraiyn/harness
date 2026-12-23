//! JSON straight into and out of Rust types.
//!
//! There is no document tree and no generic data model in between. The
//! derives write, for each type, the code one would write by hand: decoding
//! is one pass over the text with a `match` on the keys, borrowing strings
//! where it can; encoding appends string literals and fields to one buffer.
//! Both are strict (RFC 8259; nesting up to [`MAX_DEPTH`]).
//!
//! ```
//! use json::{Decode, Encode, Schema};
//!
//! #[derive(Debug, PartialEq, Encode, Decode)]
//! #[json(tag = "type")]
//! enum Event<'a> {
//!     Delta { index: u64, text: std::borrow::Cow<'a, str> },
//!     #[json(name = "message_stop")]
//!     Stop,
//!     #[json(other)]
//!     Unknown(json::Raw<'a>),
//! }
//!
//! let text = r#"{"type":"delta","index":3,"text":"hi"}"#;
//! let event = Event::Delta { index: 3, text: "hi".into() };
//! assert_eq!(json::decode::<Event>(text), Ok(event));
//! assert_eq!(json::encode(&json::decode::<Event>(text).unwrap()), text);
//!
//! #[derive(Decode, Schema)]
//! struct Input {
//!     /// What to run.
//!     command: String,
//!     timeout: Option<u64>,
//! }
//! assert!(Input::SCHEMA.contains(r#""required":["command"]"#));
//! ```
//!
//! # Attributes
//!
//! | On | Attribute | Meaning |
//! |----|-----------|---------|
//! | field, variant | `#[json(name = "x")]` | its name in the text (default: a field's own, a variant's in `snake_case`) |
//! | enum | `#[json(tag = "type")]` | objects told apart by that member; without it the enum is one of some strings |
//! | struct | `#[json(tag = "type", name = "x")]` | written with that constant member |
//! | field | `#[json(default)]` | `Default` when missing or `null` |
//! | variant | `#[json(other)]` | takes anything the other variants do not name |
//!
//! `Option` fields are left out when `None` and `None` when left out.
//! Unknown members are checked and passed over.
#![forbid(unsafe_code)]
#![cfg_attr(not(any(test, kani)), no_std)]

extern crate alloc;
// The derives' output names this crate, in this crate's own tests too.
#[cfg(test)]
extern crate self as json;

mod codec;
mod read;
mod schema;
mod write;

#[cfg(any(test, kani))]
mod verify;

pub use codec::{Decode, Encode, Raw, With, decode, encode};
pub use json_derive::{Decode, Encode, Schema};
pub use read::{Error, MAX_DEPTH, Reader, from_base64};
pub use schema::Schema;
#[doc(hidden)]
pub use schema::{concat as __concat, len as __len};
pub use write::Writer;
