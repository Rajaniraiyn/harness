//! `SimTransport`: a [`net::transport::Transport`] whose peer is a scripted
//! OpenAI-compatible chat server running as simulated tasks.
//!
//! Each exchange draws a [`Plan`] from the server's seeded stream (or takes
//! one the scenario fixed for that exchange): connect latency, time to
//! first byte, a reply streamed as SSE `chat.completion.chunk` events split
//! at arbitrary bytes (inside SSE lines, inside UTF-8 sequences), gaps and
//! stalls between pieces, or a fault — an HTTP error with a JSON body, a
//! refused connection, a reset mid-stream, a head that never comes. The
//! native deadlines (`connect`, `idle`) are enforced here on virtual time;
//! the total deadline is the core's. Backpressure and cancellation follow
//! the contract: `set_paused` stops pushing, `cancel` ends the exchange.
//!
//! The [`ServerLog`] records what each exchange asked and how it ended:
//! the ground truth the oracles compare the screen with.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use net::transport::{
    BodyControl, BoxFuture, ChunkSender, Head, Prepared, Pushed, Transport, WsTransport,
};
use net::{HeaderMap, HeaderValue, NetError, StatusCode, TimeoutPhase};

use crate::json::{self, Value};
use crate::notify::Notify;
use crate::rng::Rng;

/// How an exchange goes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Shape {
    /// A streamed reply.
    Reply,
    /// A slowly streamed reply (long gaps: room for the user to cancel).
    Slow,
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
    /// The reply text (for replies, resets and stalls).
    pub reply: String,
    /// Largest piece pushed at once.
    pub piece_max: usize,
    /// Largest gap between pieces.
    pub gap_max: Duration,
    /// SSE lines end in CRLF.
    pub crlf: bool,
    /// Comment lines (`: keep-alive`) between events.
    pub keepalive: bool,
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
    /// Method and URL.
    pub request: String,
    /// `model` of the JSON body.
    pub model: Option<String>,
    /// Content of the last `user` message.
    pub user: Option<String>,
    /// `stream` of the JSON body.
    pub stream: Option<bool>,
    /// The body did not parse as a chat request.
    pub bad_body: Option<String>,
    /// The plan it followed.
    pub plan: Plan,
    /// Final head status, if sent.
    pub status: Option<u16>,
    /// Body bytes pushed.
    pub pushed: usize,
    /// Body bytes of the planned response.
    pub planned: usize,
    /// Times the core paused it.
    pub pauses: u64,
    /// How it ended (`None`: still running).
    pub end: Option<End>,
    /// Virtual times of start and end.
    pub started: Duration,
    /// See `started`.
    pub ended: Option<Duration>,
}

#[derive(Debug, Default)]
struct LogState {
    exchanges: Vec<Exchange>,
    fixed: BTreeMap<usize, Shape>,
}

/// The servers' record, shared with the world.
#[derive(Clone, Debug)]
pub struct ServerLog {
    state: Arc<Mutex<LogState>>,
    notify: Arc<Notify>,
}

