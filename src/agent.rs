//! Default agent — echo REPL with a model banner.

use std::io;
use std::process::ExitCode;

use input::{Editor, Helper, Suggestion};

/// Echo REPL options (parsed in [`crate::cli`]).
pub(crate) struct Agent {
    /// Model id shown in the banner.
    pub(crate) model: String,
    /// First chat message.
    pub(crate) prompt: Option<String>,
}

impl Agent {
    #[expect(clippy::print_stderr, reason = "the CLI reports its own errors")]
    pub(crate) fn run(self) -> ExitCode {
        match self.run_inner() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("harness: {err}");
                ExitCode::FAILURE
            }
        }
    }

    #[expect(clippy::print_stdout, reason = "the REPL's replies are its stdout")]
    fn run_inner(self) -> io::Result<()> {
        let model = match self.model.trim() {
            "" => "echo",
            m => m,
        };
        // The editor's own test: with stdout redirected it reads plain lines,
        // and loading the listing would be wasted.
        let interactive = Editor::is_interactive();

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
            Mentions::default()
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
                editor.set_exit_status(0);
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
/// REPL starts, so the first `@` normally finds it ready; until it is, and
/// outside a git work tree, there are no suggestions. Tab descends into a
/// folder (query stays open); Enter attaches a file or folder as an `@name`
/// token (the line keeps the full path). Attached paths rank higher for the
/// rest of the session.
#[derive(Debug, Default)]
struct Mentions {
    /// The background load and the background-QoS runtime it runs on, until
    /// the first mention after it finished; both drop then.
    loading: Option<(rt::Runtime, rt::JoinHandle<Option<find::Files>>)>,
    files: Option<find::Files>,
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
            loading: Some((rt, loading)),
            files: None,
        }
    }

    /// The listing; `None` while the background load still runs. Never
    /// waits for it: a keystroke must not wait on background-QoS I/O.
    fn files(&mut self) -> Option<&mut find::Files> {
        if let Some((_, load)) = &self.loading {
            if !load.is_finished() {
                return None;
            }
            if let Some((rt, load)) = self.loading.take() {
                // Finished: takes the result without waiting.
                self.files = rt.block_on(load);
            }
        }
        self.files.as_mut()
    }
}

/// The `@` mention the cursor is in: where it starts, the query typed so far,
/// and whether it is quoted. `@path` runs to whitespace; `@"a b/c` (not yet
/// closed) may hold spaces and `@`s. The `@` must start a word (`a@b` is not
/// one).
fn mention(before: &str) -> Option<(usize, &str, bool)> {
    let mut last = None;
    for (at, _) in before.match_indices('@') {
        let opens_word = before[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\''));
        if !opens_word {
            continue;
        }
        // The first open quote runs to the cursor, whatever it holds.
        if let Some(q) = before[at + 1..].strip_prefix('"')
            && !q.contains('"')
        {
            return Some((at, q, true));
        }
        last = Some(at);
    }
    let at = last?;
    let rest = &before[at + 1..];
    (!rest.starts_with('"') && !rest.contains(char::is_whitespace)).then_some((at, rest, false))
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

/// The path `mention_text` inserted, undoing it exactly once: the path may
/// itself start with `@`.
fn mentioned_path(insert: &str) -> &str {
    let text = insert.trim_end();
    let text = text.strip_prefix('@').unwrap_or(text);
    match text.strip_prefix('"') {
        Some(quoted) => quoted.strip_suffix('"').unwrap_or(quoted),
        None => text,
    }
}

impl Helper for Mentions {
    fn suggest(
        &mut self,
        line: &str,
        cursor: usize,
    ) -> Option<(usize, impl Iterator<Item = Suggestion>)> {
        let (start, query, quoted) = mention(&line[..cursor])?;
        let quote = if quoted { "\"" } else { "" };
        let files = self.files()?;
        if query.is_empty() {
            // A new mention: pick up files git added or removed since.
            files.refresh();
        }
        let hits = files
            .search(query, MENTION_LIMIT)
            .marked()
            .filter(|(p, _)| !p.contains('"'));
        Some((
            start,
            hits.map(move |(path, mut marks)| {
                let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
                let (folder, name) = path.split_at(base);
                // Offsets ascend: the name's follow the folder's.
                let in_name = marks.split_off(marks.partition_point(|&m| m < base));
                // One allocation (`split_off`); the shift collects in place.
                let in_name = in_name.into_iter().map(|m| m - base).collect();
                // Files and folders both get a token label so Enter can attach
                // either; Tab into a folder skips the token (editor).
                Suggestion::new(mention_text(path, quote))
                    .label(name)
                    .detail(folder)
                    .marks(in_name, marks)
                    .token(format!("@{name}"))
            }),
        ))
    }

    fn accepted(&mut self, s: &Suggestion) {
        let path = mentioned_path(&s.insert);
        if let Some(files) = self.files() {
            files.boost(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mention, mention_text, mentioned_path};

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
        assert_eq!(
            mention("@\"my dir/a @b"),
            Some((0, "my dir/a @b", true)),
            "a word-start @ inside an open quote is text"
        );
        assert_eq!(
            mention("@\"a b\" @c"),
            Some((7, "c", false)),
            "after a closed one"
        );
        assert_eq!(mention("@\"a b\" @\"c d"), Some((7, "c d", true)));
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
        // Accepting recovers the path from what was inserted, once.
        for path in ["src/a.rs", "@notes.md", "my dir/a b.rs", "my dir/", "src/"] {
            for quote in ["", "\""] {
                assert_eq!(mentioned_path(&mention_text(path, quote)), path, "{path}");
            }
        }
        // A quoted folder accepted mid-mention keeps the query going.
        let open = mention_text("my dir/", "");
        assert_eq!(mention(&open), Some((0, "my dir/", true)));
    }
}
