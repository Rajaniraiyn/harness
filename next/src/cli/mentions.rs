//! `@` mentions: the work tree's git index behind the editor's menu.
//!
//! The index loads once, in the background, as soon as the session starts, and again when a
//! query finds that git rewrote it; a keystroke never waits for a load. Until the first one
//! lands, and outside a git work tree, there is no menu. The listing as it was serves while
//! a reload runs, and a failed reload keeps it.

use std::{
    future::Future,
    num::NonZeroUsize,
    path::{self, Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

use harness::rt::{self, Qos, Work};

use crate::cli::{
    find::{Files, Repo, Scratch},
    term::edit::{Attachment, MenuItem, Query, Revision},
};

/// Menu entries per query.
const LIMIT: NonZeroUsize = NonZeroUsize::new(50).expect("50 is not zero");

/// A work tree and its listing.
#[derive(Debug)]
struct Loaded {
    repo: Repo,
    files: Files,
    /// The working directory below the work tree root, `/`-separated with a trailing `/`:
    /// the listing names paths from the root, the tools resolve them from the directory.
    prefix: Box<str>,
}

/// The menu on screen: the query it answers and, by item id, the paths it offers.
#[derive(Debug)]
struct Open {
    query: Query,
    paths: Vec<Box<str>>,
}

/// What the editor needs to show a menu: the revision it answers and its items.
pub(crate) type Menu = (Revision, Vec<MenuItem>);

#[derive(Debug)]
pub(crate) struct Mentions {
    cwd: PathBuf,
    loaded: Option<Loaded>,
    /// The load in flight, if any.
    job: Option<Work<Option<Loaded>>>,
    scratch: Scratch,
    open: Option<Open>,
}

/// Finds the work tree around `cwd` (or reuses `repo`) and reads its listing; `None` outside
/// a work tree and when the read fails.
fn load(repo: Option<Repo>, cwd: &Path) -> Option<Loaded> {
    let repo = match repo {
        Some(repo) => repo,
        None => Repo::discover(cwd).ok()??,
    };
    let files = repo.load().ok()?;
    let below = path::absolute(cwd).ok()?;
    let prefix = below
        .strip_prefix(repo.work_tree())
        .ok()?
        .components()
        .map(|part| format!("{}/", part.as_os_str().to_string_lossy()))
        .collect();
    Some(Loaded {
        repo,
        files,
        prefix,
    })
}

impl Mentions {
    /// Starts loading the listing around `cwd` at background priority: the user may never
    /// type `@`, and nothing waits for it.
    pub(crate) fn new(cwd: PathBuf) -> Self {
        let background = cwd.clone();
        let job = rt::work(Qos::Background, move || load(None, &background)).ok();
        Self {
            cwd,
            loaded: None,
            job,
            scratch: Scratch::default(),
            open: None,
        }
    }

    /// Whether a mention is open (its menu may or may not have items yet).
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Takes in a load that landed; `cx` is woken when the running one does. The menu of the
    /// open query, refreshed against the new listing, when there is one.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Option<Menu> {
        let job = self.job.as_mut()?;
        let Poll::Ready(loaded) = Pin::new(job).poll(cx) else {
            return None;
        };
        self.job = None;
        // A failed reload keeps the listing it would have replaced.
        self.loaded = loaded.or(self.loaded.take());
        let query = self.open.take()?.query;
        self.query(query)
    }

    /// Answers a query from the listing, or `None` while there is none. Git having rewritten
    /// its index since the listing was read starts a reload.
    pub(crate) fn query(&mut self, query: Query) -> Option<Menu> {
        if self.job.is_none()
            && let Some(loaded) = &self.loaded
            && loaded.is_stale()
        {
            let repo = loaded.repo.clone();
            let cwd = self.cwd.clone();
            self.job = rt::work(Qos::Background, move || load(Some(repo), &cwd)).ok();
        }
        let Some(loaded) = &self.loaded else {
            // Recorded all the same: the load that lands answers it, and Esc closes it.
            self.open = Some(Open {
                query,
                paths: Vec::new(),
            });
            return None;
        };
        let (items, paths) = items(loaded, &mut self.scratch, &query.text);
        let rev = query.rev;
        self.open = Some(Open { query, paths });
        Some((rev, items))
    }

    /// The mention closed.
    pub(crate) fn close(&mut self) {
        self.open = None;
    }

    /// The item the user accepted, as the attachment that replaces the mention; its path
    /// ranks higher for the rest of the session.
    pub(crate) fn accept(&mut self, item: u64) -> Option<Attachment> {
        let open = self.open.as_ref()?;
        let path = open.paths.get(usize::try_from(item).ok()?)?;
        self.scratch.boost(path);
        Some(Attachment {
            id: item,
            display: file_name(path).into(),
            value: path.clone(),
        })
    }
}

impl Loaded {
    /// Whether the index changed on disk since it was read.
    fn is_stale(&self) -> bool {
        self.repo.stamp().ok() != self.files.stamp()
    }
}

/// The part of a path after its last separator, a folder's trailing `/` included.
fn file_name(path: &str) -> &str {
    path.split_at(path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1))
        .1
}

