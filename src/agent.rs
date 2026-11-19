//! Default agent — echo REPL with a model banner.

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use usage_rs::{Args, Run};

use input::{Editor, Helper, Suggestion};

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

        let mut editor = Editor::with_helper(if interactive {
            Mentions::load()
        } else {
            Mentions::none()
        });
        if interactive {
            editor.set_placeholder("message");
        }
        let prompt = if interactive { "> " } else { "" };
        // One task: waiting for keys parks nothing but this future, so replies
        // and tools can run on the same runtime while the user types.
        rt::run(async {
            loop {
                let line = match editor.read_line(prompt).await {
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
        })
    }
}

/// Suggestions shown for one `@` mention.
const MENTION_LIMIT: usize = 50;

/// `@path` mentions: files and folders from the work tree's git index.
///
/// The index loads on a background thread at background QoS as soon as the
/// REPL starts, so the first `@` normally finds it ready; outside a git work
/// tree there are no suggestions. Accepted files become `@name` tokens (the
/// line keeps the full path) and rank higher for the rest of the session.
#[derive(Debug)]
struct Mentions {
    /// Runs the load on the OS thread pool (Win32 thread pool, GCD) at
    /// background QoS; idle once it is done.
    rt: Option<rt::Runtime>,
    /// The background load, until its result is first needed.
    loading: Option<rt::JoinHandle<Option<find::Files>>>,
    files: Option<find::Files>,
    marks: Vec<usize>,
}

impl Mentions {
    /// Start loading the work tree's listing in the background.
    fn load() -> Self {
        let rt = rt::Builder::new().qos(qos::Qos::Background).build();
        let loading = rt.spawn_blocking(|| {
            std::env::current_dir()
                .ok()
                .and_then(|dir| find::Files::open(&dir))
        });
        Self {
            rt: Some(rt),
            loading: Some(loading),
            files: None,
            marks: Vec::new(),
        }
    }

    /// No mentions (input is not a terminal).
    fn none() -> Self {
        Self {
            rt: None,
            loading: None,
            files: None,
            marks: Vec::new(),
        }
    }

    /// The listing, waiting for the background load the first time.
    fn files(&mut self) -> Option<&mut find::Files> {
        if let (Some(load), Some(rt)) = (self.loading.take(), &self.rt) {
            self.files = rt.block_on(load);
        }
        self.files.as_mut()
    }
}

/// The `@` mention the cursor is in: where it starts, the query typed so far,
/// and whether it is quoted. `@path` runs to whitespace; `@"a b/c` (not yet
/// closed) may hold spaces. The `@` must start a word (`a@b` is not one).
fn mention(before: &str) -> Option<(usize, &str, bool)> {
    for (at, _) in before.rmatch_indices('@') {
        let opens_word = before[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\''));
        if !opens_word {
            continue;
        }
        let rest = &before[at + 1..];
        return match rest.strip_prefix('"') {
            Some(q) if !q.contains('"') => Some((at, q, true)),
            Some(_) => None,
            None if rest.contains(char::is_whitespace) => None,
            None => Some((at, rest, false)),
        };
    }
    None
}

/// The text a candidate inserts: quoted when it has whitespace or the user
/// opened a quote (`quote` is then `"`). Folders stay open, so the mention
/// continues inside them; files end with a space.
fn mention_text(path: &str, quote: &str) -> String {
    let q = if path.contains(char::is_whitespace) {
        "\""
    } else {
        quote
    };
    if path.ends_with('/') {
        format!("@{q}{path}")
    } else {
        format!("@{q}{path}{q} ")
    }
}

impl Helper for Mentions {
    fn suggest(&mut self, line: &str, cursor: usize, out: &mut Vec<Suggestion>) -> Option<usize> {
        let (start, query, quoted) = mention(&line[..cursor])?;
        let mut marks = std::mem::take(&mut self.marks);
        let files = self.files()?;
        if query.is_empty() {
            // A new mention: pick up files git added or removed since.
            files.refresh();
        }
        files.search(query, MENTION_LIMIT);
        let hits: Vec<String> = files
            .hits()
            .filter(|p| !p.contains('"'))
            .map(str::to_owned)
            .collect();
        for path in hits {
            let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
            let (folder, name) = path.split_at(base);
            files.positions(query, &path, &mut marks);
            let (in_folder, in_name): (Vec<usize>, Vec<usize>) =
                marks.iter().partition(|&&m| m < base);
            let in_name = in_name.into_iter().map(|m| m - base).collect();
            let mut s = Suggestion::new(mention_text(&path, if quoted { "\"" } else { "" }))
                .label(name)
                .detail(folder)
                .marks(in_name, in_folder);
            if !path.ends_with('/') {
                s = s.token(format!("@{name}"));
            }
            out.push(s);
        }
        self.marks = marks;
        Some(start)
    }

    fn accepted(&mut self, s: &Suggestion) {
        let path = s
            .insert
            .trim_end()
            .trim_start_matches('@')
            .trim_matches('"');
        if let Some(files) = self.files() {
            files.boost(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mention, mention_text};

    #[test]
    fn mentions_start_words_and_quotes_hold_spaces() {
        assert_eq!(mention("see @src/ma"), Some((4, "src/ma", false)));
        assert_eq!(mention("@"), Some((0, "", false)));
        assert_eq!(mention("(@a"), Some((1, "a", false)), "after a bracket");
        assert_eq!(mention("mail a@b.c"), None, "not at a word start");
        assert_eq!(mention("@src/a.rs done"), None, "the cursor left it");
        assert_eq!(mention("@\"my dir/a b"), Some((0, "my dir/a b", true)));
        assert_eq!(mention("@\"my dir/a.rs\" x"), None, "closed quote");
        assert_eq!(
            mention("@\"x a@b"),
            Some((0, "x a@b", true)),
            "inner @ is text"
        );
        assert_eq!(mention("é @ü"), Some((3, "ü", false)), "non-ASCII");
    }

    #[test]
    fn inserted_text_quotes_spaces_and_keeps_folders_open() {
        assert_eq!(mention_text("src/a.rs", ""), "@src/a.rs ");
        assert_eq!(mention_text("src/", ""), "@src/");
        assert_eq!(mention_text("my dir/a b.rs", ""), "@\"my dir/a b.rs\" ");
        assert_eq!(mention_text("my dir/", ""), "@\"my dir/");
        assert_eq!(
            mention_text("plain.rs", "\""),
            "@\"plain.rs\" ",
            "the user opened a quote"
        );
        // A quoted folder accepted mid-mention keeps the query going.
        let open = mention_text("my dir/", "");
        assert_eq!(mention(&open), Some((0, "my dir/", true)));
    }
}
