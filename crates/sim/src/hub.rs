//! The `hub` scenario: front ends come and go, talk, stop replies, switch
//! sessions and vanish, on hubs that start when needed and leave by
//! themselves.
//!
//! What has to hold: whoever connects is served; all who watch a session
//! see the same log, and so does whoever comes later; a hub stays while it
//! is needed and leaves [`hub::IDLE`] after; nothing runs once it left.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use proto::{Ask, Event, Link, Open, Question, SessionId, Tell};
use rt::sim::{Policy, Sim};

use crate::conn::SimConn;
use crate::fs::{FsFaults, SimFs};
use crate::notify::Notify;
use crate::rng::Rng;
use crate::suites::report;
use crate::tool::SimTool;
use crate::transport::{ServerFaults, ServerLog, SimTransport, provider};
use crate::world::{Report, panic_message};

/// Where front ends knock.
#[derive(Default)]
struct Door {
    waiting: VecDeque<SimConn>,
    open: bool,
    waker: Option<Waker>,
    /// Hubs that served so far.
    hubs: usize,
    /// When the last one left.
    left: Option<rt::Instant>,
}

struct SimListener(Arc<Mutex<Door>>);

impl os::Listener for SimListener {
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn os::Conn>>> {
        let mut door = crate::lock(&self.0);
        if let Some(conn) = door.waiting.pop_front() {
            return Poll::Ready(Ok(Box::new(conn)));
        }
        door.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn close(&mut self) -> Option<Box<dyn os::Conn>> {
        let mut door = crate::lock(&self.0);
        let late = door.waiting.pop_front();
        door.open = late.is_some();
        late.map(|c| Box::new(c) as Box<dyn os::Conn>)
    }
}

/// One world of hubs.
#[derive(Clone)]
struct World {
    door: Arc<Mutex<Door>>,
    client: net::Client,
    log: ServerLog,
    /// They outlive the hubs.
    disk: store::testing::Memory,
    fs: SimFs,
}

impl World {
    /// Connect, starting a hub if there is none, as `ipc` does.
    fn connect(&self, rng: &mut Rng) -> Link {
        let (ours, theirs) = proto::pipe();
        let mut disturbed = |pipe| SimConn::new(pipe, Rng::new(rng.next_u64()));
        let (ours, theirs) = (disturbed(ours), disturbed(theirs));
        let mut door = crate::lock(&self.door);
        door.waiting.push_back(theirs);
        let waker = door.waker.take();
        let start = !std::mem::replace(&mut door.open, true);
        door.hubs += usize::from(start);
        drop(door);
        if let Some(waker) = waker {
            waker.wake();
        }
        if start {
            let world = self.clone();
            drop(rt::spawn(async move { world.serve().await }));
        }
        let mut link = Link::new(Box::new(ours));
        let open = Open {
            version: proto::VERSION,
            cwd: ["/a", "/b"][rng.urange(0, 1)].to_owned(),
            env: Vec::new(),
        };
        link.send(&Ask::Open { open });
        link
    }

    async fn serve(&self) {
        let log = self.log.clone();
        let prepare = move |_: Arc<Open>| {
            Ok(hub::Setup {
                config: hub::Config {
                    providers: [true, false].map(forgetful).into(),
                    model: Some("claude-opus-5-6".to_owned()),
                    system: String::new(),
                    compact: 1,
                },
                tools: vec![Box::new(SimTool { log: log.clone() })],
            })
        };
        let keep = hub::Keep {
            store: store::Store::new(Arc::new(self.disk.clone())),
            history: "/history".into(),
            clock: || rt::now().since_origin(),
        };
        let fs = Arc::new(self.fs.clone());
        let hub = hub::Hub::new(self.client.clone(), fs, true, Some(keep), Box::new(prepare));
        let listener = Box::new(SimListener(Arc::clone(&self.door)));
        hub.serve(listener, hub::IDLE).await.expect("a listener");
        crate::lock(&self.door).left = Some(rt::now());
    }
}

/// A provider that keeps what it cached for a while.
fn forgetful(claude: bool) -> Arc<llm::Provider> {
    let mut provider = provider(claude);
    provider.keeps = Some(KEEPS);
    provider.warms = true;
    Arc::new(provider)
}

/// How long. (Front ends are quiet for longer.)
const KEEPS: Duration = Duration::from_secs(40);

/// Whether the conversation is being summed up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Summing {
    No,
    /// The turn is for that.
    Turn,
    /// It is a step of the turn.
    Step,
}

