//! One interface to language models.
//!
//! Conversations are neutral data ([`Message`], [`Reply`], [`Block`]). A
//! [`Protocol`] turns them into an HTTP request (plain data, [`Request`]) and
//! turns the bytes that come back into a [`Reply`], piece by piece. Nothing
//! here opens a connection, reads a clock or knows an async runtime: whoever
//! embeds the crate moves the bytes.
//!
//! ```
//! use llm::{Message, Prompt, Provider};
//!
//! let claude = Provider::anthropic("sk-…");
//! let log = [Message::user("hi")];
//! let request = claude.request(&Prompt::new("claude-opus-5-6", &log));
//! assert_eq!(request.url, "https://api.anthropic.com/v1/messages");
//!
//! // … send it, then feed the body as it arrives:
//! let mut stream = claude.stream();
//! let body = b"event: ping\ndata: {\"type\": \"ping\"}\n\n";
//! stream.push(body, &mut |delta| println!("{delta:?}")).unwrap();
//! ```
//!
//! # Adding a provider
//!
//! A server that speaks a known protocol is a [`Provider`] value. A new wire
//! format is one [`Protocol`] implementation; nothing else changes.
//!
//! # What goes back to the model
//!
//! The log keeps everything a model said. What is sent again follows from
//! how the reply ended ([`Reply::replay`]), and never changes once a message
//! is in the log: every request body's message list starts with the one
//! before it, which provider caches and signed thinking rely on.
#![forbid(unsafe_code)]
#![cfg_attr(not(any(test, kani, doctest)), no_std)]

extern crate alloc;

mod anthropic;
mod catalog;
mod encode;
mod message;
mod openai;
mod price;
mod provider;
mod saved;
pub mod socket;
mod stream;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod vendor;

#[cfg(test)]
mod verify;

pub use anthropic::Anthropic;
pub use catalog::{Efforts, Facts, Long, Price, Rates};
pub use message::{Block, Call, Image, Message, Part, Reply, Stop, Tool, ToolResult, Usage};
pub use openai::OpenAi;
pub use provider::{About, Error, Model, ModelPage, Prompt, Protocol, Provider, Request};
pub use stream::{Delta, Draft, Stream};
pub use vendor::{VENDORS, Vendor};
