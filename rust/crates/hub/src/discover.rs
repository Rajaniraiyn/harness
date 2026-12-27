//! Which repository a directory is in: up to the first ancestor with a
//! `.git`. A directory is the git dir; a file (linked worktrees, submodules)
//! begins with `gitdir:` and names it. The object format (SHA-1 or SHA-256)
//! is `extensions.objectFormat` in the config of the common dir (`commondir`,
//! for a linked worktree) or the git dir.

use std::path::{Path, PathBuf};

use find::Hash;

/// A work tree's index and how its paths relate to the start directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    /// The file to read and to stat for staleness.
    pub index: PathBuf,
    /// Start directory relative to the work tree, `/`-separated with a
    /// trailing `/` (empty at the root). Listed paths have it removed.
    pub prefix: String,
    /// Object format (entry layout of the index).
    pub hash: Hash,
}

/// The repository `cwd` (an absolute path) is in, if it is in one.
pub async fn discover(fs: &dyn os::Fs, cwd: &Path) -> Option<Repo> {
    let text = async |path: PathBuf| String::from_utf8(fs.read(&path).await.ok()?).ok();
    for root in cwd.ancestors() {
        let dot = root.join(".git");
        let Ok(meta) = fs.metadata(&dot).await else {
            continue;
        };
        let git_dir = if meta.is_dir {
            dot
        } else {
            // Anything else stops the walk (as git does).
            let link = text(dot).await?;
            root.join(link.strip_prefix("gitdir:")?.trim())
        };
        let common = text(git_dir.join("commondir")).await;
        let common = common.map_or_else(|| git_dir.clone(), |to| git_dir.join(to.trim()));
        let config = text(common.join("config")).await;
        let mut prefix = String::new();
        for part in cwd.strip_prefix(root).ok()?.components() {
            prefix.push_str(part.as_os_str().to_str()?);
            prefix.push('/');
        }
        return Some(Repo {
            index: git_dir.join("index"),
            prefix,
            hash: match config {
                Some(config) if object_format_sha256(&config) => Hash::Sha256,
                _ => Hash::Sha1,
            },
        });
    }
    None
}

/// `objectFormat` under `[extensions]` is `sha256` in git config text (the
/// last setting wins; section and key names are case-insensitive, values may
/// be quoted and followed by a `#` / `;` comment). Subsections, includes and
/// continuation lines are not handled.
fn object_format_sha256(config: &str) -> bool {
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
    use std::future::ready;
    use std::io;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// An in-memory tree: directories (without bytes) and files by path.
    #[derive(Default)]
    struct Tree(BTreeMap<PathBuf, Option<Vec<u8>>>);

    impl Tree {
        fn dir(mut self, p: &str) -> Self {
            self.0.insert(p.into(), None);
            self
        }

        fn file(mut self, p: &str, body: &str) -> Self {
            self.0.insert(p.into(), Some(body.into()));
            self
        }
    }

    impl os::Fs for Tree {
        fn read<'a>(&'a self, path: &'a Path) -> os::BoxFuture<'a, io::Result<Vec<u8>>> {
            let file = self.0.get(path).cloned().flatten();
            Box::pin(ready(file.ok_or_else(|| io::ErrorKind::NotFound.into())))
        }

        fn metadata<'a>(&'a self, path: &'a Path) -> os::BoxFuture<'a, io::Result<os::Meta>> {
            let meta = self.0.get(path).map(|file| os::Meta {
                len: 0,
                modified_ns: None,
                is_dir: file.is_none(),
            });
            Box::pin(ready(meta.ok_or_else(|| io::ErrorKind::NotFound.into())))
        }

        fn write_atomic<'a>(
            &'a self,
            _: &'a Path,
            _: Vec<u8>,
        ) -> os::BoxFuture<'a, io::Result<()>> {
            unreachable!("it only looks")
        }

        fn append<'a>(&'a self, _: &'a Path, _: Vec<u8>) -> os::BoxFuture<'a, io::Result<()>> {
            unreachable!("it only looks")
        }
    }

    fn discover(dir: &Path, tree: &Tree) -> Option<Repo> {
        let found = pin!(super::discover(tree, dir));
        match found.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(found) => found,
            Poll::Pending => unreachable!("nothing takes time"),
        }
    }

    #[test]
    fn finds_the_nearest_git_dir_and_prefix() {
        let t = Tree::default().dir("/w/.git").dir("/w/a/b");
        let r = discover(Path::new("/w/a/b"), &t).expect("repo");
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
        assert_eq!(r.index, Path::new("/w/sub/../.git/modules/sub/index"));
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
