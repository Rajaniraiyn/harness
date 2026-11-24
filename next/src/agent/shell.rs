//! The shell tool: runs one program with an argument vector.

use std::{
    collections::VecDeque,
    ffi::OsString,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use crate::{
    Stream,
    agent::{BoxFuture, BoxStream, RawJson, Text, Tool, ToolCx, ToolEvent, ToolOutcome, ToolSpec},
    proc::{Child, Command},
};

use super::json::Value;

/// Runs `argv` with null stdin in [`ToolCx::workdir`] and streams stdout and stderr.
///
/// The result includes the combined output tail (32 KiB by default) and the exit status.
/// The command needs approval. Arguments are passed directly to the program. The child
/// inherits this process's environment less the variables named by [`Shell::env_remove`].
#[derive(Clone, Debug)]
pub struct Shell {
    spec: ToolSpec,
    removed: Arc<[OsString]>,
}

impl Shell {
    /// The shell tool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: Text::from_static("shell"),
                description: Text::from_static(
                    "Run a program with an argument vector and return its output.",
                ),
                schema: RawJson::from_static(
                    r#"{"type":"object","properties":{"argv":{"type":"array","minItems":1,"items":{"type":"string"}}},"required":["argv"],"additionalProperties":false}"#,
                ),
                needs_approval: true,
            },
            removed: Arc::new([]),
        }
    }

    /// Keeps `key` out of every command's environment: a credential such as a provider's
    /// API key variable, which a command the model chose should not see.
    #[must_use]
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        let mut removed = self.removed.to_vec();
        removed.push(key.into());
        self.removed = removed.into();
        self
    }
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for Shell {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn call(&self, input: RawJson, cx: ToolCx) -> BoxStream<'static, ToolEvent> {
        Box::pin(Call::Start(input, cx, Arc::clone(&self.removed)))
    }
}

/// The command `input` names: `{"argv": [program, args...]}` and nothing else, every
/// element a string without a NUL, the program not empty.
fn command(input: &RawJson) -> Option<Command> {
    let input = Value::parse(input.as_str())?;
    // `argv` once and no other member.
    (input.members().count() == 1).then_some(())?;
    let mut argv = (input.get("argv")?.items()).map(|arg| arg.str().filter(|a| !a.contains('\0')));
    let program = argv.next()?.filter(|program| !program.is_empty())?;
    let mut command = Command::new(&*program);
    for arg in argv {
        command.arg(&*arg?);
    }
    Some(command)
}

enum Call {
    Start(RawJson, ToolCx, Arc<[OsString]>),
    Running(Box<Running>),
    Waiting(BoxFuture<'static, ToolOutcome>),
    Done,
}

struct Running {
    child: Child,
    first: usize,
    tail: Tail,
}

impl Running {
    fn start(command: &mut Command, cx: &ToolCx) -> io::Result<Self> {
        let child = command.current_dir(&cx.workdir).spawn()?;
        Ok(Self {
            child,
            first: 0,
            tail: Tail::new(cx.output_cap.get()),
        })
    }

    fn poll_pipes(&mut self, cx: &mut Context<'_>) -> Poll<Option<ToolEvent>> {
        // When both pipes are ready, alternate which is served first.
        let pipes = [&mut self.child.stdout, &mut self.child.stderr];
        for index in [self.first, 1 - self.first] {
            let slot = &mut *pipes[index];
            let Some(pipe) = slot.as_mut() else {
                continue;
            };
            match Pin::new(pipe).poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    self.first = 1 - index;
                    self.tail.push(&bytes);
                    return Poll::Ready(Some(ToolEvent::Output(bytes)));
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Some(ToolEvent::Done(
                        self.tail
                            .finish(&format!("read process output: {err}"), true),
                    )));
                }
                Poll::Ready(None) => *slot = None,
                Poll::Pending => {}
            }
        }
        if self.child.stdout.is_some() || self.child.stderr.is_some() {
            return Poll::Pending;
        }
        Poll::Ready(None)
    }

    async fn finish(mut self) -> ToolOutcome {
        match self.child.wait().await {
            Ok(status) => self.tail.finish(&status.to_string(), !status.success()),
            Err(err) => self.tail.finish(&format!("wait for process: {err}"), true),
        }
    }
}

