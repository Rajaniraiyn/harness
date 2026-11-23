//! HTTP/1.1 over Winsock and SChannel.

use std::{
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Wake, Waker, ready},
};

use bytes::{Buf, BytesMut};
use futures_core::Stream;
use rt::Qos;

use super::{
    h1::{self, Decoder, Framing, ResponseHead, Step},
    inflate::{self, Inflater},
    lock, os_error,
    pool::{Key, Shared},
    socket::{Done, Link, ResultSlot},
    tls::{Credential, Progress, Tls},
};
use crate::{
    Body, Bytes, Error, Kind, Request, Url,
    exchange::{self, BodySender, Event, Head, Pushed},
};

const WINDOW: usize = 16 * 1024;

#[derive(Copy, Clone)]
enum ReadEnd {
    Open,
    TcpFin,
    TlsNotify,
}

pub(super) struct Wire {
    socket: Link,
    tls: Option<Tls>,
    encrypted: BytesMut,
    pub(super) input: BytesMut,
    pending_rx: Option<ResultSlot>,
    pending_tx: Option<ResultSlot>,
    output: Bytes,
    read_end: ReadEnd,
    pub(super) proxy_form: bool,
}

impl Wire {
    pub(super) fn new(socket: Link) -> Self {
        Self {
            socket,
            tls: None,
            encrypted: BytesMut::new(),
            input: BytesMut::new(),
            pending_rx: None,
            pending_tx: None,
            output: Bytes::new(),
            read_end: ReadEnd::Open,
            proxy_form: false,
        }
    }

    pub(super) fn queue(&mut self, data: Bytes) -> Result<(), Error> {
        if self.output.is_empty() && self.tls.is_none() {
            self.output = data;
            return Ok(());
        }
        let mut output = self.output.to_vec();
        if let Some(tls) = &mut self.tls {
            tls.write(&data, &mut output)?;
        } else {
            output.extend_from_slice(&data);
        }
        self.output = output.into();
        Ok(())
    }

    pub(super) fn close_notify(&mut self) {
        if let Some(tls) = &mut self.tls {
            let mut output = Vec::new();
            tls.close(&mut output);
            self.output = output.into();
        }
    }

    pub(super) fn probe(&self, wake: &Waker) -> std::io::Result<ResultSlot> {
        self.socket.recv(0, wake)
    }

