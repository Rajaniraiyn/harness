//! Serializes Winsock, timer, certificate, and exchange events for a QUIC session.

use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    io,
    net::SocketAddr,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use rt::{Qos, Timer};

use super::super::{
    Signal, dns, lock, os_error,
    socket::{Done, ResultSlot},
};
use super::{
    conn::{Closed, Conn, Event},
    h3::{self, Failure, Replay, RequestStream, Streams, UPLOAD_CHUNK, Upload},
    params::Local,
    qpack,
    tls::Credential,
    udp::{self, Udp},
};
use crate::{Body, Error, Kind, Request, Response, Url, exchange};

const LOCAL: Local = Local {
    idle_ms: 30_000,
    max_data: 16 << 20,
    stream_window: 1 << 20,
    max_streams_uni: 16,
};

const CLOSED: Error = Error::new(Kind::Connect, "QUIC connection closed");
const UDP_RETRY: Duration = Duration::from_millis(1);

fn same_peer(a: SocketAddr, b: SocketAddr) -> bool {
    (a.ip(), a.port()) == (b.ip(), b.port())
}

pub(in super::super) struct Session {
    mailbox: Mutex<Mailbox>,
    ready: Signal<Result<(), DialFailure>>,
    alive: AtomicBool,
    next: AtomicU64,
    qos: Qos,
}

/// Whether an unsuccessful dial established that the alternative is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum DialFailure {
    Broken,
    Retry,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Mailbox {
    timer: Option<Timer>,
    armed_at: Option<Instant>,
    state: Option<Driver>,
    commands: VecDeque<Command>,
    notified: bool,
    closed: bool,
    cancelling: Option<Arc<Session>>,
}

#[derive(Debug)]
enum Command {
    Request(u64, Box<RequestStream>),
    Upload(u64, Upload),
    StopUpload(u64),
    Retire,
    Flow(u64, exchange::Event),
    Verified(Result<(), Error>),
}

#[derive(Debug)]
struct Driver {
    udp: Udp,
    conn: Conn,
    streams: Streams,
    recv: Option<ResultSlot>,
    packet: Vec<u8>,
    batch: Vec<u8>,
    segment: usize,
    wake: Waker,
    ready: bool,
    failed: bool,
    retiring: bool,
}

struct Completion(Weak<Session>);

impl Wake for Completion {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(session) = self.0.upgrade() {
            session.drive();
        }
    }
}

impl Session {
    pub(in super::super) async fn connect(
        credential: Arc<Credential>,
        origin: Url,
        alt: super::Alternative,
        qos: Qos,
    ) -> Result<Arc<Self>, DialFailure> {
        let peers = dns::resolve(&alt.host, alt.port)
            .await
            .map_err(|_| DialFailure::Broken)?;
        Self::connect_addresses(peers, qos, |peer| {
            Self::open(Arc::clone(&credential), origin.host(), peer, qos)
        })
        .await
    }

