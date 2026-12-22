//! One session: a conversation, its log, and whoever watches it, in a task
//! of its own.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Context, Poll};

use proto::{Ask, Event, Link, Tell};

use crate::Shared;
use crate::chat::Chat;
use crate::log::Log;

/// Requests taken from one viewer, and events from the turn, before the
/// others get their turn.
const BURST: usize = 32;
/// Bytes a viewer may be behind before the turn waits for it, as it would
/// for a terminal of its own.
const BEHIND: usize = 1 << 20;
/// Bytes of the first message that name the session.
const TITLE: usize = 80;

struct Viewer {
    id: u64,
    link: Link,
    /// It waits for the models.
    wants_offers: bool,
}

pub(crate) struct Session {
    id: u64,
    shared: Arc<Shared>,
    chat: Chat,
    /// Who said what while a reply was under way.
    queue: VecDeque<(u64, String)>,
    log: Log,
    title: String,
    viewers: Vec<Viewer>,
    next_viewer: u64,
    /// The last viewer wants no more of it.
    quit: Option<Link>,
}

/// What became of a request.
enum Then {
    Stay,
    /// The viewer watches another session now, or none.
    Gone,
    Quit,
}

impl Session {
    pub(crate) fn new(id: u64, shared: Arc<Shared>, chat: Chat, link: Link) -> Self {
        let mut session = Self {
            id,
            shared,
            chat,
            queue: VecDeque::new(),
            log: Log::default(),
            title: String::new(),
            viewers: Vec::new(),
            next_viewer: 1,
            quit: None,
        };
        session.join(link);
        session
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await;
        // The turn, if any, ends here; only then do the links close.
        drop(self.chat);
    }

    /// Whoever comes is told the model and the log so far.
    fn join(&mut self, mut link: Link) {
        let viewer = self.next_viewer;
        self.next_viewer += 1;
        self.quit = None;
        link.send(&Tell::Opened {
            session: self.id,
            viewer,
            background: self.shared.background,
            left: self.shared.left(self.id),
        });
        link.send(&Tell::Model {
            model: self.chat.model(),
        });
        for event in self.log.iter() {
            let event = event.clone();
            link.send(&Tell::Event { event });
        }
        self.viewers.push(Viewer {
            id: viewer,
            link,
            wants_offers: false,
        });
    }

