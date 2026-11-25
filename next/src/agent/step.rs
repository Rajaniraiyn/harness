//! The step reducer: one model step's deltas in, assembled content out.
//!
//! Pure and synchronous (no streams, no wakers), so the turn stays a thin driver and the
//! assembly rules can be tested, model-checked and run under Miri on their own.

use crate::agent::{
    CallId, Content, Delta, Error, Message, RawJson, Role, StopReason, Text, ToolCall, Usage,
};

/// The most bytes of tool-call input fragments one step may accumulate, over all its calls.
pub(super) const MAX_INPUT: usize = 4 << 20;

/// A tool call whose input is still arriving.
struct Partial<I = CallId, N = Text> {
    index: u32,
    id: I,
    name: N,
    input: String,
}

/// Starts a call: its `index` and `id` are each taken once.
fn start<I: PartialEq, N>(
    calls: &mut Vec<Partial<I, N>>,
    index: u32,
    id: I,
    name: N,
) -> Result<(), Error> {
    if calls.iter().any(|c| c.index == index || c.id == id) {
        return Err(Error::Decode("duplicate tool call"));
    }
    calls.push(Partial {
        index,
        id,
        name,
        input: String::new(),
    });
    Ok(())
}

/// Appends `fragment` to the input of the call started at `index`.
fn feed<I, N>(calls: &mut [Partial<I, N>], index: u32, fragment: &str) -> Result<(), Error> {
    let call = (calls.iter_mut().find(|c| c.index == index))
        .ok_or(Error::Decode("input for an unknown tool call"))?;
    call.input.push_str(fragment);
    Ok(())
}

/// What [`Step::apply`] made of one delta.
#[derive(Debug, PartialEq)]
pub(super) enum Applied {
    /// A fragment of the answer to show.
    Text(Text),
    /// A fragment of reasoning to show.
    Thinking(Text),
    /// Nothing to show yet.
    Nothing,
    /// The step is complete.
    Stopped(Stopped),
}

/// A complete step: the assistant content in order, then the tool calls in provider order.
#[derive(Debug, PartialEq)]
pub(super) struct Stopped {
    pub(super) reason: StopReason,
    pub(super) usage: Usage,
    pub(super) content: Vec<Content>,
}

impl Stopped {
    /// The step's tool calls, in provider order.
    pub(super) fn calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|c| match c {
            Content::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    /// The assistant message to append once the step is complete.
    pub(super) fn into_message(self) -> Message {
        Message {
            role: Role::Assistant,
            content: self.content,
        }
    }
}

/// `text` as shared text without the capacity its fragments grew it to: the conversation
/// keeps it for good.
fn exact(mut text: String) -> Text {
    text.shrink_to_fit();
    Text::from(text)
}

/// The assistant message under assembly.
///
/// Consecutive text (or thinking) fragments merge into one block. Tool calls collect by their
/// `index`, and are validated and appended after the other content when the step stops.
#[derive(Debug)]
pub(super) struct Step {
    content: Vec<Content>,
    text: String,
    thinking: String,
    signature: Option<Text>,
    calls: Vec<Partial>,
    /// Input fragment bytes taken so far, over all calls.
    input: usize,
    limit: usize,
}

impl<I: std::fmt::Debug, N> std::fmt::Debug for Partial<I, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Partial")
            .field("index", &self.index)
            .field("id", &self.id)
            .field("input", &self.input.len())
            .finish_non_exhaustive()
    }
}

impl Default for Step {
    fn default() -> Self {
        Self::new(MAX_INPUT)
    }
}