/// A front end, and what it saw.
struct Front {
    link: Link,
    session: SessionId,
    log: Vec<Event>,
    others: Vec<String>,
    /// One of the others was at work, when last asked.
    work: bool,
    busy: bool,
    /// So the hub says.
    works: bool,
    /// The turn sums up.
    summing: Summing,
    /// Tool calls under way.
    calls: usize,
    /// Our number.
    me: u64,
    /// What we said and did not hear of since, and what we took back.
    unheard: VecDeque<String>,
    unsaid: Vec<String>,
    /// How much we asked that has to be taken care of, and how much was.
    sent: u64,
    seen: u64,
    /// The last question, until it is answered; and how many there were.
    question: Option<(u64, Question)>,
    asked: u64,
    /// Where the conversation could go back to, when last asked.
    turns: usize,
    /// What was asked to be suggested, and whether that was.
    typed: (u64, bool),
    /// How many files the last answer had.
    files: usize,
}

impl Front {
    async fn open(world: &World, rng: &mut Rng) -> Self {
        let mut front = Self {
            link: world.connect(rng),
            session: SessionId::default(),
            log: Vec::new(),
            others: Vec::new(),
            work: false,
            busy: false,
            works: false,
            summing: Summing::No,
            calls: 0,
            me: 0,
            unheard: VecDeque::new(),
            unsaid: Vec::new(),
            sent: 0,
            seen: 0,
            question: None,
            asked: 0,
            turns: 0,
            typed: (0, true),
            files: 0,
        };
        while front.session == SessionId::default() {
            front.hear().await;
        }
        front
    }

    /// Take in the next message.
    async fn hear(&mut self) {
        let link = &mut self.link;
        let tell = poll_fn(|cx| {
            if let Poll::Ready(Err(e)) = link.poll_flush(cx) {
                return Poll::Ready(Err(e));
            }
            link.poll_next::<Tell>(cx)
        });
        match tell.await {
            Ok(Some(tell)) => self.told(tell),
            other => panic!("a front end was left alone: {other:?}"),
        }
    }

    /// Enter `text`.
    fn enter(&mut self, text: impl Into<String>) {
        self.sent += 1;
        self.link.send(&Ask::Enter { text: text.into() });
    }

    fn cancel(&mut self) {
        self.sent += 1;
        self.link.send(&Ask::Cancel);
    }

    /// Leave the question, or take one of its choices.
    fn decide(&mut self, value: Option<String>) {
        if let Some((nth, _)) = self.question.take() {
            self.sent += 1;
            self.link.send(&Ask::Answer { nth, value });
        }
    }

    /// Have a look at what the question lets us choose from.
    fn asked(&mut self, nth: u64, question: Question) {
        assert!(
            nth == self.asked || nth == self.asked + 1,
            "one after the other"
        );
        assert!(nth > self.asked || question.about == "model", "once");
        if nth == self.asked && self.question.is_none() {
            return;
        }
        self.asked = nth;
        match &*question.about {
            "resume" => {
                let own = self.session.to_string();
                let choices = &question.choices;
                assert!(choices.iter().all(|c| c.value != own));
                self.work = choices.iter().any(|c| c.detail.contains("running"));
                self.others = choices.iter().map(|c| c.value.clone()).collect();
            }
            "rewind" => self.turns = question.choices.len(),
            proto::SURE => assert_eq!(question.choices.len(), 3, "yes, first, no"),
            _ => {}
        }
        self.question = Some((nth, question));
    }

