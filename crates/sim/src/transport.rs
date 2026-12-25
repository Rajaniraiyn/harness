//! `SimTransport`: a [`net::transport::Transport`] whose peer is a scripted
//! model server running as simulated tasks: Anthropic Messages at
//! [`CLAUDE`], `OpenAI` Responses at [`GPT`], and the list of models at each.
//!
//! Each exchange draws a [`Plan`] from the server's seeded stream (its shape
//! may be fixed by the scenario for a whole turn): connect latency, time to
//! first byte, a reply (reasoning, prose, tool calls) streamed as server-sent
//! events split at arbitrary bytes, gaps and stalls between pieces, or a
//! fault: an HTTP error with a JSON body, a refused connection, a reset
//! mid-stream, a head that never comes. The native deadlines (`connect`,
//! `idle`) are enforced here on virtual time; the total deadline is the
//! core's. Backpressure and cancellation follow the contract: `set_paused`
//! stops pushing, `cancel` ends the exchange. The same server answers on
//! sockets ([`hub::testing::Sockets`]), which are refused or forget at times.
//!
//! The [`ServerLog`] records what each exchange asked and how it ended, by
//! turn: all exchanges for one user message. It is the ground truth the
//! oracles compare the screen with.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub::testing::{SOCKET, Sockets, Trouble};
use llm::testing::{self, Asked, Script};
use net::transport::{
    BodyControl, CONNECT_TIMEOUT, ChunkSender, Head, Prepared, Pushed, Transport,
};
use net::{HeaderMap, HeaderValue, NetError, StatusCode, TimeoutPhase};

use crate::notify::Notify;
use crate::rng::Rng;
use crate::tool::Call;

/// Base URL of the server speaking Anthropic Messages.
pub const CLAUDE: &str = "http://claude.test";
/// Base URL of the server speaking `OpenAI` Responses.
pub const GPT: &str = "http://gpt.test/v1";
/// Rounds of tools in one turn before the model stops asking for more.
const MAX_ROUNDS: usize = 3;

/// The draw that makes a reply a long one.
const LONG: usize = 33;

/// How an exchange goes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Shape {
    /// A streamed reply.
    Reply,
    /// A slowly streamed reply (long gaps: room for the user to cancel).
    Slow,
    /// A reply calling tools that take long (as much room).
    Tools,
    /// HTTP status with a JSON error body.
    Status(u16),
    /// The connection is refused.
    Refused,
    /// The stream breaks after this fraction (per mille) of its bytes.
    Reset(u32),
    /// The stream stops for this long in the middle.
    Stall(Duration),
    /// The head never comes.
    Hang,
    /// About this many bytes of events, pushed in large pieces at once
    /// (backpressure).
    Bulk(usize),
}

/// Everything drawn for one exchange.
#[derive(Clone, Debug)]
pub struct Plan {
    /// What happens.
    pub shape: Shape,
    /// Until the connection is up.
    pub connect: Duration,
    /// From connected to the head.
    pub first_byte: Duration,
    /// What the model says (for replies, resets and stalls).
    pub script: Script,
    /// Its tool calls again, as what they mean; only those to run.
    pub calls: Vec<Call>,
    /// `retry-after` seconds on an error.
    pub retry_after: Option<u64>,
    /// Largest piece pushed at once.
    pub piece_max: usize,
    /// Largest gap between pieces.
    pub gap_max: Duration,
    /// SSE lines end in CRLF.
    pub crlf: bool,
    /// Comment lines (`: keep-alive`) between events.
    pub keepalive: bool,
    /// Events carry a name too.
    pub named: bool,
}

/// Fault mix for drawn plans (per 1000 exchanges).
#[derive(Clone, Copy, Debug, Default)]
pub struct ServerFaults {
    /// 4xx/5xx with a JSON error.
    pub status: u64,
    /// Refused connection.
    pub refused: u64,
    /// Reset mid-stream.
    pub reset: u64,
    /// A stall in the middle.
    pub stall: u64,
    /// The longest connect latency.
    pub connect_max: Duration,
    /// The longest time to first byte.
    pub first_byte_max: Duration,
    /// The longest stall.
    pub stall_max: Duration,
    /// About how many tokens of a prompt are said to be cached: more than a
    /// few make the hub ask before it switches the model.
    pub cached: u64,
}

