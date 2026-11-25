//! Serializes per-request completions without holding a lock across WinHTTP or a wake.

use std::{
    collections::VecDeque,
    ffi::c_void,
    future::poll_fn,
    pin::Pin,
    ptr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use atomic_waker::AtomicWaker;
use futures_core::Stream as _;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::{
    Framing, Lane, Session, add_headers,
    dial::Permit,
    ffi::{self, Gate, Handle, lock},
    head, websocket,
};
use crate::{
    Body, Bytes, Code, Error, Headers, Kind, Method, Request, Response, Url, Version,
    exchange::{self, BodySender, Pushed, Sender},
    transport::{self, Connection, Replay},
    ws,
};

const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_DATA_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER
    | wh::WINHTTP_CALLBACK_STATUS_RESPONSE_RECEIVED;
const PROTOCOL: Error = Error::new(Kind::Protocol, "WinHTTP body framing");
/// Resends of a request whose HTTP/1 connection came from the pool and was lost. Each resend
/// may meet another stale pooled connection (a server closing all its idle ones at once).
const MAX_H1_RESENDS: u8 = 50;
/// Resends on a multiplexed (HTTP/2, HTTP/3) connection: it is shared and mostly live, so a
/// resend meets the same connection, not another stale one; one covers a connection that the
/// server closed between requests.
const MAX_MULTIPLEXED_RESENDS: u8 = 1;
const WRITE_SIZE: usize = 128 * 1024;
const READ_MIN: usize = 16 * 1024;
/// What WinHTTP releases per `WinHttpQueryDataAvailable` (its receive buffer): a read of
/// more than that waits to fill its buffer unless `WinHttpReadDataEx` completes it early.
const QUERY_RELEASE: usize = 8 * 1024;
const READ_MAX: usize = 512 * 1024;

pub(super) async fn send(
    session: Arc<Session>,
    request: Request,
    dial: Permit,
) -> Result<Response, Error> {
    let transfer = Arc::new(Transfer::default());
    let control = Arc::clone(&transfer);
    let (sender, pending) = exchange::channel(request.method, move |event| match event {
        exchange::Event::Cancel => control.cancel(),
        exchange::Event::Resume => control.post(Event::Resume),
    });
    let mut upload = transfer.start(session, request, dial, Output::Head(sender));
    let mut pending = pending;
    // The caller's task polls the request stream, never an OS callback: the head arrives only
    // after the upload ended (or failed), which ends this loop too.
    poll_fn(|cx| {
        if let Some(upload) = &mut upload {
            upload.pump(cx, &transfer);
        }
        Pin::new(&mut pending).poll(cx)
    })
    .await
}

pub(super) async fn upgrade(
    session: Arc<Session>,
    request: Request,
) -> Result<ws::WebSocket, Error> {
    let transfer = Arc::new(Transfer::default());
    let guard = Abort(&transfer);
    let reply = Arc::new(Reply::default());
    // An upgrade request is a bodyless GET: there is no upload to pump.
    let _ = transfer.start(
        session,
        request,
        Permit::default(),
        Output::Upgrade(Arc::clone(&reply)),
    );
    let result = reply.wait().await;
    drop(guard);
    result
}

struct Abort<'a>(&'a Transfer);

impl Drop for Abort<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// One result, with registration before the completion check.
pub(super) struct Reply<T> {
    result: Mutex<Option<T>>,
    wake: AtomicWaker,
}

impl<T> std::fmt::Debug for Reply<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reply").finish_non_exhaustive()
    }
}

impl<T> Default for Reply<T> {
    fn default() -> Self {
        Self {
            result: Mutex::default(),
            wake: AtomicWaker::new(),
        }
    }
}

impl<T> Reply<T> {
    pub(super) fn finish(&self, value: T) {
        *lock(&self.result) = Some(value);
        self.wake.wake();
    }