    fn is_busy(&self) -> bool {
        self.chat.is_busy() || !self.queue.is_empty()
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut again = false;
        let (mail, over) = self.shared.mail(self.id, cx.waker());
        for link in mail {
            self.join(link);
        }
        for i in (0..self.viewers.len()).rev() {
            again |= self.hear(i, cx);
        }
        if let Poll::Ready(errors) = self.chat.models.poll(cx) {
            self.offer(&errors);
        }
        again |= self.advance(cx);
        self.viewers
            .retain_mut(|v| !matches!(v.link.poll_flush(cx), Poll::Ready(Err(_))));
        if cfg!(debug_assertions) {
            self.chat.check();
            self.log.check();
        }
        let watched = !self.viewers.is_empty();
        let keep = self.shared.background && (self.is_busy() || !self.log.is_empty());
        // Whoever just came (it would have woken us) is not left standing.
        let done = over || !watched && (self.quit.is_some() || !keep);
        if self.shared.publish(self.id, |entry| {
            entry.busy = self.is_busy();
            entry.viewers = self.viewers.len() as u64;
            if entry.title != self.title {
                entry.title.clone_from(&self.title);
            }
            done && entry.mail.is_empty()
        }) {
            return Poll::Ready(());
        }
        if again || done {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// Do what viewer `i` asks. Whether there may be more.
    fn hear(&mut self, i: usize, cx: &mut Context<'_>) -> bool {
        for _ in 0..BURST {
            let then = match self.viewers[i].link.poll_next::<Ask>(cx) {
                Poll::Pending => return false,
                Poll::Ready(Ok(Some(ask))) => self.ask(i, ask),
                // It left, or does not make sense.
                Poll::Ready(Ok(None) | Err(_)) => {
                    self.viewers.swap_remove(i);
                    return false;
                }
            };
            match then {
                Then::Stay => {}
                Then::Gone => return false,
                Then::Quit => {
                    let viewer = self.viewers.swap_remove(i);
                    if self.viewers.is_empty() {
                        self.queue.clear();
                        self.chat.cancel();
                        self.quit = Some(viewer.link);
                    }
                    return false;
                }
            }
        }
        true
    }

    fn ask(&mut self, i: usize, ask: Ask) -> Then {
        let mut answer = |error| self.viewers[i].link.send(&Tell::Answer { error });
        match ask {
            Ask::Open { .. } => answer(Some("already open".to_owned())),
            Ask::Say { text } => self.queue.push_back((self.viewers[i].id, text)),
            Ask::Cancel => {
                if self.chat.is_busy() {
                    self.chat.cancel();
                    let usage = self.chat.usage();
                    self.tell(Event::Cancelled { usage });
                }
            }
            Ask::Clear => {
                self.queue.clear();
                self.chat.clear();
                self.log.clear();
                self.title.clear();
                self.send(&Tell::Event {
                    event: Event::Cleared,
                });
            }
            Ask::Select { name } => {
                let error = (!self.chat.select(&name)).then(|| self.chat.no_model());
                self.model_changed(i, error);
            }
            Ask::Effort { level } => {
                let error = (!self.chat.set_effort(level)).then(|| self.chat.no_model());
                self.model_changed(i, error);
            }
            Ask::Discover => {
                self.viewers[i].wants_offers = true;
                if !self.chat.discover() {
                    self.offer(&[]);
                }
            }
            Ask::Sessions => {
                let sessions = self.shared.sessions(self.id);
                self.viewers[i].link.send(&Tell::Sessions { sessions });
            }
            Ask::Warm => self.chat.warm_up(),
            Ask::Attach { session } => {
                if session == self.id || !self.shared.has(session) {
                    answer(Some(format!("no other session {session}")));
                } else {
                    let viewer = self.viewers.swap_remove(i);
                    self.shared.hand(session, viewer.link);
                    return Then::Gone;
                }
            }
            Ask::Quit => return Then::Quit,
        }
        Then::Stay
    }

    /// Everybody hears of the model, then viewer `i` that this was its doing.
    fn model_changed(&mut self, i: usize, error: Option<String>) {
        if error.is_none() {
            let model = self.chat.model();
            self.send(&Tell::Model { model });
        }
        self.viewers[i].link.send(&Tell::Answer { error });
    }

    /// The models are known: tell who asked.
    fn offer(&mut self, errors: &[String]) {
        let tell = Tell::Offers {
            models: self.chat.models.offers(),
            errors: errors.to_vec(),
        };
        for v in &mut self.viewers {
            if std::mem::take(&mut v.wants_offers) {
                v.link.send(&tell);
            }
        }
    }

    /// Carry on with the turn, or begin the next. Whether there may be more.
    fn advance(&mut self, cx: &mut Context<'_>) -> bool {
        for _ in 0..BURST {
            if self.viewers.iter().any(|v| v.link.backlog() > BEHIND) {
                // Writing to it goes on, which wakes us.
                return false;
            }
            if !self.chat.is_busy() {
                let Some((by, text)) = self.queue.pop_front() else {
                    return false;
                };
                if self.title.is_empty() {
                    let line = text.trim().lines().next().unwrap_or_default();
                    line[..line.floor_char_boundary(TITLE)].clone_into(&mut self.title);
                }
                let started = self.chat.start(&text);
                self.tell(Event::Said { by, text });
                if !started {
                    self.tell(Event::Done {
                        error: Some(format!("error: {}", self.chat.no_model())),
                        usage: proto::Usage::default(),
                    });
                }
                continue;
            }
            match self.chat.poll_event(cx) {
                Poll::Ready(event) => self.tell(event),
                Poll::Pending => return false,
            }
        }
        true
    }

    /// The log goes on.
    fn tell(&mut self, event: Event) {
        let tell = Tell::Event { event };
        self.send(&tell);
        if let Tell::Event { event } = tell {
            self.log.push(event);
        }
    }

    fn send(&mut self, tell: &Tell) {
        if self.viewers.is_empty() {
            return;
        }
        let line = json::encode(tell);
        for v in &mut self.viewers {
            v.link.send_line(&line);
        }
    }
}
