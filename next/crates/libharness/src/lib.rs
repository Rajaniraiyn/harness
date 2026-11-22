//! libharness: the OS-native harness SDK.
//!
//! Re-exports only. Each crate is usable alone; the features select which are present:
//!
//! | Crate | Feature | What it is |
//! |---|---|---|
//! | [`rt`] | always | the OS's async machinery as std-shaped primitives |
//! | `net` | `net` (`winsock`, `http`) | HTTP, SSE and WebSocket on the OS stack |
//! | `term` | `term` (`tty`) | the pure editor; the process's one terminal |
//! | `find` | `find` | git index snapshot and fuzzy scorer |
//! | `proc` | `proc` | async child processes |
//! | `agent` | `agent` (`anthropic`, `openai`, `shell`, `files`, `serde`) | turns, providers, tools |

pub use rt;

#[cfg(feature = "agent")]
pub use agent;
#[cfg(feature = "find")]
pub use find;
#[cfg(feature = "net")]
pub use net;
#[cfg(feature = "proc")]
pub use proc;
#[cfg(feature = "term")]
pub use term;
