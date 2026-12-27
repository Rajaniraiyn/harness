//! A tool that changes files: exact text for other text.
//!
//! The shell could do it, but for quoting: what a program's text means to
//! `bash` or `PowerShell` is what models get wrong. It can go wherever the
//! shell can, also out of the session's directory: a fence with an open gate
//! next to it keeps nobody in, and leads around by the shell.
//!
//! The text is looked for in the file as it is now, so nothing has to be
//! read before or remembered: if somebody else changed it there, it is not
//! found. A file is replaced whole by one written next to it.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use agent::{Agent, Ready, Running, Tool};
use json::{Decode, Schema};
use llm::ToolResult;

/// Bytes of the longest file it takes: more is no source.
const LARGE: u64 = 16 << 20;
/// Bytes of a diff that are shown, and of a line of one.
const SHOWN: usize = 8 << 10;
const LINE: usize = 500;
/// Unchanged lines shown on both sides of a change.
const AROUND: usize = 3;

/// What the model passes.
#[derive(Decode, Schema)]
struct Input {
    path: String,
    /// Found in the file as it is, made together or not at all.
    edits: Vec<Change>,
}

#[derive(Debug, Decode, Schema)]
struct Change {
    /// Exact text that is there once. Empty: create the file.
    old: String,
    new: String,
    /// Replace every one.
    all: Option<bool>,
}

/// The tool; and where paths begin, if not where this process is.
#[derive(Debug)]
pub(crate) struct Edit(pub(crate) Option<Arc<proto::Open>>);

impl Tool for Edit {
    fn spec(&self) -> &llm::Tool {
        const SPEC: &llm::Tool = &llm::Tool {
            name: Cow::Borrowed("edit"),
            description: Cow::Borrowed(
                "Change or create a text file. Better than the shell for that: nothing needs \
                 quoting. Line endings are kept.",
            ),
            schema: Cow::Borrowed(Input::SCHEMA),
        };
        SPEC
    }

    fn title(&self, input: &str) -> String {
        format!("edit {}", agent::about(input, |i: Input| i.path))
    }

    /// It is done when this returns: calls of one reply are made in their
    /// order, and a file takes a few milliseconds.
    fn start(&self, input: &str, _: &Agent) -> Box<dyn Running + Send> {
        agent::begin(input, |input: Input| {
            // (Else there would be a directory of that name, and somebody who
            // removes it with a shell.)
            if Path::new(&input.path).starts_with("~") {
                return Err("`~` is for the shell only: give the whole path".to_owned());
            }
            let place = self.0.as_ref().map_or(Path::new(""), |p| Path::new(&p.cwd));
            let (said, diff) = edit(&place.join(&input.path), &input.edits)?;
            Ok(Ready::shown(ToolResult::ok(said), diff))
        })
    }
}

/// Make the changes. What the model hears of it, and what the user sees.
fn edit(path: &Path, changes: &[Change]) -> Result<(String, String), String> {
    // Two sessions, or two agents of one, may be at the same file.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let create = matches!(changes, [only] if only.old.is_empty());
    let (path, there) = match open(path) {
        Ok((path, there)) => (Cow::Owned(path), Some(there)),
        Err(e) if e.kind() == ErrorKind::NotFound && create => (Cow::Borrowed(path), None),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(format!("there is no such file: {}", path.display()));
        }
        Err(e) if e.kind() == ErrorKind::InvalidData => {
            return Err("it is not UTF-8: change it with the shell".to_owned());
        }
        Err(e) => return Err(format!("could not open it to change it: {e}")),
    };
    let text = there.as_ref().map_or("", |(_, text)| text);
    let flat = flat(text);
    let changes = find(&flat, changes)?;
    let like = there.as_ref().map(|(meta, _)| meta);
    let written = write(&path, &made(text, &changes), like);
    written.map_err(|e| format!("could not write it: {e}"))?;
    let said = match changes.len() {
        _ if there.is_none() => "created".to_owned(),
        1 => "done".to_owned(),
        n => format!("done in {n} places"),
    };
    Ok((said, diff(&flat, &changes)))
}

/// Text to go in for what is in a range of the [`flat`] text.
type Found<'a> = (Range<usize>, &'a str);

/// Where in `text` the changes are to be made, in that order.
fn find<'a>(text: &str, changes: &'a [Change]) -> Result<Vec<Found<'a>>, String> {
    let mut found = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        if let Err(why) = place(text, change, &mut found) {
            return Err(match changes {
                [_] => why,
                _ => format!("edit {}, so none was made: {why}", i + 1),
            });
        }
    }
    for pair in found.windows(2) {
        if pair[0].0.end > pair[1].0.start {
            return Err(format!(
                "none was made: two are for the same text in line {}, so make them one",
                line(text, pair[1].0.start)
            ));
        }
    }
    if found.is_empty() {
        return Err("there are no edits".to_owned());
    }
    Ok(found)
}

