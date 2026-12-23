//! The hub, as a front end sees it: requests go out, and what it said last
//! is kept to look at.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::task::{Context, Poll};
use std::time::Duration;

use proto::{Ask, Event, Link, Model, Offer, Open, Tell};

/// How long the hub may take to end a session.
const GOODBYE: Duration = Duration::from_secs(2);

/// Where the turn is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Idle,
    Running,
    /// Until the hub says that it is over; nothing of it counts any more.
    Stopping,
}

#[derive(Debug)]
#[expect(clippy::struct_excessive_bools, reason = "they are independent")]
pub(crate) struct Core {
    link: Link,
    /// Our number among those who watch the session.
    me: u64,
    /// The session can go on without us.
    pub(crate) background: bool,
    /// Sessions of this place nobody watches.
    pub(crate) left: u64,
    pub(crate) model: Model,
    pub(crate) offers: Vec<Offer>,
    discovering: bool,
    turn: Turn,
    /// What we said and the model did not hear yet.
    unheard: VecDeque<String>,
    /// The first of them is on the screen already.
    shown: bool,
    warm: bool,
    /// It owes an answer to a [`request`](Self::request).
    waiting: bool,
}

/// The model and its effort, or that there is none.
pub(crate) fn title(model: &Model) -> String {
    let Some(name) = &model.name else {
        return "no model (choose one with /model)".to_owned();
    };
    let effort = model.effort.as_ref();
    let effort = effort.map_or_else(String::new, |e| format!(" \u{b7} {e} effort"));
    format!("{name}{effort}")
}

impl Core {
    /// Open a session.
    pub(crate) async fn open(conn: Box<dyn os::Conn>, open: Open) -> io::Result<Self> {
        let mut link = Link::new(conn);
        link.send(&Ask::Open { open });
        let mut core = Self {
            link,
            me: 0,
            background: false,
            left: 0,
            model: Model::default(),
            offers: Vec::new(),
            discovering: false,
            turn: Turn::Idle,
            unheard: VecDeque::new(),
            shown: false,
            warm: false,
            waiting: false,
        };
        loop {
            match core.next().await? {
                Tell::Answer { error: Some(why) } => return Err(io::Error::other(why)),
                Tell::Model { .. } => return Ok(core),
                _ => {}
            }
        }
    }

    /// What the hub says next that is to be shown.
    pub(crate) async fn next(&mut self) -> io::Result<Tell> {
        loop {
            let tell = poll_fn(|cx| self.poll(cx)).await?;
            if let Some(tell) = self.heard(tell) {
                return Ok(tell);
            }
        }
    }

