//! The tool calls of one step: approval, concurrent running and in-order results.

use std::{
    collections::VecDeque,
    sync::Arc,
    task::{Context, Poll},
};

use crate::agent::{
    BoxStream, CallId, Content, Decision, Error, Message, Role, Stale, Text, Tool, ToolCall,
    ToolCx, ToolEvent, ToolOutcome, ToolResult, TurnEvent, step::Stopped,
};

/// Where one call stands. A call ends in exactly one `Done`, which nothing replaces.
#[derive(Debug)]
pub(super) enum Slot<S> {
    /// Waiting for [`Calls::decide`].
    Approval,
    /// Running: the tool's event stream.
    Running(S),
    /// Finished, with the one result the model will see.
    Done(ToolResult),
}

impl<S> Slot<S> {
    /// Records the result, unless the call already has one; returns what was recorded.
    pub(super) fn resolve(&mut self, result: ToolResult) -> Option<&ToolResult> {
        if matches!(self, Self::Done(_)) {
            return None;
        }
        *self = Self::Done(result);
        match self {
            Self::Done(result) => Some(result),
            _ => None,
        }
    }
}

struct Call {
    request: ToolCall,
    /// The tool the call names; `None` when the agent has no such tool (the call is already
    /// `Done`, with an error result for the model).
    tool: Option<Arc<dyn Tool>>,
    slot: Slot<BoxStream<'static, ToolEvent>>,
}

/// The calls of a stopped step, in provider order, and the assistant message they belong to.
pub(super) struct Calls {
    assistant: Message,
    items: Vec<Call>,
    cx: ToolCx,
    /// Where the next poll starts, so no running call starves the others.
    start: usize,
}

impl Calls {
    /// Matches every call to its tool, then starts the calls that need no approval and asks
    /// for the others, queueing their events in provider order.
    ///
    /// A call naming a tool the agent lacks is the model's mistake, not the turn's: it ends at
    /// once with an error result, like every other call ends with exactly one.
    ///
    /// # Errors
    ///
    /// [`Error::Decode`] if a call reuses the id of an earlier call of the turn (`earlier` holds
    /// the turn's messages so far): a decision names its call by id alone. Nothing starts.
    pub(super) fn begin(
        stopped: Stopped,
        tools: &[Arc<dyn Tool>],
        earlier: &[Message],
        cx: ToolCx,
        queue: &mut VecDeque<TurnEvent>,
    ) -> Result<Self, Error> {
        let used = |id: &CallId| {
            earlier.iter().any(|m| {
                m.content
                    .iter()
                    .any(|c| matches!(c, Content::ToolCall(call) if call.id == *id))
            })
        };
        let mut calls = Vec::new();
        for call in stopped.calls() {
            if used(&call.id) {
                return Err(Error::Decode("duplicate tool call"));
            }
            let tool = tools.iter().find(|t| t.spec().name == *call.name);
            calls.push(Call {
                request: call.clone(),
                tool: tool.cloned(),
                slot: match tool {
                    Some(_) => Slot::Approval,
                    None => Slot::Done(ToolResult {
                        id: call.id.clone(),
                        output: Text::from(format!("unknown tool `{}`", &*call.name)),
                        is_error: true,
                        truncated: false,
                    }),
                },
            });
        }
        let mut this = Self {
            assistant: stopped.into_message(),
            items: calls,
            cx,
            start: 0,
        };
        for call in &mut this.items {
            match (&call.slot, &call.tool) {
                (Slot::Done(result), _) => queue.push_back(TurnEvent::ToolDone(result.clone())),
                (_, Some(tool)) if tool.spec().needs_approval => {
                    queue.push_back(TurnEvent::Approve(call.request.clone()));
                }
                _ => call.run(&this.cx, queue),
            }
        }
        Ok(this)
    }

    /// Answers the approval of the call `id`: allowed, it starts; denied, it ends with an error
    /// result and the other calls proceed.
    ///
    /// # Errors
    ///
    /// [`Stale`] if no call with that id awaits a decision.
    pub(super) fn decide(
        &mut self,
        id: &CallId,
        decision: Decision,
        queue: &mut VecDeque<TurnEvent>,
    ) -> Result<(), Stale> {
        let call = self
            .items
            .iter_mut()
            .find(|c| c.request.id == *id && matches!(c.slot, Slot::Approval))
            .ok_or(Stale)?;
        match decision {
            Decision::Allow => call.run(&self.cx, queue),
            Decision::Deny => call.finish(
                ToolResult {
                    id: id.clone(),
                    output: Text::from_static("denied by the user"),
                    is_error: true,
                    truncated: false,
                },
                queue,
            ),
        }
        Ok(())
    }