impl ServerFaults {
    /// A reply every time, fast.
    pub const NONE: Self = Self {
        status: 0,
        refused: 0,
        reset: 0,
        stall: 0,
        connect_max: Duration::from_millis(5),
        first_byte_max: Duration::from_millis(20),
        stall_max: Duration::ZERO,
        cached: 0,
    };
    /// The default mix.
    pub const SOME: Self = Self {
        status: 60,
        refused: 30,
        reset: 50,
        stall: 80,
        connect_max: Duration::from_millis(300),
        first_byte_max: Duration::from_millis(1500),
        stall_max: Duration::from_secs(8),
        cached: 0,
    };
}

/// How an exchange ended, from the server's side.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum End {
    /// The whole body was delivered and closed.
    Complete,
    /// The server failed it (fault or native deadline).
    Failed(String),
    /// The consumer cancelled (`BodyControl::cancel`).
    Cancelled,
    /// A push found the exchange closed (consumer gone or total deadline).
    Gone,
}

/// One exchange as the server saw it.
#[derive(Clone, Debug)]
pub struct Exchange {
    /// 0-based start order.
    pub index: usize,
    /// The turn it belongs to: changes with the last user message.
    pub turn: usize,
    /// Method and URL.
    pub request: String,
    /// What was asked, or why it is no request.
    pub asked: Result<Asked, String>,
    /// The body of the response, as planned.
    pub body: Arc<[u8]>,
    /// What the client itself said last, in the user's place, if it did.
    pub note: Option<String>,
    /// It failed and the client will ask again, or the reply calls tools or
    /// was too long.
    /// Set at the end.
    pub goes_on: bool,
    /// The plan it followed.
    pub plan: Plan,
    /// Final head status, if sent.
    pub status: Option<u16>,
    /// Body bytes pushed.
    pub pushed: usize,
    /// Times the core paused it.
    pub pauses: u64,
    /// How it ended (`None`: still running).
    pub end: Option<End>,
    /// Virtual times of start and end.
    pub started: Duration,
    /// See `started`.
    pub ended: Option<Duration>,
}

impl Exchange {
    /// The client has the whole reply.
    pub fn delivered(&self) -> bool {
        self.status == Some(200) && self.pushed == self.body.len()
    }

    /// It failed in a way that may pass.
    pub fn transient(&self) -> bool {
        match (&self.end, self.status) {
            (Some(End::Failed(_)), None | Some(200)) => true,
            (Some(_), Some(code)) => code == 429 || code >= 500,
            _ => false,
        }
    }

    /// The reply, or what there is of it, has words in it, by the client's
    /// own reading of the bytes.
    pub fn said(&self) -> bool {
        if self.status != Some(200) {
            return false;
        }
        let provider = provider(self.request.contains(CLAUDE));
        let mut stream = provider.stream();
        let _ = stream.push(&self.body[..self.pushed], &mut |_| {});
        !stream.into_reply().text().trim().is_empty()
    }
}

/// The provider at one of the two servers.
pub fn provider(claude: bool) -> llm::Provider {
    if claude {
        llm::Provider::new(&llm::Anthropic, CLAUDE, "sim-key")
    } else {
        let mut gpt = llm::Provider::new(&llm::OpenAi, GPT, "sim-key");
        gpt.sockets = true;
        gpt
    }
}

/// One run of a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRun {
    /// Its call's own word.
    pub id: String,
    /// The turn it ran in.
    pub turn: usize,
    /// It is over: done, or stopped.
    pub over: bool,
}

#[derive(Debug, Default)]
struct LogState {
    exchanges: Vec<Exchange>,
    tools: Vec<ToolRun>,
    /// Shapes of all exchanges of a turn.
    fixed: BTreeMap<usize, Shape>,
}