    /// What the hub says next; [`heard`](Self::heard) takes it in. Also
    /// sends what was asked.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Tell>> {
        let lost = || {
            io::Error::other(
                "the background process is gone: /resume in a new one goes on with the session",
            )
        };
        // Should this fail, reading says more.
        let _ = self.link.poll_flush(cx);
        match std::task::ready!(self.link.poll_next(cx)) {
            Ok(Some(tell)) => Poll::Ready(Ok(tell)),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Poll::Ready(Err(e)),
            Ok(None) | Err(_) => Poll::Ready(Err(lost())),
        }
    }

    /// Take in what the hub said; what is left of it to show. (The model and
    /// the offers are here now, and no longer in it.)
    pub(crate) fn heard(&mut self, mut tell: Tell) -> Option<Tell> {
        let answers = matches!(
            tell,
            Tell::Answer { .. }
                | Tell::Sure { .. }
                | Tell::Usage { .. }
                | Tell::Opened { .. }
                | Tell::Event {
                    event: Event::Cleared | Event::Compacting { .. } | Event::Rewound { .. }
                }
        );
        self.waiting &= !answers;
        match &mut tell {
            Tell::Opened {
                viewer,
                background,
                left,
                ..
            } => {
                self.me = *viewer;
                self.background = *background;
                self.left = *left;
                self.forget();
                self.offers.clear();
                self.discovering = false;
            }
            Tell::Model { model } => self.model = std::mem::take(model),
            Tell::Offers { models, .. } => {
                self.offers = std::mem::take(models);
                self.discovering = false;
            }
            Tell::Event { event } => {
                let over = matches!(
                    event,
                    Event::Done { .. } | Event::Cancelled { .. } | Event::Compacted { .. }
                );
                match (self.turn, event) {
                    // It may have come to its end by itself just now.
                    (Turn::Stopping, Event::Done { usage, .. }) => {
                        let event = Event::Cancelled { usage: *usage };
                        self.turn_over();
                        return Some(Tell::Event { event });
                    }
                    // Another front end's doing: then nobody says that the
                    // turn is cancelled.
                    (_, Event::Cleared) => self.forget(),
                    (turn, Event::Said { by, .. }) => {
                        if *by == self.me {
                            self.unheard.pop_front();
                        }
                        if turn == Turn::Idle {
                            self.turn = Turn::Running;
                        }
                    }
                    (Turn::Idle, Event::Compacting { .. }) => self.turn = Turn::Running,
                    (Turn::Stopping, _) if !over => return None,
                    _ if over => self.turn_over(),
                    _ => {}
                }
            }
            Tell::Answer { .. }
            | Tell::Sure { .. }
            | Tell::Sessions { .. }
            | Tell::Turns { .. }
            | Tell::Unsaid { .. }
            | Tell::Usage { .. } => {}
        }
        Some(tell)
    }

    /// Another begins at once if the model did not hear all of ours.
    fn turn_over(&mut self) {
        self.turn = if self.unheard.is_empty() {
            Turn::Idle
        } else {
            Turn::Running
        };
    }

    /// What was said before does not matter any more.
    fn forget(&mut self) {
        self.turn = Turn::Idle;
        self.unheard.clear();
        self.shown = false;
    }

    pub(crate) fn ask(&mut self, ask: &Ask) {
        self.link.send(ask);
    }

    /// Ask what is to be answered before anything else happens.
    pub(crate) fn request(&mut self, ask: &Ask) {
        self.waiting = true;
        self.ask(ask);
    }

    /// Whether it was not yet.
    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Those of our messages that wait for the model without being on the
    /// screen.
    pub(crate) fn queued(&self) -> impl Iterator<Item = &String> {
        self.unheard.iter().skip(usize::from(self.shown))
    }

    /// The hub gave `count` messages [back](Tell::Unsaid).
    pub(crate) fn unsaid(&mut self, kept: u64, count: usize) {
        let all = self.unheard.len();
        let start = usize::try_from(kept).map_or(all, |n| n.min(all));
        self.unheard.drain(start..(start + count).min(all));
    }

    /// Whether what `by` just [said](Event::Said) is on the screen already.
    pub(crate) fn is_shown(&mut self, by: u64) -> bool {
        self.me == by && std::mem::take(&mut self.shown)
    }

    /// Whether that is our number.
    pub(crate) fn is_me(&self, by: u64) -> bool {
        self.me == by
    }

    /// Whether a turn is under way.
    pub(crate) fn is_busy(&self) -> bool {
        self.turn != Turn::Idle
    }

    /// Whether a turn is under way that nobody stopped yet.
    pub(crate) fn is_running(&self) -> bool {
        self.turn == Turn::Running
    }

    /// Whether a turn is under way that can go on without us.
    pub(crate) fn can_go_on(&self) -> bool {
        self.is_running() && self.background
    }

    /// Say `text`, also during a turn: the model hears it when it can.
    /// `shown`: it is on the screen already (only outside of a turn).
    pub(crate) fn say(&mut self, text: &str, shown: bool) {
        if self.turn == Turn::Idle {
            self.turn = Turn::Running;
        }
        self.unheard.push_back(text.to_owned());
        self.shown |= shown;
        self.ask(&Ask::Say {
            text: text.to_owned(),
        });
    }

    /// Stop the turn: [`Event::Cancelled`] comes when it is over.
    pub(crate) fn cancel(&mut self) {
        if self.is_running() {
            self.turn = Turn::Stopping;
            self.ask(&Ask::Cancel);
        }
    }

    /// Ask what models there are, unless that is known.
    pub(crate) fn discover(&mut self) {
        if self.offers.is_empty() && !std::mem::replace(&mut self.discovering, true) {
            self.ask(&Ask::Discover);
        }
    }

    /// The user is up to something: the network stack loads while they type.
    /// (Earlier, it would delay the first frame, and take memory from
    /// sessions that never ask anything.)
    pub(crate) fn warm_up(&mut self) {
        if !std::mem::replace(&mut self.warm, true) {
            self.ask(&Ask::Warm);
        }
    }

    /// Leave the session to itself, or end it (and wait until it is).
    pub(crate) async fn leave(mut self, stop: bool) {
        if stop {
            self.ask(&Ask::Quit);
        }
        let link = &mut self.link;
        let gone = async {
            if poll_fn(|cx| link.poll_flush(cx)).await.is_ok() && stop {
                while let Ok(Some(_)) = poll_fn(|cx| link.poll_next::<Tell>(cx)).await {}
            }
        };
        let _ = rt::timeout(GOODBYE, gone).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another front end clears the session just before our stop arrives:
    /// the hub has nothing to stop then, and says no more about it.
    #[test]
    fn a_clear_ends_a_turn_that_is_being_stopped() {
        let mut core = Core {
            link: Link::new(Box::new(proto::pipe().0)),
            me: 1,
            background: true,
            left: 0,
            model: Model::default(),
            offers: Vec::new(),
            discovering: false,
            turn: Turn::Idle,
            unheard: VecDeque::new(),
            shown: false,
            warm: false,
            waiting: false,
        };
        core.say("hi", true);
        core.cancel();
        assert!(core.is_busy());
        let event = Event::Cleared;
        assert!(core.heard(Tell::Event { event }).is_some());
        assert!(!core.is_busy());
    }
}