    fn told(&mut self, tell: Tell) {
        match tell {
            Tell::Opened {
                session,
                viewer,
                from,
                ..
            } => {
                if let Some(from) = from {
                    assert!(from == self.session && !self.busy, "the same goes on");
                } else {
                    self.log.clear();
                }
                (self.session, self.me) = (session, viewer);
                self.unheard.clear();
                self.turns = 0;
                (self.busy, self.summing) = (false, Summing::No);
            }
            Tell::State { seen, busy, waits } => {
                assert!(self.seen <= seen && seen <= self.sent, "it counts");
                // (It is, too, when a turn is about to begin.)
                assert!(busy || !self.busy, "as the log has it");
                self.works = busy;
                assert!(waits.iter().all(|w| !self.unsaid.contains(w)));
                self.seen = seen;
            }
            Tell::Suggestions {
                nth,
                start,
                choices,
            } => {
                assert!(nth <= self.typed.0);
                self.typed.1 |= nth == self.typed.0;
                let having = |mark| choices.iter().filter(|c| c.value.starts_with(mark)).count();
                self.files = having('@');
                assert!(start > 4 || self.files + having('/') == choices.len());
            }
            Tell::Question { nth, question } => self.asked(nth, question),
            Tell::Event {
                event: Event::Cleared,
            } => {
                // (What was said after the hub cleared is yet to come.)
                self.unheard.clear();
                self.log.clear();
                (self.busy, self.summing) = (false, Summing::No);
            }
            Tell::Event { event } => {
                match event {
                    Event::Said { by, ref text } => {
                        assert!(!self.unsaid.contains(text), "it was taken back");
                        if by == self.me && self.unheard.contains(text) {
                            let first = self.unheard.pop_front();
                            assert_eq!(first.as_ref(), Some(text), "in order");
                        }
                        assert!(!self.log.contains(&event), "it is heard once");
                        assert!(!self.busy || self.calls == 0, "results come first");
                        (self.busy, self.calls) = (true, 0);
                    }
                    Event::Compacting { .. } => {
                        assert!(!self.busy, "in the middle of a turn");
                        (self.busy, self.calls, self.summing) = (true, 0, Summing::Turn);
                    }
                    Event::Done { .. } | Event::Cancelled { .. } => {
                        assert!(self.busy, "a turn that never began is over");
                        (self.busy, self.summing) = (false, Summing::No);
                    }
                    Event::Shortening => {
                        assert!(self.busy && self.calls == 0 && self.summing == Summing::No);
                        self.summing = Summing::Step;
                    }
                    Event::Compacted { from, .. } => {
                        assert!(self.busy && from > 0);
                        assert_ne!(self.summing, Summing::No, "nobody began that");
                        self.summing = Summing::No;
                    }
                    Event::Rewound { ref text, .. } => {
                        assert!(!self.busy, "in the middle of a turn");
                        let said = |e: &Event| matches!(e, Event::Said { text: t, .. } if text.split('\n').any(|l| l == t));
                        assert!(self.log.iter().any(said), "to what was said");
                    }
                    Event::Unsaved { .. } => {}
                    Event::Retrying { .. } => assert!(self.busy, "outside a turn"),
                    _ => {
                        assert!(self.busy, "{event:?} outside a turn");
                        assert_eq!(self.summing, Summing::No, "{event:?} of a summary");
                        match event {
                            Event::Started { .. } => self.calls += 1,
                            Event::Finished { .. } => self.calls -= 1,
                            _ => {}
                        }
                    }
                }
                push(&mut self.log, event);
            }
            Tell::Unsaid { mut texts } => {
                // (Commands wait as well.)
                texts.retain(|t| !t.starts_with('/'));
                self.unheard.retain(|t| !texts.contains(t));
                self.unsaid.extend(texts);
            }
            _ => {}
        }
    }

    /// Stop what runs, and leave what is asked.
    async fn quiet(&mut self, seconds: u64) {
        self.decide(None);
        self.cancel();
        self.listen(Duration::from_secs(seconds)).await;
    }

    /// Listen for `time`.
    async fn listen(&mut self, time: Duration) {
        let _ = rt::timeout(time, async {
            loop {
                self.hear().await;
            }
        })
        .await;
    }

    /// If that is a question, yes.
    fn sure(&mut self) {
        if matches!(&self.question, Some((_, q)) if q.about == proto::SURE) {
            self.decide(Some("yes".to_owned()));
        }
    }

