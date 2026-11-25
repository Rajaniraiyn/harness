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
    pool::{Active, Key, Shared},
    socket::{Abort, Done, Link, ResultSlot},
    tls::{Credential, Progress, Tls},
};
use crate::{
    Body, Bytes, Error, Kind, Request, Url,
    exchange::{self, BodySender, Event, Head, Pushed},
};

const WINDOW: usize = 16 * 1024;

/// Receive sizing: start at [`WINDOW`], double up to [`MAX_READ`] while reads come back full
/// (bulk transfer), halve when they shrink. A read lands straight in the input (the
/// ciphertext buffer under TLS), so larger reads amortise the call; the cap keeps a read
/// within what the response queue holds before it asks the transport to stop.
const MAX_READ: usize = 128 * 1024;

fn next_read(read: usize, got: usize) -> usize {
    if got >= read {
        (read * 2).min(MAX_READ)
    } else if got < read / 4 {
        (read / 2).max(WINDOW)
    } else {
        read
    }
}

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
    /// The next receive's size (see [`next_read`]).
    read: usize,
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
            read: WINDOW,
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

    /// Going idle in the keep-alive pool, with nothing buffered: the next response starts
    /// small and no grown receive buffer stays behind.
    fn rest(&mut self) {
        self.read = WINDOW;
        self.input = BytesMut::new();
        self.encrypted = BytesMut::new();
    }

    pub(super) fn probe(&self, wake: &Waker) -> std::io::Result<ResultSlot> {
        self.socket.readable(wake)
    }

    /// The socket's cancellation: what a transfer that owns the wire hands to its control.
    pub(super) fn abort_handle(&self) -> Abort {
        self.socket.abort_handle()
    }

    /// Bytes queued for the socket and not yet sent.
    pub(super) fn backlog(&self) -> usize {
        self.output.len()
    }

    /// Whether the handshake negotiated HTTP/2.
    pub(super) fn is_h2(&self) -> bool {
        self.tls
            .as_ref()
            .is_some_and(|tls| tls.alpn() == Some(b"h2"))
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
            // What the socket takes now goes out inline: no completion, no wake. Only a full
            // socket buffer costs an overlapped send.
            match self.socket.try_send(&self.output) {
                Ok(n) => {
                    self.output.advance(n);
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(os_error(Kind::Io, "send", &error))),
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

    /// Appends what the socket holds to the ciphertext buffer under TLS, else to the parsed
    /// input itself; 0 is the peer's FIN. Data is always read straight into that buffer, as
    /// much as the socket has up to the current read size. An empty socket costs one
    /// zero-byte overlapped receive: it completes when the socket turns readable (or fails)
    /// and wakes the task, which then reads. No buffer is pinned while waiting.
    fn poll_socket(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize, Error>> {
        let inbox = if self.tls.is_some() {
            &mut self.encrypted
        } else {
            &mut self.input
        };
        loop {
            if self.pending_rx.is_none() {
                inbox.reserve(self.read);
                match self.socket.try_recv(inbox, self.read) {
                    Ok(n) => {
                        self.read = next_read(self.read, n);
                        return Poll::Ready(Ok(n));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => return Poll::Ready(Err(os_error(Kind::Io, "recv", &error))),
                }
                self.pending_rx = Some(
                    self.socket
                        .readable(cx.waker())
                        .map_err(|e| os_error(Kind::Io, "WSARecv", &e))?,
                );
            }
            let Some(slot) = &self.pending_rx else {
                return Poll::Pending;
            };
            let readable = ready!(slot.poll(cx));
            self.pending_rx = None;
            if let Err(error) = readable {
                return Poll::Ready(Err(os_error(Kind::Io, "WSARecv", &error)));
            }
        }
    }

    /// Opens the ciphertext in [`Self::encrypted`] (nothing to do on a plain wire).
    fn decrypt(&mut self) -> Result<Progress, Error> {
        let Some(tls) = &mut self.tls else {
            return Ok(Progress::Established);
        };
        let mut output = Vec::new();
        // A failed handshake leaves its alert in `output`: it is queued before the error
        // propagates.
        let progress = tls.read(&mut self.encrypted, &mut self.input, &mut output);
        if !output.is_empty() {
            let mut queued = self.output.to_vec();
            queued.extend_from_slice(&output);
            self.output = queued.into();
        }
        progress
    }

    pub(super) fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, Error>> {
        while matches!(self.read_end, ReadEnd::Open) {
            // A plain wire receives into the input itself.
            let before = self.input.len();
            if ready!(self.poll_socket(cx))? == 0 {
                self.read_end = ReadEnd::TcpFin;
                break;
            }
            let progress = self.decrypt();
            // Post-handshake output (a KeyUpdate answer, an alert) goes out while reading: the
            // peer may be waiting for it before it sends more. The write's completion wakes
            // this task, and the next read pass polls it again. A failed record's alert is
            // best effort.
            if !self.output.is_empty() || self.pending_tx.is_some() {
                let flushed = self.poll_flush(cx);
                if progress.is_ok()
                    && let Poll::Ready(Err(error)) = flushed
                {
                    return Poll::Ready(Err(error));
                }
            }
            if matches!(progress?, Progress::Closed) {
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
        alpn: &[&[u8]],
    ) -> Result<(), Error> {
        let mut flight = Vec::new();
        let tls = Tls::connect(credential, host, alpn, &mut flight)?;
        self.tls = Some(tls);
        self.output = flight.into();
        self.flush().await?;
        loop {
            if poll_fn(|cx| self.poll_socket(cx)).await? == 0 {
                return Err(Error::new(Kind::Tls, "EOF during handshake"));
            }
            let progress = self.decrypt();
            let flushed = self.flush().await;
            // A decrypt error is the one to report, after its alert was sent.
            let progress = progress?;
            flushed?;
            match progress {
                Progress::Closed => return Err(Error::new(Kind::Tls, "close during handshake")),
                Progress::Established => break,
                Progress::Handshaking => {}
            }
        }
        let Some(tls) = &self.tls else {
            return Err(Error::new(Kind::Tls, "missing TLS context"));
        };
        if tls.alpn().is_some_and(|chosen| !alpn.contains(&chosen)) {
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
    let mut early = None;
    poll_fn(|cx| {
        loop {
            // The caller's executor polls the body. Receive readiness is registered
            // alongside upload, so the server can reply while the stream is pending.
            let sent = wire.poll_flush(cx);
            if early.is_none()
                && let Poll::Ready(head) = wire.poll_head(cx, saw)
            {
                let head = head?;
                // A refusal ends the upload. Anything else may be a server that answers on
                // the request head and then reads the body: the upload runs to its end. A
                // finished upload still waits for the send's completion: until it is reaped
                // the wire is not clean, and the connection could not be reused.
                if head.status.get() >= 300 && !matches!(upload, Upload::Done) {
                    return Poll::Ready(Ok((head, false)));
                }
                early = Some(head);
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
                Upload::Done => {
                    return early
                        .take()
                        .map_or(Poll::Pending, |head| Poll::Ready(Ok((head, true))));
                }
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
    active: Option<Active>,
) -> Result<crate::Response, Error> {
    let shared = Arc::new(Pump {
        state: Mutex::new(PumpState::Starting),
        abort: wire.socket.abort_handle(),
    });
    let control = Arc::clone(&shared);
    let (sender, pending) = exchange::channel(request.method, move |event| control.drive(event));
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
        framed: false,
        reuse: reuse.filter(|_| keep),
        _active: active,
    };
    let waker = Waker::from(Arc::new(Completion(Arc::downgrade(&shared))));
    *lock(&shared.state) = PumpState::Idle(Box::new((transfer, waker)));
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

struct Pump {
    state: Mutex<PumpState>,
    /// The socket's cancellation: only while the transfer owns the socket. A transfer that
    /// finished may have parked it in the pool, where a late cancel must not reach it.
    abort: Abort,
}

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
            let mut state = lock(&self.state);
            if cancel && !matches!(*state, PumpState::Done) {
                self.abort.cancel();
            }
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
            let mut state = lock(&self.state);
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
    framed: bool,
    reuse: Option<(Shared, Key)>,
    _active: Option<Active>,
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
                if room == 0 {
                    if self.sender.stopped() {
                        return Poll::Pending;
                    }
                    continue;
                }
                let mut out = BytesMut::new();
                let (used, _) = inflater.step(&self.compressed, room, &mut out)?;
                self.compressed.advance(used);
                if !out.is_empty() {
                    ready!(self.push(out.freeze()))?;
                    continue;
                }
                if used != 0 {
                    continue;
                }
            }
            if self.framed {
                return Poll::Ready(match &self.inflate {
                    Some(inflater) => inflater.finish(self.compressed.len()),
                    None => Ok(()),
                });
            }
            let (step, used) = self.decoder.step(&self.wire.input)?;
            match step {
                Step::Data(range) => {
                    let data = self.wire.input.split_to(used).freeze().slice(range);
                    if self.inflate.is_some() {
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
                Step::Done => {
                    // Bytes behind the body (a stray CRLF, a body on a 204) are the end of
                    // this connection's reuse, not of this response: `finish` does not park it.
                    self.wire.input.advance(used);
                    self.framed = true;
                }
                Step::Need => {
                    self.wire.input.advance(used);
                    // A lost connection is `Protocol` for the body (the transport contract); the
                    // OS code and context stay.
                    if !ready!(self.wire.poll_read(cx)).map_err(|error| Error {
                        kind: Kind::Protocol,
                        ..error
                    })? {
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

    fn finish(mut self, result: Result<(), Error>) {
        match result {
            Ok(()) => {
                if let Some((pool, key)) = self.reuse
                    && matches!(self.wire.read_end, ReadEnd::Open)
                    && self.wire.encrypted.is_empty()
                    && self.wire.input.is_empty()
                    && self.wire.pending_tx.is_none()
                    && self.wire.output.is_empty()
                {
                    self.wire.rest();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A cancel that arrives after the transfer finished (and maybe parked its socket) must
    /// not reach the socket: it would poison the pooled connection for its next user.
    #[test]
    fn a_cancel_after_the_transfer_finished_leaves_the_socket_alone() {
        let pump = Pump {
            state: Mutex::new(PumpState::Done),
            abort: Abort::default(),
        };
        pump.drive(Event::Cancel);
        assert!(!pump.abort.is_cancelled());
        *lock(&pump.state) = PumpState::Running {
            again: false,
            cancel: false,
        };
        pump.drive(Event::Cancel);
        assert!(pump.abort.is_cancelled(), "a running transfer is aborted");
    }
}
