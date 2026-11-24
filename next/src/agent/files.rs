//! File tools, anchored to the working directory: read, write and list.

use std::{
    collections::BinaryHeap,
    ffi::{OsStr, OsString},
    fs::File,
    future::Future,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll, ready},
};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use unix::Dir;
#[cfg(windows)]
use windows::Dir;

use crate::{
    Stream,
    agent::{BoxStream, RawJson, Text, Tool, ToolCx, ToolEvent, ToolOutcome, ToolSpec},
    rt,
};

use super::json::Value;

/// Builds a spec from static parts.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "private; each call site names the flag"
)]
fn spec(
    name: &'static str,
    description: &'static str,
    schema: &'static str,
    needs_approval: bool,
) -> ToolSpec {
    ToolSpec {
        name: Text::from_static(name),
        description: Text::from_static(description),
        schema: RawJson::from_static(schema),
        needs_approval,
    }
}

macro_rules! file_tool {
    ($(#[$doc:meta])* $name:ident, $op:ident, $tool:literal, $what:literal, $schema:literal, $approval:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug)]
        pub struct $name {
            spec: ToolSpec,
        }

        impl $name {
            /// The tool.
            #[must_use]
            pub fn new() -> Self {
                Self { spec: spec($tool, $what, $schema, $approval) }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl Tool for $name {
            fn spec(&self) -> &ToolSpec {
                &self.spec
            }

            fn call(&self, input: RawJson, cx: ToolCx) -> BoxStream<'static, ToolEvent> {
                Box::pin(Call::Start(Operation::$op, input, cx))
            }
        }
    };
}

file_tool! {
    /// Reads a UTF-8 prefix of a file beneath the working directory, bounded in bytes.
    ReadFile, Read, "read_file", "Read a UTF-8 file, given a path relative to the working directory.",
    r#"{"type":"object","properties":{"path":{"type":"string","minLength":1}},"required":["path"],"additionalProperties":false}"#, false
}

file_tool! {
    /// Atomically replaces a file beneath the working directory; needs approval.
    /// Once submitted to the OS pool, the write can finish even if the stream is dropped.
    WriteFile, Write, "write_file", "Write a file, given a relative path and its full contents.",
    r#"{"type":"object","properties":{"path":{"type":"string","minLength":1},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false}"#,
    true
}

file_tool! {
    /// Lists a directory beneath the working directory, returning a bounded sorted prefix.
    ListDir, List, "list_dir", "List a directory, given a relative path. Use . for the working directory.",
    r#"{"type":"object","properties":{"path":{"type":"string","minLength":1}},"required":["path"],"additionalProperties":false}"#, false
}

#[derive(Clone, Copy)]
enum Operation {
    Read,
    Write,
    List,
}

impl Operation {
    fn run(self, input: &RawJson, cx: &ToolCx) -> ToolOutcome {
        let input = Value::parse(input.as_str());
        let field = |name| input.and_then(|input| input.get(name)?.str());
        let content = field("content").filter(|_| matches!(self, Self::Write));
        // The schema's members, each once, and no other.
        let members = input.map_or(0, |input| input.members().count());
        let expected = 1 + usize::from(content.is_some());
        let Some(path) = field("path").filter(|path| !path.is_empty() && members == expected)
        else {
            return ToolOutcome::error(match self {
                Self::Write => "expected relative path and content strings",
                Self::Read | Self::List => "expected a relative path string",
            });
        };
        let cap = cx.output_cap.get();
        let result = match self {
            Self::Read => read(&cx.workdir, Path::new(&*path), cap),
            Self::List => list(&cx.workdir, Path::new(&*path), cap),
            Self::Write => {
                let Some(content) = content else {
                    return ToolOutcome::error("expected a content string");
                };
                write(&cx.workdir, Path::new(&*path), &content)
                    .map(|()| outcome(String::new(), false))
            }
        };
        result.unwrap_or_else(|err| {
            // The path comes from the model: the message is cut to the cap like any output.
            let mut message = format!("{path:?}: {err}");
            message.truncate(message.floor_char_boundary(cap));
            ToolOutcome::error(message)
        })
    }
}

enum Call {
    Start(Operation, RawJson, ToolCx),
    Working(rt::Work<ToolOutcome>),
    Done,
}

impl Stream for Call {
    type Item = ToolEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<ToolEvent>> {
        if matches!(*self, Self::Start(..))
            && let Self::Start(op, input, context) = std::mem::replace(&mut *self, Self::Done)
        {
            match rt::work(rt::Qos::Utility, move || op.run(&input, &context)) {
                Ok(job) => *self = Self::Working(job),
                Err(err) => {
                    return Poll::Ready(Some(ToolEvent::Done(ToolOutcome::error(format!(
                        "file job: {err}"
                    )))));
                }
            }
        }
        let Self::Working(job) = &mut *self else {
            return Poll::Ready(None);
        };
        let outcome = ready!(Pin::new(job).poll(cx));
        *self = Self::Done;
        Poll::Ready(Some(ToolEvent::Done(outcome)))
    }
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn lexical(rel: &Path) -> io::Result<PathBuf> {
    let mut path = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) if ordinary_name(name.as_encoded_bytes()) => path.push(name),
            _ => return Err(denied("path must stay beneath the working directory")),
        }
    }
    Ok(path)
}