/// Add where `change` is to be made.
fn place<'a>(text: &str, change: &'a Change, found: &mut Vec<Found<'a>>) -> Result<(), String> {
    /// Lines it names.
    const MOST: usize = 9;
    let (old, every) = (&*flat(&change.old), change.all == Some(true));
    if old.is_empty() {
        if !text.is_empty() {
            return Err("the file is there already: old has to be what to replace".to_owned());
        }
        found.push((0..0, &change.new));
        return Ok(());
    }
    if old == flat(&change.new) {
        return Err("old and new are the same".to_owned());
    }
    // (Where one is meant they may overlap: then it is not clear which.)
    let step = if every {
        old.len()
    } else {
        old.ceil_char_boundary(1)
    };
    let mut lines = Vec::new();
    let mut from = 0;
    while lines.len() < MOST
        && let Some(at) = text[from..].find(old)
    {
        let at = from + at;
        from = at + step;
        if !every {
            lines.push(line(text, at));
        }
        let place = found.partition_point(|(range, _)| range.start < at);
        found.insert(place, (at..at + old.len(), &change.new));
    }
    if from == 0 {
        return Err(closest(text, old));
    }
    if lines.len() > 1 {
        return Err(format!(
            "old is there more than once, in lines {}: add what is around the one you mean, or \
             set all",
            lines.join(", ")
        ));
    }
    Ok(())
}

/// `text` with `\n` for line endings.
fn flat(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n").into()
    } else {
        text.into()
    }
}

fn line(text: &str, at: usize) -> String {
    (1 + text[..at].matches('\n').count()).to_string()
}

