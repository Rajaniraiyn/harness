//! [`os::Fs`] on the real filesystem, each call on `rt::spawn_blocking`.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use os::{BoxFuture, Fs, Meta};

/// The real filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

impl Fs for RealFs {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        let path = path.to_path_buf();
        Box::pin(rt::spawn_blocking(move || std::fs::read(path)))
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Meta>> {
        let path = path.to_path_buf();
        Box::pin(rt::spawn_blocking(move || {
            std::fs::metadata(path).map(|m| meta(&m))
        }))
    }

    fn write_atomic<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        let path = path.to_path_buf();
        Box::pin(rt::spawn_blocking(move || write_atomic(&path, &bytes)))
    }

    fn append<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        let path = path.to_path_buf();
        Box::pin(rt::spawn_blocking(move || append(&path, &bytes)))
    }
}

fn meta(m: &std::fs::Metadata) -> Meta {
    Meta {
        len: m.len(),
        modified_ns: m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos()),
        is_dir: m.is_dir(),
    }
}

/// A temporary file next to `path`, unique within this process and (by the
/// pid) across processes.
fn temp_path(path: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| os::error(io::ErrorKind::InvalidInput, "write_atomic: no file name"))?;
    let mut tmp = std::ffi::OsString::from(".");
    tmp.push(name);
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(tmp))
}

/// Temp file in the same directory, written and flushed to disk, then
/// renamed over `path` (`MoveFileExW(REPLACE_EXISTING)` on Windows). The
/// parent directory is created if missing (e.g. a fresh state dir). On Unix
/// only the owner can read the result: prompts may hold secrets.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = temp_path(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let r = (|| {
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// In one write, so that two processes never mix their bytes.
fn append(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = match options.open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path.parent().unwrap_or(Path::new("")))?;
            options.open(path)
        }
        opened => opened,
    };
    file?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::RealFs;
    use os::Fs as _;

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "calls Miri does not know")]
    fn written_files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::current_dir()
            .unwrap()
            .join("../../target/term-fs-test")
            .join(format!("{}-private", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("history");
        // A file an older version left readable by everyone.
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::write_atomic(&file, b"new").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls Miri does not know")]
    fn read_write_metadata() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("../../target/term-fs-test")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("sub").join("state.txt");
        let fs = RealFs;
        rt::run(async {
            fs.write_atomic(&file, b"one".to_vec()).await.unwrap();
            assert_eq!(fs.read(&file).await.unwrap(), b"one");
            fs.write_atomic(&file, b"second".to_vec()).await.unwrap();
            assert_eq!(fs.read(&file).await.unwrap(), b"second");
            fs.append(&file, b" and".to_vec()).await.unwrap();
            assert_eq!(fs.read(&file).await.unwrap(), b"second and");
            let new = dir.join("new").join("log");
            for more in ["a", "b"] {
                fs.append(&new, more.into()).await.unwrap();
            }
            assert_eq!(fs.read(&new).await.unwrap(), b"ab");
            let m = fs.metadata(&file).await.unwrap();
            assert!(!m.is_dir);
            assert_eq!(m.len, 10);
            assert!(m.modified_ns.is_some());
            assert!(fs.metadata(&dir).await.unwrap().is_dir);
            assert_eq!(
                fs.read(&dir.join("missing")).await.unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        });
        // No temporary files left behind.
        let left: Vec<_> = std::fs::read_dir(dir.join("sub")).unwrap().collect();
        assert_eq!(left.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