fn ordinary_name(name: &[u8]) -> bool {
    if name.contains(&0)
        || name.starts_with(b"\\")
        || matches!(name, [b'A'..=b'Z' | b'a'..=b'z', b':', ..])
    {
        return false;
    }
    #[cfg(windows)]
    {
        if name.contains(&b':') || matches!(name.last(), Some(b'.' | b' ')) {
            return false;
        }
        // Win32 device aliases can resolve without a directory entry, even with an extension.
        let base = name
            .split(|b| *b == b'.')
            .next()
            .unwrap_or(name)
            .trim_ascii_end();
        if [
            b"CON".as_slice(),
            b"PRN",
            b"AUX",
            b"NUL",
            b"CONIN$",
            b"CONOUT$",
        ]
        .iter()
        .any(|device| base.eq_ignore_ascii_case(device))
            || (base.len() >= 4
                && (base[..3].eq_ignore_ascii_case(b"COM")
                    || base[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(
                    &base[3..],
                    [b'1'..=b'9'] | b"\xc2\xb9" | b"\xc2\xb2" | b"\xc2\xb3"
                ))
        {
            return false;
        }
    }
    true
}

/// What a walk does with a directory that is not there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// Fail.
    Refuse,
    /// Make it.
    Create,
}

/// The directory that holds the last name of `names`, walked one name at a time without
/// following links.
fn walk(workdir: &Path, names: &[&OsStr], missing: Missing) -> io::Result<Dir> {
    names
        .iter()
        .try_fold(Dir::root(workdir)?, |dir, name| dir.child(name, missing))
}

/// `rel` split into the directories to walk and the name inside the last of them.
fn split(rel: &Path) -> io::Result<(Vec<&OsStr>, &OsStr)> {
    let mut names: Vec<&OsStr> = rel.iter().collect();
    let name = names.pop().ok_or_else(|| denied("expected a file name"))?;
    Ok((names, name))
}

#[expect(clippy::fn_params_excessive_bools, reason = "mirrors the outcome flag")]
fn outcome(output: String, truncated: bool) -> ToolOutcome {
    ToolOutcome {
        output: output.into(),
        is_error: false,
        truncated,
    }
}

fn read(workdir: &Path, rel: &Path, cap: usize) -> io::Result<ToolOutcome> {
    let rel = lexical(rel)?;
    let (names, name) = split(&rel)?;
    let mut file = walk(workdir, &names, Missing::Refuse)?.open(name)?;
    if !file.metadata()?.is_file() {
        return Err(denied("expected a regular file"));
    }
    let mut bytes = Vec::new();
    // A few bytes of lookahead distinguish an incomplete code point from malformed UTF-8.
    (&mut file)
        .take(cap.saturating_add(3) as u64)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > cap;
    let prefix = &bytes[..cap.min(bytes.len())];
    match std::str::from_utf8(prefix) {
        Ok(text) => Ok(outcome(text.to_owned(), truncated)),
        Err(err) if truncated && err.error_len().is_none() => {
            let valid = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
            if valid.len() <= cap {
                return Err(invalid_utf8());
            }
            Ok(outcome(valid[..err.valid_up_to()].to_owned(), true))
        }
        Err(_) => Err(invalid_utf8()),
    }
}

fn invalid_utf8() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "file is not UTF-8")
}