    pub(super) async fn wait(&self) -> T {
        poll_fn(|cx| {
            self.wake.register(cx.waker());
            lock(&self.result).take().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

enum Output {
    Head(Sender),
    Body(BodySender),
    Upgrade(Arc<Reply<Result<ws::WebSocket, Error>>>),
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Sending,
    Upload,
    Writing,
    ChunkEnd,
    AwaitingHead,
    Query,
    Read,
    Paused,
    Done,
}

#[derive(Clone, Copy)]
enum Signal {
    Connected,
    Sending,
    Response,
    Sent,
    Written(u32),
    Headers,
    Available(usize),
    Read(usize),
    Failed(Error),
}

#[derive(Clone, Copy)]
enum Event {
    Start,
    Resume,
    Upload,
    Callback(u8, Signal),
}

#[derive(Default)]
struct Mailbox {
    current: Option<Driver>,
    queued: VecDeque<Event>,
}

#[derive(Default)]
struct Transfer {
    mailbox: Mutex<Mailbox>,
    active: Mutex<Weak<Attempt>>,
    cancelled: AtomicBool,
}

impl Transfer {
    /// Starts the transfer. A streaming request body comes back as the [`Upload`] its caller
    /// polls: the transfer takes chunks from it, nothing here or in a callback polls the stream.
    fn start(
        self: &Arc<Self>,
        session: Arc<Session>,
        mut request: Request,
        dial: Permit,
        output: Output,
    ) -> Option<Upload> {
        if matches!(output, Output::Upgrade(_)) {
            request.body = Body::empty();
        }
        let len = request.body.len();
        let full = if request.body.is_replayable()
            && len.is_some_and(|len| u32::try_from(len).is_ok())
        {
            match Pin::new(&mut request.body).poll_next(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(Some(Ok(bytes))) => Some(bytes),
                _ => Some(Bytes::new()),
            }
        } else {
            None
        };
        let feed = Arc::new(Feed::default());
        let upload = full.is_none().then(|| Upload {
            body: request.body,
            left: len,
            feed: Arc::clone(&feed),
            done: false,
        });
        lock(&self.mailbox).current = Some(Driver {
            session,
            output,
            method: request.method,
            url: request.url,
            headers: request.headers,
            declared: len,
            full,
            feed,
            dial,
            attempt: None,
            resends: 0,
            phase: Phase::Sending,
            connection: Connection::Reused,
            read_size: READ_MIN,
            owed: None,
            length_frames: false,
            tail: None,
        });
        self.post(Event::Start);
        upload
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let attempt = lock(&self.active).upgrade();
        if let Some(attempt) = attempt {
            attempt.gate.close();
        }
    }

    fn post(self: &Arc<Self>, event: Event) {
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let mut mailbox = lock(&self.mailbox);
        mailbox.queued.push_back(event);
        let Some(mut driver) = mailbox.current.take() else {
            return;
        };
        loop {
            let Some(event) = mailbox.queued.pop_front() else {
                mailbox.current = Some(driver);
                return;
            };
            drop(mailbox);
            if self.cancelled.load(Ordering::Acquire) {
                return;
            }
            driver.dispatch(self, event);
            mailbox = lock(&self.mailbox);
        }
    }
}

/// The one chunk of request body the transfer may be holding, and who waits for what.
#[derive(Default)]
struct Feed {
    slot: Mutex<Slot>,
    /// The caller's task: woken when the transfer needs a chunk.
    wake: AtomicWaker,
}

#[derive(Default)]
enum Slot {
    /// Nothing handed over, nothing asked for.
    #[default]
    Empty,
    /// The transfer is waiting for a chunk: the caller's next one posts [`Event::Upload`].
    Wanted,
    Chunk(Bytes),
    End,
    Failed(Error),
}

/// The caller's half of a streaming upload: it polls the stream in the caller's task and hands
/// chunks over one at a time. The transfer only consumes what is already in the slot.
struct Upload {
    body: Body,
    /// The declared length still to come; `None` is chunked.
    left: Option<u64>,
    feed: Arc<Feed>,
    done: bool,
}

impl Upload {
    fn pump(&mut self, cx: &mut Context<'_>, transfer: &Arc<Transfer>) {
        self.feed.wake.register(cx.waker());
        while !self.done && matches!(*lock(&self.feed.slot), Slot::Empty | Slot::Wanted) {
            let Poll::Ready(item) = Pin::new(&mut self.body).poll_next(cx) else {
                return;
            };
            let slot = match item {
                Some(Ok(chunk)) => match &mut self.left {
                    Some(left) => match left.checked_sub(chunk.len() as u64) {
                        Some(rest) => {
                            *left = rest;
                            Slot::Chunk(chunk)
                        }
                        None => Slot::Failed(PROTOCOL),
                    },
                    None => Slot::Chunk(chunk),
                },
                Some(Err(error)) => Slot::Failed(error),
                None if self.left.is_some_and(|left| left != 0) => Slot::Failed(PROTOCOL),
                None => Slot::End,
            };
            self.done = !matches!(slot, Slot::Chunk(_));
            let waiting = matches!(
                std::mem::replace(&mut *lock(&self.feed.slot), slot),
                Slot::Wanted
            );
            if waiting {
                transfer.post(Event::Upload);
            }
        }
    }
}

#[derive(Default)]
struct Buffers {
    writing: Bytes,
    reading: Vec<u8>,
}

/// Storage loaned to WinHTTP lives until the matching callback or `HANDLE_CLOSING`.
struct Attempt {
    gate: Gate,
    connect: Arc<Handle>,
    _session: Arc<Session>,
    transfer: Weak<Transfer>,
    id: u8,
    full: Bytes,
    buffers: Mutex<Buffers>,
}

struct Driver {
    session: Arc<Session>,
    output: Output,
    method: Method,
    url: Url,
    headers: Headers,
    /// The request body's declared length; `None` is chunked.
    declared: Option<u64>,
    /// An in-memory body, sent with the request itself (and again on a resend).
    full: Option<Bytes>,
    feed: Arc<Feed>,
    dial: Permit,
    attempt: Option<Arc<Attempt>>,
    resends: u8,
    phase: Phase,
    connection: Connection,
    read_size: usize,
    owed: Option<u64>,
    /// HTTP/1.x: WinHTTP itself frames the body by its length, so the last declared byte is
    /// its end. On HTTP/2 and HTTP/3 the stream's end is read too, so a body longer than
    /// declared fails (`REQUIRE_STREAM_END`).
    length_frames: bool,
    /// The last of the declared bytes on HTTP/2 and HTTP/3, kept until the stream's end has
    /// been read too and then delivered right before it: the consumer's one wake finds both.
    tail: Option<Bytes>,
}

/// Whether a request that failed goes out again: the shared rule ([`transport::resend`]), when
/// WinHTTP reports the connection lost. On HTTP/1 each resend may meet another stale pooled
/// connection, so the rule applies again up to [`MAX_H1_RESENDS`] times; a fresh connection
/// ends it. On a multiplexed connection the `budget` is one ([`MAX_MULTIPLEXED_RESENDS`]), as a
/// stream that failed there may have been processed. A status line cut short counts as no
/// response byte here (see [`transport::resend`]).
fn can_resend(connection: Connection, body: Replay, code: Code, resends: u8, budget: u8) -> bool {
    transport::resend(connection, body)
        && resends < budget
        && matches!(
            code,
            Code::WinHttp(
                wh::ERROR_WINHTTP_CONNECTION_ERROR
                    | wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
                    | wh::ERROR_WINHTTP_OPERATION_CANCELLED
            )
        )
}

impl Driver {
    fn dispatch(&mut self, transfer: &Arc<Transfer>, event: Event) {
        let result = match event {
            Event::Start => self.begin(transfer),
            Event::Resume if self.phase == Phase::Paused => self.read_next(),
            Event::Upload if self.phase == Phase::Upload => self.upload_next(),
            Event::Callback(id, signal) if id == self.resends && self.phase != Phase::Done => {
                self.on_callback(transfer, signal)
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.fail(error);
        }
    }

    fn begin(&mut self, transfer: &Arc<Transfer>) -> Result<(), Error> {
        let lane = if matches!(self.output, Output::Upgrade(_)) {
            Lane::WebSocket
        } else if self.dial.h3 {
            Lane::Http3
        } else {
            Lane::Http
        };
        let (request, connect) = self.session.request(self.method, &self.url, lane)?;
        let len = self.declared;
        let framing = match len {
            Some(len) if self.full.is_none() || self.headers.get("content-length").is_some() => {
                Framing::Declared(len)
            }
            Some(_) => Framing::Automatic,
            None => Framing::Chunked,
        };
        add_headers(request.raw(), &self.headers, framing)?;
        // Only the pilot of a dial learns the protocol when the connection is chosen.
        let flags = if self.dial.is_pilot() {
            FLAGS | wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST
        } else {
            FLAGS
        };
        let attempt = Arc::new(Attempt {
            gate: Gate::new(request),
            connect: Arc::new(connect),
            _session: Arc::clone(&self.session),
            transfer: Arc::downgrade(transfer),
            id: self.resends,
            full: self.full.clone().unwrap_or_default(),
            buffers: Mutex::default(),
        });
        let context = attempt
            .gate
            .call(|h| ffi::attach(h, &attempt, Some(callback), flags))?;
        self.attempt = Some(Arc::clone(&attempt));
        {
            let mut active = lock(&transfer.active);
            if transfer.cancelled.load(Ordering::Acquire) {
                return Err(ffi::CLOSED);
            }
            *active = Arc::downgrade(&attempt);
        }
        self.phase = Phase::Sending;
        self.connection = Connection::Reused;
        let full = &attempt.full;
        let size = u32::try_from(full.len()).map_err(|_| PROTOCOL)?;
        let total = len
            .and_then(|len| u32::try_from(len).ok())
            .unwrap_or(wh::WINHTTP_IGNORE_REQUEST_TOTAL_LENGTH);
        let data = if full.is_empty() {
            ptr::null()
        } else {
            full.as_ptr().cast()
        };
        attempt.gate.call(|h| {
            // SAFETY: the attempt owns the optional buffer until HANDLE_CLOSING.
            ffi::pending(
                unsafe { wh::WinHttpSendRequest(h, ptr::null(), 0, data, size, total, context) },
                "WinHttpSendRequest",
            )
        })
    }

    fn active(&self) -> Result<&Attempt, Error> {
        self.attempt.as_deref().ok_or(ffi::CLOSED)
    }

    fn on_callback(&mut self, transfer: &Arc<Transfer>, signal: Signal) -> Result<(), Error> {
        match signal {
            Signal::Connected => {
                if self.connection != Connection::Answered {
                    self.connection = Connection::Fresh;
                }
                if self.dial.h3
                    && let Some(dials) = &self.session.dials
                {
                    dials.cool(&self.url);
                }
                Ok(())
            }
            Signal::Sending => {
                if self.dial.h3
                    && let Some(protocol) = self
                        .active()?
                        .gate
                        .call(|h| Ok(ffi::query(h, wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED)))?
                {
                    self.dial.connected(protocol);
                }
                Ok(())
            }
            Signal::Response => {
                self.connection = Connection::Answered;
                Ok(())
            }
            Signal::Sent if self.phase == Phase::Sending => {
                if self.full.is_some() {
                    self.receive()
                } else {
                    self.phase = Phase::Upload;
                    self.upload_next()
                }
            }
            Signal::Written(written) if matches!(self.phase, Phase::Writing | Phase::ChunkEnd) => {
                self.written(written)
            }
            Signal::Headers if self.phase == Phase::AwaitingHead => self.headers(),
            Signal::Available(n) if self.phase == Phase::Query => self.available(n),
            Signal::Read(n) if self.phase == Phase::Read => self.completed(n),
            Signal::Failed(error) => self.on_error(transfer, error),
            _ => Ok(()),
        }
    }

    fn on_error(&mut self, transfer: &Arc<Transfer>, error: Error) -> Result<(), Error> {
        // A streamed body is replayable only before its first poll (the head is still sending).
        let replayable = self.full.is_some() || self.phase == Phase::Sending;
        // A protocol WinHTTP cannot report is HTTP/1: the pool is where stale connections are.
        let multiplexed = self.active().is_ok_and(|attempt| {
            attempt
                .gate
                .call(|h| Ok(ffi::query(h, wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED)))
                .ok()
                .flatten()
                .is_some_and(|bits| bits & (super::H2 | super::H3) != 0)
        });
        if can_resend(
            self.connection,
            replayable.into(),
            error.code,
            self.resends,
            if multiplexed {
                MAX_MULTIPLEXED_RESENDS
            } else {
                MAX_H1_RESENDS
            },
        ) {
            self.close();
            self.resends += 1;
            return self.begin(transfer);
        }
        Err(error)
    }

    fn receive(&mut self) -> Result<(), Error> {
        self.phase = Phase::AwaitingHead;
        self.active()?.gate.call(|h| {
            // SAFETY: the handle has completed its send and writes.
            ffi::pending(
                unsafe { wh::WinHttpReceiveResponse(h, ptr::null_mut()) },
                "WinHttpReceiveResponse",
            )
        })
    }

    /// Writes the next chunk the caller handed over, or asks for one: the stream itself is
    /// polled by the caller's task ([`Upload::pump`]), whose next chunk posts [`Event::Upload`].
    fn upload_next(&mut self) -> Result<(), Error> {
        let item = {
            let mut slot = lock(&self.feed.slot);
            match std::mem::take(&mut *slot) {
                Slot::Chunk(mut chunk) => {
                    if chunk.len() > WRITE_SIZE {
                        *slot = Slot::Chunk(chunk.split_off(WRITE_SIZE));
                    }
                    Slot::Chunk(chunk)
                }
                Slot::End => {
                    *slot = Slot::End;
                    Slot::End
                }
                Slot::Failed(error) => return Err(error),
                Slot::Empty | Slot::Wanted => {
                    *slot = Slot::Wanted;
                    Slot::Wanted
                }
            }
        };
        // A taken chunk or an open slot: either way the caller may fetch the next one.
        self.feed.wake.wake();
        let payload = match item {
            Slot::Chunk(chunk) => chunk,
            Slot::End => {
                return if self.declared.is_some() {
                    self.receive()
                } else {
                    self.phase = Phase::ChunkEnd;
                    self.write(Bytes::from_static(b"0\r\n\r\n"))
                };
            }
            _ => return Ok(()),
        };
        let data = if self.declared.is_none() {
            let mut data = format!("{:x}\r\n", payload.len()).into_bytes();
            data.extend_from_slice(&payload);
            data.extend_from_slice(b"\r\n");
            Bytes::from(data)
        } else {
            payload
        };
        self.phase = Phase::Writing;
        self.write(data)
    }

    fn write(&self, data: Bytes) -> Result<(), Error> {
        let attempt = self.active()?;
        let size = u32::try_from(data.len()).map_err(|_| PROTOCOL)?;
        let ptr = data.as_ptr();
        lock(&attempt.buffers).writing = data;
        attempt.gate.call(|h| {
            // SAFETY: the attempt holds this buffer until WRITE_COMPLETE or close.
            ffi::pending(
                unsafe { wh::WinHttpWriteData(h, ptr.cast(), size, ptr::null_mut()) },
                "WinHttpWriteData",
            )
        })
    }

    fn written(&mut self, written: u32) -> Result<(), Error> {
        let data = std::mem::take(&mut lock(&self.active()?.buffers).writing);
        if written as usize != data.len() {
            return Err(PROTOCOL);
        }
        if self.phase == Phase::ChunkEnd {
            self.receive()
        } else {
            self.phase = Phase::Upload;
            self.upload_next()
        }
    }

    fn headers(&mut self) -> Result<(), Error> {
        self.connection = Connection::Answered;
        let attempt = self.active()?;
        let head = attempt.gate.call(|h| head(h, self.url.clone()))?;
        if let Output::Upgrade(reply) = &self.output {
            if head.status.get() != 101 {
                return Err(Error::new(
                    Kind::Protocol,
                    "WinHTTP websocket expected status 101",
                ));
            }
            let socket = attempt.gate.call(|h| {
                // SAFETY: this request has completed a 101 upgrade.
                let raw = unsafe { wh::WinHttpWebSocketCompleteUpgrade(h, 0) };
                Handle::new(raw, "WinHttpWebSocketCompleteUpgrade")
            })?;
            let socket = websocket::open(
                socket,
                Arc::clone(&attempt.connect),
                Arc::clone(&self.session),
            )?;
            let reply = Arc::clone(reply);
            self.close();
            self.output = Output::Done;
            self.phase = Phase::Done;
            reply.finish(Ok(socket));
            return Ok(());
        }
        if self.dial.h3 {
            self.dial.connected(match head.version {
                Version::Http1 => 0,
                Version::Http2 => super::H2,
                Version::Http3 => super::H3,
            });
        }
        if let Some(dials) = &self.session.dials {
            dials.observe(&self.url, &head.headers);
        }
        // WinHTTP usually strips these itself. Keep unknown or identity encodings.
        let head = if head
            .headers
            .get("content-encoding")
            .is_some_and(|encoding| {
                encoding.eq_ignore_ascii_case("gzip") || encoding.eq_ignore_ascii_case("deflate")
            }) {
            head.decoded()
        } else {
            head
        };
        let event_stream = head.headers.get("content-type").is_some_and(|value| {
            value.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("text/event-stream")
            })
        });
        self.length_frames = head.version == Version::Http1;
        self.owed = if self.method != Method::Head
            && !event_stream
            && head.headers.get("transfer-encoding").is_none()
        {
            head.headers
                .get("content-length")
                .and_then(|value| value.parse().ok())
        } else {
            None
        };
        if let Output::Head(sender) = std::mem::replace(&mut self.output, Output::Done) {
            self.output = Output::Body(sender.head(head));
        }
        self.read_next()
    }

    fn body(&self) -> Result<&BodySender, Error> {
        match &self.output {
            Output::Body(sender) => Ok(sender),
            _ => Err(PROTOCOL),
        }
    }

    fn read_next(&mut self) -> Result<(), Error> {
        if self.owed == Some(0) && self.length_frames {
            self.finish();
            return Ok(());
        }
        let room = self.body()?.room();
        // Bytes the declared length still owes are read directly: no query round trip to
        // learn what has arrived, and (with `WinHttpReadDataEx`) no waiting for a full buffer.
        if let Some(owed) = self.owed.and_then(|size| usize::try_from(size).ok()) {
            let direct = owed.min(room).min(self.read_size);
            if direct
                > if ffi::reads_partial() {
                    0
                } else {
                    QUERY_RELEASE
                }
            {
                return self.read(direct);
            }
        }
        self.phase = Phase::Query;
        self.active()?.gate.call(|h| {
            // SAFETY: an async query reports its count via the callback.
            ffi::pending(
                unsafe { wh::WinHttpQueryDataAvailable(h, ptr::null_mut()) },
                "WinHttpQueryDataAvailable",
            )
        })
    }

    fn close(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            attempt.gate.close();
        }
    }

    fn finish(&mut self) {
        self.close();
        self.phase = Phase::Done;
        if let Output::Body(sender) = std::mem::replace(&mut self.output, Output::Done) {
            if let Some(tail) = self.tail.take() {
                sender.push_quiet(tail);
            }
            sender.end();
        }
    }

    fn fail(&mut self, error: Error) {
        self.close();
        self.phase = Phase::Done;
        self.dial.failed(error);
        match std::mem::replace(&mut self.output, Output::Done) {
            Output::Head(sender) => sender.fail(error),
            Output::Body(sender) => {
                if let Some(tail) = self.tail.take() {
                    sender.push_quiet(tail);
                }
                sender.fail(
                    if matches!(error.kind, Kind::Connect | Kind::Io | Kind::Cancelled) {
                        Error {
                            kind: Kind::Protocol,
                            ..error
                        }
                    } else {
                        error
                    },
                );
            }
            Output::Upgrade(reply) => reply.finish(Err(error)),
            Output::Done => {}
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.close();
        // A driver that dies unfinished (a panic on the upgrade lane) fails the waiting caller.
        if let Output::Upgrade(reply) = &self.output {
            reply.finish(Err(ffi::CLOSED));
        }
    }
}

impl Driver {
    fn available(&mut self, size: usize) -> Result<(), Error> {
        if size == 0 {
            self.finish();
            return Ok(());
        }
        let size = size.min(self.read_size).min(self.body()?.room()).max(1);
        self.read(size)
    }

    fn read(&mut self, size: usize) -> Result<(), Error> {
        self.phase = Phase::Read;
        let attempt = self.active()?;
        let mut data = Vec::<u8>::with_capacity(size);
        let ptr = data.as_mut_ptr().cast();
        lock(&attempt.buffers).reading = data;
        let size = u32::try_from(size).map_err(|_| PROTOCOL)?;
        attempt.gate.call(|h| {
            // SAFETY: the attempt owns this buffer until READ_COMPLETE or HANDLE_CLOSING.
            unsafe { ffi::read(h, ptr, size) }
        })
    }

    fn completed(&mut self, size: usize) -> Result<(), Error> {
        let mut data = std::mem::take(&mut lock(&self.active()?.buffers).reading);
        if size > data.capacity() {
            return Err(PROTOCOL);
        }
        if size == 0 {
            self.finish();
            return Ok(());
        }
        // The read size follows the link: it doubles while reads fill it, halves when they
        // fall well short.
        if size >= self.read_size {
            self.read_size = (self.read_size * 2).min(READ_MAX);
        } else if size < self.read_size / 4 {
            self.read_size = (self.read_size / 2).max(READ_MIN);
        }
        // SAFETY: READ_COMPLETE reports the number of bytes WinHTTP initialized.
        unsafe { data.set_len(size) };
        let completes = self
            .owed
            .is_some_and(|owed| (1..=size as u64).contains(&owed));
        self.owed = self.owed.map(|len| len.saturating_sub(size as u64));
        // The exchange counts and holds what it is given: a short read does not keep the
        // buffer it was asked for.
        let chunk = if data.capacity() > 2 * size {
            Bytes::copy_from_slice(&data)
        } else {
            Bytes::from(data)
        };
        if completes && !self.length_frames {
            self.tail = Some(chunk);
            return self.read_next();
        }
        let tail = self.tail.take();
        let body = self.body()?;
        if let Some(tail) = tail {
            body.push_quiet(tail);
        }
        match body.push(chunk) {
            Pushed::Cancelled => self.finish(),
            Pushed::Full if body.stopped() => self.phase = Phase::Paused,
            Pushed::Full | Pushed::Queued => return self.read_next(),
        }
        Ok(())
    }
}

unsafe extern "system" fn callback(
    _: ffi::Raw,
    context: usize,
    status: u32,
    info: *mut c_void,
    len: u32,
) {
    if context == 0 {
        return;
    }
    if status == wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: this final callback owns the count that was lent to this handle.
        drop(unsafe { ffi::reclaim::<Attempt>(context) });
        return;
    }
    // SAFETY: the handle's lent count remains live during this callback.
    let attempt = unsafe { ffi::borrow::<Attempt>(context) };
    let Some(transfer) = attempt.transfer.upgrade() else {
        return;
    };
    let signal = match status {
        wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER => Signal::Connected,
        wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST => Signal::Sending,
        wh::WINHTTP_CALLBACK_STATUS_RESPONSE_RECEIVED => Signal::Response,
        wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Signal::Sent,
        wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Signal::Headers,
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Signal::Read(len as usize),
        wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE | wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
            if !info.is_null() && len as usize >= size_of::<u32>() =>
        {
            // SAFETY: these statuses supply a DWORD.
            let count = unsafe { info.cast::<u32>().read_unaligned() };
            if status == wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE {
                Signal::Available(count as usize)
            } else {
                Signal::Written(count)
            }
        }
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
            if !info.is_null() && len as usize >= size_of::<wh::WINHTTP_ASYNC_RESULT>() =>
        {
            // SAFETY: this status supplies a WINHTTP_ASYNC_RESULT.
            let error = unsafe { info.cast::<wh::WINHTTP_ASYNC_RESULT>().read_unaligned() };
            Signal::Failed(ffi::error(error.dwError, "WinHTTP request"))
        }
        wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE
        | wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => Signal::Failed(PROTOCOL),
        _ => return,
    };
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        transfer.post(Event::Callback(attempt.id, signal));
    }))
    .is_err()
    {
        transfer.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        num::NonZeroUsize,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn resends_on_a_stale_connection_at_most_fifty_times_on_http1_once_when_multiplexed() {
        let lost = Code::WinHttp(wh::ERROR_WINHTTP_CONNECTION_ERROR);
        let resend = |connection, body, code, resends| {
            can_resend(connection, body, code, resends, MAX_H1_RESENDS)
        };
        assert!(resend(Connection::Reused, Replay::Possible, lost, 49));
        assert!(!resend(Connection::Reused, Replay::Possible, lost, 50));
        assert!(!resend(Connection::Reused, Replay::Gone, lost, 0));
        assert!(!resend(Connection::Fresh, Replay::Possible, lost, 0));
        assert!(!resend(Connection::Answered, Replay::Possible, lost, 0));
        assert!(!resend(
            Connection::Reused,
            Replay::Possible,
            Code::WinHttp(wh::ERROR_WINHTTP_TIMEOUT),
            0
        ));
        assert!(can_resend(
            Connection::Reused,
            Replay::Possible,
            lost,
            0,
            MAX_MULTIPLEXED_RESENDS
        ));
        assert!(!can_resend(
            Connection::Reused,
            Replay::Possible,
            lost,
            1,
            MAX_MULTIPLEXED_RESENDS
        ));
    }

    #[test]
    fn read_claim_pauses_at_the_exchange_high_water_mark() {
        const SIZE: usize = 4 << 20;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let fixture = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut socket = BufReader::new(socket);
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let socket = socket.get_mut();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            socket.write_all(&vec![b'z'; SIZE]).unwrap();
        });

        let config = crate::Config {
            proxy: crate::Proxy::None,
            ..crate::Config::default()
        };
        let session = Arc::new(Session::open(&config).unwrap());
        let transfer = Arc::new(Transfer::default());
        let control = Arc::clone(&transfer);
        let (sender, response) = exchange::channel(Method::Get, move |event| match event {
            exchange::Event::Resume => control.post(Event::Resume),
            exchange::Event::Cancel => control.cancel(),
        });
        let request = Request::get(url.as_str()).unwrap();
        transfer.start(session, request, Permit::default(), Output::Head(sender));
        let response = rt::block_on(response).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(Driver {
                phase: Phase::Paused,
                output: Output::Body(body),
                ..
            }) = &lock(&transfer.mailbox).current
            {
                assert_eq!(body.room(), 0);
                break;
            }
            assert!(Instant::now() < deadline, "read did not pause at 256 KiB");
            thread::yield_now();
        }
        let bytes = rt::block_on(response.body.collect(NonZeroUsize::new(SIZE).unwrap())).unwrap();
        assert_eq!(bytes.len(), SIZE);
        assert!(bytes.iter().all(|&byte| byte == b'z'));
        fixture.join().unwrap();
    }
}