impl LogState {
    /// How many whole replies right before exchange `i`, in its turn, were
    /// cut at the output limit.
    fn lengths(&self, i: usize) -> usize {
        let turn = self.exchanges[i].turn;
        let before = self.exchanges[..i].iter().rev();
        let before = before.take_while(|e| e.turn == turn);
        let whole = before.filter(|e| e.delivered());
        whole.take_while(|e| e.plan.script.cut).count()
    }
}

/// The servers' record, shared with the world.
#[derive(Clone, Debug)]
pub struct ServerLog {
    state: Arc<Mutex<LogState>>,
    notify: Arc<Notify>,
}

impl ServerLog {
    fn lock(&self) -> MutexGuard<'_, LogState> {
        crate::lock(&self.state)
    }

    /// A copy of every exchange so far.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.lock().exchanges.clone()
    }

    /// Every tool run so far.
    pub fn tools(&self) -> Vec<ToolRun> {
        self.lock().tools.clone()
    }

    /// The first `turns` turns ran to their end by themselves.
    pub fn over(&self, turns: usize) -> bool {
        let st = self.lock();
        let last = st.exchanges.last();
        turns == 0
            || last.is_some_and(|e| {
                e.turn >= turns || e.turn + 1 == turns && e.end.is_some() && !e.goes_on
            })
    }

    /// Nothing is being sent.
    pub fn idle(&self) -> bool {
        self.lock().exchanges.iter().all(|e| e.end.is_some())
    }

    /// Turn `t` was answered something, an error included.
    pub fn streamed(&self, t: usize) -> bool {
        let st = self.lock();
        let mut of = st.exchanges.iter().filter(|e| e.turn == t);
        of.any(|e| e.pushed > 0 || e.end.is_some())
    }

    /// A tool ran in turn `t`, or the turn is over.
    pub fn ran_tool(&self, t: usize) -> bool {
        self.lock().tools.iter().any(|r| r.turn == t) || self.over(t + 1)
    }

    /// Fix the shape of all exchanges of turn `t` (instead of drawing it).
    pub fn fix(&self, t: usize, shape: Shape) {
        self.lock().fixed.insert(t, shape);
    }

    pub(crate) fn tool_started(&self, id: &str) {
        let mut st = self.lock();
        let turn = st.exchanges.last().map_or(0, |e| e.turn);
        st.tools.push(ToolRun {
            id: id.to_owned(),
            turn,
            over: false,
        });
        drop(st);
        self.notify.bump();
    }

    pub(crate) fn tool_stopped(&self, id: &str) {
        for run in self.lock().tools.iter_mut().filter(|r| r.id == id) {
            run.over = true;
        }
        self.notify.bump();
    }

    fn update(&self, i: usize, f: impl FnOnce(&mut Exchange)) {
        if let Some(e) = self.lock().exchanges.get_mut(i) {
            f(e);
        }
        self.notify.bump();
    }
}

/// The transport.
#[derive(Clone, Debug)]
pub struct SimTransport {
    log: ServerLog,
    rng: Arc<Mutex<Rng>>,
    faults: ServerFaults,
}

impl SimTransport {
    /// A server with `faults`, drawing from `rng`.
    pub fn new(rng: Rng, faults: ServerFaults, notify: Arc<Notify>) -> Self {
        Self {
            log: ServerLog {
                state: Arc::new(Mutex::new(LogState::default())),
                notify,
            },
            rng: Arc::new(Mutex::new(rng)),
            faults,
        }
    }

    /// The record.
    pub fn log(&self) -> ServerLog {
        self.log.clone()
    }

