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

use proto::{Ask, Change, Event, Link, Open, SessionId, Tell};
use rt::sim::{Policy, Sim};

use crate::conn::SimConn;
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
    /// It outlives the hubs.
    disk: store::testing::Memory,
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
        let prepare = move |_: Open| {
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
            clock: || rt::now().since_origin(),
        };
        let hub = hub::Hub::new(self.client.clone(), true, Some(keep), Box::new(prepare));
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
    /// The turn sums up.
    summing: Summing,
    /// Tool calls under way.
    calls: usize,
    /// Our number.
    me: u64,
    /// What we said and did not hear of since, and what we took back.
    unheard: VecDeque<String>,
    unsaid: Vec<String>,
    /// Where the conversation could go back to, when last asked.
    turns: Vec<String>,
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
            summing: Summing::No,
            calls: 0,
            me: 0,
            unheard: VecDeque::new(),
            unsaid: Vec::new(),
            turns: Vec::new(),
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
                self.turns.clear();
                (self.busy, self.summing) = (false, Summing::No);
            }
            Tell::Sessions { sessions } => {
                let own = self.session.to_string();
                assert!(sessions.iter().all(|s| s.name != own));
                self.work = sessions.iter().any(|s| s.busy);
                self.others = sessions.into_iter().map(|s| s.name).collect();
            }
            Tell::Event {
                event: Event::Cleared,
            } => {
                // (What was said after the hub cleared is yet to come.)
                self.unheard.clear();
                self.log.clear();
                (self.busy, self.summing) = (false, Summing::No);
            }
            Tell::Turns { turns } => self.turns = turns,
            Tell::Sure { to, cached, .. } => {
                assert!(cached > 0, "nothing to ask about");
                // Some change their mind.
                if cached % 2 == 0 {
                    self.link.send(&Ask::Change { to, sure: true });
                }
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
                    Event::Done { .. } | Event::Cancelled { .. } | Event::Compacted { .. } => {
                        assert!(self.busy, "a turn that never began is over");
                        let made = matches!(event, Event::Compacted { .. });
                        assert!(!made || self.summing == Summing::Turn, "nobody began that");
                        (self.busy, self.summing) = (false, Summing::No);
                    }
                    Event::Shortening => {
                        assert!(self.busy && self.calls == 0);
                        assert_eq!(self.summing, Summing::No);
                        self.summing = Summing::Step;
                    }
                    Event::Shortened { from, .. } => {
                        assert!(self.summing == Summing::Step && from > 0);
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
            Tell::Unsaid { kept, texts } => {
                assert!(texts.is_empty() || self.busy, "no turn it waits for");
                // (All of it, unless somebody cleared the session.)
                let known = self.unheard.iter().skip(kept as usize);
                let known = known.zip(&texts).filter(|(a, b)| a == b).count();
                if known > 0 {
                    assert_eq!(known, texts.len(), "in order");
                    self.unheard.drain(kept as usize..kept as usize + known);
                }
                self.unsaid.extend(texts);
            }
            _ => {}
        }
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

    /// Do things for a while; `None`: it left.
    async fn act(mut self, rng: &mut Rng) -> Option<Self> {
        if rng.chance(1, 3) {
            // One that cannot read much, which only the list tells.
            self.link.send(&Ask::Discover);
            self.listen(Duration::from_secs(1)).await;
            let name = "claude-1".to_owned();
            let to = Change::Model { name };
            self.link.send(&Ask::Change { to, sure: true });
        }
        for _ in 0..rng.urange(1, 12) {
            let n = rng.next_u64();
            match rng.below(26) {
                0..=5 => {
                    let text = format!("say {n}");
                    self.unheard.push_back(text.clone());
                    self.link.send(&Ask::Say { text });
                }
                16 => self.link.send(&Ask::Unsay),
                6 | 7 => self.link.send(&Ask::Cancel),
                8 => self.link.send(&Ask::Clear),
                9 | 10 => self.link.send(&Ask::Sessions),
                11 | 12 if !self.others.is_empty() => {
                    let session = rng.pick(&self.others).clone();
                    self.link.send(&Ask::Attach { session });
                }
                17 | 18 => self.link.send(&Ask::Compact { focus: None }),
                19 => {
                    let name =
                        (*rng.pick(&["claude-opus-5-6", "gpt-6", "claude-1", "gpt-1"])).to_owned();
                    let to = Change::Model { name };
                    self.link.send(&Ask::Change { to, sure: false });
                }
                22 | 23 => self.link.send(&Ask::Turns),
                // (There may be fewer by now.)
                24 if !self.turns.is_empty() => {
                    let to = rng.below(self.turns.len() as u64);
                    self.link.send(&Ask::Rewind { to });
                }
                25 => self.link.send(&Ask::Fork),
                13 => self.link.send(&Ask::Discover),
                14 if rng.chance(1, 2) => return None,
                15 if rng.chance(1, 2) => {
                    self.link.send(&Ask::Quit);
                    let link = &mut self.link;
                    // It says goodbye by closing, whatever it said before.
                    let _ = poll_fn(|cx| link.poll_flush(cx)).await;
                    while let Ok(Some(_)) = poll_fn(|cx| link.poll_next::<Tell>(cx)).await {}
                    return None;
                }
                _ => {}
            }
            self.listen(rng.ms(0, 3_000)).await;
        }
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
                front.link.send(&Ask::Cancel);
                front.listen(Duration::from_secs(60)).await;
                Some(front)
            })
        })
        .collect();
    let mut stayed = Vec::new();
    for front in fronts {
        stayed.extend(front.await);
    }
    for front in &mut stayed {
        // What was said during a turn that is stopped begins another.
        while front.busy {
            front.link.send(&Ask::Cancel);
            front.listen(Duration::from_secs(1)).await;
        }
        front.listen(Duration::from_secs(1)).await;
    }
    for front in &stayed {
        let mut late = Front::open(&world, &mut rng).await;
        let session = front.session;
        late.link.send(&Ask::Attach {
            session: session.to_string(),
        });
        late.listen(Duration::from_secs(1)).await;
        assert_eq!(late.session, session, "a session that is watched is there");
        assert_eq!(late.log, front.log, "all see the same");
    }
    let any = !stayed.is_empty();
    // One left behind may have work to do yet.
    let mut work = false;
    if let Some(front) = stayed.last_mut() {
        front.link.send(&Ask::Sessions);
        front.listen(Duration::from_millis(100)).await;
        work = front.work;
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
    front.link.send(&Ask::Sessions);
    front.listen(Duration::from_secs(1)).await;
    for name in std::mem::take(&mut front.others).into_iter().take(4) {
        let before = front.session;
        front.link.send(&Ask::Attach { session: name });
        front.listen(Duration::from_secs(1)).await;
        assert_ne!(front.session, before, "it is there again");
        assert!(!front.busy, "what is shown of it ends");
        if rng.chance(1, 4) {
            front.link.send(&Ask::Turns);
            front.listen(Duration::from_secs(1)).await;
            if !front.turns.is_empty() {
                let to = rng.below(front.turns.len() as u64);
                front.link.send(&Ask::Rewind { to });
            }
        }
        let text = format!("say {}", rng.next_u64());
        front.link.send(&Ask::Say { text });
        front.listen(Duration::from_secs(30)).await;
        front.link.send(&Ask::Cancel);
        front.listen(Duration::from_secs(1)).await;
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
    let world = World {
        door: Arc::default(),
        client,
        log: log.clone(),
        disk: store::testing::Memory::default(),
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
