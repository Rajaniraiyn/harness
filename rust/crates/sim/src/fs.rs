//! `SimFs`: an in-memory [`os::Fs`] with seeded faults, and a generator for
//! repositories with a valid `.git/index`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use os::{BoxFuture, Meta};

use crate::rng::Rng;

/// Fault knobs (per 1000 operations).
#[derive(Clone, Copy, Debug, Default)]
pub struct FsFaults {
    /// A read fails with an I/O error.
    pub read_errors: u64,
    /// A read (or stat) takes a while (virtual time).
    pub slow: u64,
    /// The longest slow operation.
    pub slow_max: Duration,
    /// An atomic write fails (nothing changes).
    pub write_errors: u64,
}

#[derive(Clone, Debug)]
enum Node {
    Dir,
    File { bytes: Vec<u8>, modified_ns: u128 },
}

#[derive(Debug)]
struct Tree {
    nodes: BTreeMap<PathBuf, Node>,
    rng: Rng,
    faults: FsFaults,
    clock_ns: u128,
    reads: u64,
    writes: u64,
    failed: u64,
}

/// The in-memory filesystem (cheap to clone: shared).
#[derive(Clone, Debug)]
pub struct SimFs {
    tree: Arc<Mutex<Tree>>,
}

/// Counters for oracles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsStats {
    /// Reads served (or failed).
    pub reads: u64,
    /// Atomic writes that succeeded.
    pub writes: u64,
    /// Operations failed by injection.
    pub failed: u64,
}