    async fn connect_addresses(
        peers: Vec<SocketAddr>,
        qos: Qos,
        mut start: impl FnMut(SocketAddr) -> Result<Arc<Self>, Error>,
    ) -> Result<Arc<Self>, DialFailure> {
        let first_v4 = peers.first().is_some_and(SocketAddr::is_ipv4);
        let (preferred, other): (Vec<_>, Vec<_>) = peers
            .into_iter()
            .partition(|peer| peer.is_ipv4() == first_v4);
        let mut preferred = preferred.into_iter();
        let mut other = other.into_iter();
        let mut prefer_first = true;
        let mut peers = std::iter::from_fn(move || {
            prefer_first = !prefer_first;
            if prefer_first {
                other.next().or_else(|| preferred.next())
            } else {
                preferred.next().or_else(|| other.next())
            }
        })
        .peekable();
        let mut sessions: Vec<Arc<Self>> = Vec::new();
        let mut timer = None;
        let mut next_at = Instant::now();
        let mut failure = DialFailure::Broken;
        poll_fn(|cx| {
            loop {
                let mut i = 0;
                while i < sessions.len() {
                    match sessions[i].ready.poll(cx) {
                        Poll::Ready(Ok(())) => return Poll::Ready(Ok(sessions.swap_remove(i))),
                        Poll::Ready(Err(last)) => {
                            if last == DialFailure::Retry {
                                failure = last;
                            }
                            sessions.swap_remove(i);
                            next_at = Instant::now();
                        }
                        Poll::Pending => i += 1,
                    }
                }
                let Some(&peer) = peers.peek() else {
                    return if sessions.is_empty() {
                        Poll::Ready(Err(failure))
                    } else {
                        Poll::Pending
                    };
                };
                if Instant::now() < next_at && !sessions.is_empty() {
                    if timer.is_none() {
                        let wake = Arc::new(atomic_waker::AtomicWaker::new());
                        let notify = Arc::clone(&wake);
                        timer = Timer::new(qos, move || notify.wake())
                            .ok()
                            .map(|timer| (timer, wake));
                    }
                    if let Some((timer, wake)) = &timer {
                        wake.register(cx.waker());
                        timer.set(next_at);
                        if Instant::now() < next_at {
                            return Poll::Pending;
                        }
                    }
                }
                peers.next();
                if let Ok(session) = start(peer) {
                    sessions.push(session);
                    next_at = Instant::now() + Duration::from_millis(250);
                }
            }
        })
        .await
    }

    fn open(
        credential: Arc<Credential>,
        host: &str,
        peer: SocketAddr,
        qos: Qos,
    ) -> Result<Arc<Self>, Error> {
        let udp = Udp::connect(peer, qos).map_err(|e| os_error(Kind::Connect, "QUIC UDP", &e))?;
        let conn = Conn::new(credential, host, LOCAL, Instant::now())?;
        let session = Arc::new(Self {
            mailbox: Mutex::default(),
            ready: Signal::default(),
            alive: AtomicBool::new(true),
            next: AtomicU64::new(0),
            qos,
        });
        let weak = Arc::downgrade(&session);
        let timer = Timer::new(qos, move || {
            if let Some(session) = weak.upgrade() {
                session.on_timer();
            }
        })
        .map_err(|e| os_error(Kind::Io, "QUIC timer", &e))?;
        let wake = Waker::from(Arc::new(Completion(Arc::downgrade(&session))));
        let mut mailbox = lock(&session.mailbox);
        mailbox.timer = Some(timer);
        mailbox.state = Some(Driver {
            udp,
            conn,
            streams: Streams::default(),
            recv: None,
            packet: Vec::new(),
            batch: Vec::new(),
            segment: 0,
            wake,
            ready: false,
            failed: false,
            retiring: false,
        });
        drop(mailbox);
        session.drive();
        Ok(session)
    }