/// `text` with the changes made: with the line endings it has, and what was
/// not to change as it was.
fn made(text: &str, changes: &[Found<'_>]) -> String {
    let first = text.find('\n').map(|at| text[..at].ends_with('\r'));
    let mut out = String::with_capacity(text.len());
    let (mut done, mut ends) = (0, 0);
    let mut returns = text.match_indices("\r\n").map(|(at, _)| at).peekable();
    // Where that is with the `\r`s that `find` did not see.
    let mut place = |at: usize| {
        while returns.next_if(|r| r - ends < at).is_some() {
            ends += 1;
        }
        at + ends
    };
    for (range, new) in changes {
        out.push_str(&text[done..place(range.start)]);
        done = place(range.end);
        match first {
            Some(true) => out.push_str(&flat(new).replace('\n', "\r\n")),
            Some(false) => out.push_str(&flat(new)),
            // It has none yet: they are as the model wants them.
            None => out.push_str(new),
        }
    }
    out.push_str(&text[done..]);
    out
}

/// How many bytes two texts have in common at the start, and then at the end.
fn common(a: &str, b: &str) -> (usize, usize) {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let most = a.len().min(b.len());
    let mut start = 0;
    while start < most && a[start] == b[start] {
        start += 1;
    }
    let mut end = 0;
    while end < most - start && a[a.len() - 1 - end] == b[b.len() - 1 - end] {
        end += 1;
    }
    (start, end)
}

/// What to say when `old` is not there: what is there in its place.
fn closest(text: &str, old: &str) -> String {
    /// Lines of `old` it goes by.
    const MOST: usize = 40;
    /// Lines it shows.
    const SHOW: usize = 6;
    let want: Vec<&str> = old.lines().take(MOST).collect();
    let have: Vec<&str> = text.lines().collect();
    // As much of them as has to be the same: half.
    let (mut best, mut most) = (None, want.iter().map(|line| line.trim().len()).sum());
    for from in 0..have.len() {
        let mut score = 0;
        for (a, b) in want.iter().zip(&have[from..]) {
            let (a, b) = (a.trim(), b.trim());
            let (start, end) = common(a, b);
            // (Less by what one is longer.)
            score += (2 * (start + end)).saturating_sub(a.len().abs_diff(b.len()));
        }
        if score > most {
            (best, most) = (Some(from), score);
        }
    }
    let Some(from) = best else {
        return "old is not there, nor anything like it: look at the file again".to_owned();
    };
    // From the first line that is not the same.
    let same = (want.iter().zip(&have[from..])).take_while(|(a, b)| a == b);
    let from = (from + same.count()).min(have.len() - 1);
    let mut out = format!(
        "old is not there. What comes closest, from line {}:\n",
        from + 1
    );
    let to = have.len().min(from + want.len().min(SHOW));
    for line in &have[from..to] {
        show(&mut out, "", line);
    }
    out.pop();
    out
}

fn show(out: &mut String, mark: &str, line: &str) {
    out.push_str(mark);
    out.push_str(&line[..line.floor_char_boundary(LINE)]);
    out.push('\n');
}

/// The changes as a unified diff, as much of it as is worth showing.
fn diff(text: &str, changes: &[Found<'_>]) -> String {
    let mut out = String::new();
    let begins = |text: &str, at: usize| {
        let before = text.as_bytes()[..at].iter();
        before.len() - before.rev().take_while(|b| **b != b'\n').count()
    };
    let ends = |text: &str, at: usize| {
        let rest = &text.as_bytes()[at..];
        let line = rest.iter().position(|b| *b == b'\n');
        line.map_or(text.len(), |n| at + n + 1)
    };
    let count = |text: &str| text.lines().count();
    // What of `text` is told, and the next line's number, before and after.
    let (mut done, mut minus, mut plus) = (0, 1, 1);
    let mut changes = changes;
    while let [(range, new), rest @ ..] = changes {
        changes = rest;
        // The lines it is in, and what else changes in those.
        let from = begins(text, range.start);
        let (mut at, mut to) = (range.end, ends(text, range.end));
        let mut new = [&text[from..range.start], &flat(new)].concat();
        while let [(range, more), rest @ ..] = changes
            && range.start < to
        {
            changes = rest;
            new.push_str(&text[at..range.start]);
            new.push_str(&flat(more));
            (at, to) = (range.end, ends(text, range.end));
        }
        new.push_str(&text[at..to]);

        // Less the lines that are the same at their start and end.
        let old = &text[from..to];
        if old == new {
            continue;
        }
        let (head, tail) = common(old, &new);
        let head = begins(old, head);
        let (mut a, mut b) = (old.len() - tail, new.len() - tail);
        if begins(old, a) != a || begins(&new, b) != b {
            let line = ends(old, a) - a;
            (a, b) = (a + line, b + line);
        }
        let (old, new) = (&old[head..a], &new[head..b]);
        let (from, to) = (from + head, from + a);

        let next = changes.first();
        let next = next.map_or(text.len(), |(range, _)| begins(text, range.start));
        let (mut before, mut after) = (from, to);
        for _ in 0..AROUND {
            if before > done {
                before = begins(text, before - 1).max(done);
            }
            if after < next {
                after = ends(text, after);
            }
        }
        let passed = count(&text[done..before]);
        (minus, plus) = (minus + passed, plus + passed);
        done = after;
        let (before, after) = (&text[before..from], &text[to..after]);
        let around = count(before) + count(after);
        let (less, more) = (around + count(old), around + count(new));
        // (Before the first line, if there is none.)
        let (a, b) = (
            minus - usize::from(less == 0),
            plus - usize::from(more == 0),
        );
        let _ = writeln!(out, "@@ -{a},{less} +{b},{more} @@");
        for (mark, lines) in [(" ", before), ("-", old), ("+", new), (" ", after)] {
            for line in lines.lines() {
                if out.len() > SHOWN {
                    out.push_str("\u{2026}\n");
                    return out;
                }
                show(&mut out, mark, line);
            }
        }
        (minus, plus) = (minus + less, plus + more);
    }
    out
}

/// The file itself, whatever links lead to it, if it may be changed: what
/// the system knows of it, and what is in it.
fn open(path: &Path) -> io::Result<(PathBuf, (Metadata, String))> {
    let path = if path.symlink_metadata()?.is_symlink() {
        path.canonicalize()
            .map_err(|_| io::Error::other("a link that leads nowhere"))?
    } else {
        path.to_path_buf()
    };
    // (Others, a pipe say, may never be open.)
    if !path.metadata()?.is_file() {
        return Err(io::Error::other("it is no file"));
    }
    // Replacing it would not ask whether it may be written to.
    let mut file = File::options().read(true).write(true).open(&path)?;
    let meta = file.metadata()?;
    if meta.len() > LARGE {
        return Err(io::Error::other("it is too large, so use the shell"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok((path, (meta, text)))
}

/// Write it whole, or not at all; `like` the one that was there.
fn write(path: &Path, text: &str, like: Option<&Metadata>) -> io::Result<()> {
    if let (Some(dir), None) = (path.parent(), like) {
        std::fs::create_dir_all(dir)?;
    }
    let next = path.with_file_name(format!(".harness-{}.tmp", std::process::id()));
    let mut file = File::options().write(true).create_new(true).open(&next)?;
    let written = (|| {
        #[cfg(unix)]
        if let Some(like) = like {
            use std::os::unix::fs::{MetadataExt as _, fchown};
            // (Only root can, and only then may it be somebody else's.)
            let _ = fchown(&file, Some(like.uid()), Some(like.gid()));
            file.set_permissions(like.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        if like.is_some() {
            return replace(path, &next);
        }
        std::fs::rename(&next, path)
    })();
    // (It is the only copy if the other is gone: see `replace`.)
    if written.is_err() && (like.is_none() || path.exists()) {
        let _ = std::fs::remove_file(&next);
    }
    written
}

/// Put `next` where `path` is. It keeps who may do what with it, when it was
/// made and its attributes, which a rename does not on Windows.
#[cfg(windows)]
fn replace(path: &Path, next: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2;
    use windows_sys::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain([0]).collect() };
    let (old, new, nothing) = (wide(path), wide(next), std::ptr::null());
    // SAFETY: both end with a zero.
    let done = unsafe {
        ReplaceFileW(
            old.as_ptr(),
            new.as_ptr(),
            nothing,
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            nothing.cast(),
            nothing.cast(),
        )
    };
    if done == 0 {
        let why = io::Error::last_os_error();
        // It can fail halfway: the old file is gone, the new one has yet to
        // get its name.
        if why.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.cast_signed()) {
            return std::fs::rename(next, path).map_err(|e| {
                io::Error::other(format!("{e}; all of the new text is in {}", next.display()))
            });
        }
        return Err(why);
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "real files")]
#[path = "edit/tests.rs"]
mod tests;
