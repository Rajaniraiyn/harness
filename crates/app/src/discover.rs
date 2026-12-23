//! Repository discovery without OS access: a step-wise state machine the
//! caller drives by answering stat and read requests.
//!
//! Walk up from the start directory to the first ancestor with a `.git`
//! entry. A `.git` directory is the git dir; a `.git` file must start with
//! `gitdir:` (linked worktrees, submodules) and names it. The object format
//! (SHA-1 or SHA-256) comes from `extensions.objectFormat` in the config of
//! the common dir (`commondir`, for a linked worktree) or the git dir.

use std::path::{Path, PathBuf};

use find::Hash;

/// A work tree's index and how its paths relate to the start directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    /// The work-tree root (the ancestor holding `.git`).
    pub work_tree: PathBuf,
    /// The git dir (`.git`, or what a `.git` file points at).
    pub git_dir: PathBuf,
    /// `git_dir/index`: the file to read and to stat for staleness.
    pub index: PathBuf,
    /// Start directory relative to the work tree, `/`-separated with a
    /// trailing `/` (empty at the root). Listed paths have it removed.
    pub prefix: String,
    /// Object format (entry layout of the index).
    pub hash: Hash,
}

/// What a stat found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A directory.
    Dir,
    /// Anything else that exists (a file).
    File,
}

/// What [`Discover`] needs next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Stat this path (following symlinks); answer [`Answer::Stat`].
    Stat(PathBuf),
    /// Read this whole file; answer [`Answer::Read`].
    Read(PathBuf),
    /// Finished: the repository, or `None` outside a work tree.
    Done(Option<Repo>),
}

/// The caller's answer to the previous [`Step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The first call (no request answered yet).
    Start,
    /// Result of a [`Step::Stat`]: `None` when the path does not exist.
    Stat(Option<Kind>),
    /// Result of a [`Step::Read`]: `None` when it cannot be read.
    Read(Option<Vec<u8>>),
}

#[derive(Clone, Debug)]
enum State {
    /// Next: stat `ancestors[i]/.git`.
    Walk(usize),
    /// Stat of `ancestors[i]/.git` asked.
    Statted(usize),
    /// Read of the `.git` file of `ancestors[i]` asked.
    Link(usize),
    /// Read of `git_dir/commondir` asked.
    Common(Found),
    /// Read of `common/config` asked.
    Config(Found),
    Done,
}

#[derive(Clone, Debug)]
struct Found {
    root: usize,
    git_dir: PathBuf,
}

/// Step-wise repository discovery (sans-IO). Construct with an absolute
/// start directory, then call [`step`](Self::step) with [`Answer::Start`]
/// and afterwards with the answer to each request until [`Step::Done`].
///
/// An answer of the wrong kind counts as "not found" / "unreadable".
#[derive(Clone, Debug)]
pub(crate) struct Discover {
    dir: PathBuf,
    ancestors: Vec<PathBuf>,
    state: State,
}