    pub(in super::super) fn is_open(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Retire the cached session after its current exchanges finish.
    pub(in super::super) fn retire(self: &Arc<Self>) {
        self.alive.store(false, Ordering::Release);
        let _ = self.enqueue(Command::Retire);
    }

    fn on_timer(self: &Arc<Self>) {
        // A one-shot callback consumes the arm even if the clock still shows time left.
        lock(&self.mailbox).armed_at = None;
        self.drive();
    }

    fn enqueue(self: &Arc<Self>, command: Command) -> Result<(), Command> {
        let mut mailbox = lock(&self.mailbox);
        if mailbox.closed {
            return Err(command);
        }
        if matches!(
            command,
            Command::Flow(_, exchange::Event::Cancel) | Command::Retire
        ) {
            // The consumer may own the last handle after its client has already dropped.
            mailbox.cancelling = Some(Arc::clone(self));
        }
        let request = matches!(command, Command::Request(..));
        mailbox.commands.push_back(command);
        if mailbox.state.is_some() {
            if request {
                // The request is already being polled. Start it without a timer hop.
                drop(mailbox);
                self.drive();
            } else {
                mailbox.arm(Some(Instant::now()));
            }
        }
        Ok(())
    }

    fn drive(self: &Arc<Self>) {
        let mut driver = {
            let mut mailbox = lock(&self.mailbox);
            let Some(driver) = mailbox.state.take() else {
                mailbox.notified = true;
                return;
            };
            driver
        };
        // Only the drainer owns the state, and no mutex is held when it wakes an exchange.
        for _ in 0..16 {
            let commands = {
                let mut mailbox = lock(&self.mailbox);
                mailbox.notified = false;
                std::mem::take(&mut mailbox.commands)
            };
            for command in commands {
                driver.command(command);
            }
            if !driver.tick(self) {
                let (commands, timer) = {
                    let mut mailbox = lock(&self.mailbox);
                    mailbox.closed = true;
                    mailbox.cancelling = None;
                    (std::mem::take(&mut mailbox.commands), mailbox.timer.take())
                };
                drop(timer);
                for command in commands {
                    driver.command(command);
                }
                return;
            }
            let mut mailbox = lock(&self.mailbox);
            if !mailbox.notified && mailbox.commands.is_empty() {
                if !driver.retiring {
                    mailbox.cancelling = None;
                }
                let next = driver.deadline(Instant::now);
                mailbox.state = Some(driver);
                mailbox.arm(next);
                return;
            }
        }
        let mut mailbox = lock(&self.mailbox);
        mailbox.state = Some(driver);
        mailbox.arm(Some(Instant::now()));
    }

    pub(super) async fn request(
        self: Arc<Self>,
        request: Request,
        replay: Replay,
    ) -> Result<Response, Error> {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        let session = Arc::clone(&self);
        let fields = qpack::encode_request(&request);
        let mut frame = h3::frame_header(1, fields.len());
        frame.extend(fields);
        let (sender, mut pending) = exchange::channel(request.method, move |event| {
            let _ = session.enqueue(Command::Flow(key, event));
        });
        let mut req = RequestStream::new(request.method, request.url, frame.into(), sender);
        req.replay = replay;
        if request.body.is_replayable() && request.body.len() == Some(0) {
            req.finish_with_head();
        }
        let upload_closed = req.upload_closed();
        self.enqueue(Command::Request(key, Box::new(req)))
            .map_err(|_| h3::UNPROCESSED)?;
        let mut upload = pin!(self.upload(key, request.body));
        let mut abort_upload = StopUpload {
            session: &self,
            key,
            armed: false,
        };
        let mut uploaded = upload_closed.is_none();
        let mut response = None;
        poll_fn(|cx| {
            if response.is_none()
                && let Poll::Ready(head) = Pin::new(&mut pending).poll(cx)
            {
                let head = head?;
                abort_upload.armed = !uploaded;
                if uploaded || head.status.get() >= 300 {
                    return Poll::Ready(Ok(head));
                }
                response = Some(head);
            }
            if !uploaded
                && let Some(upload_closed) = &upload_closed
                && let Poll::Ready(error) = upload_closed.poll(cx)
            {
                uploaded = true;
                if error != h3::UPLOAD_CLOSED {
                    return Poll::Ready(Err(error));
                }
            }
            if !uploaded && let Poll::Ready(result) = upload.as_mut().poll(cx) {
                uploaded = true;
                if let Err(error) = result
                    && error != h3::UPLOAD_CLOSED
                {
                    return Poll::Ready(Err(error));
                }
            }
            if uploaded {
                abort_upload.armed = false;
                if let Some(head) = response.take() {
                    return Poll::Ready(Ok(head));
                }
            }
            Poll::Pending
        })
        .await
    }

    async fn upload(self: &Arc<Self>, key: u64, mut body: Body) -> Result<(), Error> {
        let mut sent = 0u64;
        let len = body.len();
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            let mut chunk = chunk?;
            sent = sent.saturating_add(chunk.len() as u64);
            if len.is_some_and(|n| sent > n) {
                return Err(Error::new(
                    Kind::Protocol,
                    "HTTP/3 request exceeds content length",
                ));
            }
            while !chunk.is_empty() {
                let take = chunk.len().min(UPLOAD_CHUNK);
                self.upload_chunk(key, Some(chunk.split_to(take))).await?;
            }
        }
        if len.is_some_and(|len| len != sent) {
            return Err(Error::new(Kind::Protocol, "HTTP/3 truncated upload"));
        }
        self.upload_chunk(key, None).await
    }

