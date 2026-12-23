//! A session's log, for those who come later: what was sent, with pieces
//! that continue each other joined, and the oldest turns forgotten when it
//! grows too large.

use std::collections::VecDeque;

use proto::Event;

/// Bytes kept.
const MAX: usize = 4 << 20;
/// Pieces are joined up to this size.
const PIECE: usize = 16 << 10;

#[derive(Clone, Debug, Default)]
pub(crate) struct Log {
    events: VecDeque<Event>,
    size: usize,
}

impl Log {
    pub(crate) fn push(&mut self, event: Event) {
        let event = match self.events.back_mut() {
            Some(last) if last.size() < PIECE => {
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
        self.size += event.size();
        self.events.push_back(event);
        self.trim(MAX);
    }

    fn trim(&mut self, max: usize) {
        while self.size > max {
            // Whole turns, but never the last one: of that, what follows
            // the message.
            let Some(first) = self.events.pop_front() else {
                return;
            };
            let rest = self.events.iter();
            let turn = rest.take_while(|e| !matches!(e, Event::Said { .. }));
            let gone = match turn.count() {
                n if n < self.events.len() => {
                    let rest = (0..n).filter_map(|_| self.events.pop_front());
                    first.size() + rest.map(|e| e.size()).sum::<usize>()
                }
                _ => {
                    let next = self.events.pop_front();
                    self.events.push_front(first);
                    match next {
                        Some(event) => event.size(),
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
        self.events.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Event> {
        self.events.iter()
    }

    pub(crate) fn check(&self) {
        let size: usize = self.events.iter().map(Event::size).sum();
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
        let events = |log: &Log| log.iter().cloned().collect::<Vec<_>>();
        let last = [said("d"), text("e")];
        assert_eq!(events(&log)[..2], [said("a"), text("bc")]);
        assert_eq!(events(&log)[2..], last);
        log.trim(log.size - 1);
        log.check();
        assert_eq!(events(&log), last);
        log.trim(0);
        log.check();
        assert_eq!(events(&log), last[..1], "the message itself stays");
    }
}
