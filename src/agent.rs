//! Default agent — echo REPL with a model banner.

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use usage_rs::{Args, Run};

use input::Editor;

/// Echo REPL options.
#[derive(Args, Debug)]
pub(crate) struct Agent {
    /// Model id shown in the banner
    #[usage(short = 'm', long, default = "echo", env = "HARNESS_MODEL")]
    model: String,

    /// First chat message
    #[usage(value_name = "PROMPT")]
    prompt: Option<String>,
}

impl Run for Agent {
    type Output = ExitCode;

    #[expect(clippy::print_stderr, reason = "the CLI reports its own errors")]
    fn run(self) -> Self::Output {
        match self.run_inner() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("harness: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

impl Agent {
    #[expect(clippy::print_stdout, reason = "the REPL's replies are its stdout")]
    fn run_inner(self) -> io::Result<()> {
        let model = match self.model.trim() {
            "" => "echo",
            m => m,
        };
        let interactive = io::stdin().is_terminal();

        println!("harness · {model}");

        if let Some(msg) = self
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            println!("{model}> {msg}");
            if !interactive {
                return Ok(());
            }
        }

        let mut editor = Editor::new();
        if interactive {
            editor.set_placeholder("message");
        }
        let prompt = if interactive { "> " } else { "" };
        loop {
            let line = match editor.readline(prompt) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                // Ctrl+C abandons the current line, like a shell.
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if matches!(line, "exit" | "quit" | ":q" | "/exit" | "/quit") {
                break;
            }
            println!("{model}> {line}");
        }
        Ok(())
    }
}
