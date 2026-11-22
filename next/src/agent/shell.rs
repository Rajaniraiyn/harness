//! The shell tool: runs one program with an argument vector.

use crate::agent::{BoxStream, RawJson, Text, Tool, ToolCx, ToolEvent, ToolSpec};

/// Runs `argv` as a child process under the working directory and streams its output.
///
/// It returns the last 32 KiB of output with `truncated` set when more was produced, and it
/// needs approval.
#[derive(Clone, Debug)]
pub struct Shell {
    spec: ToolSpec,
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
                    r#"{"type":"object","properties":{"argv":{"type":"array","items":{"type":"string"}}},"required":["argv"]}"#,
                ),
                needs_approval: true,
            },
        }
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
        todo!("U15: argv via proc, 32 KiB tail")
    }
}
