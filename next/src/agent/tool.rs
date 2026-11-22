//! The tool seam: validated JSON input in, a stream of events ending in one result out.

use std::{num::NonZeroUsize, path::Path, sync::Arc};

use crate::agent::{BoxStream, Bytes, RawJson, Text, ToolSpec};

/// What a tool call runs against.
#[derive(Clone, Debug)]
pub struct ToolCx {
    /// The directory file and process tools are anchored to.
    pub workdir: Arc<Path>,
    /// The most output bytes a tool should keep in its [`ToolOutcome`].
    pub output_cap: NonZeroUsize,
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
