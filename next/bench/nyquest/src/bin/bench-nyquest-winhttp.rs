//! System under test (Windows): nyquest over its WinHTTP backend, blocking API.

#[path = "../common.rs"]
mod common;

fn main() {
    #[cfg(windows)]
    common::main(nyquest_backend_winhttp::register);
    #[cfg(not(windows))]
    bench::unsupported("winhttp");
}
