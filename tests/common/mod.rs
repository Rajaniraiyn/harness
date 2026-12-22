//! What the tests of the binary share.

use std::ffi::OsString;

/// The binary under test; `HARNESS_BIN` names another build of it.
pub(crate) fn binary() -> OsString {
    #[expect(clippy::disallowed_methods, reason = "the tests' own configuration")]
    let other = std::env::var_os("HARNESS_BIN");
    other.unwrap_or_else(|| env!("CARGO_BIN_EXE_harness").into())
}
