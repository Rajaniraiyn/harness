//! The agent loop: ask the model, run the tools it calls, ask again, until
//! it is done.
//!
//! - [`Agent`] is the loop as a state machine. It owns the conversation and
//!   decides what happens next ([`Step`]); it does nothing itself.
//! - [`Turn`] carries those steps out on a [`Host`], which supplies HTTP,
//!   tools and a timer as plain futures. It spawns nothing and needs no
//!   particular runtime: poll it from anywhere.
//! - [`Tool`] is what a host keeps a list of: built-in commands, and later
//!   MCP servers or subagents.
//!
//! Neither knows of terminals, files, processes, environment variables or
//! sessions; those belong to whoever embeds the crate.
//!
//! # The log
//!
//! [`Agent::log`] is everything that was said, in order, only ever appended
//! to ([`Agent::rewind`] apart): cancelled and failed replies too, with token counts and how each
//! ended. It is the only copy of the conversation; request bodies are built
//! from it and gone once sent.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod core;
mod drive;
mod tool;

#[cfg(test)]
mod verify;

pub use crate::core::{
    Agent, CANCELLED, CUT, Config, LENGTH, MAX_LENGTHS, MAX_RETRIES, Model, Outcome, Role, Step,
    is_note,
};
pub use drive::{Body, Event, Host, Progress, Response, Running, Turn};
pub use tool::{Ready, Tool, about, begin};
