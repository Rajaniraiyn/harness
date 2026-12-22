//! A streaming chat-completion body (`text/event-stream`) → text deltas.
//!
//! Chunk boundaries do not matter: SSE framing is [`net::SseDecoder`]'s, and
//! each event's data is one JSON document read by [`json::fields`](crate::json::fields).

use bytes::Bytes;

use crate::json;

/// What one SSE event meant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// Assistant text to append.
    Text(String),
    /// The server reported an error inside the stream.
    Error(String),
    /// `data: [DONE]`.
    Done,
}

/// Body bytes in, [`Event`]s out.
#[derive(Debug, Default)]
pub(crate) struct Completion {
    sse: net::SseDecoder,
    done: bool,
}

impl Completion {
    /// Queue the next body chunk.
    pub(crate) fn feed(&mut self, chunk: Bytes) {
        if !self.done {
            self.sse.feed(chunk);
        }
    }

    /// The next event from the bytes fed so far; `Ok(None)` = feed more.
    /// After [`Event::Done`] nothing more comes.
    ///
    /// # Errors
    /// SSE framing failed (an event over the size limit).
    pub(crate) fn next(&mut self) -> Result<Option<Event>, String> {
        while !self.done {
            let Some(ev) = self.sse.next_event().map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let data = ev.data();
            if data.trim_ascii() == b"[DONE]" {
                self.done = true;
                return Ok(Some(Event::Done));
            }
            let f = json::fields(data);
            if let Some(e) = f.error {
                return Ok(Some(Event::Error(e)));
            }
            if let Some(t) = f.content
                && !t.is_empty()
            {
                return Ok(Some(Event::Text(t)));
            }
        }
        Ok(None)
    }
}

/// Every event of `body` fed in pieces cut at `cuts` (offsets, any order,
/// clamped): the shape the property tests compare across splits.
#[cfg(any(test, kani))]
pub(crate) fn events_split(body: &[u8], cuts: &[usize]) -> Vec<Result<Event, String>> {
    let mut at: Vec<usize> = cuts.iter().map(|&c| c.min(body.len())).collect();
    at.sort_unstable();
    at.push(body.len());
    let mut c = Completion::default();
    let mut out = Vec::new();
    let mut prev = 0;
    for cut in at {
        c.feed(Bytes::copy_from_slice(&body[prev..cut]));
        prev = cut;
        loop {
            match c.next() {
                Ok(Some(e)) => out.push(Ok(e)),
                Ok(None) => break,
                Err(e) => {
                    out.push(Err(e));
                    return out;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Event, events_split};

    const BODY: &[u8] = b": keep-alive\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo \\u00e9\"}}]}\n\ndata: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"after\"}}]}\n\n";

    #[test]
    fn deltas_then_done() {
        let got = events_split(BODY, &[]);
        assert_eq!(
            got,
            vec![
                Ok(Event::Text("Hel".into())),
                Ok(Event::Text("lo \u{e9}".into())),
                Ok(Event::Done)
            ]
        );
        for cut in 0..BODY.len() {
            assert_eq!(events_split(BODY, &[cut]), got, "cut at {cut}");
        }
    }

    #[test]
    fn error_events() {
        let got = events_split(b"data: {\"error\":{\"message\":\"overloaded\"}}\n\n", &[3]);
        assert_eq!(got, vec![Ok(Event::Error("overloaded".into()))]);
    }
}
