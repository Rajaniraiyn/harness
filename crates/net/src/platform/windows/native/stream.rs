//! A byte stream over a [`Socket`], plain or TLS, with one plaintext receive
//! buffer the protocol layers parse in place and split body chunks off
//! (zero-copy for plain TCP; TLS records are decrypted in place in a
//! ciphertext buffer and their plaintext appended to it, one copy).

use std::future::poll_fn;
use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::BytesMut;

use super::super::Origin;
use super::pool::Lease;
use super::tcp::Socket;
use super::tls::{self, Alpn, Credential, Open, Sizes, Sspi};
use crate::error::NetError;

/// Receive sizing: start small (small responses allocate little), double
/// while reads come back full (bulk transfer), halve when they shrink.
/// Plaintext lands straight in `rx` (large reads amortise the syscall);
/// TLS reads batch records into a buffer that is decrypted in place and
/// copied out, so a cache-sized cap wins there.
const MIN_READ: usize = 16 * 1024;
const MAX_PLAIN_READ: usize = 512 * 1024;
const MAX_TLS_READ: usize = 128 * 1024;

fn next_read(cur: usize, got: usize, offered: usize, max: usize) -> usize {
    if got >= offered {
        (cur * 2).min(max)
    } else if got < cur / 4 {
        (cur / 2).max(MIN_READ)
    } else {
        cur
    }
}
/// TLS bodies are sealed and sent this much at a time, so the write
/// buffer never grows to the body's size.
pub(crate) const WRITE_WINDOW: usize = 64 * 1024;
/// Write buffers above this (a window plus record overhead) are released
/// after a flush.
const KEEP_WRITE: usize = WRITE_WINDOW + WRITE_WINDOW / 4;

struct TlsState {
    rec: Sspi,
    sizes: Sizes,
    /// Ciphertext not yet opened (`crx[..]`, front = next record).
    crx: Vec<u8>,
    /// Post-handshake replies waiting to go out.
    reply: Vec<u8>,
    /// `close_notify` received.
    closed: bool,
}

impl TlsState {
    fn new(rec: Sspi, leftover: Vec<u8>) -> Self {
        Self {
            sizes: rec.sizes(),
            rec,
            crx: leftover,
            reply: Vec::new(),
            closed: false,
        }
    }
}

/// A connected transport stream.
pub(crate) struct Conn {
    sock: Socket,
    tls: Option<TlsState>,
    /// Plaintext received and not yet consumed.
    pub(crate) rx: BytesMut,
    /// Outgoing bytes (sealed for TLS) not yet sent.
    wbuf: Vec<u8>,
    alpn: Alpn,
    /// Current receive size (see [`next_read`]).
    read: usize,
    /// The origin's connection slot this one holds (pooled requests only).
    pub(crate) lease: Option<Lease>,
    /// A proxy that forwards plain HTTP requests (absolute-form targets).
    pub(crate) forward: Option<Origin>,
    /// Bytes handed to the socket so far: a request none of whose bytes
    /// went out cannot have reached the peer.
    pub(crate) sent: u64,
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn")
            .field("tls", &self.tls.is_some())
            .field("alpn", &self.alpn)
            .field("rx", &self.rx.len())
            .finish_non_exhaustive()
    }
}

impl Conn {
    /// Plain TCP over a connected socket.
    pub(crate) fn plain(sock: Socket) -> Self {
        Self {
            sock,
            tls: None,
            rx: BytesMut::new(),
            wbuf: Vec::new(),
            alpn: Alpn::Http1,
            read: MIN_READ,
            lease: None,
            forward: None,
            sent: 0,
        }
    }

    /// TLS to `host` over this (plain, drained) stream, offering `offer`.
    pub(crate) async fn start_tls(
        &mut self,
        cred: &Arc<Credential>,
        host: &str,
        offer: Alpn,
    ) -> Result<(), NetError> {
        debug_assert!(
            self.tls.is_none() && self.rx.is_empty() && self.wbuf.is_empty(),
            "TLS starts on a fresh, drained stream"
        );
        let (session, leftover) = tls::handshake(&self.sock, cred, host, offer).await?;
        self.alpn = session.alpn();
        self.tls = Some(TlsState::new(Sspi::new(session), leftover));
        Ok(())
    }