    /// A `net::Client` on this transport.
    ///
    /// # Panics
    /// If the client cannot be built (it always can).
    pub fn client(
        &self,
        configure: impl FnOnce(net::ClientOptions) -> net::ClientOptions,
    ) -> net::Client {
        let rng = Mutex::new(crate::lock(&self.rng).clone());
        // Somebody on the way knows nothing of sockets.
        let never = crate::lock(&rng).chance(1, 4);
        let troubles = move |message: Option<&str>| {
            let mut rng = crate::lock(&rng);
            match message {
                None => (never || rng.chance(1, 20)).then_some(Trouble::Refused),
                Some(m) if !m.contains("previous_response_id") => None,
                Some(_) => match rng.below(20) {
                    0 => Some(Trouble::Forgets),
                    1 => Some(Trouble::TooOld),
                    _ => None,
                },
            }
        };
        let server = Sockets::new(Arc::new(self.clone()), Box::new(troubles));
        configure(net::Client::builder().transport(Arc::new(server)))
            .build()
            .expect("sim client")
    }

    /// Draw the next exchange, after `rounds` rounds of tools in its turn.
    fn plan(&self, rng: &mut Rng, fixed: Option<Shape>, index: usize, rounds: usize) -> Plan {
        let fl = self.faults;
        let shape = fixed.unwrap_or_else(|| {
            let roll = rng.below(1000);
            let to_status = fl.status;
            let to_refused = to_status + fl.refused;
            let to_reset = to_refused + fl.reset;
            let to_stall = to_reset + fl.stall;
            if roll < to_status {
                Shape::Status(*rng.pick(&[400, 401, 404, 429, 500, 502, 503]))
            } else if roll < to_refused {
                Shape::Refused
            } else if roll < to_reset {
                Shape::Reset(rng.range(0, 999) as u32)
            } else if roll < to_stall {
                Shape::Stall(rng.ms(0, u64::try_from(fl.stall_max.as_millis()).unwrap_or(0)))
            } else {
                Shape::Reply
            }
        });
        let slow = shape == Shape::Slow;
        let bulk = matches!(shape, Shape::Bulk(_));
        let long = shape == Shape::Tools;
        let count = if long {
            rng.urange(1, 3)
        } else if rounds < MAX_ROUNDS && !slow && rng.chance(1, 3) {
            rng.urange(1, 4)
        } else {
            0
        };
        let calls: Vec<Call> = (0..count).map(|_| Call::draw(rng, long)).collect();
        let script = Script {
            thinking: if rng.chance(1, 3) {
                let text = reply_text(rng, 't', index);
                pieces(rng, &text)
            } else {
                Vec::new()
            },
            text: if calls.is_empty() || rng.chance(1, 2) {
                let text = reply_text(rng, 'r', index);
                pieces(rng, &text)
            } else {
                Vec::new()
            },
            calls: calls.iter().map(Call::wire).collect(),
            cut: rng.chance(1, 20),
            cached: match fl.cached {
                0 => 0,
                n => n + index as u64,
            },
        };
        // Cut off, a reply's calls are void: their inputs may lack an end.
        let calls = if script.cut { Vec::new() } else { calls };
        Plan {
            script,
            calls,
            retry_after: rng.chance(1, 4).then(|| rng.range(0, 3)),
            named: rng.chance(1, 2),
            connect: rng.ms(0, u64::try_from(fl.connect_max.as_millis()).unwrap_or(0)),
            first_byte: rng.ms(0, u64::try_from(fl.first_byte_max.as_millis()).unwrap_or(0)),
            piece_max: if bulk {
                64 * 1024
            } else if rng.chance(1, 3) {
                rng.urange(1, 8)
            } else {
                rng.urange(8, 400)
            },
            gap_max: if slow {
                rng.ms(200, 600)
            } else if bulk {
                Duration::ZERO
            } else {
                rng.ms(0, 120)
            },
            crlf: rng.chance(1, 5),
            keepalive: rng.chance(1, 4),
            shape,
        }
    }
}

