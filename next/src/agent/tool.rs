//! The tool seam: validated JSON input in, a stream of events ending in one result out.

use std::{num::NonZeroUsize, path::Path, sync::Arc};

use crate::agent::{BoxStream, Bytes, RawJson, Text, ToolSpec};

/// What a tool call runs against.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ToolCx {
    /// The directory file and process tools are anchored to.
    pub workdir: Arc<Path>,
    /// The most output bytes a tool should keep in its [`ToolOutcome`].
    pub output_cap: NonZeroUsize,
}

impl ToolCx {
    /// The default [`ToolCx::output_cap`]: 32 KiB.
    pub const DEFAULT_OUTPUT_CAP: NonZeroUsize =
        NonZeroUsize::new(32 * 1024).expect("32 KiB is not zero");

    /// A context anchored to `workdir`, keeping at most `output_cap` output bytes.
    #[must_use]
    pub fn new(workdir: Arc<Path>, output_cap: NonZeroUsize) -> Self {
        Self {
            workdir,
            output_cap,
        }
    }
}

/// One event of a running tool call.
#[derive(Debug)]
#[non_exhaustive]
pub enum ToolEvent {
    /// A chunk of live output, for display while the tool runs.
    Output(Bytes),
    /// The final result. Exactly one, and last.
    Done(ToolOutcome),
}

/// The result of a tool call, as the model will see it.
#[derive(Debug)]
pub struct ToolOutcome {
    /// The text handed back to the model.
    pub output: Text,
    /// The call failed; `output` says why.
    pub is_error: bool,
    /// `output` was cut to fit [`ToolCx::output_cap`].
    pub truncated: bool,
}

#[cfg(any(feature = "files", feature = "shell"))]
impl ToolOutcome {
    /// A failed call whose output says why.
    pub(crate) fn error(message: impl Into<Text>) -> Self {
        Self {
            output: message.into(),
            is_error: true,
            truncated: false,
        }
    }
}

/// Maps validated input to an output stream plus a result.
///
/// The stream yields any number of [`ToolEvent::Output`] and exactly one [`ToolEvent::Done`],
/// last. A stream that ends without one is reported to the model as an error result. The
/// stream owns what it needs (`'static`); dropping it cancels the call and any child it started.
pub trait Tool: Send + Sync {
    /// The tool's name, description and input schema.
    fn spec(&self) -> &ToolSpec;
    /// Starts a call with `input`, which is valid JSON but not yet checked against the schema.
    fn call(&self, input: RawJson, cx: ToolCx) -> BoxStream<'static, ToolEvent>;
}