    pub(crate) fn alpn(&self) -> Alpn {
        self.alpn
    }

    /// Idle-connection liveness check (see [`Socket::is_stale`]).
    pub(crate) fn is_stale(&self) -> bool {
        !self.rx.is_empty() || self.sock.is_stale()
    }

    /// A parked connection became unusable; else `cx` is woken when it may
    /// have (see [`Socket::poll_closed`]).
    pub(crate) fn poll_closed(&self, cx: &mut Context<'_>) -> bool {
        !self.rx.is_empty() || self.sock.poll_closed(cx)
    }

    /// Receive more plaintext into `rx`. `Ok(n > 0)` = bytes appended,
    /// `Ok(0)` = clean end of stream.
    pub(crate) fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        self.trim();
        let Some(t) = &mut self.tls else {
            self.rx.reserve(self.read);
            let spare = self.rx.spare_capacity_mut();
            let offered = spare.len().min(self.read);
            let n = std::task::ready!(self.sock.poll_recv(cx, &mut spare[..offered]))?;
            // SAFETY: `recv` initialized `n` bytes of the spare capacity.
            unsafe { self.rx.set_len(self.rx.len() + n) };
            self.read = next_read(self.read, n, offered, MAX_PLAIN_READ);
            return Poll::Ready(Ok(n));
        };
        loop {
            let got = open_all(t, &mut self.rx).map_err(io::Error::other)?;
            if !t.reply.is_empty() {
                // Rare (KeyUpdate / renegotiation): queue behind pending writes.
                self.wbuf.append(&mut t.reply);
                let _ = try_flush(&self.sock, &mut self.wbuf);
            }
            if got > 0 {
                return Poll::Ready(Ok(got));
            }
            if t.closed {
                return Poll::Ready(Ok(0));
            }
            t.crx.reserve(self.read);
            let spare = t.crx.spare_capacity_mut();
            let offered = spare.len().min(self.read);
            let n = std::task::ready!(self.sock.poll_recv(cx, &mut spare[..offered]))?;
            self.read = next_read(self.read, n, offered, MAX_TLS_READ);
            if n == 0 {
                // TCP FIN without close_notify: truncation unless framing says otherwise.
                return Poll::Ready(Ok(0));
            }
            // SAFETY: `recv` initialized `n` bytes of the spare capacity.
            unsafe { t.crx.set_len(t.crx.len() + n) };
        }
    }

    /// Queue `data` for sending (sealed into records for TLS).
    pub(crate) fn queue(&mut self, data: &[u8]) -> Result<(), NetError> {
        self.queue_with(data.len(), |off, dst| {
            dst.copy_from_slice(&data[off..off + dst.len()]);
        })
    }

    /// Queue `len` bytes produced in place by `fill(offset, dst)` (called
    /// once per record for TLS, once for plain TCP): framing such as
    /// WebSocket masking writes straight into the outgoing record.
    pub(crate) fn queue_with(
        &mut self,
        len: usize,
        mut fill: impl FnMut(usize, &mut [u8]),
    ) -> Result<(), NetError> {
        let Some(t) = &mut self.tls else {
            let at = self.wbuf.len();
            self.wbuf.resize(at + len, 0);
            fill(0, &mut self.wbuf[at..]);
            return Ok(());
        };
        let Sizes {
            header,
            trailer,
            max_plaintext,
        } = t.sizes;
        // One allocation for every record of this write (growing per record
        // would reallocate a window-sized buffer several times per request).
        let per = max_plaintext.max(1);
        self.wbuf
            .reserve(len + len.div_ceil(per) * (header + trailer));
        let mut off = 0;
        while off < len {
            let n = (len - off).min(per);
            let at = self.wbuf.len();
            self.wbuf.resize(at + header + n + trailer, 0);
            fill(off, &mut self.wbuf[at + header..at + header + n]);
            let sealed = t.rec.seal(&mut self.wbuf[at..], n)?;
            self.wbuf.truncate(at + sealed);
            off += n;
        }
        Ok(())
    }

    /// Bytes queued and not yet sent.
    pub(crate) fn pending_write(&self) -> usize {
        self.wbuf.len()
    }

    /// Send everything queued.
    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut at = 0;
        let r = loop {
            if at == self.wbuf.len() {
                break Poll::Ready(Ok(()));
            }
            match self.sock.poll_send(cx, &self.wbuf[at..]) {
                Poll::Ready(Ok(0)) => break Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(n)) => {
                    at += n;
                    self.sent += n as u64;
                }
                Poll::Ready(Err(e)) => break Poll::Ready(Err(e)),
                Poll::Pending => break Poll::Pending,
            }
        };
        self.wbuf.drain(..at);
        if self.wbuf.is_empty() && self.wbuf.capacity() > KEEP_WRITE {
            self.wbuf = Vec::new();
        }
        r
    }

    pub(crate) async fn flush(&mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    /// Queue + flush (anything already queued leads the first write); a
    /// plain large `data` goes to the socket without a copy, a TLS one is
    /// sealed and sent [`WRITE_WINDOW`] at a time.
    pub(crate) async fn write_all(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.tls.is_none() && data.len() > KEEP_WRITE {
            self.flush().await?;
            let mut rest = data;
            while !rest.is_empty() {
                let n = poll_fn(|cx| self.sock.poll_send(cx, rest)).await?;
                if n == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero).into());
                }
                self.sent += n as u64;
                rest = &rest[n..];
            }
            return Ok(());
        }
        let mut rest = data;
        loop {
            let (now, later) = rest.split_at(rest.len().min(WRITE_WINDOW));
            self.queue(now)?;
            self.flush().await?;
            if later.is_empty() {
                return Ok(());
            }
            rest = later;
        }
    }

    /// Release receive buffers a bulk transfer grew, once drained and the
    /// read size has dropped back (cheap check, run before each fill).
    fn trim(&mut self) {
        let keep = 2 * self.read;
        if self.rx.is_empty() && self.rx.capacity() > keep {
            self.rx = BytesMut::new();
        }
        if let Some(t) = &mut self.tls
            && t.crx.is_empty()
            && t.crx.capacity() > keep
        {
            t.crx = Vec::new();
        }
    }

    /// Going idle (keep-alive pool): start the next response small and
    /// hold no grown buffers meanwhile.
    pub(crate) fn park(&mut self) {
        self.read = MIN_READ;
        self.trim();
        if self.wbuf.is_empty() {
            self.wbuf = Vec::new();
        }
    }

    /// Best-effort graceful close: `close_notify`, then FIN.
    pub(crate) fn shutdown(&mut self) {
        if let Some(t) = &mut self.tls {
            let mut out = Vec::new();
            t.rec.close_notify(&mut out);
            self.wbuf.append(&mut out);
        }
        let _ = try_flush(&self.sock, &mut self.wbuf);
        self.sock.shutdown_send();
    }

    /// Stop both directions and release TLS and receive state.
    pub(crate) fn abort(&mut self) {
        self.sock.shutdown_both();
        self.rx = BytesMut::new();
        self.tls = None;
        // Leave any queued write for its pending flush to observe the shutdown.
    }
}