impl Discover {
    /// Discovery from `dir`, which should be absolute (the caller resolves
    /// it: `std::path::absolute` reads the current directory).
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            ancestors: dir.ancestors().map(Path::to_path_buf).collect(),
            state: State::Walk(0),
        }
    }

    /// Advance with the answer to the last request.
    pub(crate) fn step(&mut self, answer: Answer) -> Step {
        let state = std::mem::replace(&mut self.state, State::Done);
        match (state, answer) {
            (State::Walk(i), _) => self.walk(i),
            (State::Statted(i), Answer::Stat(Some(Kind::Dir))) => {
                let git_dir = self.ancestors[i].join(".git");
                self.found(i, git_dir)
            }
            (State::Statted(i), Answer::Stat(Some(Kind::File))) => {
                self.state = State::Link(i);
                Step::Read(self.ancestors[i].join(".git"))
            }
            (State::Statted(i), _) => self.walk(i + 1),
            (State::Link(i), Answer::Read(Some(bytes))) => {
                // `gitdir: <path>`: anything else stops the walk (as git does).
                let Some(rest) = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|s| s.strip_prefix("gitdir:"))
                else {
                    return self.finish(None);
                };
                let git_dir = self.ancestors[i].join(rest.trim());
                self.found(i, git_dir)
            }
            (State::Link(_) | State::Done, _) => self.finish(None),
            (State::Common(f), answer) => {
                let common = match answer {
                    Answer::Read(Some(bytes)) => match std::str::from_utf8(&bytes) {
                        Ok(c) => f.git_dir.join(c.trim()),
                        Err(_) => f.git_dir.clone(),
                    },
                    _ => f.git_dir.clone(),
                };
                let config = common.join("config");
                self.state = State::Config(f);
                Step::Read(config)
            }
            (State::Config(f), answer) => {
                let sha256 = match answer {
                    Answer::Read(Some(bytes)) => {
                        std::str::from_utf8(&bytes).is_ok_and(object_format_sha256)
                    }
                    _ => false,
                };
                let repo = self.repo(f, if sha256 { Hash::Sha256 } else { Hash::Sha1 });
                self.finish(repo)
            }
        }
    }

    fn walk(&mut self, i: usize) -> Step {
        match self.ancestors.get(i) {
            Some(root) => {
                let dot = root.join(".git");
                self.state = State::Statted(i);
                Step::Stat(dot)
            }
            None => self.finish(None),
        }
    }

    fn found(&mut self, root: usize, git_dir: PathBuf) -> Step {
        let commondir = git_dir.join("commondir");
        self.state = State::Common(Found { root, git_dir });
        Step::Read(commondir)
    }

    fn finish(&mut self, repo: Option<Repo>) -> Step {
        self.state = State::Done;
        Step::Done(repo)
    }

    fn repo(&self, f: Found, hash: Hash) -> Option<Repo> {
        let root = &self.ancestors[f.root];
        let mut prefix = String::new();
        for part in self.dir.strip_prefix(root).ok()?.components() {
            prefix.push_str(part.as_os_str().to_str()?);
            prefix.push('/');
        }
        Some(Repo {
            work_tree: root.clone(),
            index: f.git_dir.join("index"),
            git_dir: f.git_dir,
            prefix,
            hash,
        })
    }
}

/// The repository `cwd` (an absolute path) is in, if it is in one.
pub async fn discover(fs: &dyn os::Fs, cwd: &Path) -> Option<Repo> {
    let mut d = Discover::new(cwd);
    let mut answer = Answer::Start;
    loop {
        answer = match d.step(answer) {
            Step::Stat(p) => Answer::Stat(match fs.metadata(&p).await {
                Ok(m) if m.is_dir => Some(Kind::Dir),
                Ok(_) => Some(Kind::File),
                Err(_) => None,
            }),
            Step::Read(p) => Answer::Read(fs.read(&p).await.ok()),
            Step::Done(repo) => return repo,
        };
    }
}

