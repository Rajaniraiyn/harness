//! agent: conversations, providers, tools and turns as std streams.
//!
//! - A [`Provider`] maps a [`ModelRequest`] to a stream of [`Delta`]s (any LLM, local or
//!   remote, HTTP or not).
//! - A [`Tool`] maps validated JSON input to a stream of [`ToolEvent`]s ending in one
//!   [`ToolEvent::Done`].
//! - [`Agent::turn`] runs the loop as a [`Turn`]: a `'static + Send` stream of
//!   [`TurnEvent`]s that owns its [`Conversation`] and appends only completed steps.
//! - [`Credentials`] is the pluggable, per-request secret lookup.
#![expect(
    unused_variables,
    reason = "Phase 0: §C stubs; the work units fill the bodies"
)]

mod calls;
mod conversation;
mod credentials;
mod error;
#[cfg(any(feature = "anthropic", feature = "openai"))]
mod http;
mod json;
mod provider;
mod step;
mod tool;
#[cfg(any(feature = "files", feature = "shell"))]
#[path = "files/input.rs"]
mod tool_input;
mod turn;
#[cfg(feature = "serde")]
mod wire;

pub mod echo;

#[cfg(feature = "anthropic")]
pub mod anthropic;
#[cfg(feature = "files")]
pub mod files;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(feature = "shell")]
pub mod shell;

pub use net::{Bytes, Text};

pub use {
    conversation::{
        CallId, Content, Conversation, Message, Role, StopReason, ToolCall, ToolResult, ToolSpec,
        Usage,
    },
    credentials::{CredentialRequest, Credentials, Secret},
    error::{ApiKind, Error},
    json::RawJson,
    provider::{Delta, ModelRequest, Provider},
    tool::{Tool, ToolCx, ToolEvent, ToolOutcome},
    turn::{Agent, Decision, Stale, Turn, TurnEvent},
};

/// A boxed, `Send` stream (the same alias as [`net::BoxStream`]).
pub type BoxStream<'a, T> = net::BoxStream<'a, T>;
/// A boxed, `Send` future (the same alias as [`net::BoxFuture`]).
pub type BoxFuture<'a, T> = net::BoxFuture<'a, T>;
