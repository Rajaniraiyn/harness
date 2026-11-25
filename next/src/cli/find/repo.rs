//! Repository discovery and atomic index loading.

use std::{
    fs::{self, File, Metadata},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};

use super::{Error, Files};

const MAX_INDEX: u64 = 256 << 20;

/// A Git work tree and the index belonging to that work tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Repo {
    work_tree: PathBuf,
    index: PathBuf,
    hash_len: usize,
}

/// Portable index staleness hint, consisting of file length and modification time.
///
/// Git writes a fresh index before renaming it into place, so ordinary
/// replacements change the mtime even when their length stays the same.
/// A replacement with identical metadata is indistinguishable in one stat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    mtime: SystemTime,
}

impl Stamp {
    fn read(meta: &Metadata) -> Result<Self, Error> {
        Ok(Self {
            len: meta.len(),
            mtime: meta.modified()?,
        })
    }
}

impl Repo {
    /// Walks up from the given directory to the nearest Git work tree.
    ///
    /// Follows gitdir indirection, including linked worktrees and submodules.
    /// A worktree's own index supplies paths relative to [`Self::work_tree`].
    ///
    /// `dir` is absolute (the caller's `current_dir`): `std::path::absolute` would be a
    /// second Win32 path normalizer, 1.2 KB, for a path that already is one.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when repository metadata cannot be read, or
    /// [`Error::Corrupt`] for malformed gitdir or commondir data.
    pub(crate) fn discover(dir: &Path) -> Result<Option<Repo>, Error> {
        for root in dir.ancestors() {
            let dot = root.join(".git");
            let git_dir = match fs::metadata(&dot) {
                Ok(meta) if meta.is_dir() => dot,
                Ok(meta) if meta.is_file() => {
                    let link = fs::read_to_string(dot)?;
                    let path = link
                        .strip_prefix("gitdir:")
                        .ok_or(Error::Corrupt("gitdir"))?;
                    resolve(root, path.strip_prefix(' ').unwrap_or(path), "gitdir")?
                }
                Ok(_) => return Err(Error::Corrupt(".git entry")),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let config_dir = match fs::read_to_string(git_dir.join("commondir")) {
                Ok(common) => resolve(&git_dir, &common, "commondir")?,
                Err(error) if error.kind() == ErrorKind::NotFound => git_dir.clone(),
                Err(error) => return Err(error.into()),
            };
            let hash_len = match fs::read(config_dir.join("config")) {
                Ok(config) if object_format_sha256(&String::from_utf8_lossy(&config)) => 32,
                Ok(_) => 20,
                Err(error) if error.kind() == ErrorKind::NotFound => 20,
                Err(error) => return Err(error.into()),
            };
            return Ok(Some(Self {
                work_tree: root.to_path_buf(),
                index: git_dir.join("index"),
                hash_len,
            }));
        }
        Ok(None)
    }

    /// The work tree root.
    pub(crate) fn work_tree(&self) -> &Path {
        &self.work_tree
    }

    /// Reads the index metadata in one call for comparison with [`Files::stamp`].
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the index metadata cannot be read.
    pub(crate) fn stamp(&self) -> Result<Stamp, Error> {
        Stamp::read(&fs::metadata(&self.index)?)
    }

    /// Reads, validates and builds the listing as one operation.
    ///
    /// The stamp and bytes come from the same open file. Git can replace the
    /// path during the read and the resulting listing still describes one index.
    /// The read is bounded to 256 MiB.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the read fails, [`Error::Corrupt`] if validation fails, or
    /// [`Error::Unsupported`] for an oversized index or unsupported format.
    pub(crate) fn load(&self) -> Result<Files, Error> {
        let mut file = File::open(&self.index)?;
        let stamp = Stamp::read(&file.metadata()?)?;
        if stamp.len > MAX_INDEX {
            return Err(Error::Unsupported("index size"));
        }
        let mut bytes = vec![0; stamp.len as usize];
        file.read_exact(&mut bytes)?;
        Files::from_index(&bytes, self.hash_len, stamp)
    }
}

fn resolve(root: &Path, link: &str, kind: &'static str) -> Result<PathBuf, Error> {
    let path = link.trim_end_matches(['\r', '\n']);
    if path.is_empty() || path.contains(['\0', '\n', '\r']) {
        return Err(Error::Corrupt(kind));
    }
    Ok(root.join(path))
}

/// `objectFormat` under `[extensions]` is `sha256` in git config text (the
/// last setting wins; section and key names are case-insensitive, values may
/// be quoted and followed by a `#` / `;` comment).
pub(super) fn object_format_sha256(config: &str) -> bool {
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

#[cfg(all(test, not(miri)))]
mod tests {
    use super::super::{Error, Scratch, git::tests::test_index};
    use super::Repo;
    use std::{
        fs::{self, File},
        io::ErrorKind,
        num::NonZeroUsize,
        path::PathBuf,
        time::{Duration, SystemTime},
    };

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir();
            for suffix in 0.. {
                let path = root.join(format!(
                    "harness-find-{}-{label}-{suffix}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("create temporary directory: {error}"),
                }
            }
            unreachable!("temporary suffixes are unbounded")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discovers_from_nested_directory_and_follows_gitdir_files() {
        let temp = Temp::new("discover");
        let root = temp.0.join("a project");
        let nested = root.join("deep/sub");
        fs::create_dir_all(&nested).unwrap();
        assert!(Repo::discover(&nested).unwrap().is_none());

        let git_dir = temp.0.join("git metadata");
        fs::create_dir(&git_dir).unwrap();
        fs::write(root.join(".git"), "gitdir: ../git metadata\r\n").unwrap();
        fs::write(git_dir.join("index"), test_index(&["deep/sub/a file"])).unwrap();

        let repo = Repo::discover(&nested).unwrap().unwrap();
        assert_eq!(repo.work_tree(), root);
        let files = repo.load().unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files.iter().last().unwrap().raw, b"deep/sub/a file");

        fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        assert_eq!(
            Repo::discover(&nested)
                .unwrap()
                .unwrap()
                .load()
                .unwrap()
                .len(),
            3
        );

        fs::write(nested.join(".git"), "gitdir: \n").unwrap();
        assert_eq!(Repo::discover(&nested), Err(Error::Corrupt("gitdir")));
    }

    #[test]
    fn linked_worktree_uses_local_index_and_common_config() {
        let temp = Temp::new("linked");
        let common = temp.0.join("main/.git");
        let local = common.join("worktrees/linked");
        let work_tree = temp.0.join("linked");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir(&work_tree).unwrap();
        fs::write(
            work_tree.join(".git"),
            "gitdir: ../main/.git/worktrees/linked\n",
        )
        .unwrap();
        fs::write(local.join("commondir"), "../..\n").unwrap();
        fs::write(
            common.join("config"),
            "[extensions]\nobjectFormat = sha256\n",
        )
        .unwrap();
        let mut index = test_index(&[]);
        index.extend([0; 12]);
        fs::write(local.join("index"), index).unwrap();
        fs::write(common.join("index"), b"not this index").unwrap();

        let repo = Repo::discover(&work_tree).unwrap().unwrap();
        assert_eq!(repo.work_tree(), work_tree);
        assert!(repo.load().unwrap().is_empty());
        assert_eq!(repo.load().unwrap().stamp(), Some(repo.stamp().unwrap()));
    }

    #[test]
    fn stale_listings_reload_atomically_and_keep_boosts() {
        let temp = Temp::new("reload");
        let git_dir = temp.0.join(".git");
        fs::create_dir(&git_dir).unwrap();
        let repo = Repo::discover(&temp.0).unwrap().unwrap();
        assert!(matches!(repo.load(), Err(Error::Io(ErrorKind::NotFound))));

        let index = git_dir.join("index");
        fs::write(&index, test_index(&["a.rs", "z.rs"])).unwrap();
        let initial = repo.load().unwrap();
        assert_eq!(initial.stamp(), Some(repo.stamp().unwrap()));
        let mut scratch = Scratch::default();
        scratch.boost("z.rs");
        let limit = NonZeroUsize::MIN;
        assert_eq!(
            initial
                .search("rs", limit, &mut scratch)
                .next()
                .unwrap()
                .entry
                .path,
            "z.rs"
        );

        // A bad second entry fails after the first has decoded.
        fs::write(&index, test_index(&["z.rs", "a.rs"])).unwrap();
        assert!(matches!(repo.load(), Err(Error::Corrupt(_))));
        assert_eq!(
            initial.iter().map(|entry| entry.path).collect::<Vec<_>>(),
            ["a.rs", "z.rs"]
        );

        fs::write(&index, test_index(&["a.rs", "b/c.rs", "z.rs"])).unwrap();
        let loaded = repo.load().unwrap();
        assert_ne!(initial.stamp(), loaded.stamp());
        assert_eq!(loaded.stamp(), Some(repo.stamp().unwrap()));
        assert_eq!(
            loaded.iter().map(|entry| entry.path).collect::<Vec<_>>(),
            ["a.rs", "b/", "b/c.rs", "z.rs"]
        );
        assert_eq!(
            loaded
                .search("rs", limit, &mut scratch)
                .next()
                .unwrap()
                .entry
                .path,
            "z.rs"
        );
    }

    #[test]
    fn same_length_atomic_replacement_changes_stamp() {
        let temp = Temp::new("rename");
        let git_dir = temp.0.join(".git");
        fs::create_dir(&git_dir).unwrap();
        let repo = Repo::discover(&temp.0).unwrap().unwrap();
        let write_at = |name: &str, file: &str, seconds| {
            let path = git_dir.join(name);
            fs::write(&path, test_index(&[file])).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
            path
        };
        let index = write_at("index", "a.rs", 1_700_000_000);
        let previous = repo.load().unwrap();
        let lock = write_at("index.lock", "z.rs", 1_700_000_002);
        fs::rename(lock, index).unwrap();
        let newer = repo.load().unwrap();
        assert_eq!(previous.stamp().unwrap().len, newer.stamp().unwrap().len);
        assert_ne!(previous.stamp(), newer.stamp());
        assert_eq!(newer.iter().next().unwrap().path, "z.rs");
    }
}
