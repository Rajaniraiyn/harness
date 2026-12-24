//! A session's log, for those who come later: what was sent, with pieces
//! that continue each other joined, and the oldest turns forgotten when it
//! grows too large.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use llm::{Block, Message, Part, Reply, ToolResult};
use proto::Event;

/// Bytes kept.
const MAX: usize = 4 << 20;
/// Pieces are joined up to this size.
const PIECE: usize = 16 << 10;

/// What the conversation has too is shared with it, not copied.
#[derive(Clone, Debug)]
enum Entry {
    Event(Event),
    /// A whole reply.
    Reply(Arc<Reply>),
    /// Output of call `nth`: so much of its result.
    Output {
        results: Arc<Vec<ToolResult>>,
        nth: u64,
        part: Range<usize>,
    },
}

impl Entry {
    fn size(&self) -> usize {
        let text = match self {
            Self::Event(event) => return event.size(),
            Self::Output { part, .. } => part.len(),
            Self::Reply(reply) => {
                let text = reply.content.iter().map(|block| match block {
                    Block::Text { text, .. } | Block::Thinking { text, .. } => text.len(),
                    _ => 0,
                });
                text.sum()
            }
        };
        size_of::<Self>() + text
    }
}

/// The text of result `nth`.
fn text(results: &[ToolResult], nth: u64) -> &str {
    match results.get(nth as usize).and_then(|r| r.content.first()) {
        Some(Part::Text(text)) => text,
        _ => "",
    }
}

/// How much of `a` is also the start of `b`.
fn common(a: &str, b: &str) -> usize {
    let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b);
    a.floor_char_boundary(same.count())
}

