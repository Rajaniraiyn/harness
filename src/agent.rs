//! Default agent — echo REPL with a model banner.

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use usage_rs::{Args, Run};

use input::{Editor, Helper};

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

        let mut editor = Editor::with_helper(Mentions::default());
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

/// Suggestions shown for one `@` mention.
const MENTION_LIMIT: usize = 50;

/// `@path` mentions: files and folders from the work tree's git index, opened
/// on the first `@`. Outside a git work tree there are no suggestions.
#[derive(Debug, Default)]
struct Mentions {
    /// The listing (if there is a work tree), opened on the first `@`.
    files: Option<find::Files>,
    opened: bool,
}

impl Helper for Mentions {
    fn suggest(&mut self, line: &str, cursor: usize, out: &mut Vec<String>) -> Option<usize> {
        let before = &line[..cursor];
        let word = before.rfind(char::is_whitespace).map_or(0, |i| {
            i + before[i..].chars().next().map_or(1, char::len_utf8)
        });
        let query = before[word..].strip_prefix('@')?;
        if !std::mem::replace(&mut self.opened, true) {
            self.files = std::env::current_dir()
                .ok()
                .and_then(|dir| find::Files::open(&dir));
        }
        let files = self.files.as_mut()?;
        if query.is_empty() {
            // A new mention: pick up files git added or removed since.
            files.refresh();
        }
        files.search(query, MENTION_LIMIT);
        // Folders continue the mention; a file ends it with a space.
        out.extend(files.hits().map(|p| {
            if p.ends_with('/') {
                p.to_owned()
            } else {
                format!("{p} ")
            }
        }));
        Some(word + 1)
    }
}