    /// Polls the running calls, each fairly, and queues the first event any of them has.
    ///
    /// `Ready` means something happened (an event queued, or every call is finished); `Pending`
    /// means every running call is pending and approvals are outstanding or tools are working.
    pub(super) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        queue: &mut VecDeque<TurnEvent>,
    ) -> Poll<()> {
        let n = self.items.len();
        if self.finished() {
            return Poll::Ready(());
        }
        for k in 0..n {
            let i = (self.start + k) % n;
            let call = &mut self.items[i];
            let Slot::Running(stream) = &mut call.slot else {
                continue;
            };
            let outcome = match stream.as_mut().poll_next(cx) {
                Poll::Pending => continue,
                Poll::Ready(Some(ToolEvent::Output(bytes))) => {
                    queue.push_back(TurnEvent::ToolOutput(call.request.id.clone(), bytes));
                    None
                }
                Poll::Ready(Some(ToolEvent::Done(outcome))) => Some(outcome),
                Poll::Ready(None) => Some(ToolOutcome {
                    output: Text::from_static("the tool ended without a result"),
                    is_error: true,
                    truncated: false,
                }),
            };
            if let Some(outcome) = outcome {
                let result = outcome.into_result(call.request.id.clone());
                call.finish(result, queue);
            }
            self.start = i + 1;
            return Poll::Ready(());
        }
        Poll::Pending
    }

    /// Whether every call has its result.
    pub(super) fn finished(&self) -> bool {
        self.items.iter().all(|c| matches!(c.slot, Slot::Done(_)))
    }

    /// The messages that complete the step: the assistant's, then one carrying the results in
    /// provider order.
    pub(super) fn into_messages(self) -> [Message; 2] {
        let results = self
            .items
            .into_iter()
            .filter_map(|c| match c.slot {
                Slot::Done(result) => Some(Content::ToolResult(result)),
                _ => None,
            })
            .collect();
        [
            self.assistant,
            Message {
                role: Role::User,
                content: results,
            },
        ]
    }
}

impl Call {
    /// Starts the tool and announces it.
    fn run(&mut self, cx: &ToolCx, queue: &mut VecDeque<TurnEvent>) {
        let Some(tool) = &self.tool else { return };
        let stream = tool.call(self.request.input.clone(), cx.clone());
        self.slot = Slot::Running(stream);
        queue.push_back(TurnEvent::ToolStarted(self.request.id.clone()));
    }

    /// Records the call's result and announces it.
    fn finish(&mut self, result: ToolResult, queue: &mut VecDeque<TurnEvent>) {
        if let Some(result) = self.slot.resolve(result) {
            queue.push_back(TurnEvent::ToolDone(result.clone()));
        }
    }
}

impl ToolOutcome {
    fn into_result(self, id: CallId) -> ToolResult {
        ToolResult {
            id,
            output: self.output,
            is_error: self.is_error,
            truncated: self.truncated,
        }
    }
}

impl std::fmt::Debug for Calls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Calls")
            .field("calls", &self.items.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: &'static str, output: &'static str) -> ToolResult {
        ToolResult {
            id: CallId::new(id),
            output: Text::from_static(output),
            is_error: false,
            truncated: false,
        }
    }

    #[test]
    fn a_slot_keeps_its_first_result() {
        let mut slot: Slot<()> = Slot::Running(());
        assert_eq!(slot.resolve(result("a", "one")), Some(&result("a", "one")));
        assert_eq!(slot.resolve(result("a", "two")), None);
        assert!(matches!(&slot, Slot::Done(r) if r.output == *"one"));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// However a call is resolved, it ends with at most one result: the first one.
    #[kani::proof]
    #[kani::unwind(4)]
    fn at_most_one_result_per_call() {
        let mut slot: Slot<()> = if kani::any() {
            Slot::Approval
        } else {
            Slot::Running(())
        };
        let result = |output: &'static str| ToolResult {
            id: CallId::new("a"),
            output: Text::from_static(output),
            is_error: false,
            truncated: false,
        };
        let first = result("one");
        let second = result("two");
        assert!(slot.resolve(first.clone()).is_some());
        assert!(slot.resolve(second).is_none());
        assert!(matches!(slot, Slot::Done(r) if r == first));
    }
}
