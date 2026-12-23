//! What a command says: the two ends of it for the model, and all of it in
//! a file once that is more.

use std::collections::VecDeque;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Bytes of output kept from its start, and as many from its end.
pub(super) const KEEP: usize = 16 << 10;
/// The most a file takes.
const MOST: usize = 64 << 20;
/// Files older than this go, now and then when a new one is made.
const OLD: Duration = Duration::from_hours(7 * 24);
/// Bytes of output that go with the news of a command's end.
const LAST: usize = 2 << 10;

/// The start and the end of what went through, and how much did not stay.
#[derive(Debug, Default)]
pub(super) struct Ends {
    pub(super) head: Vec<u8>,
    pub(super) tail: VecDeque<u8>,
    pub(super) cut: usize,
}

impl Ends {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        let (head, rest) = bytes.split_at(bytes.len().min(KEEP - self.head.len()));
        self.head.extend_from_slice(head);
        let rest = {
            let skip = rest.len().saturating_sub(KEEP);
            self.cut += skip;
            &rest[skip..]
        };
        let over = (self.tail.len() + rest.len()).saturating_sub(KEEP);
        self.cut += over;
        self.tail.drain(..over);
        self.tail.extend(rest);
    }

    /// `more` is what the notice of a cut says beyond how much is missing.
    pub(super) fn text(mut self, more: &str) -> String {
        if self.cut == 0 {
            self.head.extend(self.tail);
            return String::from_utf8_lossy_owned(self.head);
        }
        // No half characters where it is cut.
        let head = self.head.len() - unfinished(&self.head);
        let begun = |b: &&u8| **b & 0xC0 == 0x80;
        let tail = self.tail.iter().take(3).take_while(begun).count();
        let cut = self.cut + (self.head.len() - head) + tail;
        self.tail.drain(..tail);
        format!(
            "{}\n[\u{2026} {cut} bytes left out{more} \u{2026}]\n{}",
            String::from_utf8_lossy(&self.head[..head]),
            String::from_utf8_lossy(self.tail.make_contiguous())
        )
    }

    /// The last lines.
    fn last(mut self) -> String {
        // (There is no tail before the head is full.)
        self.head.extend(self.tail);
        let from = self.head.len().saturating_sub(LAST);
        let mut last = &self.head[from..];
        if from > 0
            && let Some(line) = last.iter().position(|b| *b == b'\n')
            && line + 1 < last.len()
        {
            last = &last[line + 1..];
        }
        String::from_utf8_lossy(last).trim_end().to_owned()
    }
}

/// How many bytes at the end are the start of a character.
pub(super) fn unfinished(bytes: &[u8]) -> usize {
    let last = bytes.utf8_chunks().last().map_or(&[][..], |c| c.invalid());
    match str::from_utf8(last) {
        Err(e) if e.error_len().is_none() => last.len(),
        _ => 0,
    }
}

/// All a command said.
#[derive(Debug, Default)]
pub(super) struct Log {
    pub(super) ends: Ends,
    /// Where files go, if anywhere.
    dir: Option<PathBuf>,
    path: Option<PathBuf>,
    /// The file, while it takes more.
    file: Option<File>,
    /// How much more it takes.
    pub(super) room: usize,
    /// Why not all is in a file.
    flaw: Option<String>,
}

impl Log {
    pub(super) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            room: MOST,
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        if self.ends.head.len() + self.ends.tail.len() + bytes.len() > 2 * KEEP {
            self.save();
        }
        self.write(bytes);
        self.ends.push(bytes);
    }

    /// Have it all in a file from here on.
    pub(super) fn save(&mut self) {
        if self.path.is_some() || self.flaw.is_some() {
            return;
        }
        let Some(dir) = &self.dir else { return };
        match create(dir) {
            Ok((path, file)) => {
                (self.path, self.file) = (Some(path), Some(file));
                let ends = std::mem::take(&mut self.ends);
                let (a, b) = ends.tail.as_slices();
                for part in [&ends.head, a, b] {
                    self.write(part);
                }
                self.ends = ends;
            }
            Err(e) => self.flaw = Some(format!("it could not be kept in a file: {e}")),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        let Some(file) = &mut self.file else { return };
        let fits = bytes.len().min(self.room);
        self.room -= fits;
        let why = match file.write_all(&bytes[..fits]) {
            Ok(()) if fits == bytes.len() => return,
            Ok(()) => format!("the file ends after {} MiB", MOST >> 20),
            Err(e) => format!("the file ends early: {e}"),
        };
        // For whoever reads it while the command goes on.
        let _ = write!(file, "\n[{why}]\n");
        self.flaw = Some(why);
        self.file = None;
    }

    /// Where all of it is, or why not; to go on a line. Empty if nobody asked
    /// for files.
    pub(super) fn whereabouts(&self) -> String {
        match (&self.path, &self.flaw) {
            (Some(path), None) => format!("; all output: {}", path.display()),
            (Some(path), Some(why)) => format!("; all output: {} ({why})", path.display()),
            (None, Some(why)) => format!("; {why}"),
            (None, None) => String::new(),
        }
    }

    /// As the model reads it.
    pub(super) fn text(self) -> String {
        let place = self.whereabouts();
        self.ends.text(&place)
    }

    pub(super) fn last(self) -> String {
        self.ends.last()
    }
}

/// A file with `script` in it, if there can be one; it goes as the others do.
pub(super) fn script(dir: &Path, script: &str) -> Option<PathBuf> {
    let (path, mut file) = create(dir).ok()?;
    file.write_all(script.as_bytes()).ok()?;
    Some(path)
}

/// A new file in `dir`, for this user only: output may hold secrets.
#[expect(
    clippy::disallowed_methods,
    reason = "real files, with real times, are what this is about"
)]
fn create(dir: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut maker = DirBuilder::new();
    maker.recursive(true);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
        maker.mode(0o700);
        options.mode(0o600);
    }
    maker.create(dir)?;
    // One that was there already may be open to others, or another's: then
    // this fails. (Windows: it is in the user's profile, which is private.)
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let now = SystemTime::now();
    let nth = NEXT.fetch_add(1, Ordering::Relaxed);
    if nth.is_multiple_of(64) {
        for entry in std::fs::read_dir(dir)?.flatten() {
            let changed = entry.metadata().and_then(|m| m.modified());
            if changed.is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > OLD)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let seconds = now.duration_since(SystemTime::UNIX_EPOCH);
    let path = dir.join(format!(
        "{}-{}-{nth}.txt",
        seconds.unwrap_or_default().as_secs(),
        std::process::id()
    ));
    let file = options.open(&path)?;
    Ok((path, file))
}