impl Stream for Call {
    type Item = ToolEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<ToolEvent>> {
        if let Self::Start(input, context, removed) = &*self {
            let outcome = match command(input) {
                Some(mut command) => match Running::start(
                    removed
                        .iter()
                        .fold(&mut command, |c, key| c.env_remove(key)),
                    context,
                ) {
                    Ok(running) => {
                        *self = Self::Running(Box::new(running));
                        None
                    }
                    Err(err) => Some(ToolOutcome::error(format!("spawn process: {err}"))),
                },
                None => Some(ToolOutcome::error(
                    "expected argv with a program and string arguments",
                )),
            };
            if let Some(outcome) = outcome {
                *self = Self::Done;
                return Poll::Ready(Some(ToolEvent::Done(outcome)));
            }
        }
        if let Self::Running(running) = &mut *self {
            if let Some(event) = ready!(running.poll_pipes(cx)) {
                if matches!(event, ToolEvent::Done(_)) {
                    *self = Self::Done;
                }
                return Poll::Ready(Some(event));
            }
            if let Self::Running(running) = std::mem::replace(&mut *self, Self::Done) {
                *self = Self::Waiting(Box::pin((*running).finish()));
            }
        }
        let Self::Waiting(wait) = &mut *self else {
            return Poll::Ready(None);
        };
        let outcome = ready!(wait.as_mut().poll(cx));
        *self = Self::Done;
        Poll::Ready(Some(ToolEvent::Done(outcome)))
    }
}

struct Tail {
    bytes: VecDeque<u8>,
    cap: usize,
}

impl Tail {
    fn new(cap: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            cap,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        // Keep up to three bytes of context to distinguish a cut code point from malformed
        // bytes that must be decoded lossily.
        let limit = self.cap.saturating_add(3);
        if bytes.len() >= limit {
            self.bytes.clear();
            self.bytes.extend(&bytes[bytes.len() - limit..]);
        } else {
            let discard = self.bytes.len().saturating_sub(limit - bytes.len());
            self.bytes.drain(..discard);
            self.bytes.extend(bytes);
        }
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "mirrors the outcome flag")]
    fn finish(&mut self, status: &str, is_error: bool) -> ToolOutcome {
        let bytes = self.bytes.make_contiguous();
        let mut start = bytes.len().saturating_sub(self.cap);
        let truncated = start != 0;
        for at in start.saturating_sub(3)..start {
            let valid = bytes[at..(at + 4).min(bytes.len())]
                .utf8_chunks()
                .next()
                .map_or("", |chunk| chunk.valid());
            if let Some(c) = valid.chars().next()
                && at + c.len_utf8() > start
            {
                start = at + c.len_utf8();
                break;
            }
        }
        let mut output = String::from_utf8_lossy(&bytes[start..]).into_owned();
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        // The cap counts the bytes of the text as sent: invalid bytes render as three-byte
        // replacement characters, and the status line has its place reserved.
        let status = format!("{status}\n");
        let status = &status[..status.floor_char_boundary(self.cap)];
        let room = self.cap - status.len();
        let mut truncated = truncated;
        if output.len() > room {
            let from = output.len() - room;
            output.drain(..output.ceil_char_boundary(from));
            truncated = true;
        }
        output.push_str(status);
        ToolOutcome {
            output: output.into(),
            is_error,
            truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RawJson, Tail, command};

    #[test]
    fn command_needs_a_program_and_string_arguments() {
        for bad in [
            "null",
            "{}",
            r#"{"argv":[]}"#,
            r#"{"argv":[""]}"#,
            r#"{"argv":["x",0]}"#,
            r#"{"argv":["x\u0000"]}"#,
            r#"{"argv":["x"],"cwd":"."}"#,
            r#"{"argv":["x"],"argv":["y"]}"#,
        ] {
            assert!(command(&RawJson::from_static(bad)).is_none(), "{bad}");
        }
        assert!(
            command(&RawJson::from_static(
                r#"{"\u0061rgv":["x","", "\ud83d\ude00"]}"#
            ))
            .is_some()
        );
    }

    #[test]
    fn tail_preserves_invalid_bytes_for_lossy_decoding() {
        let mut tail = Tail::new(16);
        tail.push(&[b'x', 0x80, b'a', b'b', b'c']);
        let result = tail.finish("exit", false);
        assert_eq!(result.output.as_str(), "x\u{fffd}abc\nexit\n");
        assert!(!result.truncated);
    }

    #[test]
    fn tail_discards_a_code_point_cut_across_chunks() {
        let mut tail = Tail::new(6);
        tail.push(&[b'x', 0xf0, 0x9f]);
        tail.push(&[0x98, 0x80, b'!', b'\n']);
        let result = tail.finish("x", false);
        assert_eq!(result.output.as_str(), "!\nx\n");
        assert!(result.truncated);
    }

    #[test]
    fn the_cap_counts_rendered_bytes_and_keeps_room_for_the_status() {
        // Twelve invalid bytes render as 36 bytes; the whole text still fits the cap.
        let mut tail = Tail::new(8);
        tail.push(&[0x80; 12]);
        let result = tail.finish("x", true);
        assert!(result.output.len() <= 8, "{:?}", result.output);
        assert_eq!(result.output.as_str(), "\u{fffd}\nx\n");
        assert!(result.truncated && result.is_error);
        // A status longer than the cap is itself cut, on a character boundary.
        let result = Tail::new(3).finish("status \u{e9}", false);
        assert_eq!(result.output.as_str(), "sta");
    }
}