    pub(super) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        loop {
            if let Some(slot) = &self.pending_tx {
                let result = ready!(slot.poll(cx));
                self.pending_tx = None;
                match result {
                    Ok(Done::Written(n)) if n > 0 && n <= self.output.len() => {
                        self.output.advance(n);
                    }
                    Err(error) => return Poll::Ready(Err(os_error(Kind::Io, "WSASend", &error))),
                    _ => return Poll::Ready(Err(Error::new(Kind::Io, "short socket send"))),
                }
            }
            if self.output.is_empty() {
                return Poll::Ready(Ok(()));
            }
            self.pending_tx = Some(
                self.socket
                    .send(
                        self.output.slice(..self.output.len().min(WINDOW)),
                        cx.waker(),
                    )
                    .map_err(|e| os_error(Kind::Io, "WSASend", &e))?,
            );
        }
    }

    pub(super) async fn flush(&mut self) -> Result<(), Error> {
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    fn poll_socket(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes, Error>> {
        if self.pending_rx.is_none() {
            self.pending_rx = Some(
                self.socket
                    .recv(WINDOW, cx.waker())
                    .map_err(|e| os_error(Kind::Io, "WSARecv", &e))?,
            );
        }
        let Some(slot) = &self.pending_rx else {
            return Poll::Pending;
        };
        let result = ready!(slot.poll(cx));
        self.pending_rx = None;
        Poll::Ready(match result {
            Ok(Done::Read(data)) => Ok(data),
            Err(error) => Err(os_error(Kind::Io, "WSARecv", &error)),
            _ => Err(Error::new(Kind::Io, "unexpected socket completion")),
        })
    }

    fn decrypt(&mut self, data: Bytes) -> Result<Progress, Error> {
        let Some(tls) = &mut self.tls else {
            if self.input.is_empty() {
                self.input = data
                    .try_into_mut()
                    .unwrap_or_else(|data| BytesMut::from(&data[..]));
            } else {
                self.input.extend_from_slice(&data);
            }
            return Ok(Progress::Established);
        };
        self.encrypted.extend_from_slice(&data);
        let mut output = Vec::new();
        let progress = tls.read(&mut self.encrypted, &mut self.input, &mut output)?;
        if !output.is_empty() {
            let mut queued = self.output.to_vec();
            queued.extend_from_slice(&output);
            self.output = queued.into();
        }
        Ok(progress)
    }

    pub(super) fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, Error>> {
        while matches!(self.read_end, ReadEnd::Open) {
            let data = ready!(self.poll_socket(cx))?;
            if data.is_empty() {
                self.read_end = ReadEnd::TcpFin;
                break;
            }
            let before = self.input.len();
            if matches!(self.decrypt(data)?, Progress::Closed) {
                self.read_end = ReadEnd::TlsNotify;
            }
            if self.input.len() > before {
                return Poll::Ready(Ok(true));
            }
        }
        Poll::Ready(Ok(false))
    }

    pub(super) async fn handshake(
        &mut self,
        credential: &Arc<Credential>,
        host: &str,
        qos: Qos,
    ) -> Result<(), Error> {
        let mut flight = Vec::new();
        let tls = Tls::connect(credential, host, &[b"http/1.1"], &mut flight)?;
        self.tls = Some(tls);
        self.output = flight.into();
        self.flush().await?;
        loop {
            let data = poll_fn(|cx| self.poll_socket(cx)).await?;
            if data.is_empty() {
                return Err(Error::new(Kind::Tls, "EOF during handshake"));
            }
            let progress = self.decrypt(data)?;
            self.flush().await?;
            match progress {
                Progress::Closed => return Err(Error::new(Kind::Tls, "close during handshake")),
                Progress::Established => break,
                Progress::Handshaking => {}
            }
        }
        let Some(tls) = &self.tls else {
            return Err(Error::new(Kind::Tls, "missing TLS context"));
        };
        if tls.alpn().is_some_and(|alpn| alpn != b"http/1.1") {
            return Err(Error::new(Kind::Protocol, "unexpected ALPN"));
        }
        let verifier = tls.verifier(host)?;
        rt::work(qos, verifier)
            .map_err(|e| os_error(Kind::Tls, "TLS verifier", &e))?
            .await
    }

    pub(super) fn poll_head(
        &mut self,
        cx: &mut Context<'_>,
        saw_bytes: &mut bool,
    ) -> Poll<Result<ResponseHead, Error>> {
        loop {
            *saw_bytes |= !self.input.is_empty();
            if let Some((head, used)) = h1::parse_head(&self.input)? {
                self.input.advance(used);
                if head.status.get() == 101 || head.status.get() >= 200 {
                    return Poll::Ready(Ok(head));
                }
                continue;
            }
            if !ready!(self.poll_read(cx))? {
                return Poll::Ready(Err(Error::new(Kind::Protocol, "EOF before response head")));
            }
        }
    }

    pub(super) async fn head(&mut self) -> Result<ResponseHead, Error> {
        let mut saw_bytes = false;
        poll_fn(|cx| self.poll_head(cx, &mut saw_bytes)).await
    }
}

pub(super) async fn request(
    wire: &mut Wire,
    req: &mut Request,
    saw: &mut bool,
) -> Result<(ResponseHead, bool), Error> {
    let len = req.body.len();
    let mut head = Vec::new();
    h1::encode_head(
        req.method,
        &req.url,
        wire.proxy_form,
        &req.headers,
        len,
        &mut head,
    );
    wire.queue(head.into())?;
    let mut left = len;
    let mut chunk = Bytes::new();
    let mut upload = if len == Some(0) && req.body.is_replayable() {
        Upload::Done
    } else {
        Upload::Body(&mut req.body)
    };
    poll_fn(|cx| {
        loop {
            // The caller's executor polls the body. Receive readiness is registered
            // alongside upload, so the server can reply while the stream is pending.
            let sent = wire.poll_flush(cx);
            if let Poll::Ready(head) = wire.poll_head(cx, saw) {
                return Poll::Ready(head.map(|head| (head, matches!(upload, Upload::Done))));
            }
            ready!(sent)?;
            if !chunk.is_empty() {
                let data = chunk.split_to(chunk.len().min(WINDOW));
                if len.is_none() {
                    let mut coded = Vec::new();
                    h1::encode_chunk(&data, &mut coded);
                    wire.queue(coded.into())?;
                } else {
                    wire.queue(data)?;
                }
                continue;
            }
            match &mut upload {
                Upload::Body(body) => match ready!(Pin::new(&mut **body).poll_next(cx)) {
                    Some(data) => {
                        chunk = data?;
                        if let Some(left) = &mut left {
                            *left = left
                                .checked_sub(chunk.len() as u64)
                                .ok_or(Error::new(Kind::Protocol, "long request body"))?;
                        }
                    }
                    None if left.is_some_and(|left| left != 0) => {
                        return Poll::Ready(Err(Error::new(Kind::Protocol, "short request body")));
                    }
                    None if len.is_none() => {
                        let mut out = Vec::new();
                        h1::encode_last_chunk(&mut out);
                        wire.queue(out.into())?;
                        upload = Upload::Finishing;
                    }
                    None => upload = Upload::Done,
                },
                Upload::Finishing => upload = Upload::Done,
                Upload::Done => return Poll::Pending,
            }
        }
    })
    .await
}

enum Upload<'a> {
    Body(&'a mut Body),
    Finishing,
    Done,
}

// From the final head onward only the socket and the body credit drive the
// transfer. Neither the completion nor Resume polls a caller's stream.
pub(super) fn deliver(
    wire: Wire,
    request: &Request,
    head: ResponseHead,
    reuse: Option<(Shared, Key)>,
) -> Result<crate::Response, Error> {
    let abort = wire.socket.abort_handle();
    let shared = Arc::new(Pump(Mutex::new(PumpState::Starting)));
    let control = Arc::clone(&shared);
    let (sender, pending) = exchange::channel(request.method, move |event| {
        if matches!(event, Event::Cancel) {
            abort.cancel();
        }
        control.drive(event);
    });
    let framing = match h1::framing(request.method, &head) {
        Ok(framing) => framing,
        Err(error) => {
            sender.fail(error);
            return response(pending);
        }
    };
    let keep = !matches!(framing, Framing::CloseDelimited)
        && h1::keep_alive(&head)
        && !request
            .headers
            .get_all("connection")
            .flat_map(|s| s.split(','))
            .any(|s| s.trim().eq_ignore_ascii_case("close"));
    let coding = if matches!(framing, Framing::None | Framing::Length(0)) {
        None
    } else {
        inflate::coding(&head.headers)
    };
    let mut exchange_head = Head {
        status: head.status,
        version: head.version,
        url: request.url.clone(),
        headers: head.headers,
    };
    if coding.is_some() {
        exchange_head = exchange_head.decoded();
    }
    let sender = sender.head(exchange_head);
    let transfer = Transfer {
        wire,
        sender,
        wake_needed: false,
        decoder: Decoder::new(framing),
        inflate: coding.map(Inflater::new),
        compressed: Bytes::new(),
        finished_coding: false,
        framed: false,
        reuse: reuse.filter(|_| keep),
    };
    let waker = Waker::from(Arc::new(Completion(Arc::downgrade(&shared))));
    *lock(&shared.0) = PumpState::Idle(Box::new((transfer, waker)));
    shared.drive(Event::Resume);
    response(pending)
}

fn response(mut pending: exchange::Pending) -> Result<crate::Response, Error> {
    // The producer published the head before the consumer is visible.
    let cx = &mut Context::from_waker(Waker::noop());
    match std::future::Future::poll(Pin::new(&mut pending), cx) {
        Poll::Ready(response) => response,
        Poll::Pending => Err(Error::new(Kind::Protocol, "missing HTTP response head")),
    }
}

struct Pump(Mutex<PumpState>);

enum PumpState {
    Starting,
    Idle(Box<(Transfer, Waker)>),
    Running { again: bool, cancel: bool },
    Done,
}

struct Completion(Weak<Pump>);

impl Wake for Completion {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(pump) = self.0.upgrade() {
            pump.drive(Event::Resume);
        }
    }
}