/// Lexically normalized absolute form (no `.`/`..`), so lookups agree.
fn norm(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in path.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

impl SimFs {
    /// An empty tree (just `/`) with `faults` drawn from `rng`.
    pub fn new(rng: Rng, faults: FsFaults) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(PathBuf::from("/"), Node::Dir);
        Self {
            tree: Arc::new(Mutex::new(Tree {
                nodes,
                rng,
                faults,
                clock_ns: 1_700_000_000_000_000_000,
                reads: 0,
                writes: 0,
                failed: 0,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Tree> {
        crate::lock(&self.tree)
    }

    /// Create (or replace) a file, with its parent directories.
    pub fn put(&self, path: impl AsRef<Path>, bytes: impl Into<Vec<u8>>) {
        let mut t = self.lock();
        put(&mut t, &norm(path.as_ref()), bytes.into());
    }

    /// Create a directory and its parents.
    pub fn mkdir(&self, path: impl AsRef<Path>) {
        let mut t = self.lock();
        mkdirs(&mut t, &norm(path.as_ref()));
    }

    /// The file's bytes, if it exists (no faults).
    pub fn get(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        match self.lock().nodes.get(&norm(path.as_ref())) {
            Some(Node::File { bytes, .. }) => Some(bytes.clone()),
            _ => None,
        }
    }

    /// Every file path, sorted.
    pub fn files(&self) -> Vec<PathBuf> {
        self.lock()
            .nodes
            .iter()
            .filter(|(_, n)| matches!(n, Node::File { .. }))
            .map(|(p, _)| p.clone())
            .collect()
    }

    /// Counters so far.
    pub fn stats(&self) -> FsStats {
        let t = self.lock();
        FsStats {
            reads: t.reads,
            writes: t.writes,
            failed: t.failed,
        }
    }

    /// A git work tree at `root` with `n` source files (paths from `rng`)
    /// and a valid `.git/index` listing them (v2–v4, SHA-1 or SHA-256).
    /// Returns the relative paths, sorted.
    pub fn repo(&self, root: &Path, n: usize, rng: &mut Rng) -> Vec<String> {
        const DIRS: &[&str] = &[
            "src",
            "src/net",
            "src/ui",
            "crates/core/src",
            "docs",
            "tests",
            "scripts",
            "assets/img",
            "lib/util",
            "examples",
        ];
        const STEMS: &[&str] = &[
            "main", "lib", "client", "parser", "render", "screen", "token", "config", "error",
            "buffer", "history", "menu", "paint", "query", "index", "worker",
        ];
        const EXTS: &[&str] = &["rs", "md", "toml", "txt", "json", "sh"];
        let mut paths = Vec::with_capacity(n);
        for i in 0..n {
            let dir = rng.pick(DIRS);
            let stem = rng.pick(STEMS);
            let ext = rng.pick(EXTS);
            paths.push(format!("{dir}/{stem}_{i}.{ext}"));
        }
        if rng.chance(1, 4) {
            paths.push("README.md".into());
        }
        paths.sort();
        paths.dedup();
        let version = *rng.pick(&[2u32, 3, 4]);
        let hash = if rng.chance(1, 5) {
            find::Hash::Sha256
        } else {
            find::Hash::Sha1
        };
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let index = find::testing::index_of(version, hash, &refs);
        let git = root.join(".git");
        self.put(git.join("index"), index);
        self.put(git.join("HEAD"), "ref: refs/heads/main\n");
        let config = if hash == find::Hash::Sha256 {
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectFormat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n"
        };
        self.put(git.join("config"), config);
        for p in &paths {
            self.put(root.join(p), format!("// {p}\n"));
        }
        paths
    }

    /// Draw the faults of one operation: `Err` if it fails, else the delay.
    fn fault(&self, path: &Path, write: bool) -> Result<Duration, io::Error> {
        let mut t = self.lock();
        let f = t.faults;
        let fail = if write { f.write_errors } else { f.read_errors };
        if t.rng.chance(fail, 1000) {
            t.failed += 1;
            return Err(io::Error::other(format!(
                "sim: injected I/O error on {}",
                path.display()
            )));
        }
        Ok(if t.rng.chance(f.slow, 1000) {
            let max = u64::try_from(f.slow_max.as_millis()).unwrap_or(u64::MAX);
            t.rng.ms(1, max.max(1))
        } else {
            Duration::ZERO
        })
    }
}

fn mkdirs(t: &mut Tree, dir: &Path) {
    for a in dir.ancestors() {
        t.nodes.entry(a.to_path_buf()).or_insert(Node::Dir);
    }
}

fn put(t: &mut Tree, path: &Path, bytes: Vec<u8>) {
    if let Some(parent) = path.parent() {
        mkdirs(t, parent);
    }
    t.clock_ns += 1_000_000;
    let modified_ns = t.clock_ns;
    t.nodes
        .insert(path.to_path_buf(), Node::File { bytes, modified_ns });
}

async fn delay(d: Duration) {
    if !d.is_zero() {
        rt::sleep(d).await;
    }
}

fn not_found(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("sim: {} not found", path.display()),
    )
}

impl os::Fs for SimFs {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        Box::pin(async move {
            self.lock().reads += 1;
            let d = self.fault(path, false)?;
            delay(d).await;
            let p = norm(path);
            match self.lock().nodes.get(&p) {
                Some(Node::File { bytes, .. }) => Ok(bytes.clone()),
                Some(Node::Dir) => Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "sim: is a directory",
                )),
                None => Err(not_found(path)),
            }
        })
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Meta>> {
        Box::pin(async move {
            // Stats are cheap and never fail by injection; they may be slow.
            let d = self.fault(path, false).unwrap_or(Duration::ZERO);
            delay(d).await;
            let p = norm(path);
            match self.lock().nodes.get(&p) {
                Some(Node::File { bytes, modified_ns }) => Ok(Meta {
                    len: bytes.len() as u64,
                    modified_ns: Some(*modified_ns),
                    is_dir: false,
                }),
                Some(Node::Dir) => Ok(Meta {
                    len: 0,
                    modified_ns: None,
                    is_dir: true,
                }),
                None => Err(not_found(path)),
            }
        })
    }

    fn write_atomic<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            let d = self.fault(path, true)?;
            delay(d).await;
            let p = norm(path);
            let mut t = self.lock();
            if matches!(t.nodes.get(&p), Some(Node::Dir)) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "sim: is a directory",
                ));
            }
            put(&mut t, &p, bytes);
            t.writes += 1;
            Ok(())
        })
    }

    fn append<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            let d = self.fault(path, true)?;
            delay(d).await;
            let p = norm(path);
            let mut t = self.lock();
            if matches!(t.nodes.get(&p), Some(Node::Dir)) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "sim: is a directory",
                ));
            }
            let mut all = match t.nodes.get(&p) {
                Some(Node::File { bytes, .. }) => bytes.clone(),
                _ => Vec::new(),
            };
            all.extend(bytes);
            put(&mut t, &p, all);
            t.writes += 1;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_repo_is_discovered_and_listed() {
        for seed in 0..32 {
            let mut rng = Rng::new(seed);
            let fs = SimFs::new(Rng::new(seed), FsFaults::default());
            let root = Path::new("/home/u/proj");
            let paths = fs.repo(root, 40, &mut rng);
            let find = |dir| rt::sim::Sim::new(seed).block_on(hub::discover(&fs, dir));
            let src = root.join("src");
            let repo = find(&src).expect("repo found");
            assert_eq!(repo.index, root.join(".git").join("index"));
            let bytes = fs.get(&repo.index).expect("index");
            let mut files = find::Files::parse(&bytes, repo.hash, &repo.prefix).expect("parses");
            let m = files.search("", 1000);
            assert!(!m.is_empty(), "seed {seed}: listing");
            let top = find(root).expect("root");
            let mut all = find::Files::parse(&bytes, top.hash, &top.prefix).expect("parses");
            let target = &paths[paths.len() / 2];
            let hit = all.search(target, 5);
            assert_eq!(hit[0].path, *target, "seed {seed}: exact path ranks first");
        }
    }

    #[test]
    fn faults_are_seeded() {
        let run = |seed| {
            let fs = SimFs::new(
                Rng::new(seed),
                FsFaults {
                    read_errors: 500,
                    ..FsFaults::default()
                },
            );
            fs.put("/a", "x");
            let sim = rt::sim::Sim::new(seed);
            sim.block_on(async {
                let mut v = Vec::new();
                for _ in 0..32 {
                    v.push(os::Fs::read(&fs, Path::new("/a")).await.is_ok());
                }
                v
            })
        };
        assert_eq!(run(3), run(3));
        assert!(run(3).contains(&false) && run(3).contains(&true));
    }
}
