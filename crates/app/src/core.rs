//! The hub, as a front end sees it: requests go out, and what it said last
//! is kept to look at.

use std::future::poll_fn;
use std::io;
use std::task::{Context, Poll};
use std::time::Duration;

use proto::{Ask, Event, Link, Model, Open, Tell};

/// How long the hub may take to end a session, and to answer once the
/// terminal is gone.
pub(crate) const GOODBYE: Duration = Duration::from_secs(2);

#[derive(Debug)]
#[expect(clippy::struct_excessive_bools, reason = "they are independent")]
pub(crate) struct Core {
    link: Link,
    /// Our number among those who watch the session.
    me: u64,
    /// What the hub said when the session was opened.
    pub(crate) note: String,
    pub(crate) model: Model,
    /// A turn is under way.
    busy: bool,
    /// What we entered that waits.
    waits: Vec<String>,
    /// The first of it is on the screen already.
    shown: bool,
    /// How much we asked that the hub has to [take care
    /// of](Tell::State::seen), and of how much it did.
    sent: u64,
    seen: u64,
    /// How long the conversation is, and may be.
    pub(crate) context: (u64, u64),
    /// We stopped the turn: until the hub says that it is over, nothing of it
    /// counts any more.
    stopping: bool,
    warm: bool,
}

impl Core {
    fn new(conn: Box<dyn os::Conn>) -> Self {
        Self {
            link: Link::new(conn),
            me: 0,
            note: String::new(),
            model: Model::default(),
            busy: false,
            waits: Vec::new(),
            shown: false,
            sent: 0,
            seen: 0,
            context: (0, 0),
            stopping: false,
            warm: false,
        }
    }

    /// Open a session.
    pub(crate) async fn open(conn: Box<dyn os::Conn>, open: Open) -> io::Result<Self> {
        let mut core = Self::new(conn);
        core.ask(&Ask::Open { open });
        loop {
            match core.next().await? {
                Tell::Note { text, failed: true } => {
                    return Err(os::error(io::ErrorKind::Other, text));
                }
                Tell::Opened { note, .. } => core.note = note,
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
            os::error(
                io::ErrorKind::Other,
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

    /// Take in what the hub said; what is left of it to show. (The model is
    /// here now, and no longer in it; so are the lines that wait.)
    pub(crate) fn heard(&mut self, mut tell: Tell) -> Option<Tell> {
        match &mut tell {
            Tell::Opened { viewer, .. } => {
                self.me = *viewer;
                (self.busy, self.stopping) = (false, false);
            }
            Tell::Model { model } => self.model = std::mem::take(model),
            Tell::State {
                seen,
                busy,
                waits,
                context,
                window,
            } => {
                (self.seen, self.busy) = (*seen, *busy);
                self.context = (*context, *window);
                self.waits = std::mem::take(waits);
                if !self.owes() {
                    self.stopping = false;
                    // (Else it was taken back, or forgotten.)
                    self.shown &= !self.waits.is_empty();
                }
            }
            Tell::Event { event } if self.stopping => match event {
                // It may have come to its end by itself just now.
                Event::Done { usage, .. } => {
                    self.stopping = false;
                    let event = Event::Cancelled { usage: *usage };
                    return Some(Tell::Event { event });
                }
                Event::Cancelled { .. } | Event::Cleared => self.stopping = false,
                Event::Said { .. } | Event::Compacted { .. } => {}
                _ => return None,
            },
            _ => {}
        }
        Some(tell)
    }

    pub(crate) fn ask(&mut self, ask: &Ask) {
        self.link.send(ask);
    }

    /// Ask for something the hub [takes care of](Tell::State::seen).
    fn want(&mut self, ask: &Ask) {
        self.sent += 1;
        self.ask(ask);
    }

    /// Whether the hub has yet to take care of something we asked.
    pub(crate) fn owes(&self) -> bool {
        self.seen < self.sent
    }

    /// The user entered `text`. `shown`: it is on the screen already (only
    /// when nothing is under way).
    pub(crate) fn enter(&mut self, text: String, shown: bool) {
        self.shown |= shown;
        self.want(&Ask::Enter { text });
    }

    /// Answer question `nth`, or leave it.
    pub(crate) fn answer(&mut self, nth: u64, value: Option<String>) {
        self.want(&Ask::Answer { nth, value });
    }

    /// Have our lines back that nobody did anything about yet.
    pub(crate) fn unsay(&mut self) {
        self.want(&Ask::Unsay);
    }

    /// Leave. `ask`: the user is there to say how.
    pub(crate) fn leave(&mut self, ask: bool) {
        self.want(&Ask::Leave { ask });
    }

    /// Those of our lines that wait without being on the screen.
    pub(crate) fn queued(&self) -> &[String] {
        self.waits.get(usize::from(self.shown)..).unwrap_or(&[])
    }

    /// Whether our first line that waited, which is up now, is on the screen
    /// already.
    pub(crate) fn is_shown(&mut self) -> bool {
        std::mem::take(&mut self.shown)
    }

    /// Whether that is our number.
    pub(crate) fn is_me(&self, by: u64) -> bool {
        self.me == by
    }

    /// Whether a turn is under way.
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// Whether a turn is under way, or about to be, that nobody stopped yet.
    pub(crate) fn is_running(&self) -> bool {
        (self.busy || self.owes()) && !self.stopping
    }

    /// Stop the turn: [`Event::Cancelled`] comes when it is over.
    pub(crate) fn cancel(&mut self) {
        if self.is_running() {
            self.stopping = true;
            self.want(&Ask::Cancel);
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

    /// Until the hub, which said [goodbye](Tell::Bye), has ended the session.
    pub(crate) async fn gone(mut self) {
        let link = &mut self.link;
        let gone =
            async { while let Ok(Some(_)) = poll_fn(|cx| link.poll_next::<Tell>(cx)).await {} };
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
        let mut core = Core::new(Box::new(proto::pipe().0));
        core.enter("hi".to_owned(), true);
        core.cancel();
        assert!(!core.is_running());
        let text = Event::Text { text: "no".into() };
        assert!(core.heard(Tell::Event { event: text }).is_none());
        let event = Event::Cleared;
        assert!(core.heard(Tell::Event { event }).is_some());
        let state = Tell::State {
            seen: 2,
            busy: false,
            waits: Vec::new(),
            context: 0,
            window: 0,
        };
        assert!(core.heard(state).is_some());
        assert!(!core.is_running() && !core.owes() && !core.is_shown());
    }
}