impl Pump {
    fn drive(&self, event: Event) {
        let cancel = matches!(event, Event::Cancel);
        let mut transfer = {
            let mut state = lock(&self.0);
            match &mut *state {
                PumpState::Running {
                    again,
                    cancel: aborted,
                } => {
                    *again = true;
                    *aborted |= cancel;
                    return;
                }
                PumpState::Idle(_) => {}
                PumpState::Starting | PumpState::Done => return,
            }
            let next = if cancel {
                PumpState::Done
            } else {
                PumpState::Running {
                    again: false,
                    cancel: false,
                }
            };
            let PumpState::Idle(transfer) = std::mem::replace(&mut *state, next) else {
                return;
            };
            transfer
        };
        if cancel {
            return;
        }
        loop {
            let (transfer_state, waker) = &mut *transfer;
            let step = transfer_state.poll(&mut Context::from_waker(waker));
            if std::mem::take(&mut transfer_state.wake_needed) {
                transfer_state.sender.wake();
            }
            let mut state = lock(&self.0);
            if matches!(*state, PumpState::Running { cancel: true, .. }) {
                *state = PumpState::Done;
                return;
            }
            match step {
                Poll::Ready(result) => {
                    *state = PumpState::Done;
                    drop(state);
                    transfer.0.finish(result);
                    return;
                }
                Poll::Pending if matches!(*state, PumpState::Running { again: true, .. }) => {
                    *state = PumpState::Running {
                        again: false,
                        cancel: false,
                    };
                }
                Poll::Pending => {
                    *state = PumpState::Idle(transfer);
                    return;
                }
            }
        }
    }
}