impl Step {
    /// An empty step that accepts at most `limit` bytes of tool-call input.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            content: Vec::new(),
            text: String::new(),
            thinking: String::new(),
            signature: None,
            calls: Vec::new(),
            input: 0,
            limit,
        }
    }

    /// Takes one delta.
    ///
    /// # Errors
    ///
    /// [`Error::Decode`] for a repeated call index or id, input for an index that never
    /// started, input that is not one JSON value of a call that stops the step, and a
    /// `ToolUse` stop without a call (another reason drops the calls it cut short);
    /// [`Error::Limit`] when the
    /// input fragments exceed the step's limit.
    pub(super) fn apply(&mut self, delta: Delta) -> Result<Applied, Error> {
        match delta {
            Delta::Text(text) => {
                self.flush_thinking();
                self.text.push_str(&text);
                Ok(Applied::Text(text))
            }
            Delta::Thinking(text) => {
                self.flush_text();
                if self.signature.is_some() {
                    // A signed block is closed: later reasoning is a block of its own.
                    self.flush_thinking();
                }
                self.thinking.push_str(&text);
                Ok(Applied::Thinking(text))
            }
            Delta::ThinkingSignature(signature) => {
                self.signature = Some(signature);
                Ok(Applied::Nothing)
            }
            Delta::RedactedThinking(data) => {
                self.flush_text();
                self.flush_thinking();
                self.content.push(Content::RedactedThinking(data));
                Ok(Applied::Nothing)
            }
            Delta::ToolCallStart { index, id, name } => {
                start(&mut self.calls, index, id, name)?;
                Ok(Applied::Nothing)
            }
            Delta::ToolCallInput { index, fragment } => {
                self.input = self.input.saturating_add(fragment.len());
                if self.input > self.limit {
                    return Err(Error::Limit("tool call input"));
                }
                feed(&mut self.calls, index, &fragment)?;
                Ok(Applied::Nothing)
            }
            Delta::Stop { reason, usage } => {
                self.stop(&reason)?;
                let limit = self.limit;
                let mut content = std::mem::replace(self, Self::new(limit)).content;
                // The history keeps this for the life of the conversation: no slack.
                content.shrink_to_fit();
                Ok(Applied::Stopped(Stopped {
                    reason,
                    usage,
                    content,
                }))
            }
        }
    }

    fn flush_text(&mut self) {
        if !self.text.is_empty() {
            self.content
                .push(Content::Text(exact(std::mem::take(&mut self.text))));
        }
    }

    fn flush_thinking(&mut self) {
        if !self.thinking.is_empty() || self.signature.is_some() {
            self.content.push(Content::Thinking {
                text: exact(std::mem::take(&mut self.thinking)),
                signature: self.signature.take(),
            });
        }
    }

    /// Closes the open blocks and validates the calls into `content`.
    fn stop(&mut self, reason: &StopReason) -> Result<(), Error> {
        if *reason == StopReason::ToolUse {
            if self.calls.is_empty() {
                return Err(Error::Decode("stop reason disagrees with the tool calls"));
            }
        } else {
            // A call cut short (token limit, refusal) never ran; the step ends with its reason.
            self.calls.clear();
        }
        self.flush_thinking();
        self.flush_text();
        for call in std::mem::take(&mut self.calls) {
            let mut input = call.input;
            input.shrink_to_fit();
            let input = if input.trim().is_empty() {
                // A call without arguments streams no input at all.
                RawJson::from_static("{}")
            } else {
                RawJson::try_from(input)?
            };
            self.content.push(Content::ToolCall(ToolCall {
                id: call.id,
                name: call.name,
                input,
            }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &'static str) -> Text {
        Text::from_static(s)
    }

    fn start(index: u32, id: &'static str, name: &'static str) -> Delta {
        Delta::ToolCallStart {
            index,
            id: CallId::new(id),
            name: text(name),
        }
    }

    fn input(index: u32, fragment: &'static str) -> Delta {
        Delta::ToolCallInput {
            index,
            fragment: text(fragment),
        }
    }

    fn stop(reason: StopReason) -> Delta {
        Delta::Stop {
            reason,
            usage: Usage::default(),
        }
    }

    /// Applies every delta; the last must stop the step.
    fn run(step: &mut Step, deltas: Vec<Delta>) -> Result<Stopped, Error> {
        let mut last = Applied::Nothing;
        for delta in deltas {
            last = step.apply(delta)?;
        }
        match last {
            Applied::Stopped(stopped) => Ok(stopped),
            _ => Err(Error::Decode("the step did not stop")),
        }
    }

    #[test]
    fn a_stopped_step_keeps_no_slack() {
        let stopped = run(
            &mut Step::default(),
            vec![
                Delta::Thinking(text("a")),
                Delta::Text(text("b")),
                stop(StopReason::EndTurn),
            ],
        )
        .unwrap();
        assert_eq!(stopped.content.len(), 2);
        assert_eq!(
            stopped.content.capacity(),
            2,
            "the history keeps the block list for good"
        );
    }

    #[test]
    fn fragments_merge_into_one_block_each() {
        let stopped = run(
            &mut Step::default(),
            vec![
                Delta::Thinking(text("a")),
                Delta::Thinking(text("b")),
                Delta::ThinkingSignature(text("sig")),
                Delta::Text(text("c")),
                Delta::Text(text("d")),
                stop(StopReason::EndTurn),
            ],
        )
        .unwrap();
        assert_eq!(
            stopped.content,
            [
                Content::Thinking {
                    text: text("ab"),
                    signature: Some(text("sig")),
                },
                Content::Text(Text::from(String::from("cd"))),
            ]
        );
    }

    #[test]
    fn interleaved_calls_assemble_by_index_in_provider_order() {
        let stopped = run(
            &mut Step::default(),
            vec![
                Delta::Text(text("let me look")),
                start(1, "b", "read"),
                start(0, "a", "list"),
                input(0, "{\"pa"),
                input(1, "{\"x\":"),
                input(0, "th\":\"/\"}"),
                input(1, "1}"),
                stop(StopReason::ToolUse),
            ],
        )
        .unwrap();
        let calls: Vec<_> = stopped.calls().collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, CallId::new("b"));
        assert_eq!(calls[0].input.as_str(), "{\"x\":1}");
        assert_eq!(calls[1].id, CallId::new("a"));
        assert_eq!(calls[1].input.as_str(), "{\"path\":\"/\"}");
        assert!(matches!(stopped.content[0], Content::Text(_)));
    }

    #[test]
    fn a_call_without_input_gets_an_empty_object() {
        let stopped = run(
            &mut Step::default(),
            vec![start(0, "a", "now"), stop(StopReason::ToolUse)],
        )
        .unwrap();
        assert_eq!(stopped.calls().next().unwrap().input.as_str(), "{}");
    }

    #[test]
    fn duplicate_ids_and_indexes_are_errors() {
        let mut step = Step::default();
        step.apply(start(0, "a", "t")).unwrap();
        assert_eq!(
            step.apply(start(1, "a", "t")),
            Err(Error::Decode("duplicate tool call"))
        );
        assert_eq!(
            step.apply(start(0, "b", "t")),
            Err(Error::Decode("duplicate tool call"))
        );
    }

    #[test]
    fn input_for_an_unknown_index_is_an_error() {
        assert_eq!(
            Step::default().apply(input(3, "{}")),
            Err(Error::Decode("input for an unknown tool call"))
        );
    }

    #[test]
    fn invalid_input_fails_at_the_stop_only() {
        let mut step = Step::default();
        step.apply(start(0, "a", "t")).unwrap();
        assert_eq!(step.apply(input(0, "{\"a\":")).unwrap(), Applied::Nothing);
        assert_eq!(
            step.apply(stop(StopReason::ToolUse)),
            Err(Error::Decode("invalid json"))
        );
    }

    #[test]
    fn the_fragment_total_is_capped_over_all_calls() {
        let mut step = Step::new(4);
        step.apply(start(0, "a", "t")).unwrap();
        step.apply(start(1, "b", "t")).unwrap();
        step.apply(input(0, "\"ab\"")).unwrap();
        assert_eq!(
            step.apply(input(1, "1")),
            Err(Error::Limit("tool call input"))
        );
    }

    #[test]
    fn stop_reason_must_agree_with_the_calls() {
        assert_eq!(
            run(&mut Step::default(), vec![stop(StopReason::ToolUse)]),
            Err(Error::Decode("stop reason disagrees with the tool calls"))
        );
    }

    #[test]
    fn a_call_cut_short_by_another_stop_is_dropped() {
        let stopped = run(
            &mut Step::default(),
            vec![
                Delta::Text(text("so far")),
                start(0, "a", "t"),
                input(0, "{\"a\":"),
                stop(StopReason::MaxTokens),
            ],
        )
        .unwrap();
        assert_eq!(stopped.reason, StopReason::MaxTokens);
        assert_eq!(stopped.calls().count(), 0);
        assert_eq!(stopped.content, [Content::Text(text("so far"))]);
    }

    #[test]
    fn a_redacted_block_keeps_its_place_between_the_others() {
        let mut step = Step::default();
        let stopped = run(
            &mut step,
            vec![
                Delta::Thinking(text("a")),
                Delta::ThinkingSignature(text("s")),
                Delta::RedactedThinking(text("opaque")),
                Delta::Text(text("t")),
                stop(StopReason::EndTurn),
            ],
        )
        .expect("stops");
        assert_eq!(
            stopped.content,
            [
                Content::Thinking {
                    text: text("a"),
                    signature: Some(text("s"))
                },
                Content::RedactedThinking(text("opaque")),
                Content::Text(text("t")),
            ]
        );
    }

    #[test]
    fn each_signed_thinking_block_stays_its_own() {
        let stopped = run(
            &mut Step::default(),
            vec![
                Delta::Thinking(text("a")),
                Delta::ThinkingSignature(text("s1")),
                Delta::Thinking(text("b")),
                Delta::ThinkingSignature(text("s2")),
                stop(StopReason::EndTurn),
            ],
        )
        .unwrap();
        assert_eq!(
            stopped.content,
            [
                Content::Thinking {
                    text: text("a"),
                    signature: Some(text("s1")),
                },
                Content::Thinking {
                    text: text("b"),
                    signature: Some(text("s2")),
                },
            ]
        );
    }

    #[test]
    fn a_stopped_step_starts_over() {
        let mut step = Step::default();
        run(
            &mut step,
            vec![start(0, "a", "t"), stop(StopReason::ToolUse)],
        )
        .unwrap();
        step.apply(start(0, "a", "t")).unwrap();
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Fragments of one call, however they are cut, concatenate in order without loss.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::solver(cadical)]
    fn fragments_assemble_by_index_without_loss() {
        let cut: usize = kani::any();
        kani::assume(cut <= 3);
        let whole = "[1,2]";
        let (head, tail) = whole.split_at(cut);
        let mut calls = Vec::new();
        assert!(start(&mut calls, 7, 0u8, ()).is_ok());
        assert!(feed(&mut calls, 7, head).is_ok());
        assert!(feed(&mut calls, 7, tail).is_ok());
        assert_eq!(calls[0].input, whole);
    }

    /// A second start with a taken id or index is rejected, whatever the other half is, and
    /// leaves the calls as they were.
    #[kani::proof]
    #[kani::unwind(4)]
    #[kani::solver(cadical)]
    fn duplicates_are_rejected() {
        let ((first, first_id), (second, second_id)): ((u32, u8), (u32, u8)) =
            (kani::any(), kani::any());
        let mut calls = Vec::new();
        assert!(start(&mut calls, first, first_id, ()).is_ok());
        let again = start(&mut calls, second, second_id, ());
        let taken = first == second || first_id == second_id;
        assert_eq!(again.is_err(), taken);
        assert_eq!(calls.len(), if taken { 1 } else { 2 });
    }
}