    /// Do things for a while; `None`: it left.
    async fn act(mut self, rng: &mut Rng) -> Option<Self> {
        if rng.chance(1, 3) {
            // One that cannot read much, which only the list tells.
            self.enter("/model");
            self.listen(Duration::from_secs(1)).await;
            self.decide(Some("claude-1".to_owned()));
            self.sure();
        }
        for _ in 0..rng.urange(1, 12) {
            let n = rng.next_u64();
            match rng.below(28) {
                0..=5 => {
                    let text = format!("say {n}");
                    self.unheard.push_back(text.clone());
                    self.enter(text);
                }
                16 => {
                    self.sent += 1;
                    self.link.send(&Ask::Unsay);
                }
                6 | 7 => self.cancel(),
                8 => self.enter("/clear"),
                9 | 10 => self.enter("/resume"),
                11 | 12 if !self.others.is_empty() => {
                    let session = rng.pick(&self.others).clone();
                    self.enter(format!("/resume {session}"));
                }
                17 | 18 => self.enter("/compact"),
                19 => {
                    let name = *rng.pick(&["claude-opus-5-6", "gpt-6", "claude-1", "gpt-1"]);
                    self.enter(format!("/model {name}"));
                }
                22 | 23 => self.enter("/rewind"),
                // (There may be fewer by now.)
                24 if self.turns > 0 => {
                    let to = rng.urange(1, self.turns);
                    self.enter(format!("/rewind {to}"));
                }
                25 => self.enter("/fork"),
                13 => self.enter("/model"),
                14 if rng.chance(1, 2) => return None,
                15 if rng.chance(1, 2) => {
                    self.link.send(&Ask::Leave { ask: false });
                    let link = &mut self.link;
                    // It says goodbye and closes, whatever it said before.
                    let _ = poll_fn(|cx| link.poll_flush(cx)).await;
                    let mut last = None;
                    while let Ok(Some(tell)) = poll_fn(|cx| link.poll_next::<Tell>(cx)).await {
                        last = Some(tell);
                    }
                    assert!(matches!(last, Some(Tell::Bye { .. })), "{last:?}");
                    return None;
                }
                20 | 21 | 26 => {
                    let text = *rng.pick(&["@", "see @s", "/m", "/model c", "/effort ", "a/b"]);
                    self.typed = (self.typed.0 + 1, false);
                    self.link.send(&Ask::Suggest {
                        nth: self.typed.0,
                        text: text.to_owned(),
                        at: 0,
                    });
                }
                _ => {}
            }
            self.listen(rng.ms(0, 3_000)).await;
            // Some look at a question for a while, and some change their mind.
            if let Some((_, question)) = &self.question
                && rng.chance(2, 3)
            {
                let choices = &question.choices;
                let choice = (!choices.is_empty() && rng.chance(1, 2))
                    .then(|| rng.pick(choices).value.clone());
                self.decide(choice);
            }
        }
        self.decide(None);
        Some(self)
    }
}

/// `log` with `event`, however the pieces were cut.
fn push(log: &mut Vec<Event>, event: Event) {
    let rest = match log.last_mut() {
        Some(last) => last.join(event),
        None => Err(event),
    };
    log.extend(rest.err());
}

/// Every front end's story, then the comparison.
async fn story(world: World, seed: u64) {
    let mut rng = Rng::derive(seed, "hub");
    let fronts: Vec<_> = (0..rng.urange(2, 6))
        .map(|i| {
            let world = world.clone();
            let mut rng = Rng::derive(seed, &format!("front {i}"));
            rt::spawn(async move {
                rt::sleep(rng.ms(0, 25_000)).await;
                let front = Front::open(&world, &mut rng).await;
                let mut front = front.act(&mut rng).await?;
                // Whatever still runs is stopped; then all is quiet.
                front.listen(Duration::from_secs(60)).await;
                front.quiet(60).await;
                Some(front)
            })
        })
        .collect();
    let mut stayed = Vec::new();
    for front in fronts {
        stayed.extend(front.await);
    }
    // What was said during a turn that is stopped begins another, and what one
    // stops the others hear of.
    while stayed.iter().any(|f| f.busy || f.works) {
        for front in &mut stayed {
            front.quiet(1).await;
        }
        for front in &mut stayed {
            front.listen(Duration::from_millis(1)).await;
        }
    }
    for front in &mut stayed {
        front.listen(Duration::from_secs(1)).await;
        assert_eq!(front.seen, front.sent, "all of it was taken care of");
        assert!(front.typed.1, "it was answered");
        // The listing may be new to the hub: it says so when it is there.
        front.link.send(&Ask::Suggest {
            nth: front.typed.0 + 1,
            text: "@".to_owned(),
            at: 0,
        });
        front.typed = (front.typed.0 + 1, false);
        front.listen(Duration::from_secs(1)).await;
        assert!(front.files > 0, "there are files here");
        let mut late = Front::open(&world, &mut rng).await;
        late.enter(format!("/resume {}", front.session));
        late.listen(Duration::from_secs(1)).await;
        assert_eq!(
            late.session, front.session,
            "a session that is watched is there"
        );
        // (It may be summed up just now: until both have heard the same.)
        for _ in 0..5 {
            if late.log != front.log {
                late.listen(Duration::from_millis(1)).await;
                front.listen(Duration::from_millis(1)).await;
            }
        }
        assert_eq!(late.log, front.log, "all see the same");
    }
    let any = !stayed.is_empty();
    // One left behind may have work to do yet.
    let mut work = false;
    if let Some(front) = stayed.last_mut() {
        front.decide(None);
        front.enter("/resume");
        front.listen(Duration::from_millis(100)).await;
        work = front.work || front.works;
    }
    let last = rt::now();
    drop(stayed);
    // (A long reply may come byte by byte, and another after it.)
    rt::sleep(Duration::from_hours(3)).await;
    let left = {
        let door = crate::lock(&world.door);
        assert!(!door.open, "a hub nobody needs leaves");
        door.left.expect("it left")
    };
    if any {
        let after = left.saturating_duration_since(last);
        let slack = Duration::from_millis(100);
        assert!(
            after >= hub::IDLE && (work || after < hub::IDLE + slack),
            "it left after {after:?}"
        );
    }
    next_day(&world, &mut rng).await;
}