/// What was told of `block` while it came.
fn told(block: &Block) -> Option<Event> {
    Some(match block {
        Block::Text { text, .. } if !text.is_empty() => Event::Text { text: text.clone() },
        Block::Thinking { text, .. } => Event::Thinking { text: text.clone() },
        Block::ToolCall { name, .. } => Event::Calling { name: name.clone() },
        _ => return None,
    })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Log {
    entries: VecDeque<Entry>,
    size: usize,
}

impl Log {
    pub(crate) fn push(&mut self, event: Event) {
        let event = match self.entries.back_mut() {
            Some(Entry::Event(last)) if last.size() < PIECE => {
                let before = last.size();
                let left = last.join(event);
                self.size += last.size() - before;
                match left {
                    Ok(()) => return,
                    Err(event) => event,
                }
            }
            _ => event,
        };
        self.add(Entry::Event(event));
    }

    pub(crate) fn extend(&mut self, events: impl IntoIterator<Item = Event>) {
        events.into_iter().for_each(|event| self.push(event));
    }

    /// `message`, of which the last events told, is in the conversation: what
    /// they said is not kept twice.
    pub(crate) fn share(&mut self, message: &Message) {
        let is_piece = |e: &Event| match (e, message) {
            (Event::Text { .. } | Event::Thinking { .. } | Event::Calling { .. }, m) => {
                matches!(m, Message::Assistant(_))
            }
            (Event::Started { .. } | Event::Output { .. } | Event::Finished { .. }, m) => {
                matches!(m, Message::Tools(_))
            }
            // (What the disk says may be among them.)
            (e, _) => matches!(e, Event::Unsaved { .. }),
        };
        let other = |e: &Entry| !matches!(e, Entry::Event(e) if is_piece(e));
        let unsaved = |e: &Entry| matches!(e, Entry::Event(Event::Unsaved { .. }));
        let mut from = self.entries.iter().rposition(other).map_or(0, |at| at + 1);
        if let Message::Assistant(_) = message {
            from += self
                .entries
                .range(from..)
                .take_while(|e| unsaved(e))
                .count();
            // All see the same in the same order: a reply with something else
            // in the middle stays in its pieces, as rare as that is.
            let pieces = self.entries.range(from..);
            if pieces.skip_while(|e| !unsaved(e)).any(|e| !unsaved(e)) {
                return;
            }
        }
        let told = self.entries.split_off(from);
        self.size -= told.iter().map(Entry::size).sum::<usize>();
        if let Message::Assistant(reply) = message {
            self.add(Entry::Reply(Arc::clone(reply)));
        }
        // How far each result was told.
        let mut ends = Vec::new();
        for entry in told {
            match (entry, message) {
                (Entry::Event(Event::Output { nth, text: more }), Message::Tools(results)) => {
                    ends.resize(results.len(), 0);
                    let Some(end) = ends.get_mut(nth as usize) else {
                        continue;
                    };
                    let same = common(&more, &text(results, nth)[*end..]);
                    let part = *end..*end + same;
                    *end = part.end;
                    let (results, rest) = (Arc::clone(results), &more[same..]);
                    if !part.is_empty() {
                        self.add(Entry::Output { results, nth, part });
                    }
                    if !rest.is_empty() {
                        let text = rest.to_owned();
                        self.add(Entry::Event(Event::Output { nth, text }));
                    }
                }
                (
                    Entry::Event(
                        Event::Text { .. } | Event::Thinking { .. } | Event::Calling { .. },
                    ),
                    _,
                ) => {}
                (entry, _) => self.add(entry),
            }
        }
    }

    fn add(&mut self, entry: Entry) {
        self.size += entry.size();
        self.entries.push_back(entry);
        self.trim(MAX);
    }

    fn trim(&mut self, max: usize) {
        while self.size > max {
            // Whole turns, but never the last one: of that, what follows
            // the message.
            let Some(first) = self.entries.pop_front() else {
                return;
            };
            let rest = self.entries.iter();
            let turn = rest.take_while(|e| !matches!(e, Entry::Event(Event::Said { .. })));
            let gone = match turn.count() {
                n if n < self.entries.len() => {
                    let rest = (0..n).filter_map(|_| self.entries.pop_front());
                    first.size() + rest.map(|e| e.size()).sum::<usize>()
                }
                _ => {
                    let next = self.entries.pop_front();
                    self.entries.push_front(first);
                    match next {
                        Some(next) => next.size(),
                        None => return,
                    }
                }
            };
            self.size -= gone;
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Go through it.
    pub(crate) fn each(&self, mut see: impl FnMut(&Event)) {
        for entry in &self.entries {
            match entry {
                Entry::Event(event) => see(event),
                Entry::Reply(reply) => {
                    let told = reply.content.iter().filter_map(told);
                    told.for_each(|event| see(&event));
                }
                Entry::Output { results, nth, part } => {
                    let text = text(results, *nth)[part.clone()].to_owned();
                    see(&Event::Output { nth: *nth, text });
                }
            }
        }
    }

    pub(crate) fn check(&self) {
        let size: usize = self.entries.iter().map(Entry::size).sum();
        assert_eq!(size, self.size, "the log knows its size");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(text: &str) -> Event {
        Event::Said {
            by: 1,
            text: text.into(),
        }
    }

    fn text(text: &str) -> Event {
        Event::Text { text: text.into() }
    }

    #[test]
    fn pieces_join_and_old_turns_go_first() {
        let mut log = Log::default();
        for event in [said("a"), text("b"), text("c"), said("d"), text("e")] {
            log.push(event);
        }
        let events = |log: &Log| {
            let mut events = Vec::new();
            log.each(|e| events.push(e.clone()));
            events
        };
        let last = [said("d"), text("e")];
        assert_eq!(events(&log)[..2], [said("a"), text("bc")]);
        assert_eq!(events(&log)[2..], last);
        log.trim(log.size - 1);
        log.check();
        assert_eq!(events(&log), last);
        log.trim(0);
        log.check();
        assert_eq!(events(&log), last[..1], "the message itself stays");

        let unsaved = Event::Unsaved {
            error: "full".into(),
        };
        let reply = Arc::new(Reply {
            content: vec![Block::Text {
                text: "fg".into(),
                native: String::new(),
            }],
            ..Reply::default()
        });
        let (u, f, g) = (&unsaved, &text("f"), &text("g"));
        for (told, count) in [([u, f, g], 2), ([f, g, u], 2), ([f, u, g], 1)] {
            log.clear();
            for event in told {
                log.push(event.clone());
            }
            let told = events(&log);
            log.share(&Message::Assistant(Arc::clone(&reply)));
            log.check();
            assert_eq!(Arc::strong_count(&reply), count, "shared if in one piece");
            assert_eq!(events(&log), told, "and nothing changes");
        }

        let output = |nth, text: &str| Event::Output {
            nth,
            text: text.into(),
        };
        let started = |nth| Event::Started {
            nth,
            title: String::new(),
        };
        let done = |nth| Event::Finished { nth, error: None };
        let accents = "\u{e9}".repeat(PIECE);
        log.clear();
        for event in [
            started(0),
            started(1),
            output(0, &accents),
            output(1, "a"),
            output(0, "\u{e8}\n"),
            done(1),
            done(0),
        ] {
            log.push(event);
        }
        let told = events(&log);
        // (The last character told and the one in the result begin alike.)
        let results = [format!("{accents}\u{e9}"), "b".to_owned()].map(ToolResult::ok);
        let results = Arc::new(results.to_vec());
        log.share(&Message::Tools(Arc::clone(&results)));
        log.check();
        assert_eq!(Arc::strong_count(&results), 2, "what is the same is shared");
        assert_eq!(events(&log), told, "and nothing changes");
    }
}