    async fn upload_chunk(self: &Arc<Self>, key: u64, bytes: Option<Bytes>) -> Result<(), Error> {
        let credit = Arc::new(Signal::default());
        self.enqueue(Command::Upload(
            key,
            Upload {
                bytes,
                credit: Arc::clone(&credit),
            },
        ))
        .map_err(|_| h3::UPLOAD_CLOSED)?;
        credit.wait().await
    }
}

struct StopUpload<'a> {
    session: &'a Arc<Session>,
    key: u64,
    armed: bool,
}

impl Drop for StopUpload<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.session.enqueue(Command::StopUpload(self.key));
        }
    }
}

impl Mailbox {
    fn arm(&mut self, at: Option<Instant>) {
        if let Some(timer) = &self.timer {
            match (self.armed_at, at) {
                (armed, Some(at)) if armed.is_none_or(|armed| at < armed) => {
                    self.armed_at = Some(at);
                    timer.set(at);
                }
                (Some(_), None) => {
                    self.armed_at = None;
                    timer.cancel();
                }
                // An earlier callback rechecks the live QUIC deadlines. Let it
                // fire instead of reprogramming the OS timer on every receive.
                _ => {}
            }
        }
    }
}

impl Driver {
    fn deadline(&self, now: impl FnOnce() -> Instant) -> Option<Instant> {
        self.conn.timeout().map(|at| {
            if self.recv.is_none() || !self.batch.is_empty() {
                let now = now();
                let retry = now + UDP_RETRY;
                // A due ACK can stay pending while the socket is blocked.
                if at <= now { retry } else { at.min(retry) }
            } else {
                at
            }
        })
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Request(_, req) if self.failed || self.retiring => req.fail(h3::UNPROCESSED),
            Command::Request(key, req) => self.streams.request(key, req),
            Command::Upload(key, upload) => self.streams.upload(&mut self.conn, key, upload),
            Command::StopUpload(key) => self.streams.stop_upload(&mut self.conn, key),
            Command::Flow(key, event) => self.streams.control(&mut self.conn, key, event),
            Command::Retire => self.retiring = true,
            Command::Verified(result) => self.conn.verified(result),
        }
    }

    fn verified(&mut self, session: &Arc<Session>) {
        let result = self.conn.tls().verify_job();
        match result {
            Ok(Some(verify)) => {
                let weak = Arc::downgrade(session);
                if let Err(error) = rt::work(session.qos, move || {
                    let result = verify();
                    if let Some(session) = weak.upgrade() {
                        let _ = session.enqueue(Command::Verified(result));
                    }
                }) {
                    self.conn
                        .verified(Err(os_error(Kind::Tls, "QUIC certificate work", &error)));
                }
            }
            Ok(None) => self.conn.verified(Ok(())),
            Err(error) => self.conn.verified(Err(error)),
        }
    }

    fn tick(&mut self, session: &Arc<Session>) -> bool {
        let now = Instant::now();
        let mut can_start = false;
        let mut error = self.on_recv(now, Udp::recv).err();
        if error.is_none() {
            let now = Instant::now();
            if self.conn.timeout().is_some_and(|at| at <= now) {
                self.conn.on_timeout(now);
            }
            let events: Vec<_> = self.conn.events().collect();
            for event in events {
                if event == Event::HandshakeComplete {
                    self.verified(session);
                } else {
                    self.streams.event(&mut self.conn, event);
                }
            }
            if !self.conn.is_closing() {
                can_start = self.streams.start(&mut self.conn);
                self.streams.next_streams(&mut self.conn);
            }
            if self.retiring && self.streams.is_empty() && !self.conn.has_pending_uploads() {
                self.conn.close(0x100); // H3_NO_ERROR
            }
            error = self.flush_send(now, Udp::send).err();
        }
        if error.is_some() {
            self.conn.abandon();
        }
        if self.conn.is_closing() && !self.failed {
            self.failed = true;
            session.alive.store(false, Ordering::Release);
            let path_lost = matches!(
                self.conn.closed(),
                Some(
                    Closed::Idle
                        | Closed::Abandoned
                        | Closed::Reset
                        | Closed::Peer {
                            code: 0x100,
                            app: true,
                            ..
                        }
                        | Closed::Local {
                            code: 0x100,
                            app: true
                        }
                )
            );
            let error = error.unwrap_or_else(|| match self.conn.closed() {
                Some(Closed::Tls(error)) => *error,
                Some(Closed::Local { .. } | Closed::Peer { .. }) => {
                    Error::new(Kind::Protocol, "QUIC connection close")
                }
                _ => CLOSED,
            });
            let failure = if path_lost {
                Failure::PathLost(error)
            } else {
                Failure::Other(error)
            };
            self.streams.fail(&self.conn, failure);
            if !self.ready {
                let dial_failure =
                    if self.conn.closed() == Some(&Closed::Idle) && self.conn.heard_peer() {
                        DialFailure::Retry
                    } else {
                        DialFailure::Broken
                    };
                session.ready.finish(Err(dial_failure));
            }
        } else if can_start && !self.ready {
            self.ready = true;
            session.ready.finish(Ok(()));
        }
        if self.failed || !self.streams.accepting() {
            session.alive.store(false, Ordering::Release);
        }
        self.conn.timeout().is_some()
    }

    fn on_recv(
        &mut self,
        now: Instant,
        submit: impl FnOnce(&Udp, BytesMut, &Waker) -> io::Result<ResultSlot>,
    ) -> Result<(), Error> {
        let mut cx = Context::from_waker(&self.wake);
        let mut data = if let Some(recv) = &self.recv {
            let Poll::Ready(result) = recv.poll(&mut cx) else {
                return Ok(());
            };
            self.recv = None;
            match result {
                Ok(Done::Datagram {
                    mut data,
                    peer,
                    control,
                }) => {
                    if same_peer(peer, self.udp.peer()) {
                        let segment = udp::segment_size(&control, data.len());
                        self.receive_batch(&mut data, segment, now);
                    }
                    data
                }
                Err(error) if udp::lost(&error) => BytesMut::with_capacity(udp::MAX_COALESCED),
                Err(error) => return Err(os_error(Kind::Io, "QUIC receive", &error)),
                Ok(_) => return Err(Error::new(Kind::Io, "QUIC receive completion")),
            }
        } else {
            BytesMut::with_capacity(udp::MAX_COALESCED)
        };
        // Drain queued packets on this wake. Post one overlapped receive for the
        // next burst, or to yield to the pool when there is a sustained backlog.
        for _ in 0..64 {
            if self.conn.is_closing() {
                return Ok(());
            }
            match self.udp.try_recv(&mut data) {
                Ok(segment) => self.receive_batch(&mut data, segment, Instant::now()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if udp::lost(&error) => {}
                Err(error) => return Err(os_error(Kind::Io, "QUIC receive", &error)),
            }
        }
        if !self.conn.is_closing() {
            match submit(&self.udp, data, &self.wake) {
                Ok(recv) => self.recv = Some(recv),
                // With no receive pending, the deadline schedules another drain.
                Err(error) if udp::lost(&error) => {}
                Err(error) => return Err(os_error(Kind::Io, "QUIC receive", &error)),
            }
        }
        Ok(())
    }

    fn receive_batch(&mut self, data: &mut [u8], segment: usize, now: Instant) {
        for datagram in data.chunks_mut(segment) {
            self.conn.recv(datagram, now);
        }
    }

    fn flush_send(
        &mut self,
        now: Instant,
        mut send: impl FnMut(&mut Udp, &[u8], usize) -> io::Result<usize>,
    ) -> Result<(), Error> {
        if !self.batch.is_empty() {
            if self.conn.is_closing() {
                self.batch.clear();
                self.packet.clear();
            } else if !self.send_batch(&mut send)? {
                return Ok(());
            }
        }
        while !self.packet.is_empty() || self.conn.poll_transmit(&mut self.packet, now) {
            let len = self.packet.len();
            if !self.batch.is_empty()
                && (len > self.segment || self.batch.len() + len > udp::MAX_COALESCED)
                && !self.send_batch(&mut send)?
            {
                // The packet that ended the batch is already counted in flight too.
                return Ok(());
            }
            if self.batch.is_empty() {
                self.segment = len;
            }
            self.batch.extend_from_slice(&self.packet);
            self.packet.clear();
            if len < self.segment && !self.send_batch(&mut send)? {
                return Ok(());
            }
        }
        if !self.batch.is_empty() {
            self.send_batch(&mut send)?;
        }
        Ok(())
    }

    fn send_batch(
        &mut self,
        send: impl FnOnce(&mut Udp, &[u8], usize) -> io::Result<usize>,
    ) -> Result<bool, Error> {
        let consumed = send(&mut self.udp, &self.batch, self.segment)
            .map_err(|e| os_error(Kind::Io, "QUIC send", &e))?;
        if consumed == self.batch.len() {
            self.batch.clear();
            Ok(true)
        } else {
            self.batch.drain(..consumed);
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winsock::{
        quic::conn::tests::{established, exhaust_application_key},
        socket,
    };
    use std::net::{Ipv4Addr, UdpSocket};

    #[test]
    fn connected_datagrams_match_by_ip_and_port() {
        use std::net::{Ipv6Addr, SocketAddrV6};
        let ip: Ipv6Addr = "fe80::1".parse().unwrap();
        let peer = SocketAddrV6::new(ip, 443, 0, 4).into();
        assert!(same_peer(peer, SocketAddrV6::new(ip, 443, 1, 0).into()));
        assert!(!same_peer(peer, SocketAddrV6::new(ip, 444, 0, 4).into()));
    }

    fn test_session() -> Arc<Session> {
        Arc::new(Session {
            mailbox: Mutex::default(),
            ready: Signal::default(),
            alive: AtomicBool::new(true),
            next: AtomicU64::new(0),
            qos: Qos::Default,
        })
    }

    fn setup(conn: Conn) -> (Arc<Session>, Driver, UdpSocket) {
        socket::startup().unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let session = test_session();
        let driver = Driver {
            udp: Udp::connect(peer.local_addr().unwrap(), session.qos).unwrap(),
            conn,
            streams: Streams::default(),
            recv: None,
            packet: Vec::new(),
            batch: Vec::new(),
            segment: 0,
            wake: Waker::noop().clone(),
            ready: false,
            failed: false,
            retiring: false,
        };
        (session, driver, peer)
    }

    #[test]
    fn early_timer_fire_allows_the_same_deadline_to_be_armed_again() {
        let session = test_session();
        let deadline = Instant::now() + Duration::from_secs(60);
        lock(&session.mailbox).armed_at = Some(deadline);

        session.on_timer();
        let mut mailbox = lock(&session.mailbox);
        assert!(mailbox.armed_at.is_none());
        mailbox.timer = Some(Timer::new(session.qos, || {}).unwrap());
        mailbox.arm(Some(deadline));
        assert_eq!(mailbox.armed_at, Some(deadline));
    }

    #[test]
    fn recoverable_receive_submission_schedules_a_retry() {
        use windows_sys::Win32::Networking::WinSock as ws;

        let (conn, _) = established();
        let (_session, mut driver, _peer) = setup(conn);
        let now = Instant::now();
        for code in [ws::WSAECONNRESET, ws::WSAEMSGSIZE, ws::WSAENETRESET] {
            driver
                .on_recv(now, |_, _, _| Err(io::Error::from_raw_os_error(code)))
                .unwrap();
            assert!(driver.recv.is_none());
            assert_eq!(driver.deadline(|| now), Some(now + UDP_RETRY));
        }
        assert!(
            driver
                .on_recv(now, |_, _, _| Err(io::Error::from_raw_os_error(
                    ws::WSAENOTSOCK
                )))
                .is_err()
        );
        driver.on_recv(now, Udp::recv).unwrap();
        assert!(driver.recv.is_some());
        assert_eq!(driver.deadline(|| now), driver.conn.timeout());
    }

    #[test]
    fn next_drive_sends_the_blocked_tail_before_the_lookahead_packet() {
        let (conn, _) = established();
        let (_session, mut driver, _peer) = setup(conn);
        let now = Instant::now();
        driver.on_recv(now, Udp::recv).unwrap();
        driver.batch.extend_from_slice(b"aabbc");
        driver.segment = 2;
        driver.packet.extend_from_slice(b"ddd");

        driver
            .flush_send(now, |_, data, segment| {
                assert_eq!((data, segment), (&b"aabbc"[..], 2));
                Ok(2)
            })
            .unwrap();
        assert_eq!(driver.deadline(|| now), Some(now + UDP_RETRY));
        let due = driver.conn.timeout().unwrap();
        assert_eq!(driver.deadline(|| due), Some(due + UDP_RETRY));

        let mut datagrams = Vec::new();
        driver
            .flush_send(now + UDP_RETRY, |_, data, segment| {
                datagrams.extend(data.chunks(segment).map(<[u8]>::to_vec));
                Ok(data.len())
            })
            .unwrap();
        assert_eq!(&datagrams[..3], [b"bb".as_slice(), b"c", b"ddd"]);
        assert_eq!(driver.batch, b"", "the tail was sent");
        assert_eq!(driver.deadline(|| now), driver.conn.timeout());
    }

    #[test]
    fn closing_discards_the_blocked_tail() {
        let (conn, _) = established();
        let (_session, mut driver, _peer) = setup(conn);
        driver.batch.extend_from_slice(b"aa");
        driver.segment = 2;
        driver.packet.extend_from_slice(b"bbb");
        driver.conn.abandon();

        driver
            .flush_send(Instant::now(), |_, _, _| panic!("sent after close"))
            .unwrap();
        assert_eq!(driver.batch, b"", "close drops the batch");
        assert_eq!(driver.packet, b"", "close drops the packet");
    }

    #[test]
    fn a_pending_handshake_does_not_hold_up_the_other_address_family() {
        let v6 = "[::1]:443".parse().unwrap();
        let v4 = "127.0.0.1:443".parse().unwrap();
        let another_v6 = "[::2]:443".parse().unwrap();
        let pending = test_session();
        let available = test_session();
        let mut started = Vec::new();
        let connected = rt::block_on(Session::connect_addresses(
            vec![v6, another_v6, v4],
            Qos::Default,
            |peer| {
                started.push(peer);
                if peer == v6 {
                    Ok(Arc::clone(&pending))
                } else {
                    assert_eq!(peer, v4);
                    available.ready.finish(Ok(()));
                    Ok(Arc::clone(&available))
                }
            },
        ))
        .unwrap();
        assert!(Arc::ptr_eq(&connected, &available));
        assert_eq!(started, [v6, v4]);
    }

    #[test]
    fn terminal_send_settles_a_dial_before_publishing_readiness() {
        let (mut conn, _) = established();
        exhaust_application_key(&mut conn);
        let (session, mut driver, _peer) = setup(conn);
        driver.tick(&session);
        assert!(matches!(
            session.ready.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(_))
        ));
        assert!(!session.is_open());
    }
}