/// Another day, and another hub: every conversation goes on from disk.
async fn next_day(world: &World, rng: &mut Rng) {
    let mut front = Front::open(world, rng).await;
    front.enter("/resume");
    front.listen(Duration::from_secs(1)).await;
    front.decide(None);
    for name in std::mem::take(&mut front.others).into_iter().take(4) {
        let before = front.session;
        front.enter(format!("/resume {name}"));
        front.listen(Duration::from_secs(1)).await;
        assert_ne!(front.session, before, "it is there again");
        assert!(!front.busy, "what is shown of it ends");
        if rng.chance(1, 4) {
            front.enter("/rewind");
            front.listen(Duration::from_secs(1)).await;
            let turns = front.turns;
            let to = (turns > 0).then(|| rng.urange(1, turns).to_string());
            front.decide(to);
        }
        let text = format!("say {}", rng.next_u64());
        front.enter(text);
        front.listen(Duration::from_secs(30)).await;
        front.quiet(1).await;
    }
}

/// The scenario for one seed.
pub fn run(seed: u64) -> Report {
    let sim = Sim::new(seed)
        .policy(Policy::Random)
        .record(false)
        .time_limit(Duration::from_hours(48));
    let server = SimTransport::new(
        Rng::derive(seed, "server"),
        ServerFaults {
            // (The longer ones are worth keeping warm before that.)
            cached: if seed.is_multiple_of(2) {
                1_000
            } else {
                20_000
            },
            ..ServerFaults::SOME
        },
        Notify::new(),
    );
    let log = server.log();
    let client = server.client(|o| o.idle_timeout(Duration::from_secs(30)));
    let mut rng = Rng::derive(seed, "files");
    let fs = SimFs::new(Rng::derive(seed, "fs"), FsFaults::default());
    for place in ["/a", "/b"] {
        fs.repo(std::path::Path::new(place), 20, &mut rng);
    }
    let world = World {
        door: Arc::default(),
        client,
        log: log.clone(),
        disk: store::testing::Memory::default(),
        fs,
    };
    if seed.is_multiple_of(5) {
        // A disk that is full now and then.
        let mut rng = Rng::derive(seed, "disk");
        world.disk.set_faults(move |op| match op {
            store::testing::Op::Append(size) if rng.chance(1, 40) => Some(rng.urange(0, size - 1)),
            _ => None,
        });
    }
    let ran = panic::catch_unwind(AssertUnwindSafe(|| sim.block_on(story(world, seed))));
    let mut failures = Vec::new();
    if let Err(p) = ran {
        failures.push(format!("panic: {}", panic_message(&*p)));
    }
    let panicked = sim.panicked();
    if !panicked.is_empty() {
        failures.push(format!("tasks panicked: {panicked:?}"));
    }
    for asked in log.exchanges().iter().filter_map(|e| e.asked.as_ref().ok()) {
        let mut said: Vec<&str> = asked.users.iter().flat_map(|u| u.split("say ")).collect();
        said.retain(|s| !s.is_empty());
        let all = said.len();
        said.sort_unstable();
        said.dedup();
        if said.len() < all {
            failures.push(format!("the model hears it twice: {:?}", asked.users));
        }
    }
    if log.exchanges().iter().any(|e| e.end.is_none()) {
        failures.push("a request goes on after the last hub left".to_owned());
    }
    if log.tools().iter().any(|t| !t.over) {
        failures.push("a tool goes on after the last hub left".to_owned());
    }
    report(seed, &sim, failures, Vec::new())
}