/// The menu for `text`: items whose ids index the paths beside them.
///
/// Only what lies below the working directory is offered, named from it: those are the paths
/// the tools take.
fn items(loaded: &Loaded, scratch: &mut Scratch, text: &str) -> (Vec<MenuItem>, Vec<Box<str>>) {
    let below = loaded.prefix.chars().count();
    loaded
        .files
        .search(text, LIMIT, scratch)
        .filter(|hit| {
            hit.entry.path.len() > loaded.prefix.len()
                && hit.entry.path.starts_with(&*loaded.prefix)
        })
        .enumerate()
        .map(|(id, hit)| {
            let path = &hit.entry.path[loaded.prefix.len()..];
            let (folder, name) = path.split_at(path.len() - file_name(path).len());
            // The hit's marks index the whole path; the label is its last part.
            let skip = u32::try_from(below + folder.chars().count()).unwrap_or(u32::MAX);
            let item = MenuItem {
                id: id as u64,
                label: name.into(),
                detail: folder.into(),
                marks: hit
                    .marks
                    .iter()
                    .filter_map(|m| m.checked_sub(skip))
                    .collect(),
                descends: hit.entry.is_dir,
            };
            (item, Box::from(path))
        })
        .unzip()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;
    use crate::cli::term::edit::{Editor, Event, Key, KeyCode, Outcome};

    /// A version 2 git index naming `paths` (sorted, as git writes them).
    fn index(paths: &[&str]) -> Vec<u8> {
        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&u32::try_from(paths.len()).unwrap().to_be_bytes());
        for path in paths {
            out.extend_from_slice(&[0; 40]); // times, device, inode, mode, ids, size
            out.extend_from_slice(&[0; 20]); // object name
            out.extend_from_slice(&u16::try_from(path.len()).unwrap().to_be_bytes());
            out.extend_from_slice(path.as_bytes());
            // One to eight NULs: the entry ends on a multiple of eight bytes.
            out.resize(out.len() + 8 - (62 + path.len()) % 8, 0);
        }
        out.extend_from_slice(&[0; 20]); // checksum, unchecked
        out
    }

    /// A work tree in the temp directory whose index git "wrote".
    struct Tree(PathBuf);

    impl Tree {
        fn new(paths: &[&str]) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("harness-mentions-{}-{id}", std::process::id()));
            fs::create_dir_all(root.join(".git")).unwrap();
            let tree = Self(root);
            tree.rewrite(paths);
            tree
        }

        fn rewrite(&self, paths: &[&str]) {
            fs::write(self.0.join(".git").join("index"), index(paths)).unwrap();
        }

        fn mentions(&self) -> Mentions {
            Mentions {
                loaded: load(None, &self.0),
                ..Mentions::bare(self.0.clone())
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Mentions {
        fn bare(cwd: PathBuf) -> Self {
            Self {
                cwd,
                loaded: None,
                job: None,
                scratch: Scratch::default(),
                open: None,
            }
        }
    }

    fn query(rev: Revision, text: &str) -> Query {
        Query {
            rev,
            trigger: '@',
            text: text.into(),
        }
    }

    /// Types `text` and returns the last query the editor opened.
    fn typed(editor: &mut Editor, text: &str) -> Query {
        let mut last = None;
        for c in text.chars() {
            if let Outcome::Query(q) = editor.event(Event::Key(Key::from(KeyCode::Char(c)))) {
                last = Some(q);
            }
        }
        last.expect("a mention opened")
    }

    #[test]
    fn labels_are_names_with_their_folder_beside() {
        let tree = Tree::new(&["README.md", "src/main.rs", "src/util/mod.rs"]);
        let mut mentions = tree.mentions();
        let (rev, items) = mentions.query(query(Revision::zero(), "main")).unwrap();
        assert_eq!(rev, Revision::zero());
        let top = &items[0];
        assert_eq!((&*top.label, &*top.detail), ("main.rs", "src/"));
        assert!(!top.descends);
        assert!(
            top.marks.iter().all(|&m| m < 7),
            "marks index the label, not the path: {:?}",
            top.marks
        );
        let (_, items) = mentions
            .query(query(Revision::zero(), "src/util/"))
            .unwrap();
        assert!(items.iter().any(|i| &*i.label == "mod.rs"), "{items:?}");
        let (_, items) = mentions.query(query(Revision::zero(), "src")).unwrap();
        let folder = items
            .iter()
            .find(|i| &*i.label == "src/")
            .expect("the folder");
        assert!(folder.descends, "Tab opens a folder");
    }

    #[test]
    fn accepting_an_item_attaches_its_path() {
        let tree = Tree::new(&["a/b/c.rs"]);
        let mut mentions = tree.mentions();
        assert!(mentions.accept(0).is_none(), "nothing is open yet");
        mentions.query(query(Revision::zero(), "c.rs")).unwrap();
        assert!(mentions.is_open());
        let attachment = mentions.accept(0).unwrap();
        assert_eq!(
            (&*attachment.value, &*attachment.display),
            ("a/b/c.rs", "c.rs")
        );
        assert!(mentions.accept(9).is_none(), "an id the menu never had");
        mentions.close();
        assert!(!mentions.is_open());
    }

    #[test]
    fn no_listing_no_menu() {
        let mut mentions = Mentions::bare(PathBuf::new());
        assert!(mentions.query(query(Revision::zero(), "x")).is_none());
        assert!(
            mentions.is_open(),
            "recorded: the load that lands answers it"
        );
        mentions.close();
        assert!(!mentions.is_open());
    }

    #[test]
    fn paths_are_named_from_the_working_directory() {
        let tree = Tree::new(&["docs/x.md", "main.rs", "src/main.rs", "src/util/mod.rs"]);
        let mut mentions = Mentions {
            loaded: load(None, &tree.0.join("src")),
            ..Mentions::bare(tree.0.join("src"))
        };
        let (_, items) = mentions.query(query(Revision::zero(), "m")).unwrap();
        let labels: Vec<_> = items.iter().map(|i| (&*i.label, &*i.detail)).collect();
        assert_eq!(labels, [("main.rs", ""), ("mod.rs", "util/")]);
        assert_eq!(&*mentions.accept(1).unwrap().value, "util/mod.rs");
        let (_, outside) = mentions.query(query(Revision::zero(), "x.md")).unwrap();
        assert!(
            outside.is_empty(),
            "the tools cannot reach above the directory"
        );
    }

    #[test]
    fn a_menu_for_an_old_draft_is_not_shown() {
        let tree = Tree::new(&["abc.rs", "abd.rs"]);
        let mut mentions = tree.mentions();
        let mut editor = Editor::new();
        let q = typed(&mut editor, "@a");
        let (rev, items) = mentions.query(q).unwrap();
        assert!(editor.set_menu(rev, items.clone()), "the draft is current");
        // The user typed on before the answer arrived.
        typed(&mut editor, "b");
        assert!(!editor.set_menu(rev, items), "stale: ignored");
    }

    #[test]
    fn a_rewritten_index_is_noticed_by_its_stamp_and_reloaded() {
        let tree = Tree::new(&["a.rs"]);
        let mut mentions = tree.mentions();
        mentions.query(query(Revision::zero(), "")).unwrap();
        assert!(mentions.job.is_none(), "a fresh listing starts no reload");

        tree.rewrite(&["a.rs", "b.rs"]);
        assert!(
            mentions.loaded.as_ref().unwrap().is_stale(),
            "git added a file"
        );
        mentions.query(query(Revision::zero(), "")).unwrap();
        assert!(mentions.job.is_some(), "the next query starts a reload");
        // The reload finishes on its own; the old listing served meanwhile.
        let reloaded = rt::block_on(async move {
            std::future::poll_fn(|cx| match mentions.poll(cx) {
                Some(menu) => Poll::Ready(menu),
                None => Poll::Pending,
            })
            .await
        });
        assert_eq!(reloaded.1.len(), 2, "the refreshed menu has the new file");
    }

    #[test]
    fn outside_a_work_tree_there_is_nothing_to_load() {
        let root = std::env::temp_dir().join(format!("harness-nogit-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        // The temp directory is not inside a repository on any machine the tests run on.
        assert!(load(None, &root).is_none());
        fs::remove_dir_all(&root).unwrap();
    }
}