/// `objectFormat` under `[extensions]` is `sha256` in git config text (the
/// last setting wins; section and key names are case-insensitive, values may
/// be quoted and followed by a `#` / `;` comment). Subsections, includes and
/// continuation lines are not handled.
pub(crate) fn object_format_sha256(config: &str) -> bool {
    let mut in_extensions = false;
    let mut sha256 = false;
    for line in config.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let name = section.split(']').next().unwrap_or("").trim();
            in_extensions = name.eq_ignore_ascii_case("extensions");
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if in_extensions && key.trim().eq_ignore_ascii_case("objectformat") {
            let value = value.split(['#', ';']).next().unwrap_or("").trim();
            sha256 = value.trim_matches('"').eq_ignore_ascii_case("sha256");
        }
    }
    sha256
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// An in-memory tree: directories and files by path.
    #[derive(Default)]
    struct Tree {
        dirs: Vec<PathBuf>,
        files: BTreeMap<PathBuf, Vec<u8>>,
    }

    impl Tree {
        fn dir(mut self, p: &str) -> Self {
            self.dirs.push(PathBuf::from(p));
            self
        }
        fn file(mut self, p: &str, body: &str) -> Self {
            self.files
                .insert(PathBuf::from(p), body.as_bytes().to_vec());
            self
        }
    }

    impl Tree {
        fn kind(&self, path: &Path) -> Option<Kind> {
            if self.dirs.iter().any(|d| d == path) {
                Some(Kind::Dir)
            } else if self.files.contains_key(path) {
                Some(Kind::File)
            } else {
                None
            }
        }
        fn read(&self, path: &Path) -> Option<Vec<u8>> {
            self.files.get(path).cloned()
        }
    }

    /// Run [`Discover`] to completion against `probe`. `None` outside a work tree.
    fn discover(dir: &Path, probe: &Tree) -> Option<Repo> {
        let mut d = Discover::new(dir);
        let mut answer = Answer::Start;
        loop {
            answer = match d.step(answer) {
                Step::Stat(p) => Answer::Stat(probe.kind(&p)),
                Step::Read(p) => Answer::Read(probe.read(&p)),
                Step::Done(repo) => return repo,
            };
        }
    }

    #[test]
    fn finds_the_nearest_git_dir_and_prefix() {
        let t = Tree::default().dir("/w/.git").dir("/w/a/b");
        let r = discover(Path::new("/w/a/b"), &t).expect("repo");
        assert_eq!(r.work_tree, Path::new("/w"));
        assert_eq!(r.index, Path::new("/w/.git/index"));
        assert_eq!(r.prefix, "a/b/");
        assert_eq!(r.hash, Hash::Sha1);
        assert_eq!(discover(Path::new("/w"), &t).expect("root").prefix, "");
        assert_eq!(discover(Path::new("/elsewhere"), &Tree::default()), None);
    }

    #[test]
    fn gitdir_files_and_commondir() {
        let t = Tree::default()
            .file("/w/sub/.git", "gitdir: ../.git/modules/sub\n")
            .file(
                "/w/sub/../.git/modules/sub/config",
                "[extensions]\nobjectformat=sha256\n",
            );
        let r = discover(Path::new("/w/sub/x"), &t).expect("submodule");
        assert_eq!(r.git_dir, Path::new("/w/sub/../.git/modules/sub"));
        assert_eq!(r.prefix, "x/");
        assert_eq!(r.hash, Hash::Sha256);
        // A linked worktree: config lives in the common dir.
        let t = Tree::default()
            .file("/wt/.git", "gitdir: /main/.git/worktrees/wt")
            .file("/main/.git/worktrees/wt/commondir", "../..\n")
            .file(
                "/main/.git/worktrees/wt/../../config",
                "[Extensions]\n objectFormat = \"sha256\"",
            );
        let r = discover(Path::new("/wt"), &t).expect("worktree");
        assert_eq!(r.index, Path::new("/main/.git/worktrees/wt/index"));
        assert_eq!(r.hash, Hash::Sha256);
        // A `.git` file without `gitdir:` stops the walk.
        let t = Tree::default().dir("/.git").file("/w/.git", "nonsense");
        assert_eq!(discover(Path::new("/w"), &t), None);
    }

    #[test]
    fn wrong_answers_are_not_found() {
        let mut d = Discover::new(Path::new("/w"));
        assert_eq!(d.step(Answer::Start), Step::Stat(PathBuf::from("/w/.git")));
        assert_eq!(
            d.step(Answer::Read(None)),
            Step::Stat(PathBuf::from("/.git"))
        );
        assert_eq!(d.step(Answer::Stat(None)), Step::Done(None));
        assert_eq!(d.step(Answer::Start), Step::Done(None), "stays done");
    }

    #[test]
    fn object_format_is_read_from_extensions_only() {
        let sha256 = object_format_sha256;
        assert!(sha256(
            "[core]\n\tbare = false\n[extensions]\n\tobjectFormat = sha256\n"
        ));
        assert!(sha256(
            "[Extensions]\nobjectformat = \"sha256\" ; set by init\n"
        ));
        assert!(!sha256("[core]\nobjectFormat = sha256\n"), "other section");
        assert!(!sha256("[extensions]\nobjectFormat = sha1\n"));
        assert!(
            !sha256("[extensions]\nobjectFormat = sha256\nobjectFormat = sha1\n"),
            "last wins"
        );
        assert!(
            !sha256("[extensions]\n# objectFormat = sha256\n"),
            "comment"
        );
    }
}