struct Transfer {
    wire: Wire,
    sender: BodySender,
    wake_needed: bool,
    decoder: Decoder,
    inflate: Option<Inflater>,
    compressed: Bytes,
    finished_coding: bool,
    framed: bool,
    reuse: Option<(Shared, Key)>,
}

impl Transfer {
    fn push(&mut self, bytes: Bytes) -> Poll<Result<(), Error>> {
        let pushed = if self.inflate.is_some() {
            self.wake_needed = true;
            self.sender.push_quiet(bytes)
        } else {
            self.sender.push(bytes)
        };
        match pushed {
            Pushed::Cancelled => {
                Poll::Ready(Err(Error::new(Kind::Cancelled, "response cancelled")))
            }
            Pushed::Full if self.sender.stopped() => Poll::Pending,
            Pushed::Full | Pushed::Queued => Poll::Ready(Ok(())),
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        loop {
            if let Some(inflater) = &mut self.inflate {
                let room = self.sender.room();
                if room == 0 && self.sender.stopped() {
                    return Poll::Pending;
                }
                if room > 0 && !self.finished_coding {
                    let mut out = BytesMut::new();
                    let (used, done) = inflater.step(&self.compressed, room, &mut out)?;
                    self.compressed.advance(used);
                    self.finished_coding = done;
                    if !out.is_empty() {
                        ready!(self.push(out.freeze()))?;
                        continue;
                    }
                    if used != 0 {
                        continue;
                    }
                }
                if self.finished_coding && !self.compressed.is_empty() {
                    return Poll::Ready(Err(Error::new(
                        Kind::Protocol,
                        "trailing compressed bytes",
                    )));
                }
            }
            if self.framed {
                return Poll::Ready(if self.inflate.is_some() && !self.finished_coding {
                    Err(Error::new(Kind::Protocol, "truncated compressed response"))
                } else {
                    Ok(())
                });
            }
            let (step, used) = self.decoder.step(&self.wire.input)?;
            match step {
                Step::Data(range) => {
                    let data = self.wire.input.split_to(used).freeze().slice(range);
                    if self.inflate.is_some() {
                        if self.finished_coding {
                            return Poll::Ready(Err(Error::new(
                                Kind::Protocol,
                                "trailing compressed bytes",
                            )));
                        }
                        if self.compressed.is_empty() {
                            self.compressed = data;
                        } else {
                            let mut together = self.compressed.to_vec();
                            together.extend_from_slice(&data);
                            self.compressed = together.into();
                        }
                    } else {
                        ready!(self.push(data))?;
                    }
                }
                Step::Done { .. } => {
                    self.wire.input.advance(used);
                    if !self.wire.input.is_empty() {
                        return Poll::Ready(Err(Error::new(
                            Kind::Protocol,
                            "bytes after response body",
                        )));
                    }
                    self.framed = true;
                }
                Step::Need => {
                    self.wire.input.advance(used);
                    if !ready!(self.wire.poll_read(cx))
                        .map_err(|_| Error::new(Kind::Protocol, "lost response body"))?
                    {
                        self.decoder.eof(
                            self.wire.tls.is_none()
                                || matches!(self.wire.read_end, ReadEnd::TlsNotify),
                        )?;
                        self.framed = true;
                    }
                }
            }
        }
    }

    fn finish(self, result: Result<(), Error>) {
        match result {
            Ok(()) => {
                if let Some((pool, key)) = self.reuse
                    && matches!(self.wire.read_end, ReadEnd::Open)
                    && self.wire.encrypted.is_empty()
                    && self.wire.pending_tx.is_none()
                    && self.wire.output.is_empty()
                {
                    pool.park(key, self.wire);
                }
                self.sender.end();
            }
            Err(error) => self.sender.fail(error),
        }
    }
}

pub(super) fn authority(url: &Url) -> String {
    let host = url.host();
    if host.contains(':') {
        format!("[{host}]:{}", url.port())
    } else {
        format!("{host}:{}", url.port())
    }
}
