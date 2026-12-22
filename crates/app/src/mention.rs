//! `@path` mentions: files and folders from the work tree's `.git/index`.
//!
//! The listing loads in a task, through [`os::Fs`], the first time a
//! mention is typed (a session that never types `@` reads nothing); when it
//! lands the editor is asked to query again. Each new mention (an `@` with
//! nothing typed after it yet) stats the index once and reloads it if git
//! rewrote it; the old listing serves meanwhile. Outside a work tree there
//! are no suggestions.
//!
//! Tab descends into a folder (the query stays open), Enter attaches the
//! pick as an `@name` token (the line keeps the full path); attached paths
//! rank higher for the rest of the session.

use std::future::Future as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll};

use edit::Suggestion;

/// Suggestions shown for one mention.
pub(crate) const LIMIT: usize = 50;

/// The `@` mention the cursor is in: where it starts, the query typed so
/// far, and whether it is quoted. `@path` runs to whitespace; `@"a b/c` (not
/// yet closed) may hold spaces and `@`s. The `@` must start a word (`a@b` is
/// not one).
pub(crate) fn mention(before: &str) -> Option<(usize, &str, bool)> {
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
pub(crate) fn mention_text(path: &str, quote: &str) -> String {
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

/// The path [`mention_text`] inserted, undoing it exactly once (the path
/// may itself start with `@`).
pub(crate) fn mentioned_path(insert: &str) -> &str {
    let text = insert.trim_end();
    let text = text.strip_prefix('@').unwrap_or(text);
    match text.strip_prefix('"') {
        Some(quoted) => quoted.strip_suffix('"').unwrap_or(quoted),
        None => text,
    }
}

/// One menu item for a search hit.
pub(crate) fn suggestion(m: &find::Match, quote: &str) -> Suggestion {
    let path = m.path.as_str();
    let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
    let (folder, name) = path.split_at(base);
    let split = m.positions.partition_point(|&p| p < base);
    let in_folder = m.positions[..split].to_vec();
    let in_name = m.positions[split..].iter().map(|&p| p - base).collect();
    // Files and folders both get a token label so Enter attaches either;
    // Tab into a folder skips the token (the editor).
    Suggestion::new(mention_text(path, quote))
        .label(name)
        .detail(folder)
        .marks(in_name, in_folder)
        .token(format!("@{}", name.trim_end_matches('/')))
}

/// What a load task found.
#[derive(Debug)]
pub(crate) enum Loaded {
    /// No work tree here.
    NoRepo,
    /// The index could not be read or parsed (retried at the next mention).
    Failed(find::Repo),
    /// The index did not change since it was read.
    Unchanged,
    /// A fresh listing and the stamp it was read with.
    Fresh(find::Repo, Stamp, Box<find::Files>),
}

/// When the index was read: `(len, mtime)`.
pub(crate) type Stamp = (u64, Option<u128>);

async fn discover(fs: &dyn os::Fs, cwd: &Path) -> Option<find::Repo> {
    let mut d = find::Discover::new(cwd);
    let mut answer = find::Answer::Start;
    loop {
        answer = match d.step(answer) {
            find::Step::Stat(p) => find::Answer::Stat(match fs.metadata(&p).await {
                Ok(m) if m.is_dir => Some(find::Kind::Dir),
                Ok(_) => Some(find::Kind::File),
                Err(_) => None,
            }),
            find::Step::Read(p) => find::Answer::Read(fs.read(&p).await.ok()),
            find::Step::Done(repo) => return repo,
            _ => return None,
        };
    }
}

/// Discover (when `repo` is `None`), stat, and read + parse the index
/// unless its stamp is still `known`.
pub(crate) async fn load(
    fs: Arc<dyn os::Fs>,
    cwd: PathBuf,
    repo: Option<find::Repo>,
    known: Option<Stamp>,
) -> Loaded {
    let repo = match repo {
        Some(r) => r,
        None => match discover(&*fs, &cwd).await {
            Some(r) => r,
            None => return Loaded::NoRepo,
        },
    };
    let Ok(meta) = fs.metadata(&repo.index).await else {
        return Loaded::Failed(repo);
    };
    let stamp = (meta.len, meta.modified_ns);
    if known == Some(stamp) {
        return Loaded::Unchanged;
    }
    if meta.len > find::MAX_INDEX_BYTES as u64 {
        return Loaded::Failed(repo);
    }
    let Ok(bytes) = fs.read(&repo.index).await else {
        return Loaded::Failed(repo);
    };
    match find::Files::parse(&bytes, repo.hash, &repo.prefix) {
        Ok(files) => Loaded::Fresh(repo, stamp, Box::new(files)),
        Err(_) => Loaded::Failed(repo),
    }
}

/// The session's mention provider.
pub(crate) struct Mentions {
    fs: Arc<dyn os::Fs>,
    cwd: PathBuf,
    repo: Option<find::Repo>,
    stamp: Option<Stamp>,
    files: Option<find::Files>,
    loading: Option<rt::JoinHandle<Loaded>>,
    /// Discovery found no work tree: never look again.
    no_repo: bool,
    /// Start of the mention a load was started for (one per `@`).
    checked: Option<usize>,
}

impl std::fmt::Debug for Mentions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mentions")
            .field("repo", &self.repo)
            .field("files", &self.files.as_ref().map(find::Files::len))
            .field("loading", &self.loading.is_some())
            .finish_non_exhaustive()
    }
}