fn list(workdir: &Path, rel: &Path, cap: usize) -> io::Result<ToolOutcome> {
    let rel = lexical(rel)?;
    let names: Vec<&OsStr> = rel.iter().collect();
    let mut entries = BinaryHeap::<(OsString, bool)>::new();
    let mut omitted = None;
    let mut size = 0;
    for entry in walk(workdir, &names, Missing::Refuse)?.entries()? {
        let entry = entry?;
        if omitted.as_ref().is_some_and(|first| &entry.0 >= first) {
            continue;
        }
        let mut remaining = cap - size;
        let width = entry_width(&entry);
        entries.push(entry);
        // Retain only the smallest names that fit, even when read_dir arrives unsorted.
        while remaining < width
            && let Some(entry) = entries.pop()
        {
            remaining += entry_width(&entry);
            omitted = Some(entry.0);
        }
        size = cap - remaining.saturating_sub(width);
    }
    let mut output = String::with_capacity(size);
    for (name, is_dir) in entries.into_sorted_vec() {
        output.push_str(&name.to_string_lossy());
        if is_dir {
            output.push('/');
        }
        output.push('\n');
    }
    Ok(outcome(output, omitted.is_some()))
}

fn entry_width((name, is_dir): &(OsString, bool)) -> usize {
    name.to_string_lossy().len() + usize::from(*is_dir) + 1
}