/// Open every complete record in `t.crx`, appending plaintext to `rx`.
/// Returns the plaintext byte count.
fn open_all(t: &mut TlsState, rx: &mut BytesMut) -> Result<usize, NetError> {
    let mut pos = 0;
    let mut got = 0;
    while pos < t.crx.len() && !t.closed {
        match t.rec.open(&mut t.crx[pos..], &mut t.reply)? {
            Open::Incomplete => break,
            Open::Closed => t.closed = true,
            Open::Data { used, plain } => {
                if !plain.is_empty() {
                    rx.extend_from_slice(&t.crx[pos + plain.start..pos + plain.end]);
                    got += plain.len();
                }
                if used == 0 {
                    break;
                }
                pos += used;
            }
        }
    }
    t.crx.drain(..pos);
    Ok(got)
}

/// Send what the socket takes right now (no readiness wait, so no waker is
/// registered over the owning task's).
fn try_flush(sock: &Socket, wbuf: &mut Vec<u8>) -> io::Result<()> {
    let mut at = 0;
    let r = loop {
        if at == wbuf.len() {
            break Ok(());
        }
        match sock.try_send(&wbuf[at..]) {
            Ok(n) if n > 0 => at += n,
            Ok(_) => break Err(io::ErrorKind::WriteZero.into()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    wbuf.drain(..at);
    r
}
