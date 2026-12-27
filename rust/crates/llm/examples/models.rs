//! `mise run models`: write the table of models from models.dev's `api.json`.
#![expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "a development tool"
)]

use std::process::ExitCode;
use std::{env, fs};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let (Some(from), Some(to)) = (args.next(), args.next()) else {
        eprintln!("usage: models <api.json> <table.rs>");
        return ExitCode::FAILURE;
    };
    let text = fs::read_to_string(from).map_err(|e| e.to_string());
    let table = text.and_then(|t| llm::testing::compile(&t));
    let done = table.and_then(|t| fs::write(to, t).map_err(|e| e.to_string()));
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("models: {e}");
            ExitCode::FAILURE
        }
    }
}