fn write(workdir: &Path, rel: &Path, content: &str) -> io::Result<()> {
    let rel = lexical(rel)?;
    let (names, name) = split(&rel)?;
    let dir = walk(workdir, &names, Missing::Create)?;
    // The destination's permissions carry over to its replacement.
    let permissions = match dir.open(name) {
        Ok(existing) => {
            let meta = existing.metadata()?;
            if !meta.is_file() {
                return Err(denied("expected a regular file"));
            }
            Some(meta.permissions())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let (mut file, temp) = Temporary::create(&dir, name)?;
    file.write_all(content.as_bytes())?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    drop(file);
    temp.replace(name)
}

/// A file being staged in a directory: removed again unless it was renamed into place.
struct Temporary<'a> {
    dir: &'a Dir,
    name: OsString,
}

impl Temporary<'_> {
    fn replace(mut self, destination: &OsStr) -> io::Result<()> {
        self.dir.rename(&self.name, destination)?;
        self.name.clear();
        Ok(())
    }

    fn create<'a>(dir: &'a Dir, destination: &OsStr) -> io::Result<(File, Temporary<'a>)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!(".harness-{}-{id}.tmp", std::process::id());
            if destination
                .as_encoded_bytes()
                .eq_ignore_ascii_case(name.as_bytes())
            {
                continue;
            }
            let name = OsString::from(name);
            match dir.create(&name) {
                Ok(file) => return Ok((file, Temporary { dir, name })),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let _ = self.dir.remove(&self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Dir, Missing, OsStr, Path, Temporary, lexical, walk};

    #[test]
    fn lexical_walk_rejects_escapes_before_any_io() {
        for path in [
            "../file",
            "dir/../file",
            "/file",
            "C:file",
            "C:/file",
            "dir/C:file",
            r"\\server\file",
            "a\0b",
        ] {
            assert!(lexical(Path::new(path)).is_err(), "{path:?}");
        }
        assert_eq!(
            lexical(Path::new("./dir//./file")).unwrap(),
            Path::new("dir/file")
        );
    }

    #[cfg(windows)]
    #[test]
    fn lexical_walk_rejects_windows_aliases() {
        for path in [
            r"dir\.. \file",
            r"dir\file:stream",
            "dir/NUL.txt",
            "dir/CoM¹",
        ] {
            assert!(lexical(Path::new(path)).is_err(), "{path:?}");
        }
    }

    #[test]
    fn failed_rename_removes_staging_and_preserves_destination() {
        use std::{env, fs, io::Write};

        let parent = env::temp_dir();
        let dir = Dir::root(&parent).unwrap();
        let (mut file, staged) = Temporary::create(&dir, OsStr::new("")).unwrap();
        let staged_path = parent.join(&staged.name);
        let destination = staged_path.with_extension("dir");
        fs::create_dir(&destination).unwrap();
        file.write_all(b"replacement").unwrap();
        drop(file);
        let result = staged.replace(destination.file_name().unwrap());
        let preserved = destination.is_dir();
        fs::remove_dir(&destination).unwrap();
        assert!(result.is_err());
        assert!(preserved);
        assert!(!staged_path.exists());
    }

    /// The walk's directory is the one that was opened, whatever its path becomes.
    #[cfg(unix)]
    #[test]
    fn a_walked_directory_stays_put_when_its_path_is_swapped_for_a_link() {
        use std::{fs, os::unix::fs::symlink};

        let base = std::env::temp_dir().join(format!("harness-walk-{}", std::process::id()));
        let (inside, outside) = (base.join("inside"), base.join("outside"));
        fs::create_dir_all(inside.join("dir")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(inside.join("dir/file"), "inside").unwrap();
        fs::write(outside.join("file"), "outside").unwrap();
        let dir = walk(&inside, &[OsStr::new("dir")], Missing::Refuse).unwrap();
        // The directory is replaced by a link to another while the walk holds it.
        fs::rename(inside.join("dir"), inside.join("moved")).unwrap();
        symlink(&outside, inside.join("dir")).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut dir.open(OsStr::new("file")).unwrap(), &mut text)
            .unwrap();
        assert_eq!(text, "inside");
        // A walk begun now meets the link and refuses it.
        assert!(walk(&inside, &[OsStr::new("dir")], Missing::Refuse).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    /// A replaced file keeps the permissions of the one it replaces.
    #[cfg(unix)]
    #[test]
    fn write_keeps_the_destination_permissions() {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, PermissionsExt},
        };

        let base = std::env::temp_dir().join(format!("harness-mode-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let script = base.join("build.sh");
        fs::write(&script, "old").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        super::write(&base, Path::new("build.sh"), "new").unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), "new");
        assert_eq!(fs::metadata(&script).unwrap().mode() & 0o777, 0o755);
        fs::remove_dir_all(&base).unwrap();
    }

    /// A junction is met and refused like a symlink.
    #[cfg(windows)]
    #[test]
    fn a_junction_is_refused() {
        use std::{fs, process::Command};

        let base = std::env::temp_dir().join(format!("harness-junction-{}", std::process::id()));
        let (inside, outside) = (base.join("inside"), base.join("outside"));
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let made = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(inside.join("link"))
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(walk(&inside, &[OsStr::new("link")], Missing::Refuse).is_err());
        fs::remove_dir(inside.join("link")).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    /// A pinned directory cannot be renamed away under the walk.
    #[cfg(windows)]
    #[test]
    fn a_walked_directory_cannot_be_renamed_away() {
        use std::fs;

        let base = std::env::temp_dir().join(format!("harness-walk-{}", std::process::id()));
        fs::create_dir_all(base.join("dir")).unwrap();
        let dir = walk(&base, &[OsStr::new("dir")], Missing::Refuse).unwrap();
        assert!(fs::rename(base.join("dir"), base.join("moved")).is_err());
        drop(dir);
        fs::rename(base.join("dir"), base.join("moved")).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }
}