/// A reply: a unique nonce word first, then words with non-ASCII, JSON
/// escapes and sometimes line breaks.
fn reply_text(rng: &mut Rng, prefix: char, index: usize) -> String {
    const WORDS: &[&str] = &[
        "the",
        "stream",
        "of",
        "tokens",
        "arrives",
        "in",
        "pieces",
        "café",
        "naïve",
        "日本語",
        "über",
        "\"quoted\"",
        "back\\slash",
        "a/b",
        "ok",
        "😀",
        "x",
        "harness",
        "terminal",
        "résumé",
        "Ω",
        "🦀rust",
    ];
    let mut s = nonce(rng, prefix, index);
    // Now and then a long one, in paragraphs taller than a small screen.
    let (words, line) = match rng.urange(1, 40) {
        LONG => (700, 90),
        n => (n, 14),
    };
    for _ in 0..words {
        s.push(if rng.chance(1, line) { '\n' } else { ' ' });
        s.push_str(rng.pick(WORDS));
    }
    s
}

/// A word no other text contains: `prefix`, two digits of `index`, letters.
pub fn nonce(rng: &mut Rng, prefix: char, index: usize) -> String {
    let mut s = format!("{prefix}{:02}", index % 100);
    for _ in 0..4 {
        s.push((b'a' + rng.below(26) as u8) as char);
    }
    s.push('q');
    s
}

/// `text` in the pieces a model says it in.
fn pieces(rng: &mut Rng, text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut rest = &chars[..];
    while !rest.is_empty() {
        let (piece, more) = rest.split_at(rng.urange(1, 12).min(rest.len()));
        out.push(piece.iter().collect());
        rest = more;
    }
    out
}