impl ServerLog {
    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of every exchange so far.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.lock().exchanges.clone()
    }

    /// Exchanges started.
    pub fn started(&self) -> usize {
        self.lock().exchanges.len()
    }

    /// Exchanges that ended.
    pub fn ended(&self) -> usize {
        self.lock()
            .exchanges
            .iter()
            .filter(|e| e.end.is_some())
            .count()
    }

    /// Exchange `i` pushed body bytes.
    pub fn streamed(&self, i: usize) -> bool {
        self.lock().exchanges.get(i).is_some_and(|e| e.pushed > 0)
    }

    /// Fix the shape of exchange `i` (instead of drawing it).
    pub fn fix(&self, i: usize, shape: Shape) {
        self.lock().fixed.insert(i, shape);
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
        configure(net::Client::builder().transport(Arc::new(self.clone())))
            .build()
            .expect("sim client")
    }

    fn plan(&self, rng: &mut Rng, fixed: Option<Shape>, index: usize) -> Plan {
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
        Plan {
            connect: rng.ms(0, u64::try_from(fl.connect_max.as_millis()).unwrap_or(0)),
            first_byte: rng.ms(0, u64::try_from(fl.first_byte_max.as_millis()).unwrap_or(0)),
            reply: reply_text(rng, index),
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
fn reply_text(rng: &mut Rng, index: usize) -> String {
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
    let mut s = nonce(rng, 'r', index);
    let n = rng.urange(1, 40);
    for _ in 0..n {
        s.push(if rng.chance(1, 14) { '\n' } else { ' ' });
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

/// The SSE body of a streamed reply (role, content pieces, stop, `[DONE]`).
pub fn sse_body(plan: &Plan, rng: &mut Rng) -> Vec<u8> {
    let nl = if plan.crlf { "\r\n" } else { "\n" };
    let mut out = String::new();
    let event = |data: &str, out: &mut String| {
        out.push_str("data: ");
        out.push_str(data);
        out.push_str(nl);
        out.push_str(nl);
    };
    let head = r#"{"id":"chatcmpl-sim","object":"chat.completion.chunk","created":1,"model":"sim","choices":[{"index":0,"#;
    event(
        &format!(r#"{head}"delta":{{"role":"assistant","content":""}},"finish_reason":null}}]}}"#),
        &mut out,
    );
    let chars: Vec<char> = plan.reply.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let n = rng.urange(1, 12).min(chars.len() - i);
        let piece: String = chars[i..i + n].iter().collect();
        i += n;
        if plan.keepalive && rng.chance(1, 6) {
            out.push_str(": keep-alive");
            out.push_str(nl);
            out.push_str(nl);
        }
        let q = json::quote(&piece, Some(rng));
        event(
            &format!(r#"{head}"delta":{{"content":{q}}},"finish_reason":null}}]}}"#),
            &mut out,
        );
    }
    event(
        &format!(r#"{head}"delta":{{}},"finish_reason":"stop"}}]}}"#),
        &mut out,
    );
    event("[DONE]", &mut out);
    out.into_bytes()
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
        let (index, plan, body) = {
            let mut st = self.log.lock();
            let index = st.exchanges.len();
            let fixed = st.fixed.get(&index).cloned();
            let mut rng = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
            let plan = self.plan(&mut rng, fixed, index);
            let body = match &plan.shape {
                Shape::Status(code) => {
                    format!(
                        r#"{{"error":{{"message":"sim: status {code}","type":"sim_error","code":{code}}}}}"#
                    )
                    .into_bytes()
                }
                Shape::Bulk(n) => {
                    let line = format!("data: {}\n\n", "x".repeat(1000));
                    line.repeat(n.div_ceil(line.len())).into_bytes()
                }
                _ => sse_body(&plan, &mut rng),
            };
            let (model, user, stream, bad_body) = read_request(req.body.as_deref());
            st.exchanges.push(Exchange {
                index,
                request: format!("{} {}", req.method, req.url),
                model,
                user,
                stream,
                bad_body,
                planned: body.len(),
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
            let mut r = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
            Rng::new(r.next_u64())
        };
        let server = Server {
            log: self.log.clone(),
            index,
            tx,
            control,
            rng,
            idle: req.timeouts.idle,
            connect_limit: req.timeouts.connect,
        };
        drop(rt::spawn(async move { server.serve(plan, body).await }));
        self.log.notify.bump();
        Ok(())
    }

    fn connect_ws(
        &self,
        _req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        Box::pin(async { Err(NetError::Unsupported("sim: no WebSocket server")) })
    }
}

fn read_request(
    body: Option<&[u8]>,
) -> (Option<String>, Option<String>, Option<bool>, Option<String>) {
    let Some(body) = body else {
        return (None, None, None, Some("no body".into()));
    };
    match json::parse(body) {
        Ok(v) => {
            let model = v.get("model").and_then(Value::as_str).map(str::to_owned);
            let stream = match v.get("stream") {
                Some(Value::Bool(b)) => Some(*b),
                _ => None,
            };
            let user = v.get("messages").and_then(Value::as_arr).and_then(|m| {
                m.iter()
                    .rev()
                    .find(|x| x.get("role").and_then(Value::as_str) == Some("user"))
                    .and_then(|x| x.get("content"))
                    .and_then(Value::content_text)
            });
            let bad = (user.is_none()).then(|| "no user message".to_owned());
            (model, user, stream, bad)
        }
        Err(e) => (None, None, None, Some(e)),
    }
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
    connect_limit: Duration,
}

impl Server {
    fn cancelled(&self) -> bool {
        self.control.cancelled.load(Ordering::Acquire)
    }

    fn end(&self, end: End) {
        let at = rt::now().since_origin();
        self.log.update(self.index, |e| {
            if e.end.is_none() {
                e.end = Some(end);
                e.ended = Some(at);
            }
        });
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

    async fn serve(mut self, plan: Plan, body: Vec<u8>) {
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
        if plan.connect > self.connect_limit {
            let n = Arc::clone(&self.log.notify);
            let control = Arc::clone(&self.control);
            if n.until(self.connect_limit, || {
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
                HeaderValue::try_from(body.len().to_string()).expect("digits"),
            );
        }
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        self.tx.respond(Head::with_status(code, headers, None));
        self.log.update(self.index, |e| e.status = Some(status));

        let cut = match plan.shape {
            Shape::Reset(per_mille) => Some(body.len() * per_mille as usize / 1000),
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
            if let Some(c) = cut
                && to >= c
            {
                to = c;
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
            if at < body.len() {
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
