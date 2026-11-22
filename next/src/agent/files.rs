//! File tools, anchored to the working directory: read, write and list.

use crate::agent::{BoxStream, RawJson, Text, Tool, ToolCx, ToolEvent, ToolSpec};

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
    ($(#[$doc:meta])* $name:ident, $tool:literal, $what:literal, $schema:literal, $approval:literal) => {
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
                todo!("U15: rt::work + std::fs, workdir-anchored")
            }
        }
    };
}

file_tool! {
    /// Reads a file beneath the working directory, bounded in bytes.
    ReadFile, "read_file", "Read a file, given a path relative to the working directory.",
    r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#, false
}

file_tool! {
    /// Writes a file beneath the working directory; needs approval.
    WriteFile, "write_file", "Write a file, given a relative path and its full contents.",
    r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#,
    true
}

file_tool! {
    /// Lists a directory beneath the working directory.
    ListDir, "list_dir", "List a directory, given a path relative to the working directory.",
    r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#, false
}
