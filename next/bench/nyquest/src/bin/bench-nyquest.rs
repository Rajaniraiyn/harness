//! System under test: nyquest with its preset backend (Windows: `WinRT`
//! `Windows.Web.Http.HttpClient`; Apple: `NSURLSession`; else libcurl), blocking API.

#[path = "../common.rs"]
mod common;

fn main() {
    common::main(nyquest_preset::register);
}