impl Mentions {
    pub(crate) fn new(fs: Arc<dyn os::Fs>, cwd: PathBuf) -> Self {
        Self {
            fs,
            cwd,
            repo: None,
            stamp: None,
            files: None,
            loading: None,
            no_repo: false,
            checked: None,
        }
    }

    fn start_load(&mut self) {
        if self.loading.is_some() || self.no_repo {
            return;
        }
        let fs = Arc::clone(&self.fs);
        let (cwd, repo, stamp) = (self.cwd.clone(), self.repo.clone(), self.stamp);
        let known = self.files.is_some().then_some(stamp).flatten();
        self.loading = Some(rt::spawn(load(fs, cwd, repo, known)));
    }

    /// Suggestions for the mention the cursor is in, if any.
    pub(crate) fn suggest(
        &mut self,
        text: &str,
        cursor: usize,
    ) -> Option<(usize, Vec<Suggestion>)> {
        let Some((start, query, quoted)) = text.get(..cursor).and_then(mention) else {
            self.checked = None;
            return None;
        };
        // A new mention (once per `@`): load, or pick up files git added
        // or removed since.
        if (query.is_empty() || self.files.is_none()) && self.checked != Some(start) {
            self.checked = Some(start);
            self.start_load();
        }
        let files = self.files.as_mut()?;
        let quote = if quoted { "\"" } else { "" };
        let items = files
            .search(query, LIMIT)
            .iter()
            .filter(|m| !m.path.contains('"'))
            .map(|m| suggestion(m, quote))
            .collect();
        Some((start, items))
    }

    /// A load in flight finished: `Ready(true)` when the listing changed.
    pub(crate) fn poll_load(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        let Some(job) = &mut self.loading else {
            return Poll::Pending;
        };
        let Poll::Ready(loaded) = std::pin::Pin::new(job).poll(cx) else {
            return Poll::Pending;
        };
        self.loading = None;
        Poll::Ready(match loaded {
            Loaded::NoRepo => {
                self.no_repo = true;
                false
            }
            Loaded::Failed(repo) => {
                self.repo = Some(repo);
                false
            }
            Loaded::Unchanged => false,
            Loaded::Fresh(repo, stamp, newer) => {
                self.repo = Some(repo);
                self.stamp = Some(stamp);
                match &mut self.files {
                    Some(files) => files.update(*newer),
                    None => self.files = Some(*newer),
                }
                true
            }
        })
    }

    /// A suggestion was accepted: rank its path higher from now on.
    pub(crate) fn accepted(&mut self, s: &Suggestion) {
        if let Some(files) = &mut self.files
            && s.insert.starts_with('@')
        {
            files.boost(mentioned_path(&s.insert));
        }
    }

    /// Stop a load in flight (session end).
    pub(crate) fn abort(&mut self) {
        if let Some(job) = self.loading.take() {
            job.abort();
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
        // A quoted folder accepted mid-mention keeps the query going.
        let open = mention_text("my dir/", "");
        assert_eq!(mention(&open), Some((0, "my dir/", true)));
    }
}
