//! File tools, anchored to the working directory: read, write and list.

use std::{
    collections::BinaryHeap,
    ffi::OsString,
    fs::{self, File, Metadata, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll, ready},
};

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
            Self::Read => {
                anchored(&cx.workdir, Path::new(&*path)).and_then(|path| read(&path, cap))
            }
            Self::List => {
                anchored(&cx.workdir, Path::new(&*path)).and_then(|path| list(&path, cap))
            }
            Self::Write => {
                let Some(content) = content else {
                    return ToolOutcome::error("expected a content string");
                };
                write(&cx.workdir, Path::new(&*path), &content)
                    .map(|()| outcome(String::new(), false))
            }
        };
        result.unwrap_or_else(|err| ToolOutcome::error(format!("{path:?}: {err}")))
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

fn checked_metadata(path: &Path) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(denied("reparse points are refused"));
        }
    }
    if meta.is_symlink() {
        return Err(denied("symlinks are refused"));
    }
    Ok(meta)
}

fn anchored(workdir: &Path, rel: &Path) -> io::Result<PathBuf> {
    let rel = lexical(rel)?;
    let mut path = workdir.to_path_buf();
    for name in &rel {
        path.push(name);
        checked_metadata(&path)?;
    }
    Ok(path)
}

#[expect(clippy::fn_params_excessive_bools, reason = "mirrors the outcome flag")]
fn outcome(output: String, truncated: bool) -> ToolOutcome {
    ToolOutcome {
        output: output.into(),
        is_error: false,
        truncated,
    }
}

fn read(path: &Path, cap: usize) -> io::Result<ToolOutcome> {
    if !fs::metadata(path)?.is_file() {
        return Err(denied("expected a regular file"));
    }
    let mut bytes = Vec::new();
    // A few bytes of lookahead distinguish an incomplete code point from malformed UTF-8.
    File::open(path)?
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

fn list(path: &Path, cap: usize) -> io::Result<ToolOutcome> {
    let mut entries = BinaryHeap::<(OsString, bool)>::new();
    let mut omitted = None;
    let mut size = 0;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if omitted.as_ref().is_some_and(|first| &name >= first) {
            continue;
        }
        let mut remaining = cap - size;
        let entry = (name, entry.file_type()?.is_dir());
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
    let name = rel
        .file_name()
        .ok_or_else(|| denied("expected a file name"))?;
    let mut parent = workdir.to_path_buf();
    for component in rel.parent().into_iter().flat_map(Path::iter) {
        parent.push(component);
        match fs::create_dir(&parent) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        if !checked_metadata(&parent)?.is_dir() {
            return Err(denied("parent must be a directory"));
        }
    }
    let path = parent.join(name);
    match checked_metadata(&path) {
        Ok(meta) if !meta.is_file() => return Err(denied("expected a regular file")),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let (mut file, temp) = Temporary::create(&parent, name)?;
    let written = file.write_all(content.as_bytes());
    drop(file);
    written?;
    temp.replace(&path)
}

struct Temporary(PathBuf);

impl Temporary {
    fn replace(mut self, destination: &Path) -> io::Result<()> {
        fs::rename(&self.0, destination)?;
        self.0.clear();
        Ok(())
    }

    fn create(parent: &Path, destination: &std::ffi::OsStr) -> io::Result<(File, Self)> {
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
            let path = parent.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((file, Self(path))),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, Temporary, lexical};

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
        use std::{env, ffi::OsStr, fs, io::Write};

        let parent = env::temp_dir();
        let (mut file, staged) = Temporary::create(&parent, OsStr::new("")).unwrap();
        let staged_path = staged.0.clone();
        let destination = staged_path.with_extension("dir");
        fs::create_dir(&destination).unwrap();
        file.write_all(b"replacement").unwrap();
        drop(file);
        let result = staged.replace(&destination);
        let preserved = destination.is_dir();
        fs::remove_dir(&destination).unwrap();
        assert!(result.is_err());
        assert!(preserved);
        assert!(!staged_path.exists());
    }
}
