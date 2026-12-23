//! `@path` mentions: files and folders from the work tree's `.git/index`.
//!
//! All sessions of one directory share a [`Place`]. Its listing is read in a
//! task, through [`os::Fs`], the first time somebody types a mention (where
//! nobody does nothing is read), and those who wait for it are woken. Each
//! new mention stats the index once and has it read again if git rewrote it;
//! the old listing serves meanwhile. Outside a work tree there are no
//! suggestions. What users took ranks higher from then on.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;

use proto::Choice;

use crate::discover::{Repo, discover};

/// Suggestions for one mention.
const LIMIT: usize = 50;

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

/// What a search hit is as a suggestion.
fn choice(m: &find::Match, quote: &str) -> Choice {
    let path = m.path.as_str();
    let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
    let (folder, name) = path.split_at(base);
    let split = m.positions.partition_point(|&p| p < base);
    let marks = |at: &[usize], from| at.iter().map(|&p| (p - from) as u64).collect();
    Choice {
        value: mention_text(path, quote),
        label: name.to_owned(),
        detail: folder.to_owned(),
        marks: marks(&m.positions[split..], base),
        detail_marks: marks(&m.positions[..split], 0),
        // Files and folders alike: either can be attached.
        token: Some(format!("@{}", name.trim_end_matches('/'))),
    }
}

/// When the index was read: `(len, mtime)`.
type Stamp = (u64, Option<u128>);

#[derive(Default)]
struct Listing {
    repo: Option<Repo>,
    /// When `files` was read.
    stamp: Option<Stamp>,
    files: Option<find::Files>,
    loading: bool,
    /// How many were read so far.
    count: u64,
    /// Who waits for the next.
    waiting: Vec<Waker>,
}

/// A directory, and the files in it.
pub(crate) struct Place {
    fs: Arc<dyn os::Fs>,
    pub(crate) cwd: PathBuf,
    listing: Mutex<Listing>,
}

impl Place {
    pub(crate) fn new(fs: Arc<dyn os::Fs>, cwd: PathBuf) -> Self {
        Self {
            fs,
            cwd,
            listing: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Listing> {
        // (Nothing panics half way through a change.)
        self.listing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Have a look whether git listed other files since.
    pub(crate) fn look(self: &Arc<Self>) {
        if !std::mem::replace(&mut self.lock().loading, true) {
            drop(rt::spawn(Arc::clone(self).load()));
        }
    }

    async fn load(self: Arc<Self>) {
        let (repo, known) = {
            let listing = self.lock();
            (listing.repo.clone(), listing.stamp)
        };
        let repo = match repo {
            Some(repo) => Some(repo),
            None => discover(&*self.fs, &self.cwd).await,
        };
        let read = match &repo {
            Some(repo) => self.read(repo, known).await,
            None => None,
        };
        let mut listing = self.lock();
        listing.loading = false;
        listing.repo = repo;
        if let Some((stamp, newer)) = read {
            listing.stamp = Some(stamp);
            listing.files.get_or_insert_default().update(newer);
            listing.count += 1;
        }
        // (Those it is not for look again and wait on.)
        listing.waiting.drain(..).for_each(Waker::wake);
    }

    /// The index of `repo`, unless it is `known` or cannot be read.
    async fn read(&self, repo: &Repo, known: Option<Stamp>) -> Option<(Stamp, find::Files)> {
        let meta = self.fs.metadata(&repo.index).await.ok()?;
        let stamp = (meta.len, meta.modified_ns);
        if known == Some(stamp) || meta.len > find::MAX_INDEX_BYTES as u64 {
            return None;
        }
        let bytes = self.fs.read(&repo.index).await.ok()?;
        let files = find::Files::parse(&bytes, repo.hash, &repo.prefix).ok()?;
        Some((stamp, files))
    }

    /// Whether there is another listing than number `seen`; `waker` hears of
    /// it if one is being read.
    pub(crate) fn changed(&self, seen: &mut u64, waker: &Waker) -> bool {
        let mut listing = self.lock();
        if listing.loading && !listing.waiting.iter().any(|w| w.will_wake(waker)) {
            listing.waiting.push(waker.clone());
        }
        std::mem::replace(seen, listing.count) != listing.count
    }

    /// The best files for `query`.
    pub(crate) fn suggest(&self, query: &str, quoted: bool) -> Vec<Choice> {
        let quote = if quoted { "\"" } else { "" };
        let mut listing = self.lock();
        let found = listing.files.as_mut().map(|f| f.search(query, LIMIT));
        let found = found.iter().flatten();
        let found = found.filter(|m| !m.path.contains('"'));
        found.map(|m| choice(m, quote)).collect()
    }

    /// A suggestion was taken: its path ranks higher from now on.
    pub(crate) fn took(&self, value: &str) {
        if let Some(files) = &mut self.lock().files
            && value.starts_with('@')
        {
            files.boost(mentioned_path(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mention, mention_text, mentioned_path};

    /// What a mention inserts reads back as the same path, and an inserted
    /// folder leaves the mention open on that folder.
    fn prop_mention_round_trip(path: &str, quoted: bool) {
        if path.is_empty() || path.contains('"') {
            return;
        }
        let quote = if quoted { "\"" } else { "" };
        let ins = mention_text(path, quote);
        assert_eq!(mentioned_path(&ins), path, "{ins:?}");
        if path.ends_with('/') && !path.contains('@') {
            let open = mention(&ins).map(|(s, q, _)| (s, q));
            assert_eq!(open, Some((0, path)), "{ins:?}");
        }
    }

    #[test]
    fn mention_round_trip() {
        bolero::check!()
            .with_type::<(String, bool)>()
            .for_each(|(p, q)| prop_mention_round_trip(p, *q));
        for path in [
            "src/a.rs",
            "@notes.md",
            "my dir/a b.rs",
            "my dir/",
            "src/",
            "a ",
        ] {
            prop_mention_round_trip(path, false);
            prop_mention_round_trip(path, true);
        }
    }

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