/// `s` as a JSON string, some characters needlessly escaped.
fn quote(rng: &mut Rng, s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if c.is_control() || matches!(c, '"' | '\\') || rng.chance(1, 12) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// The event stream of a reply.
fn sse_body(plan: &Plan, claude: bool, rng: &mut Rng) -> Vec<u8> {
    let nl = if plan.crlf { "\r\n" } else { "\n" };
    let protocol = if claude { "anthropic" } else { "openai" };
    let events = testing::events(protocol, &plan.script, &mut |s| quote(rng, s));
    let mut out = String::new();
    for event in &events {
        if plan.keepalive && rng.chance(1, 6) {
            out.extend([": keep-alive", nl, nl]);
        }
        if plan.named {
            out.extend(["event: message", nl]);
        }
        out.extend(["data: ", event, nl, nl]);
    }
    out.into_bytes()
}

/// The models a server offers.
fn models(claude: bool) -> String {
    let family = if claude { "claude" } else { "gpt" };
    // One of them cannot read much.
    let list = (0..4).map(|n| {
        let window = if n == 1 { 15_000 } else { 0 };
        format!(r#"{{"id":"{family}-{n}","max_input_tokens":{window},"context_length":{window}}}"#)
    });
    let list: Vec<String> = list.collect();
    format!(r#"{{"data":[{}],"has_more":false}}"#, list.join(","))
}

/// Flow control and cancellation flags the core drives.
#[derive(Debug)]
struct Control {
    paused: AtomicBool,
    cancelled: AtomicBool,
    log: ServerLog,
    index: usize,
}

impl BodyControl for Control {
    fn set_paused(&self, paused: bool) {
        let was = self.paused.swap(paused, Ordering::AcqRel);
        if paused && !was {
            self.log.update(self.index, |e| e.pauses += 1);
        } else {
            self.log.notify.bump();
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.log.notify.bump();
    }
}

impl Transport for SimTransport {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        if !rt::sim::is_active() {
            return Err(NetError::Unsupported("sim transport outside a simulation"));
        }
        let url = req.url.as_str();
        let claude = url.starts_with(CLAUDE);
        if url.contains("/models") {
            self.list(claude, tx);
            return Ok(());
        }
        let socket = req.headers.contains_key(SOCKET);
        let mut asked = read_request(req.body.as_deref());
        let mut note = None;
        if let Ok(asked) = &mut asked {
            note = asked.users.last().filter(|u| agent::is_note(u)).cloned();
            asked.users.retain(|u| !agent::is_note(u));
        }
        if let Ok(asked) = asked.as_ref()
            && asked.warm
        {
            self.warm(claude, asked, tx);
            return Ok(());
        }
        let (index, plan, body) = {
            let mut st = self.log.lock();
            let index = st.exchanges.len();
            let user = |a: &Result<Asked, String>| a.as_ref().ok()?.users.last().cloned();
            let turn = st.exchanges.last().map_or(0, |last| {
                last.turn + usize::from(user(&last.asked) != user(&asked))
            });
            let of = st.exchanges.iter().filter(|e| e.turn == turn);
            let rounds = of.filter(|e| e.delivered()).count();
            let fixed = st.fixed.get(&turn).cloned();
            let mut rng = crate::lock(&self.rng);
            let mut plan = self.plan(&mut rng, fixed, index, rounds);
            if socket {
                // It is connected, and only whole messages count.
                plan.connect = plan.connect.saturating_sub(CONNECT_TIMEOUT);
                plan.keepalive = false;
            }
            let body = match &plan.shape {
                Shape::Status(code) => {
                    let error = format!(
                        r#"{{"error":{{"message":"sim: status {code}","type":"sim_error"}}}}"#
                    );
                    error.into_bytes()
                }
                Shape::Bulk(n) => {
                    let line = format!("data: {}\n\n", "x".repeat(1000));
                    line.repeat(n.div_ceil(line.len())).into_bytes()
                }
                _ => sse_body(&plan, claude, &mut rng),
            };
            let body: Arc<[u8]> = body.into();
            st.exchanges.push(Exchange {
                index,
                turn,
                request: format!("{} {}", req.method, req.url),
                asked,
                body: Arc::clone(&body),
                note,
                goes_on: false,
                plan: plan.clone(),
                status: None,
                pushed: 0,
                pauses: 0,
                end: None,
                started: rt::now().since_origin(),
                ended: None,
            });
            (index, plan, body)
        };
        let control = Arc::new(Control {
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            log: self.log.clone(),
            index,
        });
        tx.set_control(Arc::clone(&control) as Arc<dyn BodyControl>);
        let rng = {
            let mut r = crate::lock(&self.rng);
            Rng::new(r.next_u64())
        };
        let server = Server {
            log: self.log.clone(),
            index,
            tx,
            control,
            rng,
            // (Who listens at the socket would give up in the same instant.)
            idle: match req.idle {
                Some(idle) if socket => idle.checked_sub(Duration::from_millis(1)),
                idle => idle,
            },
            socket,
        };
        drop(rt::spawn(async move { server.serve(plan, body).await }));
        self.log.notify.bump();
        Ok(())
    }
}

impl SimTransport {
    /// Say that a prompt is still in the cache, sometimes that it is not.
    fn warm(&self, claude: bool, asked: &Asked, tx: ChunkSender) {
        assert!(!asked.stream, "there is nothing to stream");
        {
            let st = self.log.lock();
            // (Another session may have asked since.)
            let known = |e: &Exchange| {
                e.asked.as_ref().is_ok_and(|a| {
                    (&a.model, &a.effort, &a.users) == (&asked.model, &asked.effort, &asked.users)
                })
            };
            assert!(st.exchanges.iter().any(known), "it is no prompt of before");
        }
        let (delay, ok) = {
            let mut rng = crate::lock(&self.rng);
            (rng.ms(0, 3_000), !rng.chance(self.faults.status, 1000))
        };
        let (status, body) = if ok {
            let protocol = if claude { "anthropic" } else { "openai" };
            (StatusCode::OK, testing::warmed(protocol, 20_000))
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "busy".to_owned())
        };
        drop(rt::spawn(async move {
            rt::sleep(delay).await;
            tx.respond(Head::with_status(status, HeaderMap::new(), None));
            tx.push(body.as_bytes());
            tx.close();
        }));
    }

    /// Answer with the models on offer, sometimes with an error.
    fn list(&self, claude: bool, tx: ChunkSender) {
        let (delay, ok) = {
            let mut rng = crate::lock(&self.rng);
            (rng.ms(0, 300), !rng.chance(self.faults.status, 1000))
        };
        let (status, body) = if ok {
            (StatusCode::OK, models(claude))
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "busy".to_owned())
        };
        drop(rt::spawn(async move {
            rt::sleep(delay).await;
            tx.respond(Head::with_status(status, HeaderMap::new(), None));
            tx.push(body.as_bytes());
            tx.close();
        }));
    }
}

fn read_request(body: Option<&[u8]>) -> Result<Asked, String> {
    let body = std::str::from_utf8(body.ok_or("no body")?).map_err(|e| e.to_string())?;
    let asked = testing::asked(body).map_err(|e| e.to_string())?;
    if asked.users.is_empty() {
        return Err("no user message".to_owned());
    }
    Ok(asked)
}

/// Why a wait ended early.
enum Stop {
    Cancelled,
    Idle,
}

struct Server {
    log: ServerLog,
    index: usize,
    tx: ChunkSender,
    control: Arc<Control>,
    rng: Rng,
    idle: Option<Duration>,
    /// It sends whole events.
    socket: bool,
}

impl Server {
    fn cancelled(&self) -> bool {
        self.control.cancelled.load(Ordering::Acquire)
    }

    fn end(&self, end: End) {
        let at = rt::now().since_origin();
        let mut st = self.log.lock();
        // Failures right before this one in its turn.
        let before = st.exchanges[..self.index].iter().rev();
        let turn = st.exchanges[self.index].turn;
        let retries = before
            .take_while(|e| e.turn == turn && !e.delivered())
            .count();
        let lengths = st.lengths(self.index);
        let e = &mut st.exchanges[self.index];
        if e.end.is_none() {
            e.end = Some(end);
            e.ended = Some(at);
            e.goes_on = if e.delivered() {
                !e.plan.calls.is_empty()
                    || e.plan.script.cut && lengths < agent::MAX_LENGTHS as usize
            } else {
                e.transient() && retries < agent::MAX_RETRIES as usize
            };
        }
        drop(st);
        self.log.notify.bump();
    }

    /// Sleep `d` of server time without progress: stops at a cancel, or at
    /// the idle deadline if `d` exceeds it.
    async fn quiet(&self, d: Duration) -> Result<(), Stop> {
        let limit = match self.idle {
            Some(idle) if d > idle => idle,
            _ => d,
        };
        let n = Arc::clone(&self.log.notify);
        let control = Arc::clone(&self.control);
        if n.until(limit, || control.cancelled.load(Ordering::Acquire))
            .await
        {
            return Err(Stop::Cancelled);
        }
        if limit < d { Err(Stop::Idle) } else { Ok(()) }
    }

    /// Wait while the core holds the transfer paused.
    async fn unpaused(&self) -> Result<(), Stop> {
        let n = Arc::clone(&self.log.notify);
        let control = Arc::clone(&self.control);
        n.until(Duration::from_hours(24), || {
            !control.paused.load(Ordering::Acquire) || control.cancelled.load(Ordering::Acquire)
        })
        .await;
        if self.cancelled() {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    }

    fn stopped(&self, stop: &Stop) {
        match stop {
            Stop::Cancelled => self.end(End::Cancelled),
            Stop::Idle => {
                self.tx.fail(NetError::timeout(TimeoutPhase::Idle));
                self.end(End::Failed("idle timeout".into()));
            }
        }
    }

    async fn serve(mut self, plan: Plan, body: Arc<[u8]>) {
        if let Err(stop) = self.run(&plan, &body).await {
            self.stopped(&stop);
        }
        // Whatever happened, the sender goes now (a dropped sender without
        // a terminal call would fail the body; every path made one).
        let _ = &mut self.rng;
    }

    #[expect(clippy::too_many_lines, reason = "one exchange, phase by phase")]
    async fn run(&mut self, plan: &Plan, body: &[u8]) -> Result<(), Stop> {
        // Connect phase.
        if plan.connect > CONNECT_TIMEOUT {
            let n = Arc::clone(&self.log.notify);
            let control = Arc::clone(&self.control);
            if n.until(CONNECT_TIMEOUT, || {
                control.cancelled.load(Ordering::Acquire)
            })
            .await
            {
                return Err(Stop::Cancelled);
            }
            self.tx.fail(NetError::timeout(TimeoutPhase::Connect));
            self.end(End::Failed("connect timeout".into()));
            return Ok(());
        }
        let n = Arc::clone(&self.log.notify);
        let control = Arc::clone(&self.control);
        if n.until(plan.connect, || control.cancelled.load(Ordering::Acquire))
            .await
        {
            return Err(Stop::Cancelled);
        }
        if plan.shape == Shape::Refused {
            self.tx
                .fail(NetError::Connect("sim: connection refused".into()));
            self.end(End::Failed("refused".into()));
            return Ok(());
        }
        if plan.shape == Shape::Hang {
            self.quiet(Duration::from_hours(365 * 24)).await?;
            return Ok(());
        }
        self.quiet(plan.first_byte).await?;
        let (status, ctype) = match plan.shape {
            Shape::Status(code) => (code, "application/json"),
            _ => (200, "text/event-stream"),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            net::HeaderName::from_static("content-type"),
            HeaderValue::from_static(ctype),
        );
        if self.rng.chance(1, 3) {
            headers.insert(
                net::HeaderName::from_static("content-length"),
                HeaderValue::try_from(body.len().to_string().as_str()).expect("digits"),
            );
        }
        if status != 200
            && let Some(s) = plan.retry_after
        {
            headers.insert(
                net::HeaderName::from_static("retry-after"),
                HeaderValue::try_from(s.to_string().as_str()).expect("digits"),
            );
        }
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        self.tx.respond(Head::with_status(code, headers, None));
        self.log.update(self.index, |e| e.status = Some(status));

        let cut = match plan.shape {
            Shape::Reset(per_mille) => {
                Some(body.len().saturating_sub(4) * per_mille as usize / 1000)
            }
            _ => None,
        };
        let stall_at = match plan.shape {
            Shape::Stall(d) => Some((self.rng.urange(0, body.len()), d)),
            _ => None,
        };
        let mut stalled = false;
        let mut at = 0;
        while at < body.len() {
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            if self.control.paused.load(Ordering::Acquire) {
                self.unpaused().await?;
            }
            let max = plan.piece_max.max(1);
            let mut to = (at + self.rng.urange(1, max)).min(body.len());
            if self.socket {
                // (And perhaps a byte of the next.)
                let mut ends = body[to..].windows(2);
                let end = ends.position(|w| w == b"\n\n" || w == b"\n\r");
                to = end.map_or(body.len(), |n| (to + n + 3).min(body.len()));
            }
            if let Some(c) = cut
                && to >= c
            {
                to = c;
            }
            // Whether the last line ending is needed is the reader's choice:
            // it goes in one piece.
            if to + 1 == body.len() {
                to += 1;
            }
            if to > at {
                if self.tx.push(&body[at..to]) == Pushed::Closed {
                    self.end(if self.cancelled() {
                        End::Cancelled
                    } else {
                        End::Gone
                    });
                    return Ok(());
                }
                let pushed = to;
                self.log.update(self.index, |e| e.pushed = pushed);
                at = to;
            }
            if cut == Some(at) {
                self.tx.fail(NetError::io("sim: connection reset by peer"));
                self.end(End::Failed("reset".into()));
                return Ok(());
            }
            if let Some((s, d)) = stall_at
                && !stalled
                && at >= s
            {
                stalled = true;
                self.quiet(d).await?;
            }
            if at < body.len() && !(self.socket && stalled) {
                let gmax = u64::try_from(plan.gap_max.as_millis()).unwrap_or(0);
                let gap = if self.rng.chance(1, 4) {
                    Duration::ZERO
                } else {
                    self.rng.ms(0, gmax)
                };
                if !gap.is_zero() {
                    self.quiet(gap).await?;
                }
            }
        }
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        self.tx.close();
        self.end(End::Complete);
        Ok(())
    }
}
