//! One client QUIC v1 connection as a sans-I/O state machine: datagrams go
//! in ([`Conn::recv`]), datagrams come out ([`Conn::poll_transmit`]), time
//! is passed in, and one deadline ([`Conn::timeout`]) covers loss
//! detection, probes and the idle timer. The driver owns the socket.
//!
//! Scope: three packet-number spaces with ACK ranges, CRYPTO reassembly
//! into `SChannel`, RFC 9002 loss detection and PTO (with the client's
//! anti-deadlock probe), `NewReno` congestion control with `HyStart++`
//! (RFC 9406) leaving slow start on a growing round trip and persistent
//! congestion collapsing the window (RFC 9002 §7.6), connection and stream
//! flow control, Retry, peer-initiated key updates, idle timeout,
//! `CONNECTION_CLOSE`, stateless reset, one DPLPMTUD probe (lost after its
//! own deadline too), `ACK_FREQUENCY` and a reordering threshold that
//! adapts (undoing a spurious window cut, per recovery episode). A packet
//! protection failure after its frames left their queues ends the
//! connection: those frames would otherwise be lost to retransmission.
//! The client's connection ID is zero-length (one connected socket per
//! connection), so it never issues IDs and does not migrate; it does
//! rotate and retire the server's.

#![expect(
    clippy::fn_params_excessive_bools,
    clippy::struct_excessive_bools,
    reason = "QUIC wire flags (FIN, application close, key phase) are booleans on the wire"
)]

use std::collections::VecDeque;

use super::vecmap::VecMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};

use super::crypto::{self, DirKeys, PacketKey, Phase, TAG};
use super::frame::{self, Frame, PROTOCOL_VIOLATION};
use super::hystart::HyStart;
use super::packet::{self, LongType, MIN_INITIAL, Reader};
use super::params::{self, Local, Peer};
use super::tls::{Credential, Level, Progress, Tls};
use crate::{Error, Kind};

/// Datagram size we start with (the QUIC minimum, RFC 9000 §14).
pub(crate) const MAX_DATAGRAM: usize = 1200;
/// The one larger size DPLPMTUD (RFC 9000 §14.3, RFC 8899) tries: a
/// 1500-byte MTU less IPv6 + UDP headers, so it holds on either family.
pub(crate) const PROBE_DATAGRAM: usize = 1452;
/// Transport error for a key update out of turn or that cannot follow
/// (RFC 9000 §20.1).
const KEY_UPDATE_ERROR: u64 = 0x0e;
const INITIAL_RTT: Duration = Duration::from_millis(333);
const GRANULARITY: Duration = Duration::from_millis(1);
const PACKET_THRESHOLD: u64 = 3;
/// The most the packet threshold grows to on a reordering path.
const MAX_REORDER: u64 = 32;
/// Packets declared lost that an ACK may still show were only late.
const LOST_KEPT: usize = 64;
const INITIAL_WINDOW: u64 = 10 * MAX_DATAGRAM as u64;
const MIN_WINDOW: u64 = 2 * MAX_DATAGRAM as u64;
/// RFC 9002 §7.6.1: persistent congestion spans this many PTO periods.
const PERSISTENT_CONGESTION_THRESHOLD: u32 = 3;
/// ACK ranges remembered per space (older ones are dropped: the peer
/// stops retransmitting what it saw acknowledged).
const MAX_ACK_RANGES: usize = 32;
/// Out-of-order holes one reassembly buffer may hold (a loss burst of
/// that many packets inside one stream window).
const MAX_HOLES: usize = 128;
/// Undecryptable packets kept until their keys arrive.
const MAX_BUFFERED: usize = 8;
/// Server connection IDs we hold at once (our `active_connection_id_limit`,
/// left at its default).
// RFC 9001 section 6.6. Reserve the last use for CONNECTION_CLOSE.
const AES_GCM_PACKET_LIMIT: u64 = 1 << 23;

const CID_LIMIT: usize = 2;
const RETIRING_CID_LIMIT: usize = CID_LIMIT * 4;
const CONNECTION_ID_LIMIT_ERROR: u64 = 0x09;
/// Not an error code: the frame could not be taken now, so the packet
/// is dropped unacknowledged (the peer retransmits it).
const UNACKED: u64 = u64::MAX;
/// How long a lone 1-RTT packet waits for its ACK: below the default
/// `max_ack_delay` (25 ms) we announce by omission.
const ACK_DELAY: Duration = Duration::from_millis(20);
/// Our ack-delay exponent (default 3: microseconds / 8).
const ACK_DELAY_EXPONENT: u32 = 3;
/// `ACK_FREQUENCY` frame type (draft-ietf-quic-ack-frequency).
const ACK_FREQUENCY: u64 = 0xaf;

/// Connection-level events for the layer above, drained with
/// [`Conn::events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// The handshake completed: the certificate needs verification
    /// ([`Conn::verified`]) before streams send.
    HandshakeComplete,
    /// New data or FIN (or a reset) on a stream.
    Readable(u64),
    /// Flow-control credit or acknowledged data freed send room.
    Writable(u64),
    /// The peer opened a unidirectional stream.
    NewUni(u64),
    /// More bidirectional streams may be opened.
    StreamsAvailable,
}

/// Queue `e` unless it repeats the last one (a receive batch's packets of
/// one stream make one `Readable`, not one per frame).
fn push_event(events: &mut Vec<Event>, e: Event) {
    if events.last() != Some(&e) {
        events.push(e);
    }
}

/// Why the connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Closed {
    /// Idle timeout (or the handshake never finished).
    Idle,
    /// The peer closed (`app` = application error space).
    Peer {
        code: u64,
        app: bool,
        reason: String,
    },
    /// We closed (transport or application error).
    Local { code: u64, app: bool },
    /// TLS or crypto failure.
    Tls(Error),
    /// The server answered with Version Negotiation.
    Version,
    /// A stateless reset: the server lost the connection's state.
    Reset,
    /// The socket failed under it ([`Conn::abandon`]).
    Abandoned,
}

/// Something to retransmit if the packet carrying it is lost.
#[derive(Debug, Clone, Copy)]
enum Retx {
    Crypto {
        off: u64,
        len: u32,
    },
    Stream {
        id: u64,
        off: u64,
        len: u32,
        fin: bool,
    },
    MaxData,
    MaxStreamData(u64),
    MaxStreamsUni,
    ResetStream {
        id: u64,
        code: u64,
        final_size: u64,
    },
    StopSending {
        id: u64,
        code: u64,
    },
    RetireConnectionId(u64),
    /// The `ACK_FREQUENCY` request (re-sent as currently wanted).
    AckFrequency,
}

/// An ack-eliciting packet in flight (ACK-only packets are not kept).
#[derive(Debug)]
struct PreviousRx {
    key: PacketKey,
    before: u64,
    until: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RxPhase {
    Current,
    Previous,
    Next,
}

#[derive(Debug)]
struct Sent {
    pn: u64,
    time: Instant,
    size: u64,
    frames: Vec<Retx>,
}

/// What undoing a recovery episode's window cut restores ([`Conn::spurious`]).
#[derive(Debug, Clone, Copy)]
struct Undo {
    cwnd: u64,
    ssthresh: u64,
    /// The episode's losses not yet shown to be late arrivals.
    left: u32,
}

/// Bytes an Initial packet's header takes with a `dcid_len`-byte
/// destination ID, an empty source ID and a `token_len`-byte token (the
/// 2-byte Length and a 4-byte packet number, the most we use).
fn initial_header_len(dcid_len: usize, token_len: usize) -> usize {
    1 + 4 + 1 + dcid_len + 1 + packet::varint_len(token_len as u64) + token_len + 2 + 4
}

/// Room an Initial must keep after its header for frames (a CRYPTO frame
/// with some bytes, or our `CONNECTION_CLOSE`).
const MIN_INITIAL_ROOM: usize = 64;

/// Contiguous reassembly of an offset-addressed byte stream.
#[derive(Debug, Default)]
struct Recv {
    /// Offset of `ready[0]`.
    base: u64,
    /// In-order bytes not yet taken.
    ready: BytesMut,
    /// Out-of-order segments past `base + ready.len()`: (offset, bytes),
    /// ascending and disjoint, at most [`MAX_HOLES`].
    pending: Vec<(u64, BytesMut)>,
    /// Highest offset seen (flow control).
    highest: u64,
}

impl Recv {
    fn end(&self) -> u64 {
        self.base + self.ready.len() as u64
    }

    /// Add `data` at `off`. Segments are kept disjoint (overlap is
    /// trimmed, neighbours merge), so what is held never exceeds the window
    /// granted. `false`: refused, the frame would open a new hole past
    /// [`MAX_HOLES`]; the caller leaves the packet unacknowledged and the
    /// peer sends it again. Data that touches the read offset or an
    /// existing segment is always taken, so filling holes cannot stall.
    fn insert(&mut self, off: u64, data: &[u8]) -> bool {
        let end = off + data.len() as u64;
        let have = self.end();
        if end <= have {
            return true;
        }
        let (off, data) = if off < have {
            (have, &data[(have - off) as usize..])
        } else {
            (off, data)
        };
        let i = self.pending.partition_point(|p| p.0 < off);
        let before = i
            .checked_sub(1)
            .filter(|&j| self.pending[j].0 + self.pending[j].1.len() as u64 >= off);
        let touches =
            off == have || before.is_some() || self.pending.get(i).is_some_and(|p| p.0 <= end);
        if !touches && self.pending.len() >= MAX_HOLES {
            return false;
        }
        self.highest = self.highest.max(end);
        // Merge into one segment from `start`: the predecessor (or the
        // in-order bytes), the new data, every successor it reaches.
        let first = before.unwrap_or(i);
        let (start, mut seg) = match before {
            Some(j) => (self.pending[j].0, std::mem::take(&mut self.pending[j].1)),
            None if off == have => (self.base, std::mem::take(&mut self.ready)),
            None => (off, BytesMut::new()),
        };
        let seg_end = start + seg.len() as u64;
        if end > seg_end {
            seg.extend_from_slice(&data[(seg_end - off) as usize..]);
        }
        let mut last = before.map_or(i, |j| j + 1);
        while let Some((o, next)) = self.pending.get(last) {
            let cur = start + seg.len() as u64;
            if *o > cur {
                break;
            }
            let next_end = o + next.len() as u64;
            if next_end > cur {
                seg.extend_from_slice(&next[(cur - o) as usize..]);
            }
            last += 1;
        }
        self.pending.drain(first..last);
        if start == self.base {
            self.ready = seg;
        } else {
            self.pending.insert(first, (start, seg));
        }
        true
    }

    /// Take at most the requested prefix, preserving the remaining reassembly buffer.
    fn take_bounded(&mut self, limit: usize) -> Bytes {
        let n = limit.min(self.ready.len());
        self.base += n as u64;
        if n == self.ready.len() {
            std::mem::take(&mut self.ready).freeze()
        } else {
            self.ready.split_to(n).freeze()
        }
    }

    #[cfg(test)]
    fn take(&mut self) -> Bytes {
        self.take_bounded(usize::MAX)
    }

    /// Drop the first `n` in-order bytes.
    fn consume(&mut self, n: usize) {
        self.ready.advance(n);
        self.base += n as u64;
    }
}

/// Insert `(lo, hi)` into inclusive ranges kept highest first and merged.
fn add_range(ranges: &mut Vec<(u64, u64)>, lo: u64, hi: u64) {
    let mut lo = lo;
    let mut hi = hi;
    let mut i = 0;
    while i < ranges.len() {
        let (a, b) = ranges[i];
        if b + 1 < lo {
            break; // strictly below: insert here
        }
        if a > hi + 1 {
            i += 1;
            continue;
        }
        lo = lo.min(a);
        hi = hi.max(b);
        ranges.remove(i);
    }
    ranges.insert(i, (lo, hi));
}

fn in_ranges(ranges: &[(u64, u64)], v: u64) -> bool {
    ranges.iter().any(|&(a, b)| a <= v && v <= b)
}

#[derive(Debug, Default)]
struct Space {
    tx: Option<DirKeys>,
    rx: Option<DirKeys>,
    next_pn: u64,
    rx_largest: Option<u64>,
    rx_largest_at: Option<Instant>,
    rx_ranges: Vec<(u64, u64)>,
    /// Packet numbers below this fell out of `rx_ranges`: treated as seen.
    rx_floor: u64,
    /// An ACK is due now.
    ack_pending: bool,
    /// One ack-eliciting packet arrived in order since our last ACK: ACK
    /// by then (`max_ack_delay`) unless a packet we send first carries it.
    ack_deadline: Option<Instant>,
    crypto_tx: Vec<u8>,
    crypto_sent: u64,
    crypto_lost: Vec<(u64, u64)>,
    crypto_rx: Recv,
    sent: VecDeque<Sent>,
    largest_acked: Option<u64>,
    loss_time: Option<Instant>,
    last_eliciting: Option<Instant>,
    /// Packets to send regardless of congestion (PTO probes).
    probes: u8,
    /// Undecryptable packets waiting for keys.
    buffered: Vec<Vec<u8>>,
}

impl Space {
    fn has_crypto(&self) -> bool {
        !self.crypto_lost.is_empty() || self.crypto_sent < self.crypto_tx.len() as u64
    }
}

/// A stream's unacknowledged + unsent bytes: the writer's buffers as
/// given, never copied until a packet takes them (a 10 MiB request body is
/// the caller's `Bytes`, not a second and third copy). Freeing the
/// acknowledged prefix drops or trims front buffers, O(1) each.
#[derive(Debug, Default)]
struct TxQueue {
    chunks: VecDeque<Bytes>,
    len: usize,
}

impl TxQueue {
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, b: Bytes) {
        if !b.is_empty() {
            self.len += b.len();
            self.chunks.push_back(b);
        }
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    /// Drop the first `n` bytes (acknowledged).
    fn advance(&mut self, n: usize) {
        let mut n = n.min(self.len);
        self.len -= n;
        while n > 0 {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            if front.len() > n {
                front.advance(n);
                break;
            }
            n -= front.len();
            self.chunks.pop_front();
        }
    }

    /// Append bytes `from..from + n` to `out`.
    fn copy_to(&self, out: &mut Vec<u8>, mut from: usize, mut n: usize) {
        for c in &self.chunks {
            if n == 0 {
                break;
            }
            if from >= c.len() {
                from -= c.len();
                continue;
            }
            let k = (c.len() - from).min(n);
            out.extend_from_slice(&c[from..from + k]);
            from = 0;
            n -= k;
        }
    }
}

/// One stream's state (both halves; a unidirectional stream uses one).
#[derive(Debug, Default)]
struct Stream {
    /// Unacknowledged + unsent bytes from `tx_base`.
    tx: TxQueue,
    tx_base: u64,
    /// Next new offset to send.
    tx_next: u64,
    tx_fin: bool,
    tx_fin_sent: bool,
    /// The packet carrying FIN was acknowledged (or the half was reset);
    /// with [`Stream::sent_all`], the send half is done.
    tx_fin_acked: bool,
    tx_lost: Vec<(u64, u64)>,
    tx_acked: Vec<(u64, u64)>,
    /// Peer's `MAX_STREAM_DATA`.
    tx_max: u64,
    rx: Recv,
    rx_fin: Option<u64>,
    rx_reset: Option<u64>,
    /// `MAX_STREAM_DATA` we advertised.
    rx_max: u64,
    /// Bytes the application took.
    rx_taken: u64,
    /// The reader saw FIN / reset and is done with the receive half.
    rx_done: bool,
}

impl Stream {
    /// Drop what is buffered for the reader; returns the bytes to credit
    /// back to the connection window (all the peer sent so far).
    fn discard_rx(&mut self) -> u64 {
        let n = self.rx.highest.saturating_sub(self.rx_taken);
        self.rx_taken = self.rx.highest;
        self.rx.base = self.rx.highest;
        self.rx.ready = BytesMut::new();
        self.rx.pending.clear();
        n
    }

    /// Every byte and the FIN acknowledged (or the half reset): a FIN may
    /// be acknowledged before earlier bytes still to be retransmitted.
    fn sent_all(&self) -> bool {
        self.tx_fin_acked && self.tx.is_empty()
    }

    /// Abandon the send half: `RESET_STREAM` with the final size sent so far.
    fn reset_send(&mut self, id: u64, code: u64) -> Option<Retx> {
        if self.sent_all() {
            return None;
        }
        // Nothing below `tx_next` is sent again (late losses included).
        self.tx.clear();
        self.tx_base = self.tx_next;
        self.tx_lost.clear();
        self.tx_fin = true;
        self.tx_fin_sent = true;
        self.tx_fin_acked = true;
        Some(Retx::ResetStream {
            id,
            code,
            final_size: self.tx_next,
        })
    }

    /// The first lost range still unacknowledged, trimmed to `tx_base`: a
    /// range lost twice (PTO probes requeue without removing) may since
    /// have been acknowledged through its other copy.
    fn next_lost(&mut self) -> Option<(u64, u64)> {
        while let Some(r) = self.tx_lost.first_mut() {
            r.0 = r.0.max(self.tx_base);
            if r.0 < r.1 {
                return Some(*r);
            }
            self.tx_lost.remove(0);
        }
        None
    }

    fn has_tx(&self) -> bool {
        !self.tx_lost.is_empty()
            || self.tx_next < self.tx_base + self.tx.len() as u64
            || (self.tx_fin && !self.tx_fin_sent)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    Handshake,
    /// Handshake complete, certificate verification pending.
    Verifying,
    Established,
    /// Sending `CONNECTION_CLOSE`, then gone.
    Closing,
    Closed,
}

/// A client QUIC connection.
#[derive(Debug)]
pub(crate) struct Conn {
    state: State,
    closed: Option<Closed>,
    close_frame: Option<(u64, bool)>,
    tls: Tls,
    local: Local,
    peer: Peer,
    /// Destination connection ID (the server's, once it chose one).
    dcid: Vec<u8>,
    original_dcid: Vec<u8>,
    retry_scid: Option<Vec<u8>>,
    token: Vec<u8>,
    server_scid: Option<Vec<u8>>,
    /// Sequence number of `dcid` (0: the handshake's) and its stateless
    /// reset token.
    dcid_seq: u64,
    reset_token: Option<[u8; 16]>,
    /// Further server IDs (sequence, ID, reset token) and the retire floor.
    spare_cids: Vec<(u64, Vec<u8>, [u8; 16])>,
    retire_prior_to: u64,
    retiring_cids: Vec<u64>,
    spaces: [Space; 3],
    confirmed: bool,
    key_phase: bool,
    previous_rx: Option<PreviousRx>,
    next_rx: Option<Phase>,
    // RTT (RFC 9002 §5).
    latest_rtt: Duration,
    smoothed_rtt: Option<Duration>,
    rttvar: Duration,
    min_rtt: Duration,
    pto_count: u32,
    // NewReno.
    cwnd: u64,
    ssthresh: u64,
    /// Congestion avoidance: bytes acknowledged toward the next datagram of
    /// window (one per window acknowledged, however small each ACK).
    ca_acked: u64,
    in_flight: u64,
    /// The most in flight since the last transmit pass ended: the window
    /// use the ACKs that arrive before the next one judge (a receive batch
    /// of ACKs drains `in_flight` before anything is sent again).
    peak_flight: u64,
    recovery_start: Option<Instant>,
    hystart: HyStart,
    /// Packet reordering threshold, application space (RFC 9002 §6.1.1:
    /// 3, raised to the reordering an ACK proved; see [`Self::spurious`]).
    reorder: u64,
    /// Recently declared-lost 1-RTT packets: (number, largest acknowledged
    /// when declared, recovery episode), oldest first, at most
    /// [`LOST_KEPT`].
    lost_recent: VecDeque<(u64, u64, u32)>,
    /// Recovery episodes so far: losses are told apart by theirs, so a
    /// late arrival from an earlier episode cannot undo the current one.
    episode: u32,
    /// The current episode's undo: the window before it, and how many of
    /// its losses are not yet shown to be late arrivals (once none is
    /// left, it was reordering and the window is restored).
    undo: Option<Undo>,
    /// When the first RTT sample was taken: persistent congestion counts
    /// only packets sent after it (RFC 9002 §7.6.2).
    first_sample: Option<Instant>,
    /// The packets one ACK acknowledged or declared lost, a buffer kept
    /// across ACKs (no allocation per ACK).
    spent: Vec<Sent>,
    // Flow control.
    tx_max_data: u64,
    tx_data: u64,
    rx_max_data: u64,
    rx_data_taken: u64,
    rx_data_highest: u64,
    max_data_pending: bool,
    max_stream_data_pending: Vec<u64>,
    control_pending: Vec<Retx>,
    path_response: Option<[u8; 8]>,
    streams: VecMap<u64, Stream>,
    send_queue: VecDeque<u64>,
    next_bidi: u64,
    next_uni: u64,
    peer_max_bidi: u64,
    peer_max_uni: u64,
    peer_uni_opened: u64,
    rx_max_uni: u64,
    max_streams_uni_pending: bool,
    events: Vec<Event>,
    idle_deadline: Option<Instant>,
    /// An ack-eliciting packet went out since the last receive (idle rule).
    sent_since_recv: bool,
    /// Datagram size in use; the outstanding PMTU probe (packet number,
    /// size); whether probing is over (adopted, lost or not tried).
    mtu: usize,
    /// The PMTU probe out: its number, size, and when it counts as lost if
    /// no later packet has shown that (RFC 8899 §5.1: the probe timer).
    mtu_probe: Option<(u64, usize, Instant)>,
    mtu_done: bool,
    /// What the server was asked to acknowledge less often by
    /// (`ACK_FREQUENCY`, when it takes them): see [`AckFrequency`].
    ack_freq: AckFrequency,
}

/// The ack-eliciting threshold asked of the server: it acknowledges every
/// `threshold + 1`-th packet (RFC 9000: every second) and after its
/// `max_ack_delay` at the latest. A quarter of the congestion window
/// between ACKs keeps the window clocked (four ACKs a round trip) while a
/// bulk upload's ACK count, and the driver wakes they cost, drop with the
/// window (up to 128x). Steps of 2^n - 1, so the request changes only when
/// the window doubles or halves.
#[derive(Debug)]
struct AckFrequency {
    /// The threshold asked for (1: the RFC 9000 default, nothing sent).
    threshold: u64,
    /// Sequence number of the next frame.
    seq: u64,
    /// A frame (new or lost) is due.
    pending: bool,
}

/// Highest ack-eliciting threshold asked for (an ACK every 256 packets,
/// ~370 KB: a window of 1,024 datagrams or more). 31 left a loopback
/// 10 MiB upload at 172 context switches per POST, 255 at 69.
const MAX_ACK_THRESHOLD: u64 = 255;

impl Default for AckFrequency {
    fn default() -> Self {
        Self {
            threshold: 1,
            seq: 0,
            pending: false,
        }
    }
}

impl AckFrequency {
    /// The threshold wanted for a window of `packets` datagrams.
    fn wanted(packets: u64) -> u64 {
        let quarter = (packets / 4).clamp(2, MAX_ACK_THRESHOLD + 1);
        // Round down to 2^n, minus one: 1, 3, 7, ..., 255.
        (1u64 << quarter.ilog2()) - 1
    }
}

impl Conn {
    /// A connection to `host` (SNI); call [`Self::poll_transmit`] next.
    pub(crate) fn new(
        cred: Arc<Credential>,
        host: &str,
        local: Local,
        now: Instant,
    ) -> Result<Self, Error> {
        let mut dcid = vec![0u8; 8];
        crypto::random(&mut dcid)?;
        let (tx, rx) = crypto::initial(&dcid)?;
        let tp = params::encode(&local);
        let mut tls = Tls::new(cred, host, &tp);
        let progress = tls.start()?;
        let mut c = Self {
            state: State::Handshake,
            closed: None,
            close_frame: None,
            tls,
            local,
            peer: Peer::default(),
            original_dcid: dcid.clone(),
            dcid,
            retry_scid: None,
            token: Vec::new(),
            server_scid: None,
            dcid_seq: 0,
            reset_token: None,
            spare_cids: Vec::new(),
            retire_prior_to: 0,
            retiring_cids: Vec::new(),
            spaces: Default::default(),
            confirmed: false,
            key_phase: false,
            previous_rx: None,
            next_rx: None,
            latest_rtt: Duration::ZERO,
            smoothed_rtt: None,
            rttvar: INITIAL_RTT / 2,
            min_rtt: Duration::MAX,
            pto_count: 0,
            cwnd: INITIAL_WINDOW,
            ca_acked: 0,
            peak_flight: 0,
            ssthresh: u64::MAX,
            in_flight: 0,
            recovery_start: None,
            hystart: HyStart::default(),
            reorder: PACKET_THRESHOLD,
            lost_recent: VecDeque::new(),
            episode: 0,
            undo: None,
            first_sample: None,
            spent: Vec::new(),
            tx_max_data: 0,
            tx_data: 0,
            rx_max_data: local.max_data,
            rx_data_taken: 0,
            rx_data_highest: 0,
            max_data_pending: false,
            max_stream_data_pending: Vec::new(),
            control_pending: Vec::new(),
            path_response: None,
            streams: VecMap::new(),
            send_queue: VecDeque::new(),
            next_bidi: 0,
            next_uni: 2,
            peer_max_bidi: 0,
            peer_max_uni: 0,
            peer_uni_opened: 0,
            rx_max_uni: local.max_streams_uni,
            max_streams_uni_pending: false,
            events: Vec::new(),
            idle_deadline: Some(now + Duration::from_millis(local.idle_ms)),
            sent_since_recv: false,
            mtu: MAX_DATAGRAM,
            mtu_probe: None,
            mtu_done: false,
            ack_freq: AckFrequency::default(),
        };
        c.spaces[0].tx = Some(tx);
        c.spaces[0].rx = Some(rx);
        c.apply(progress, now);
        Ok(c)
    }

    pub(crate) fn is_established(&self) -> bool {
        self.state == State::Established
    }

    pub(crate) fn closed(&self) -> Option<&Closed> {
        self.closed.as_ref()
    }

    /// The code of the close we started, while closing or closed (tests).
    #[cfg(test)]
    pub(crate) fn closing_code(&self) -> Option<u64> {
        match self.closed {
            Some(Closed::Local { code, .. }) => Some(code),
            _ => None,
        }
    }

    /// Ended or ending: no new streams.
    pub(crate) fn is_closing(&self) -> bool {
        matches!(self.state, State::Closing | State::Closed)
    }

    pub(crate) fn events(&mut self) -> std::vec::Drain<'_, Event> {
        self.events.drain(..)
    }

    /// TLS state for certificate verification.
    pub(crate) fn tls(&self) -> &Tls {
        &self.tls
    }

    /// The certificate check finished: streams may send (or the connection fails).
    pub(crate) fn verified(&mut self, ok: Result<(), Error>) {
        match ok {
            Ok(()) if self.state == State::Verifying => {
                self.state = State::Established;
                for (&id, s) in &self.streams {
                    if s.has_tx() && !self.send_queue.contains(&id) {
                        self.send_queue.push_back(id);
                    }
                }
            }
            Ok(()) => {}
            Err(e) => self.fail(Closed::Tls(e), 0x100 + 42, false),
        }
    }

    // ———————————————————————————— streams ————————————————————————————

    /// Open a bidirectional stream (`None` at the peer's limit).
    pub(crate) fn open_bidi(&mut self) -> Option<u64> {
        if self.is_closing() || self.next_bidi / 4 >= self.peer_max_bidi {
            return None;
        }
        let id = self.next_bidi;
        self.next_bidi += 4;
        let s = Stream {
            tx_max: self.peer.max_stream_data_bidi_remote,
            rx_max: self.local.stream_window,
            ..Default::default()
        };
        self.streams.insert_new(id, s);
        Some(id)
    }

    /// Open a unidirectional stream (`None` at the peer's limit).
    pub(crate) fn open_uni(&mut self) -> Option<u64> {
        if self.is_closing() || self.next_uni / 4 >= self.peer_max_uni {
            return None;
        }
        let id = self.next_uni;
        self.next_uni += 4;
        let s = Stream {
            tx_max: self.peer.max_stream_data_uni,
            ..Default::default()
        };
        self.streams.insert_new(id, s);
        Some(id)
    }

    /// Queue `data` (and FIN) on stream `id`. Buffers everything (HTTP/3
    /// request bodies arrive whole); flow control bounds what is sent.
    pub(crate) fn write(&mut self, id: u64, data: Bytes, fin: bool) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        if s.tx_fin {
            return;
        }
        s.tx.push(data);
        s.tx_fin = fin;
        if s.has_tx() && self.state == State::Established && !self.send_queue.contains(&id) {
            self.send_queue.push_back(id);
        }
    }

    /// Take stream `id`'s in-order data: (bytes, FIN reached, reset code).
    pub(crate) fn read(&mut self, id: u64) -> (Bytes, bool, Option<u64>) {
        self.read_bounded(id, usize::MAX)
    }

    /// Take at most `limit` contiguous bytes, extending credit only for those bytes.
    pub(super) fn read_bounded(&mut self, id: u64, limit: usize) -> (Bytes, bool, Option<u64>) {
        let Some(s) = self.streams.get_mut(&id) else {
            return (Bytes::new(), true, None);
        };
        let data = s.rx.take_bounded(limit);
        s.rx_taken += data.len() as u64;
        let fin = s.rx_fin == Some(s.rx.base);
        if fin || s.rx_reset.is_some() {
            s.rx_done = true;
        }
        let reset = s.rx_reset;
        // Stream window: re-advertise once half is consumed.
        if !fin && s.rx_reset.is_none() && s.rx_taken + self.local.stream_window / 2 > s.rx_max {
            s.rx_max = s.rx_taken + self.local.stream_window;
            if !self.max_stream_data_pending.contains(&id) {
                self.max_stream_data_pending.push(id);
            }
        }
        self.credit(data.len() as u64);
        self.gc(id);
        (data, fin, reset)
    }

    /// Bytes the reader consumed (or that were discarded): the connection
    /// window re-opens once half of it is used.
    fn credit(&mut self, n: u64) {
        self.rx_data_taken += n;
        if self.rx_data_taken + self.local.max_data / 2 > self.rx_max_data {
            self.rx_max_data = self.rx_data_taken + self.local.max_data;
            self.max_data_pending = true;
        }
    }

    /// Bytes still queued to send or awaiting acknowledgement on this stream.
    pub(super) fn send_buffered(&self, id: u64) -> usize {
        self.streams.get(&id).map_or(0, |s| s.tx.len())
    }

    /// Whether the request stream can still accept upload bytes.
    pub(super) fn upload_open(&self, id: u64) -> bool {
        self.streams.get(&id).is_some_and(|s| !s.tx_fin)
    }

    /// Whether any response bytes arrived, including out-of-order bytes.
    pub(super) fn response_started(&self, id: u64) -> bool {
        self.streams.get(&id).is_some_and(|s| s.rx.highest != 0)
    }

    /// Whether request bytes or a FIN still need acknowledgement before retirement.
    pub(super) fn has_pending_uploads(&self) -> bool {
        for (&id, stream) in &self.streams {
            if id % 4 == 0 && !stream.sent_all() {
                return true;
            }
        }
        false
    }

    /// Abort an unfinished upload while leaving its response stream open.
    pub(super) fn stop_upload(&mut self, id: u64, code: u64) {
        if let Some(s) = self.streams.get_mut(&id)
            && !s.tx_fin
            && let Some(reset) = s.reset_send(id, code)
        {
            self.control_pending.push(reset);
        }
    }

    /// Abandon stream `id` both ways (`RESET_STREAM` + `STOP_SENDING` with
    /// `code`). The receive half lingers, discarding, until the peer's
    /// final size is known, so every byte it sent is credited back.
    pub(crate) fn reset(&mut self, id: u64, code: u64) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        let local_send = id & 2 == 0 || id & 1 == 0;
        if local_send && let Some(r) = s.reset_send(id, code) {
            self.control_pending.push(r);
        }
        let local_recv = id & 2 == 0 || id & 1 == 1;
        if local_recv && s.rx_fin.is_none() && !s.rx_done {
            self.control_pending.push(Retx::StopSending { id, code });
        }
        s.rx_done = true;
        let n = s.discard_rx();
        self.credit(n);
        self.gc(id);
    }

    /// Forget a stream both of whose halves are done.
    fn gc(&mut self, id: u64) {
        let Some(s) = self.streams.get(&id) else {
            return;
        };
        let uni = id & 2 != 0;
        let ours = id & 1 == 0;
        let send_done = (uni && !ours) || s.sent_all();
        let recv_done = (uni && ours) || (s.rx_done && s.rx_fin.is_some());
        if send_done && recv_done {
            self.streams.remove(&id);
            if uni && !ours && self.rx_max_uni < (1 << 60) {
                self.rx_max_uni += 1;
                self.max_streams_uni_pending = true;
            }
        }
    }

    // ——————————————————————————— closing ———————————————————————————

    /// Close with an application error code (`H3_NO_ERROR` = 0x100).
    pub(crate) fn close(&mut self, code: u64) {
        if self.is_closing() {
            return;
        }
        self.closed = Some(Closed::Local { code, app: true });
        self.close_frame = Some((code, true));
        self.state = State::Closing;
    }

    /// The path is gone (a socket error): closed at once, without a
    /// `CONNECTION_CLOSE` nobody could send.
    pub(crate) fn abandon(&mut self) {
        self.closed.get_or_insert(Closed::Abandoned);
        self.close_frame = None;
        self.state = State::Closed;
    }

    fn fail(&mut self, why: Closed, code: u64, app: bool) {
        if self.is_closing() {
            return;
        }
        self.closed = Some(why);
        // Before any handshake keys the server cannot read an app close.
        self.close_frame = Some((code, app));
        self.state = State::Closing;
    }

    // —————————————————————————— receiving ——————————————————————————

    /// Process one received datagram (may hold several coalesced packets).
    pub(crate) fn recv(&mut self, datagram: &mut [u8], now: Instant) {
        if matches!(self.state, State::Closed) {
            return;
        }
        // A stateless reset looks like a short-header packet that fails to
        // open; its last 16 bytes are the token (RFC 9000 §10.3.1). Copied
        // first: opening works in place.
        let tail: Option<[u8; 16]> = datagram
            .len()
            .checked_sub(16)
            .filter(|&n| n >= 5)
            .and_then(|n| datagram[n..].try_into().ok());
        let mut opened = false;
        let mut at = 0;
        while at < datagram.len() {
            let rest = &mut datagram[at..];
            let Some(h) = packet::parse_header(rest, 0) else {
                break;
            };
            let end = h.end;
            if h.version == 0 {
                // Version Negotiation: we only speak v1. Only before any
                // server packet, echoing our IDs (ours is empty), not
                // listing v1 (§6.2).
                let lists_v1 = h
                    .token
                    .as_chunks::<4>()
                    .0
                    .contains(&packet::VERSION.to_be_bytes());
                if self.before_server_initial()
                    && h.dcid.is_empty()
                    && h.scid == &self.original_dcid[..]
                    && !lists_v1
                {
                    self.closed = Some(Closed::Version);
                    self.state = State::Closed;
                }
                return;
            }
            if h.version != packet::VERSION || !h.dcid.is_empty() {
                break; // not ours (our connection ID is empty)
            }
            if h.long == Some(LongType::Retry) {
                self.on_retry(rest);
                return;
            }
            let pn_at = h.pn_at;
            let long = h.long;
            let scid = h.scid.to_vec();
            if let Some(level) = h.level() {
                opened |=
                    self.recv_packet(&mut rest[..end], pn_at, level, long.is_some(), &scid, now);
            }
            if self.state == State::Closed {
                return;
            }
            at += end;
        }
        if !opened
            && let (Some(tail), Some(token)) = (tail, self.reset_token)
            && datagram.first().is_some_and(|b| b & 0x80 == 0)
            && crypto::ct_eq(&tail, &token)
        {
            self.closed = Some(Closed::Reset);
            self.state = State::Closed;
        }
    }

    /// No server Initial was ever accepted: the one state where Version
    /// Negotiation and Retry may still act (the Initial space's own record
    /// of that goes when its keys are dropped; the server's ID stays).
    fn before_server_initial(&self) -> bool {
        self.state == State::Handshake && self.server_scid.is_none()
    }

    /// Whether the peer responded with a valid Retry or an accepted Initial.
    pub(super) fn heard_peer(&self) -> bool {
        self.server_scid.is_some() || self.retry_scid.is_some()
    }

    fn on_retry(&mut self, packet: &[u8]) {
        // Only one Retry, only before any server Initial.
        if self.retry_scid.is_some() || !self.before_server_initial() {
            return;
        }
        let Some(h) = packet::parse_header(packet, 0) else {
            return;
        };
        // A Retry must pick a new connection ID (RFC 9000 §17.2.5.2).
        if h.token.len() <= TAG
            || h.scid == &self.original_dcid[..]
            || !crypto::retry_valid(&self.original_dcid, packet)
        {
            return;
        }
        let token = h.token[..h.token.len() - TAG].to_vec();
        let scid = h.scid.to_vec();
        if initial_header_len(scid.len(), token.len()) + MIN_INITIAL_ROOM + TAG > MIN_INITIAL {
            // Our Initials could not carry the token in a minimum datagram
            // and still say anything: not a Retry we can follow.
            return;
        }
        let Ok((tx, rx)) = crypto::initial(&scid) else {
            return;
        };
        self.token = token;
        self.retry_scid = Some(scid.clone());
        self.dcid = scid;
        let sp = &mut self.spaces[0];
        sp.tx = Some(tx);
        sp.rx = Some(rx);
        // Everything sent so far is void: resend the ClientHello from 0.
        for s in sp.sent.drain(..) {
            self.in_flight = self.in_flight.saturating_sub(s.size);
        }
        sp.crypto_sent = 0;
        sp.crypto_lost.clear();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep packet-number and key-phase validation together"
    )]
    fn recv_packet(
        &mut self,
        buf: &mut [u8],
        pn_at: usize,
        level: Level,
        long: bool,
        scid: &[u8],
        now: Instant,
    ) -> bool {
        let li = level as usize;
        if long && self.server_scid.as_deref().is_some_and(|s| s != scid) {
            return false; // the server's ID is fixed by its first Initial (§7.2)
        }
        let Some(rx) = self.spaces[li].rx.as_ref() else {
            // Keys not here yet (coalesced ahead of them) or discarded.
            let undiscarded = match level {
                Level::Initial => false,
                Level::Handshake => !self.confirmed,
                Level::App => true,
            };
            let sp = &mut self.spaces[li];
            if undiscarded && sp.buffered.len() < MAX_BUFFERED {
                sp.buffered.push(buf.to_vec());
            }
            return false;
        };
        let largest = self.spaces[li].rx_largest;
        // One header-protection mask per packet (it reveals the key-phase
        // bit too). Short header: a flipped key-phase bit is a peer key
        // update, opened with the next phase's key.
        let Some(mask) = packet::header_mask(buf, pn_at, &rx.header) else {
            return false;
        };
        let (pn, start) = packet::unprotect(buf, pn_at, mask, largest);
        let flipped = !long && (buf[0] & 0x04 != 0) != self.key_phase;
        let phase = if !flipped {
            RxPhase::Current
        } else if let Some(old) = self.previous_rx.as_ref()
            && pn < old.before
            && now < old.until
        {
            RxPhase::Previous
        } else if largest.is_some_and(|largest| pn <= largest) {
            return false;
        } else {
            if self.next_rx.is_none() {
                match rx.next_phase() {
                    Ok(next) => self.next_rx = Some(next),
                    Err(error) => {
                        self.fail(Closed::Tls(error), KEY_UPDATE_ERROR, false);
                        return false;
                    }
                }
            }
            RxPhase::Next
        };
        let key = match phase {
            RxPhase::Current => &rx.packet,
            RxPhase::Previous => {
                &self
                    .previous_rx
                    .as_ref()
                    .expect("previous phase selected")
                    .key
            }
            RxPhase::Next => &self.next_rx.as_ref().expect("next phase derived").0,
        };
        let (header, ciphertext) = buf.split_at_mut(start);
        let Some(len) = key.open(pn, header, ciphertext) else {
            return false;
        };
        let reserved = if long { 0x0c } else { 0x18 };
        if header[0] & reserved != 0 {
            self.fail(
                Closed::Local {
                    code: PROTOCOL_VIOLATION,
                    app: false,
                },
                PROTOCOL_VIOLATION,
                false,
            );
            return true;
        }
        let range = start..start + len;
        let sp = &self.spaces[li];
        if in_ranges(&sp.rx_ranges, pn) || pn < sp.rx_floor {
            return true; // duplicate (or older than we still track)
        }
        if phase == RxPhase::Next && !self.advance_key_phase(pn, now) {
            return true;
        }
        if !long
            && phase == RxPhase::Current
            && let Some(previous) = &mut self.previous_rx
        {
            previous.before = previous.before.min(pn);
        }
        if level == Level::Initial && self.server_scid.is_none() {
            // The server's first Initial picks its connection ID.
            self.server_scid = Some(scid.to_vec());
            self.dcid = scid.to_vec();
        }
        self.idle_deadline = Some(now + self.idle_timeout());
        self.sent_since_recv = false;
        let eliciting = match self.on_payload(&buf[range], level, now) {
            Ok(e) => e,
            // Not acknowledged: the peer resends what it carried.
            Err(UNACKED) => return true,
            Err(code) => {
                self.fail(Closed::Local { code, app: false }, code, false);
                return true;
            }
        };
        if self.state == State::Closed {
            return true;
        }
        let sp = &mut self.spaces[li];
        add_range(&mut sp.rx_ranges, pn, pn);
        if sp.rx_ranges.len() > MAX_ACK_RANGES
            && let Some((_, hi)) = sp.rx_ranges.pop()
        {
            sp.rx_floor = hi + 1;
        }
        let in_order = sp.rx_largest.map_or(pn == 0, |l| pn == l + 1);
        if sp.rx_largest.is_none_or(|l| pn > l) {
            sp.rx_largest = Some(pn);
            sp.rx_largest_at = Some(now);
        }
        if eliciting {
            // RFC 9000 §13.2.1: acknowledge handshake packets and gaps at
            // once, and in-order application data at least every two packets.
            if level != Level::App || !in_order || sp.ack_deadline.is_some() {
                sp.ack_pending = true;
            } else {
                sp.ack_deadline = Some(now + ACK_DELAY);
            }
        }
        self.drive_tls(now);
        true
    }

    /// A packet's frames; `Ok(ack-eliciting)`, or the error to close with.
    fn on_payload(&mut self, payload: &[u8], level: Level, now: Instant) -> Result<bool, u64> {
        let mut r = Reader::new(payload);
        if r.left() == 0 {
            return Err(PROTOCOL_VIOLATION); // a packet with no frames (§12.4)
        }
        let mut eliciting = false;
        while r.left() > 0 && self.state != State::Closed {
            let f = frame::parse(&mut r)?;
            eliciting |= f.eliciting();
            self.on_frame(f, level, now)?;
        }
        Ok(eliciting)
    }

    fn idle_timeout(&self) -> Duration {
        let ours = self.local.idle_ms;
        let ms = match self.peer.idle_ms {
            0 => ours,
            p => p.min(ours),
        };
        Duration::from_millis(ms).max(3 * self.pto_base())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch of the QUIC frame types"
    )]
    fn on_frame(&mut self, f: Frame<'_>, level: Level, now: Instant) -> Result<(), u64> {
        // Initial / Handshake carry only these (RFC 9000 §12.4, Table 3).
        let handshake_ok = matches!(
            f,
            Frame::Padding
                | Frame::Ping
                | Frame::Ack { .. }
                | Frame::Crypto { .. }
                | Frame::ConnectionClose { app: false, .. }
        );
        if level != Level::App && !handshake_ok {
            return Err(PROTOCOL_VIOLATION);
        }
        match f {
            Frame::Padding
            | Frame::Ping
            | Frame::Blocked
            | Frame::NewToken
            | Frame::PathResponse => {}
            Frame::Ack {
                largest,
                delay,
                ranges,
            } => self.on_ack(level, largest, delay, &ranges, now)?,
            Frame::Crypto { offset, data } => {
                let sp = &mut self.spaces[level as usize];
                let end = offset + data.len() as u64;
                if level < self.tls.read_level() && end > sp.crypto_rx.highest {
                    return Err(PROTOCOL_VIOLATION);
                }
                if end > sp.crypto_rx.base + (64 << 10) {
                    return Err(0x0d); // CRYPTO_BUFFER_EXCEEDED
                }
                if !sp.crypto_rx.insert(offset, data) {
                    return Err(UNACKED);
                }
            }
            Frame::Stream {
                id,
                offset,
                data,
                fin,
            } => self.on_stream(id, offset, data, fin)?,
            Frame::ResetStream {
                id,
                code,
                final_size,
            } => self.on_reset(id, code, final_size)?,
            Frame::StopSending { id, code } => {
                self.send_half(id)?;
                if let Some(s) = self.streams.get_mut(&id) {
                    // The send half only: the response may still be
                    // complete (RFC 9114 §4.1.1).
                    if let Some(r) = s.reset_send(id, code) {
                        self.control_pending.push(r);
                    }
                    push_event(&mut self.events, Event::Writable(id));
                    self.gc(id);
                }
            }
            Frame::MaxData(m) => {
                if m > self.tx_max_data {
                    self.tx_max_data = m;
                    // One pass (what `queue_send` checks, per stream).
                    let established = self.state == State::Established;
                    for (&id, s) in &self.streams {
                        push_event(&mut self.events, Event::Writable(id));
                        if established && s.has_tx() && !self.send_queue.contains(&id) {
                            self.send_queue.push_back(id);
                        }
                    }
                }
            }
            Frame::MaxStreamData { id, max } => {
                self.send_half(id)?;
                if let Some(s) = self.streams.get_mut(&id)
                    && max > s.tx_max
                {
                    s.tx_max = max;
                    push_event(&mut self.events, Event::Writable(id));
                    self.queue_send(id);
                }
            }
            Frame::MaxStreams { bidi, max } => {
                if bidi && max > self.peer_max_bidi {
                    self.peer_max_bidi = max;
                    push_event(&mut self.events, Event::StreamsAvailable);
                } else if !bidi && max > self.peer_max_uni {
                    self.peer_max_uni = max;
                }
            }
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                token,
            } => self.on_new_cid(seq, retire_prior_to, cid, token)?,
            // Our connection ID is zero-length: there is nothing to retire.
            Frame::RetireConnectionId(_) => return Err(PROTOCOL_VIOLATION),
            Frame::PathChallenge(d) => self.path_response = Some(d),
            Frame::ConnectionClose { code, app, reason } => {
                self.closed = Some(Closed::Peer {
                    code,
                    app,
                    reason: String::from_utf8_lossy(reason).into_owned(),
                });
                self.state = State::Closed;
            }
            Frame::HandshakeDone => {
                if !self.confirmed {
                    self.confirmed = true;
                    self.drop_space(Level::Handshake);
                }
            }
        }
        Ok(())
    }

    /// A frame about stream `id`'s send half (`STOP_SENDING`,
    /// `MAX_STREAM_DATA`) must name a stream we can send on and opened.
    fn send_half(&self, id: u64) -> Result<(), u64> {
        let ours = id & 1 == 0;
        let uni = id & 2 != 0;
        match (ours, uni) {
            (false, true) => Err(0x05),  // STREAM_STATE_ERROR: receive-only
            (false, false) => Err(0x04), // STREAM_LIMIT_ERROR: no server bidi streams
            (true, _) if id >= if uni { self.next_uni } else { self.next_bidi } => Err(0x05),
            _ => Ok(()),
        }
    }

    /// The server's connection IDs (RFC 9000 §5.1): hold at most
    /// [`CID_LIMIT`], honour `retire_prior_to` by moving to a newer one.
    fn on_new_cid(
        &mut self,
        seq: u64,
        retire_prior_to: u64,
        cid: &[u8],
        token: [u8; 16],
    ) -> Result<(), u64> {
        if self.dcid.is_empty() {
            return Err(PROTOCOL_VIOLATION); // the server's ID is zero-length
        }
        let known = if seq == self.dcid_seq {
            Some(&self.dcid[..])
        } else {
            self.spare_cids
                .iter()
                .find(|c| c.0 == seq)
                .map(|c| &c.1[..])
        };
        match known {
            Some(k) if k != cid => return Err(PROTOCOL_VIOLATION),
            Some(_) => {}
            None if seq < self.retire_prior_to => {
                self.retire_cid(seq)?;
            }
            None => self.spare_cids.push((seq, cid.to_vec(), token)),
        }
        if retire_prior_to > self.retire_prior_to {
            self.retire_prior_to = retire_prior_to;
            let retired: Vec<_> = self
                .spare_cids
                .extract_if(.., |c| c.0 < retire_prior_to)
                .map(|c| c.0)
                .collect();
            for seq in retired {
                self.retire_cid(seq)?;
            }
            if self.dcid_seq < retire_prior_to {
                // The frame that raised the floor brought an ID above it.
                let Some(i) = (0..self.spare_cids.len()).min_by_key(|&i| self.spare_cids[i].0)
                else {
                    return Err(PROTOCOL_VIOLATION);
                };
                let (seq, cid, token) = self.spare_cids.swap_remove(i);
                self.retire_cid(self.dcid_seq)?;
                self.dcid_seq = seq;
                self.dcid = cid;
                self.reset_token = Some(token);
            }
        }
        if 1 + self.spare_cids.len() > CID_LIMIT {
            return Err(CONNECTION_ID_LIMIT_ERROR);
        }
        Ok(())
    }

    fn retire_cid(&mut self, seq: u64) -> Result<(), u64> {
        if self.retiring_cids.contains(&seq) {
            return Ok(());
        }
        if self.retiring_cids.len() == RETIRING_CID_LIMIT {
            return Err(CONNECTION_ID_LIMIT_ERROR);
        }
        self.retiring_cids.push(seq);
        self.control_pending.push(Retx::RetireConnectionId(seq));
        Ok(())
    }

    fn on_reset(&mut self, id: u64, code: u64, final_size: u64) -> Result<(), u64> {
        let conn_window = self.rx_max_data;
        let Some(s) = self.stream_rx(id)? else {
            return Ok(()); // already finished and forgotten
        };
        if final_size > s.rx_max {
            return Err(0x03); // FLOW_CONTROL_ERROR
        }
        if final_size < s.rx.highest || s.rx_fin.is_some_and(|f| f != final_size) {
            return Err(0x06); // FINAL_SIZE_ERROR
        }
        if s.rx_reset.is_some() || (s.rx_fin.is_some() && s.rx.end() == final_size) {
            return Ok(()); // repeated, or everything already arrived: deliver it
        }
        let grew = final_size - s.rx.highest;
        s.rx.highest = final_size;
        s.rx_fin = Some(final_size);
        s.rx_reset = Some(code);
        let n = s.discard_rx();
        self.rx_data_highest += grew;
        if self.rx_data_highest > conn_window {
            return Err(0x03);
        }
        self.credit(n);
        push_event(&mut self.events, Event::Readable(id));
        self.gc(id);
        Ok(())
    }

    /// The receive half of `id`, creating a peer-initiated stream on first sight.
    fn stream_rx(&mut self, id: u64) -> Result<Option<&mut Stream>, u64> {
        let ours = id & 1 == 0;
        let uni = id & 2 != 0;
        if ours && uni {
            return Err(0x05); // STREAM_STATE_ERROR: our uni streams only send
        }
        if !ours {
            if !uni {
                return Err(0x04); // STREAM_LIMIT_ERROR: we allow no server bidi streams
            }
            let n = id / 4;
            if n >= self.rx_max_uni {
                return Err(0x04);
            }
            if n >= self.peer_uni_opened {
                // Opening stream n implicitly opens every lower one.
                for k in self.peer_uni_opened..=n {
                    let sid = k * 4 + 3;
                    self.streams.insert_new(
                        sid,
                        Stream {
                            rx_max: self.local.stream_window,
                            tx_fin_acked: true,
                            ..Default::default()
                        },
                    );
                    push_event(&mut self.events, Event::NewUni(sid));
                }
                self.peer_uni_opened = n + 1;
            }
        } else if id >= if uni { self.next_uni } else { self.next_bidi } {
            return Err(0x05);
        }
        Ok(self.streams.get_mut(&id))
    }

    fn on_stream(&mut self, id: u64, offset: u64, data: &[u8], fin: bool) -> Result<(), u64> {
        let end = offset + data.len() as u64;
        let conn_window = self.rx_max_data;
        let Some(s) = self.stream_rx(id)? else {
            return Ok(()); // already finished and forgotten
        };
        if end > s.rx_max {
            return Err(0x03); // FLOW_CONTROL_ERROR
        }
        if s.rx_fin.is_some_and(|f| end > f || (fin && end != f)) || (fin && end < s.rx.highest) {
            return Err(0x06); // FINAL_SIZE_ERROR
        }
        let grew = end.saturating_sub(s.rx.highest);
        // Abandoned by the reader or reset by the peer: count, discard.
        let discard = s.rx_done || s.rx_reset.is_some();
        if discard {
            s.rx.highest = s.rx.highest.max(end);
        } else if !s.rx.insert(offset, data) {
            return Err(UNACKED);
        }
        if fin {
            s.rx_fin = Some(end);
        }
        let n = if discard { s.discard_rx() } else { 0 };
        self.rx_data_highest += grew;
        if self.rx_data_highest > conn_window {
            return Err(0x03);
        }
        if discard {
            self.credit(n);
            self.gc(id);
        } else {
            push_event(&mut self.events, Event::Readable(id));
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep ACK accounting and recovery in packet order"
    )]
    fn on_ack(
        &mut self,
        level: Level,
        largest: u64,
        delay: u64,
        ranges: &[(u64, u64)],
        now: Instant,
    ) -> Result<(), u64> {
        let li = level as usize;
        if largest >= self.spaces[li].next_pn {
            return Err(PROTOCOL_VIOLATION);
        }
        let sp = &mut self.spaces[li];
        let newly_largest = sp.largest_acked.is_none_or(|l| largest > l);
        if newly_largest {
            sp.largest_acked = Some(largest);
        }
        if level == Level::App
            && let Some((probe, size, expires)) = self.mtu_probe
        {
            if in_ranges(ranges, probe) {
                self.mtu = size; // the path carries it
                self.mtu_probe = None;
                self.mtu_done = true;
            } else if largest >= probe + PACKET_THRESHOLD || now >= expires {
                self.mtu_probe = None; // lost: stay at the minimum
                self.mtu_done = true;
            }
        }
        if level == Level::App && !self.lost_recent.is_empty() {
            self.spurious(ranges);
        }
        let sp = &mut self.spaces[li];
        let mut acked = std::mem::take(&mut self.spent);
        // `sent` ascends, `ranges` descend: one merge pass, not sent x ranges.
        let mut j = ranges.len();
        sp.sent.retain_mut(|s| {
            while j > 0 && ranges[j - 1].1 < s.pn {
                j -= 1;
            }
            if j > 0 && ranges[j - 1].0 <= s.pn {
                acked.push(Sent {
                    frames: std::mem::take(&mut s.frames),
                    ..*s
                });
                false
            } else {
                true
            }
        });
        if acked.is_empty() {
            self.spent = acked;
            return Ok(());
        }
        let mtu = self.mtu as u64;
        let slow_start = self.cwnd < self.ssthresh;
        // Only a window in use grows (RFC 9002 §7.8): a connection idling
        // between small requests would otherwise reach a window it never
        // sent, then burst it out at the next upload. In slow start half
        // of it in flight counts (the ACK clock doubles it; Linux's rule).
        // HyStart++ waits too: an idle connection's round trips would end
        // slow start at a window no transfer has tried.
        let used = self.peak_flight;
        let in_use = if slow_start {
            2 * used >= self.cwnd
        } else {
            used + mtu >= self.cwnd
        };
        if let Some(l) = acked.iter().find(|s| s.pn == largest)
            && newly_largest
        {
            let ack_delay = if level == Level::App {
                Duration::from_micros(delay.saturating_mul(1 << self.peer.ack_delay_exponent))
            } else {
                Duration::ZERO
            };
            let latest = now.saturating_duration_since(l.time);
            self.rtt_sample(latest, ack_delay);
            self.first_sample.get_or_insert(now);
            if slow_start && in_use {
                self.hystart.on_rtt(latest);
            }
        }
        // NewReno: no growth for packets sent during recovery.
        let mut grow = 0;
        for s in &acked {
            self.in_flight = self.in_flight.saturating_sub(s.size);
            if self.recovery_start.is_none_or(|r| s.time > r) {
                grow += s.size;
            }
            for f in &s.frames {
                match *f {
                    Retx::Stream { id, off, len, fin } => {
                        self.stream_acked(id, off, u64::from(len), fin);
                    }
                    Retx::RetireConnectionId(seq) => {
                        self.retiring_cids.retain(|&active| active != seq);
                        self.control_pending.retain(|pending| {
                            !matches!(*pending, Retx::RetireConnectionId(active) if active == seq)
                        });
                    }
                    _ => {}
                }
            }
        }
        acked.clear();
        self.spent = acked;
        if in_use && slow_start {
            if level == Level::App && self.hystart.on_ack(largest, self.spaces[li].next_pn) {
                self.ssthresh = self.cwnd;
            }
            self.cwnd += self.hystart.increase(grow, mtu);
        } else if in_use {
            self.ca_acked += grow;
            if self.ca_acked >= self.cwnd {
                self.ca_acked -= self.cwnd;
                self.cwnd += mtu;
            }
        }
        if level != Level::Initial {
            self.pto_count = 0;
        }
        self.detect_lost(level, now);
        if level == Level::App {
            self.tune_ack_frequency();
        }
        Ok(())
    }

    /// Ask the server (if it takes `ACK_FREQUENCY`) for the threshold the
    /// window now wants.
    fn tune_ack_frequency(&mut self) {
        if self.peer.min_ack_delay_us.is_none() {
            return;
        }
        let mut wanted = AckFrequency::wanted(self.cwnd / self.mtu as u64);
        if self.cwnd < self.ssthresh {
            // HyStart++ needs eight RTT samples per round and caps growth per ACK.
            wanted = wanted.min(7);
        }
        if wanted != self.ack_freq.threshold {
            self.ack_freq.threshold = wanted;
            self.ack_freq.pending = true;
        }
    }

    fn stream_acked(&mut self, id: u64, off: u64, len: u64, fin: bool) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        // Only what is still held: a late ACK of a copy of bytes already
        // freed would otherwise sit below `tx_base` and pin the prefix.
        let lo = off.max(s.tx_base);
        if off + len > lo {
            add_range(&mut s.tx_acked, lo, off + len - 1);
        }
        if fin {
            s.tx_fin_acked = true;
        }
        // Free the acknowledged prefix.
        if let Some(&(lo, hi)) = s.tx_acked.last()
            && lo <= s.tx_base
            && hi >= s.tx_base
        {
            let n = (hi + 1 - s.tx_base) as usize;
            s.tx.advance(n);
            s.tx_base = hi + 1;
            s.tx_acked.pop();
            push_event(&mut self.events, Event::Writable(id));
        }
        if s.sent_all() {
            self.gc(id);
        }
    }

    fn rtt_sample(&mut self, latest: Duration, ack_delay: Duration) {
        self.latest_rtt = latest;
        self.min_rtt = self.min_rtt.min(latest);
        let Some(srtt) = self.smoothed_rtt else {
            self.smoothed_rtt = Some(latest);
            self.rttvar = latest / 2;
            return;
        };
        let max_delay = Duration::from_millis(self.peer.max_ack_delay_ms);
        let ack_delay = if self.confirmed {
            ack_delay.min(max_delay)
        } else {
            ack_delay
        };
        let adjusted = if self
            .min_rtt
            .checked_add(ack_delay)
            .is_some_and(|m| latest >= m)
        {
            latest.saturating_sub(ack_delay)
        } else {
            latest
        };
        let diff = srtt.abs_diff(adjusted);
        self.rttvar = (self.rttvar * 3 + diff) / 4;
        self.smoothed_rtt = Some((srtt * 7 + adjusted) / 8);
    }

    fn pto_base(&self) -> Duration {
        let srtt = self.smoothed_rtt.unwrap_or(INITIAL_RTT);
        srtt + (self.rttvar * 4).max(GRANULARITY)
    }

    /// Packets declared lost that `ranges` acknowledge were only reordered:
    /// raise the packet threshold to the reordering seen, and when every
    /// loss of the current recovery episode was such a packet, undo its
    /// window reduction (as TCP does on a DSACK, RFC 3708 / 4015). A path that
    /// reorders a few packets (seen on the public internet) otherwise
    /// halves the window every round trip.
    fn spurious(&mut self, ranges: &[(u64, u64)]) {
        let mut late = 0;
        let episode = self.episode;
        self.lost_recent.retain(|&(pn, largest, ep)| {
            if !in_ranges(ranges, pn) {
                return true;
            }
            // Any episode's late arrival shows the path's reordering ...
            self.reorder = self.reorder.max(largest - pn + 1).min(MAX_REORDER);
            // ... only the current one's can undo its cut.
            late += u32::from(ep == episode);
            false
        });
        if let Some(u) = &mut self.undo {
            u.left = u.left.saturating_sub(late);
            if u.left == 0 {
                self.cwnd = self.cwnd.max(u.cwnd);
                self.ssthresh = u.ssthresh;
                self.recovery_start = None;
                self.undo = None;
            }
        }
    }

    fn detect_lost(&mut self, level: Level, now: Instant) {
        let li = level as usize;
        let Some(largest) = self.spaces[li].largest_acked else {
            return;
        };
        let threshold = if level == Level::App {
            self.reorder
        } else {
            PACKET_THRESHOLD
        };
        let srtt = self.smoothed_rtt.unwrap_or(INITIAL_RTT);
        let delay = (self.latest_rtt.max(srtt) * 9 / 8).max(GRANULARITY);
        let mut lost = std::mem::take(&mut self.spent);
        let sp = &mut self.spaces[li];
        sp.loss_time = None;
        sp.sent.retain_mut(|s| {
            if s.pn > largest {
                return true;
            }
            if s.time + delay <= now || largest >= s.pn + threshold {
                lost.push(Sent {
                    frames: std::mem::take(&mut s.frames),
                    ..*s
                });
                false
            } else {
                let t = s.time + delay;
                sp.loss_time = Some(sp.loss_time.map_or(t, |l: Instant| l.min(t)));
                true
            }
        });
        let mut newest = None;
        for s in &lost {
            self.in_flight = self.in_flight.saturating_sub(s.size);
            newest = Some(newest.map_or(s.time, |n: Instant| n.max(s.time)));
            self.requeue(level, &s.frames);
        }
        if let Some(t) = newest
            && self.recovery_start.is_none_or(|r| t > r)
        {
            // A new episode: what an undo restores, if its losses prove late.
            self.episode = self.episode.wrapping_add(1);
            self.undo = (level == Level::App).then_some(Undo {
                cwnd: self.cwnd,
                ssthresh: self.ssthresh,
                left: 0,
            });
            self.recovery_start = Some(now);
            self.hystart.on_loss();
            self.ssthresh = (self.cwnd / 2).max(MIN_WINDOW);
            self.cwnd = self.ssthresh;
            self.ca_acked = 0;
        }
        if level == Level::App {
            for s in &lost {
                if self.lost_recent.len() == LOST_KEPT
                    && let Some((.., ep)) = self.lost_recent.pop_front()
                    && ep == self.episode
                {
                    // The episode's evidence is gone: it can no longer be undone.
                    self.undo = None;
                }
                self.lost_recent.push_back((s.pn, largest, self.episode));
            }
            if let Some(u) = &mut self.undo {
                u.left += lost.len() as u32;
            }
        }
        if self.persistent_congestion(level, &lost) {
            // RFC 9002 §7.6.2: the path dropped everything for a while; start
            // over from the minimum window, with nothing to undo.
            self.cwnd = MIN_WINDOW;
            self.ca_acked = 0;
            self.undo = None;
        }
        lost.clear();
        self.spent = lost;
    }

    /// Two lost packets with nothing acknowledged between them (consecutive
    /// numbers: an acknowledged one, or an ACK-only one we keep no record
    /// of, leaves a gap; so this errs towards not declaring it), sent after
    /// the first RTT sample, further apart than the persistent congestion
    /// duration (RFC 9002 §7.6.1).
    fn persistent_congestion(&self, level: Level, lost: &[Sent]) -> bool {
        let Some(first) = self.first_sample else {
            return false;
        };
        let max_ack_delay = if level == Level::App {
            Duration::from_millis(self.peer.max_ack_delay_ms)
        } else {
            Duration::ZERO
        };
        let span = (self.pto_base() + max_ack_delay) * PERSISTENT_CONGESTION_THRESHOLD;
        let mut run: Option<(u64, Instant)> = None;
        for s in lost.iter().filter(|s| s.time > first) {
            match run {
                Some((prev, start)) if s.pn == prev + 1 => {
                    if s.time.saturating_duration_since(start) > span {
                        return true;
                    }
                    run = Some((s.pn, start));
                }
                _ => run = Some((s.pn, s.time)),
            }
        }
        false
    }

    /// Put lost frames back on their queues.
    fn requeue(&mut self, level: Level, frames: &[Retx]) {
        for f in frames {
            match *f {
                Retx::Crypto { off, len } => {
                    let sp = &mut self.spaces[level as usize];
                    if sp.tx.is_some() {
                        sp.crypto_lost.push((off, off + u64::from(len)));
                    }
                }
                Retx::Stream { id, off, len, fin } => {
                    if let Some(s) = self.streams.get_mut(&id) {
                        let end = off + u64::from(len);
                        if end > s.tx_base {
                            s.tx_lost.push((off.max(s.tx_base), end));
                        }
                        if fin && !s.tx_fin_acked {
                            s.tx_fin_sent = false;
                        }
                        self.queue_send(id);
                    }
                }
                Retx::MaxData => self.max_data_pending = true,
                Retx::MaxStreamsUni => self.max_streams_uni_pending = true,
                Retx::AckFrequency => self.ack_freq.pending = true,
                Retx::MaxStreamData(id) => {
                    if self.streams.contains_key(&id) && !self.max_stream_data_pending.contains(&id)
                    {
                        self.max_stream_data_pending.push(id);
                    }
                }
                r @ Retx::RetireConnectionId(seq) => {
                    if self.retiring_cids.contains(&seq) && !self.control_pending.iter().any(
                        |pending| matches!(*pending, Retx::RetireConnectionId(active) if active == seq)
                    ) {
                        self.control_pending.push(r);
                    }
                }
                r @ (Retx::ResetStream { .. } | Retx::StopSending { .. }) => {
                    self.control_pending.push(r);
                }
            }
        }
    }

    fn queue_send(&mut self, id: u64) {
        if self.state == State::Established
            && self.streams.get(&id).is_some_and(Stream::has_tx)
            && !self.send_queue.contains(&id)
        {
            self.send_queue.push_back(id);
        }
    }

    /// Discard a space's keys and state (RFC 9001 §4.9).
    fn drop_space(&mut self, level: Level) {
        let sp = &mut self.spaces[level as usize];
        if sp.tx.is_none() && sp.rx.is_none() {
            return;
        }
        for s in sp.sent.drain(..) {
            self.in_flight = self.in_flight.saturating_sub(s.size);
        }
        *sp = Space {
            next_pn: sp.next_pn,
            ..Space::default()
        };
        self.pto_count = 0;
    }

    fn advance_key_phase(&mut self, pn: u64, now: Instant) -> bool {
        let app = Level::App as usize;
        let tx_phase = self.spaces[app]
            .tx
            .as_ref()
            .and_then(|keys| keys.next_phase().ok());
        let Some((tx_phase, next)) = tx_phase.zip(self.next_rx.take()).filter(|_| self.confirmed)
        else {
            self.fail(
                Closed::Local {
                    code: KEY_UPDATE_ERROR,
                    app: false,
                },
                KEY_UPDATE_ERROR,
                false,
            );
            return false;
        };
        let until = now + (self.pto_base() + Duration::from_millis(self.peer.max_ack_delay_ms)) * 3;
        let sp = &mut self.spaces[app];
        let key = sp
            .rx
            .as_mut()
            .expect("current receiving keys")
            .set_phase(next);
        self.previous_rx = Some(PreviousRx {
            key,
            before: pn,
            until,
        });
        sp.tx
            .as_mut()
            .expect("next sending key derived")
            .set_phase(tx_phase);
        self.key_phase = !self.key_phase;
        true
    }

    /// Feed in-order CRYPTO bytes to TLS and act on what it produced.
    fn drive_tls(&mut self, now: Instant) {
        for level in [Level::Initial, Level::Handshake, Level::App] {
            let li = level as usize;
            let expected = self.tls.read_level();
            let sp = &mut self.spaces[li];
            if level > expected || sp.crypto_rx.ready.is_empty() {
                continue;
            }
            if level < expected {
                self.fail(
                    Closed::Local {
                        code: PROTOCOL_VIOLATION,
                        app: false,
                    },
                    PROTOCOL_VIOLATION,
                    false,
                );
                return;
            }
            let mut p = Progress::default();
            let data = std::mem::take(&mut sp.crypto_rx.ready);
            let res = if level == Level::App {
                // Post-handshake messages (NewSessionTicket): SChannel
                // takes them too; failures there are not fatal.
                Ok(self.tls.feed(level, &data, &mut p).unwrap_or(data.len()))
            } else {
                self.tls.feed(level, &data, &mut p)
            };
            match res {
                Ok(used) => {
                    let sp = &mut self.spaces[li];
                    sp.crypto_rx.ready = data;
                    sp.crypto_rx.consume(used);
                    if self.tls.read_level() > level && sp.crypto_rx.highest > sp.crypto_rx.base {
                        self.fail(
                            Closed::Local {
                                code: PROTOCOL_VIOLATION,
                                app: false,
                            },
                            PROTOCOL_VIOLATION,
                            false,
                        );
                        return;
                    }
                }
                Err(e) => {
                    // The TLS alert, else internal_error (80).
                    let code = 0x100 + self.tls.alert().map_or(80, u64::from);
                    self.fail(Closed::Tls(e), code, false);
                    return;
                }
            }
            self.apply(p, now);
        }
        if self.tls.is_complete() && self.state == State::Handshake {
            match self.tls.peer_transport_params().and_then(params::parse) {
                Some(p) if self.peer_ids_ok(&p) => {
                    self.tx_max_data = p.max_data;
                    self.peer_max_bidi = p.max_streams_bidi;
                    self.peer_max_uni = p.max_streams_uni;
                    self.reset_token = p.stateless_reset_token;
                    self.peer = p;
                    self.idle_deadline = Some(now + self.idle_timeout());
                    self.state = State::Verifying;
                    push_event(&mut self.events, Event::HandshakeComplete);
                }
                _ => self.fail(
                    Closed::Tls(Error::new(Kind::Tls, "QUIC invalid transport parameters")),
                    0x08,
                    false,
                ),
            }
        }
    }

    fn peer_ids_ok(&self, p: &Peer) -> bool {
        p.original_dcid.as_deref() == Some(&self.original_dcid[..])
            && p.initial_scid.as_deref() == self.server_scid.as_deref()
            && p.retry_scid.as_deref() == self.retry_scid.as_deref()
    }

    fn apply(&mut self, p: Progress, now: Instant) {
        for (li, out) in p.out.into_iter().enumerate() {
            self.spaces[li].crypto_tx.extend_from_slice(&out);
        }
        for s in p.secrets {
            let keys = match DirKeys::from_secret(s.suite, s.get()) {
                Ok(k) => k,
                Err(e) => {
                    self.fail(Closed::Tls(e), 0x01, false);
                    return;
                }
            };
            let sp = &mut self.spaces[s.level as usize];
            if s.write {
                sp.tx = Some(keys);
            } else {
                sp.rx = Some(keys);
                // Packets that came before their keys.
                let buffered = std::mem::take(&mut sp.buffered);
                for mut b in buffered {
                    if let Some(h) = packet::parse_header(&b, 0) {
                        let (pn_at, long, scid, end) =
                            (h.pn_at, h.long.is_some(), h.scid.to_vec(), h.end);
                        self.recv_packet(&mut b[..end], pn_at, s.level, long, &scid, now);
                    }
                }
            }
        }
    }

    // ——————————————————————————— sending ———————————————————————————

    /// Write the next datagram into `out` (cleared first). `false` = nothing to send.
    pub(crate) fn poll_transmit(&mut self, out: &mut Vec<u8>, now: Instant) -> bool {
        out.clear();
        if self.state == State::Closed {
            return false;
        }
        if self.spaces[Level::App as usize].next_pn >= AES_GCM_PACKET_LIMIT - 1 {
            self.close(0x100); // H3_NO_ERROR
        }
        if let Some((code, app)) = self.close_frame.take() {
            if !self.confirmed {
                let level = if self.spaces[Level::Handshake as usize].tx.is_some() {
                    Level::Handshake
                } else {
                    Level::Initial
                };
                if level == Level::Handshake || self.spaces[Level::App as usize].tx.is_none() {
                    self.write_close(out, level, code, app);
                }
            }
            self.write_close(out, Level::App, code, app);
            self.state = State::Closed;
            return !out.is_empty();
        }
        let mut initial = false;
        for li in 0..3 {
            let level = [Level::Initial, Level::Handshake, Level::App][li];
            if self.spaces[li].tx.is_none() {
                continue;
            }
            if level == Level::App && self.state == State::Handshake {
                // 1-RTT keys exist before the handshake ends: nothing to say yet.
                continue;
            }
            let room = self.mtu.saturating_sub(out.len());
            if room < 64 {
                break;
            }
            if self.build_packet(out, level, now) && level == Level::Initial {
                initial = true;
            }
            if self.state == State::Closed {
                break;
            }
            if level == Level::Handshake && self.spaces[0].tx.is_some() && !out.is_empty() {
                // First Handshake packet sent: Initial keys go (RFC 9001 §4.9.1).
                if self.spaces[1].next_pn > 0 {
                    self.drop_space(Level::Initial);
                }
            }
        }
        debug_assert!(
            !initial || out.len() >= MIN_INITIAL,
            "Initial datagrams are padded"
        );
        if out.is_empty()
            && self.state == State::Established
            && self.confirmed
            && !self.mtu_done
            && self.mtu_probe.is_none()
        {
            return self.mtu_probe(out, now);
        }
        if out.is_empty() {
            // The pass is over: the next ACKs judge the window from here.
            self.peak_flight = self.in_flight;
        }
        !out.is_empty()
    }

    /// A PMTU probe: PING padded to [`PROBE_DATAGRAM`] (capped by the
    /// peer's `max_udp_payload_size`). Not retransmitted, not counted in
    /// flight: its loss says only that the path is narrower (RFC 8899 §3).
    fn mtu_probe(&mut self, out: &mut Vec<u8>, now: Instant) -> bool {
        let size =
            PROBE_DATAGRAM.min(usize::try_from(self.peer.max_udp_payload).unwrap_or(usize::MAX));
        let sp = &self.spaces[Level::App as usize];
        let Some(keys) = sp.tx.as_ref().filter(|_| size > self.mtu) else {
            self.mtu_done = true;
            return false;
        };
        let pn = sp.next_pn;
        let pn_len = packet::pn_len(pn, sp.largest_acked);
        let (len_at, pn_at) = self.put_header(out, Level::App, pn, pn_len);
        out.push(0x01); // PING
        out.resize(size - TAG, 0);
        out.extend_from_slice(&[0; TAG]);
        let end = out.len();
        if packet::seal(out, 0, end, len_at, pn_at, pn, keys).is_err() {
            out.clear();
            self.mtu_done = true;
            return false;
        }
        self.spaces[Level::App as usize].next_pn += 1;
        // Lost if unacknowledged after the PTO period thrice over (as long
        // as persistent congestion: a probe is one packet, never retried).
        let expires = now + self.pto_base() * PERSISTENT_CONGESTION_THRESHOLD;
        self.mtu_probe = Some((pn, size, expires));
        true
    }

    /// Append one packet of `level` to the datagram in `out` if there is
    /// anything to send. Returns whether a packet was written.
    #[expect(clippy::too_many_lines, reason = "frame assembly in priority order")]
    fn build_packet(&mut self, out: &mut Vec<u8>, level: Level, now: Instant) -> bool {
        let li = level as usize;
        let established = self.state == State::Established;
        let cc_room = self.cwnd.saturating_sub(self.in_flight);
        let probing = self.spaces[li].probes > 0;
        let can_elicit = probing || cc_room >= self.mtu as u64;
        let sp = &self.spaces[li];
        let want_ack = sp.ack_pending || sp.ack_deadline.is_some_and(|d| d <= now);
        let want_crypto = sp.has_crypto() && can_elicit;
        let want_control = level == Level::App
            && established
            && can_elicit
            && (self.max_data_pending
                || self.max_streams_uni_pending
                || !self.max_stream_data_pending.is_empty()
                || !self.control_pending.is_empty()
                || self.ack_freq.pending
                || self.path_response.is_some());
        let want_stream =
            level == Level::App && established && can_elicit && !self.send_queue.is_empty();
        if !(want_ack || want_crypto || want_control || want_stream || probing) || sp.tx.is_none() {
            return false;
        }
        let start = out.len();
        let pn = sp.next_pn;
        let pn_len = packet::pn_len(pn, sp.largest_acked);
        let (len_at, pn_at) = self.put_header(out, level, pn, pn_len);
        let limit = self.mtu - TAG;
        let mut frames: Vec<Retx> = Vec::new();
        let mut eliciting = false;
        // ACK first.
        let sp = &mut self.spaces[li];
        if !sp.rx_ranges.is_empty()
            && (want_ack || probing || want_crypto || want_stream || want_control)
        {
            let delay = sp.rx_largest_at.map_or(0, |t| {
                (now.saturating_duration_since(t).as_micros() as u64) >> ACK_DELAY_EXPONENT
            });
            let delay = if level == Level::App { delay } else { 0 };
            if out.len() + frame::ack_len(&sp.rx_ranges, delay) <= limit {
                frame::put_ack(out, &sp.rx_ranges, delay);
                sp.ack_pending = false;
                sp.ack_deadline = None;
            }
        }
        // CRYPTO: lost ranges first, then new bytes.
        if can_elicit {
            while out.len() + 16 < limit {
                let sp = &mut self.spaces[li];
                let (off, end) = if let Some(&(o, e)) = sp.crypto_lost.first() {
                    (o, e)
                } else if sp.crypto_sent < sp.crypto_tx.len() as u64 {
                    (sp.crypto_sent, sp.crypto_tx.len() as u64)
                } else {
                    break;
                };
                let hdr = frame::crypto_header_len(off, (end - off) as usize);
                let n = ((limit - out.len()).saturating_sub(hdr) as u64).min(end - off) as usize;
                if n == 0 {
                    break;
                }
                frame::put_crypto_header(out, off, n);
                out.extend_from_slice(&sp.crypto_tx[off as usize..off as usize + n]);
                let new_end = off + n as u64;
                if sp.crypto_lost.first().is_some_and(|&(o, _)| o == off) {
                    if new_end >= end {
                        sp.crypto_lost.remove(0);
                    } else {
                        sp.crypto_lost[0].0 = new_end;
                    }
                } else {
                    sp.crypto_sent = new_end;
                }
                frames.push(Retx::Crypto { off, len: n as u32 });
                eliciting = true;
            }
        }
        if level == Level::App && established && can_elicit {
            self.write_control(out, limit, &mut frames, &mut eliciting);
            self.write_streams(out, limit, &mut frames, &mut eliciting);
        }
        let sp = &mut self.spaces[li];
        if probing && !eliciting {
            out.push(0x01); // PING
            eliciting = true;
        }
        if out.len() == pn_at + pn_len {
            // Nothing fit after all.
            out.truncate(start);
            return false;
        }
        // Pad: header-protection sample, and client Initials fill the datagram.
        let min_end = pn_at + pn_len + packet::min_payload(pn_len);
        let mut end = out.len().max(min_end);
        if level == Level::Initial {
            end = end.max(MIN_INITIAL - TAG);
        }
        out.resize(end, 0);
        out.extend_from_slice(&[0u8; TAG]);
        let keys = sp.tx.as_ref().expect("checked above");
        let total = out.len();
        if packet::seal(out, start, total, len_at, pn_at, pn, keys).is_err() {
            // The frames are taken from their queues already: without the
            // packet they would be lost to retransmission. Packet
            // protection failing is the end (BCrypt failed us), with no
            // `CONNECTION_CLOSE` it could protect.
            out.truncate(start);
            self.closed
                .get_or_insert(Closed::Tls(Error::new(Kind::Tls, "QUIC packet protection")));
            self.close_frame = None;
            self.state = State::Closed;
            return false;
        }
        sp.next_pn += 1;
        if sp.probes > 0 && eliciting {
            sp.probes -= 1;
        }
        let size = (out.len() - start) as u64;
        if eliciting {
            sp.last_eliciting = Some(now);
            self.in_flight += size;
            self.peak_flight = self.peak_flight.max(self.in_flight);
            if !self.sent_since_recv {
                self.sent_since_recv = true;
                self.idle_deadline = Some(now + self.idle_timeout());
            }
        }
        // ACK-only packets are neither in flight nor retransmitted: nothing
        // to remember (a download's ACKs would pile up unacknowledged).
        if eliciting {
            self.spaces[li].sent.push_back(Sent {
                pn,
                time: now,
                size,
                frames,
            });
        }
        true
    }

    fn write_control(
        &mut self,
        out: &mut Vec<u8>,
        limit: usize,
        frames: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) {
        if let Some(d) = self.path_response
            && out.len() + 9 <= limit
        {
            out.push(0x1b);
            out.extend_from_slice(&d);
            self.path_response = None;
            *eliciting = true;
        }
        if self.max_data_pending && out.len() + 9 <= limit {
            frame::put_simple(out, 0x10, &[self.rx_max_data]);
            self.max_data_pending = false;
            frames.push(Retx::MaxData);
            *eliciting = true;
        }
        if self.max_streams_uni_pending && out.len() + 9 <= limit {
            frame::put_simple(out, 0x13, &[self.rx_max_uni]);
            self.max_streams_uni_pending = false;
            frames.push(Retx::MaxStreamsUni);
            *eliciting = true;
        }
        while let Some(&id) = self.max_stream_data_pending.last() {
            if out.len() + 17 > limit {
                break;
            }
            self.max_stream_data_pending.pop();
            if let Some(s) = self.streams.get(&id) {
                frame::put_simple(out, 0x11, &[id, s.rx_max]);
                frames.push(Retx::MaxStreamData(id));
                *eliciting = true;
            }
        }
        if self.ack_freq.pending
            && let Some(min) = self.peer.min_ack_delay_us
            && out.len() + 2 + 4 * 8 <= limit
        {
            // Sequence, ack-eliciting threshold, requested max_ack_delay
            // (µs: the server's own, so PTOs are unchanged), reordering
            // threshold 1 (acknowledge a gap at once, as RFC 9000 does).
            let delay = (self.peer.max_ack_delay_ms * 1000).max(min);
            frame::put_simple(
                out,
                ACK_FREQUENCY,
                &[self.ack_freq.seq, self.ack_freq.threshold, delay, 1],
            );
            self.ack_freq.seq += 1;
            self.ack_freq.pending = false;
            frames.push(Retx::AckFrequency);
            *eliciting = true;
        }
        while let Some(&r) = self.control_pending.last() {
            if out.len() + 25 > limit {
                break;
            }
            self.control_pending.pop();
            match r {
                Retx::ResetStream {
                    id,
                    code,
                    final_size,
                } => {
                    frame::put_simple(out, 0x04, &[id, code, final_size]);
                }
                Retx::StopSending { id, code } => frame::put_simple(out, 0x05, &[id, code]),
                Retx::RetireConnectionId(seq) => frame::put_simple(out, 0x19, &[seq]),
                _ => continue,
            }
            frames.push(r);
            *eliciting = true;
        }
    }

    fn write_streams(
        &mut self,
        out: &mut Vec<u8>,
        limit: usize,
        frames: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) {
        let mut rounds = self.send_queue.len();
        while rounds > 0 && out.len() + 24 < limit {
            rounds -= 1;
            let Some(id) = self.send_queue.pop_front() else {
                break;
            };
            let conn_room = self.tx_max_data.saturating_sub(self.tx_data);
            let Some(s) = self.streams.get_mut(&id) else {
                continue;
            };
            let space = limit - out.len();
            let (off, end, retx) = if let Some((o, e)) = s.next_lost() {
                (o, e, true)
            } else {
                let queued_end = s.tx_base + s.tx.len() as u64;
                let end = queued_end.min(s.tx_max).min(s.tx_next + conn_room);
                (s.tx_next, end, false)
            };
            let avail = end.saturating_sub(off);
            let hdr = frame::stream_header_len(id, off, avail as usize);
            let n = (space.saturating_sub(hdr) as u64).min(avail) as usize;
            let all_queued = !retx && off + n as u64 == s.tx_base + s.tx.len() as u64;
            let fin = s.tx_fin && !s.tx_fin_sent && all_queued;
            if n == 0 && !fin {
                // Blocked on flow control (or no room): retry later.
                if s.has_tx() && (retx || avail > 0) {
                    self.send_queue.push_back(id);
                }
                continue;
            }
            frame::put_stream_header(out, id, off, n, fin);
            s.tx.copy_to(out, (off - s.tx_base) as usize, n);
            if retx {
                let first = &mut s.tx_lost[0];
                first.0 += n as u64;
                if first.0 >= first.1 {
                    s.tx_lost.remove(0);
                }
            } else {
                s.tx_next += n as u64;
                self.tx_data += n as u64;
            }
            if fin {
                s.tx_fin_sent = true;
            }
            frames.push(Retx::Stream {
                id,
                off,
                len: n as u32,
                fin,
            });
            *eliciting = true;
            if s.has_tx() {
                self.send_queue.push_back(id);
            }
        }
    }

    fn put_header(
        &self,
        out: &mut Vec<u8>,
        level: Level,
        pn: u64,
        pn_len: usize,
    ) -> (Option<usize>, usize) {
        let len_at;
        if level == Level::App {
            let phase = if self.key_phase { 0x04 } else { 0 };
            out.push(0x40 | phase | (pn_len as u8 - 1));
            out.extend_from_slice(&self.dcid);
            len_at = None;
        } else {
            let ty: u8 = if level == Level::Initial { 0 } else { 2 };
            out.push(0xc0 | (ty << 4) | (pn_len as u8 - 1));
            out.extend_from_slice(&packet::VERSION.to_be_bytes());
            out.push(self.dcid.len() as u8);
            out.extend_from_slice(&self.dcid);
            out.push(0); // zero-length source connection ID
            if level == Level::Initial {
                packet::put_varint(out, self.token.len() as u64);
                out.extend_from_slice(&self.token);
            }
            len_at = Some(out.len());
            out.extend_from_slice(&[0x40, 0]); // 2-byte Length, filled by seal
        }
        let pn_at = out.len();
        packet::put_pn(out, pn, pn_len);
        (len_at, pn_at)
    }

    fn write_close(&self, out: &mut Vec<u8>, level: Level, code: u64, app: bool) {
        let sp = &self.spaces[level as usize];
        let Some(keys) = sp.tx.as_ref() else {
            return;
        };
        let (code, app) = if app && level != Level::App {
            (0x0c, false)
        } else {
            (code, app)
        };
        let start = out.len();
        let pn = sp.next_pn;
        let (len_at, pn_at) = self.put_header(out, level, pn, 4);
        if app {
            frame::put_simple(out, 0x1d, &[code, 0]);
        } else {
            frame::put_simple(out, 0x1c, &[code, 0, 0]);
        }
        if level == Level::Initial {
            out.resize(MIN_INITIAL - TAG, 0);
        }
        out.extend_from_slice(&[0u8; TAG]);
        let total = out.len();
        if packet::seal(out, start, total, len_at, pn_at, pn, keys).is_err() {
            out.truncate(start);
        }
    }

    // ——————————————————————————— timers ———————————————————————————

    /// The next deadline (loss detection / PTO / idle).
    pub(crate) fn timeout(&self) -> Option<Instant> {
        if self.state == State::Closed {
            return None;
        }
        let ack = self.spaces[2].ack_deadline;
        [
            self.loss_deadline()
                .or_else(|| self.pto_deadline())
                .map(|(at, _)| at),
            self.idle_deadline,
            ack,
            self.previous_rx.as_ref().map(|previous| previous.until),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn loss_deadline(&self) -> Option<(Instant, Level)> {
        [Level::Initial, Level::Handshake, Level::App]
            .into_iter()
            .filter_map(|level| self.spaces[level as usize].loss_time.map(|at| (at, level)))
            .min_by_key(|&(at, _)| at)
    }

    fn pto_deadline(&self) -> Option<(Instant, Level)> {
        let peer_validated = self.confirmed || self.spaces[1].largest_acked.is_some();
        let backoff = 1u32 << self.pto_count.min(16);
        if self.spaces.iter().all(|s| s.sent.is_empty()) {
            if peer_validated {
                return None;
            }
            // Client anti-deadlock: keep probing until the server can send.
            let from = self.spaces.iter().filter_map(|s| s.last_eliciting).max()?;
            let level = if self.spaces[1].tx.is_some() {
                Level::Handshake
            } else {
                Level::Initial
            };
            return Some((from + self.pto_base() * backoff, level));
        }
        [Level::Initial, Level::Handshake, Level::App]
            .into_iter()
            .filter_map(|level| {
                let sp = &self.spaces[level as usize];
                if sp.sent.is_empty() || (level == Level::App && !self.confirmed) {
                    return None;
                }
                let mut d = self.pto_base();
                if level == Level::App {
                    d += Duration::from_millis(self.peer.max_ack_delay_ms);
                }
                Some((sp.last_eliciting? + d * backoff, level))
            })
            .min_by_key(|&(at, _)| at)
            .or_else(|| {
                // Only 1-RTT in flight before confirmation: still time it.
                let t = self.spaces[2].last_eliciting?;
                Some((t + self.pto_base() * backoff, Level::App))
            })
    }

    /// Act on an expired deadline.
    pub(crate) fn on_timeout(&mut self, now: Instant) {
        if self.state == State::Closed {
            return;
        }
        if self
            .previous_rx
            .as_ref()
            .is_some_and(|previous| previous.until <= now)
        {
            self.previous_rx = None;
        }
        if self.idle_deadline.is_some_and(|d| d <= now) {
            if self.closed.is_none() {
                self.closed = Some(Closed::Idle);
            }
            self.state = State::Closed;
            return;
        }
        if let Some((at, level)) = self.loss_deadline() {
            if at <= now {
                self.detect_lost(level, now);
            }
            return;
        }
        let Some((_, level)) = self.pto_deadline().filter(|(at, _)| *at <= now) else {
            return;
        };
        self.pto_count += 1;
        if self.pto_count >= 3 && self.mtu > MAX_DATAGRAM {
            // A black hole for the larger size (RFC 8899 §4.3): back down.
            self.mtu = MAX_DATAGRAM;
        }
        let target = level as usize;
        // Probe: resend the oldest unacknowledged data (no congestion
        // penalty), else a PING.
        let frames: Vec<Retx> = self.spaces[target]
            .sent
            .iter()
            .take(2)
            .flat_map(|s| s.frames.iter().copied())
            .collect();
        self.requeue(level, &frames);
        self.spaces[target].probes = 2;
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::fuzz::Rng;
    use super::*;

    #[test]
    fn ranges_merge() {
        let mut r = Vec::new();
        add_range(&mut r, 5, 5);
        add_range(&mut r, 7, 7);
        add_range(&mut r, 1, 2);
        assert_eq!(r, vec![(7, 7), (5, 5), (1, 2)], "disjoint, highest first");
        add_range(&mut r, 6, 6);
        assert_eq!(r, vec![(5, 7), (1, 2)], "bridged");
        add_range(&mut r, 3, 4);
        assert_eq!(r, vec![(1, 7)], "all");
        assert!(in_ranges(&r, 4) && !in_ranges(&r, 8), "membership");
    }

    const TEST_LOCAL: Local = Local {
        idle_ms: 30_000,
        max_data: 1 << 20,
        stream_window: 64 << 10,
        max_streams_uni: 4,
    };

    /// A connection past the handshake with fake 1-RTT keys, and the
    /// server's sealing keys for them.
    pub(in super::super) fn established() -> (Conn, DirKeys) {
        let cred = Arc::new(Credential::new(&crate::Config::default()).expect("credential"));
        let mut c = Conn::new(cred, "localhost", TEST_LOCAL, Instant::now()).expect("conn");
        let s2c = [7u8; 32];
        c.spaces[2].rx = Some(DirKeys::from_secret(crypto::Suite::Aes128, &s2c).expect("keys"));
        c.spaces[2].tx = Some(DirKeys::from_secret(crypto::Suite::Aes128, &[9; 32]).expect("keys"));
        c.state = State::Established;
        c.confirmed = true;
        c.drop_space(Level::Initial);
        c.drop_space(Level::Handshake);
        c.peer.max_stream_data_bidi_remote = 1 << 16;
        c.peer.max_stream_data_uni = 1 << 16;
        c.tx_max_data = 1 << 20;
        c.peer_max_bidi = 8;
        c.peer_max_uni = 3;
        let server = DirKeys::from_secret(crypto::Suite::Aes128, &s2c).expect("keys");
        (c, server)
    }

    /// A 1-RTT packet from the server (zero-length destination ID).
    fn short_packet(keys: &DirKeys, pn: u64, payload: &[u8]) -> Vec<u8> {
        short_packet_in_phase(keys, pn, payload, false)
    }

    fn short_packet_in_phase(keys: &DirKeys, pn: u64, payload: &[u8], phase: bool) -> Vec<u8> {
        let mut out = vec![0x43 | if phase { 0x04 } else { 0 }];
        let pn_at = out.len();
        packet::put_pn(&mut out, pn, 4);
        out.extend_from_slice(payload);
        let min = pn_at + 4 + packet::min_payload(4);
        if out.len() < min {
            out.resize(min, 0);
        }
        out.extend_from_slice(&[0; TAG]);
        let end = out.len();
        packet::seal(&mut out, 0, end, None, pn_at, pn, keys).expect("seal");
        out
    }

    /// One frame, well-formed in shape. `hostile`: any values (most are
    /// errors that close the connection); else values a correct peer might
    /// send, so the connection lives long enough to reach deep states.
    /// `sent` = packets we sent in the space (ACK bounds).
    #[expect(
        clippy::too_many_lines,
        reason = "generate every supported frame type in one match"
    )]
    pub(super) fn random_frame(rng: &mut Rng, out: &mut Vec<u8>, hostile: bool, sent: u64) {
        use packet::put_varint as v;
        let ids: &[u64] = if hostile {
            &[0, 4, 8, 1, 2, 3, 6, 7, 11, 15, 19, 100, (1 << 62) - 1]
        } else {
            &[0, 4, 8, 12, 3, 7, 11, 15]
        };
        let sid = ids[rng.below(ids.len() as u64) as usize];
        let val = |rng: &mut Rng, sane: u64| if hostile { rng.edge() } else { rng.below(sane) };
        match rng.below(if hostile { 22 } else { 19 }) {
            0 => out.push(0),
            2 | 3 if hostile || sent > 0 => {
                let largest = if hostile { rng.edge() } else { rng.below(sent) };
                let first = val(rng, 4).min(largest);
                let mut lo = largest - first;
                let mut gaps = Vec::new();
                for _ in 0..rng.below(5) {
                    let (gap, len) = (rng.below(4), rng.below(4));
                    if !hostile && lo < gap + len + 2 {
                        break;
                    }
                    gaps.push((gap, len));
                    lo = lo.saturating_sub(gap + len + 2);
                }
                out.push(2);
                v(out, largest);
                v(out, val(rng, 1000));
                v(out, gaps.len() as u64);
                v(out, first);
                for (gap, len) in gaps {
                    v(out, gap);
                    v(out, len);
                }
            }
            4 if hostile || rng.below(6) == 0 => {
                frame::put_simple(out, 0x04, &[sid, val(rng, 16), val(rng, 70_000)]);
            }
            1..=4 => out.push(1),
            5 => frame::put_simple(out, 0x05, &[sid, val(rng, 16)]),
            6 => {
                let n = rng.below(40) as usize;
                frame::put_crypto_header(out, val(rng, 2000), n);
                out.extend(rng.bytes(n));
            }
            7..=11 => {
                let n = rng.below(300) as usize;
                let off = if hostile && rng.below(2) == 0 {
                    rng.edge()
                } else {
                    rng.below(66_000)
                };
                frame::put_stream_header(
                    out,
                    sid,
                    off,
                    n,
                    rng.below(if hostile { 4 } else { 80 }) == 0,
                );
                out.extend(rng.bytes(n));
            }
            12 => frame::put_simple(out, 0x10, &[val(rng, 1 << 24)]),
            13 => frame::put_simple(out, 0x11, &[sid, val(rng, 1 << 24)]),
            14 => frame::put_simple(out, 0x12 + rng.below(2), &[val(rng, 64)]),
            15 => match rng.below(2) {
                0 => frame::put_simple(out, 0x15, &[sid, val(rng, 1 << 20)]),
                _ => frame::put_simple(
                    out,
                    [0x14, 0x16, 0x17][rng.below(3) as usize],
                    &[val(rng, 1 << 20)],
                ),
            },
            16 => {
                let seq = val(rng, 8);
                frame::put_simple(
                    out,
                    0x18,
                    &[
                        seq,
                        if hostile {
                            rng.edge()
                        } else {
                            rng.below(seq + 1)
                        },
                    ],
                );
                let n = if hostile {
                    rng.below(22) as u8
                } else {
                    1 + rng.below(20) as u8
                };
                out.push(n);
                out.extend(rng.bytes(usize::from(n) + 16));
            }
            17 => {
                out.push(0x1a + rng.below(2) as u8);
                out.extend(rng.bytes(8));
            }
            18 => out.push(0x1e),
            19 => frame::put_simple(out, 0x19, &[rng.edge()]),
            20 => {
                let n = rng.below(20);
                frame::put_simple(out, 0x1c + rng.below(2), &[rng.edge(), 0, n]);
                out.extend(rng.bytes(n as usize));
            }
            _ => {
                let n = rng.below(12) as usize;
                out.extend(rng.bytes(n));
            }
        }
    }

    /// Bytes a connection holds for the peer's streams (reassembly).
    fn rx_buffered(c: &Conn) -> usize {
        c.streams
            .iter()
            .map(|(_, s)| s.rx.ready.len() + s.rx.pending.iter().map(|p| p.1.len()).sum::<usize>())
            .sum()
    }

    /// Authenticated 1-RTT packets of hostile frames: no panic, and what
    /// the connection buffers stays inside the windows it granted.
    #[test]
    fn hostile_frames_never_panic() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut out = Vec::new();
        for round in 0..1000 {
            let (mut c, keys) = established();
            // Half the rounds before HANDSHAKE_DONE (ack delays unclamped).
            c.confirmed = round % 2 == 0;
            let t0 = Instant::now();
            for _ in 0..4 {
                let _ = c
                    .open_bidi()
                    .map(|id| c.write(id, rng.bytes(3000).into(), true));
            }
            for pn in 0..60u64 {
                let mut payload = Vec::new();
                let hostile = rng.below(40) == 0;
                for _ in 0..=rng.below(6) {
                    let sent = c.spaces[2].next_pn;
                    random_frame(&mut rng, &mut payload, hostile, sent);
                }
                let now = t0 + Duration::from_millis(pn * 3);
                let mut d = short_packet(&keys, pn + rng.below(3), &payload);
                c.recv(&mut d, now);
                while c.poll_transmit(&mut out, now) {
                    assert!(out.len() <= PROBE_DATAGRAM, "datagram size");
                }
                for ev in c.events().collect::<Vec<_>>() {
                    if let Event::Readable(id) | Event::NewUni(id) = ev
                        && rng.below(2) == 0
                    {
                        let _ = c.read(id);
                    }
                }
                if rng.below(8) == 0 {
                    c.on_timeout(now + Duration::from_secs(1));
                }
                let windows = TEST_LOCAL.stream_window as usize * (8 + 4);
                assert!(
                    rx_buffered(&c) <= windows,
                    "round {round}: {} buffered",
                    rx_buffered(&c)
                );
                assert!(
                    c.rx_data_taken <= c.rx_data_highest,
                    "credit beyond what arrived"
                );
                if c.closed().is_some() {
                    break;
                }
            }
        }
    }

    /// Garbage datagrams (and garbage after a valid header) are dropped
    /// without panicking, at every packet-number space.
    #[test]
    fn garbage_datagrams_never_panic() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let cred = Arc::new(Credential::new(&crate::Config::default()).expect("credential"));
        let mut c =
            Conn::new(Arc::clone(&cred), "localhost", TEST_LOCAL, Instant::now()).expect("conn");
        for i in 0..20_000 {
            let n = rng.below(1400) as usize;
            let mut d = rng.bytes(n);
            if let Some(b) = d.first_mut() {
                // Mostly long headers with plausible versions.
                match rng.below(4) {
                    0 => *b |= 0xc0,
                    1 => {
                        *b |= 0xc0;
                        if d.len() > 5 {
                            d[1..5].copy_from_slice(&packet::VERSION.to_be_bytes());
                        }
                    }
                    2 => *b = (*b & 0x3f) | 0x40,
                    _ => {}
                }
            }
            c.recv(&mut d, Instant::now());
            let mut out = Vec::new();
            while c.poll_transmit(&mut out, Instant::now()) {}
            if c.closed().is_some() || i % 2000 == 0 {
                c = Conn::new(Arc::clone(&cred), "localhost", TEST_LOCAL, Instant::now())
                    .expect("conn");
            }
        }
        let (mut c, _) = established();
        for _ in 0..5_000 {
            let n = rng.below(200) as usize;
            let mut d = vec![0x40 | rng.below(64) as u8];
            d.extend(rng.bytes(n));
            c.recv(&mut d, Instant::now());
        }
    }

    /// The send queue against a flat model: random writes, acknowledged
    /// prefixes and reads at random offsets agree byte for byte.
    #[test]
    fn send_queue_matches_model() {
        let mut rng = Rng(0x7e57_9a11);
        for _ in 0..200 {
            let (mut q, mut model) = (TxQueue::default(), Vec::<u8>::new());
            for _ in 0..40 {
                match rng.below(3) {
                    0 => {
                        let b = rng.some(3000);
                        model.extend_from_slice(&b);
                        q.push(b.into());
                    }
                    1 => {
                        let n = rng.below(model.len() as u64 + 2) as usize;
                        q.advance(n);
                        model.drain(..n.min(model.len()));
                    }
                    _ => {
                        let from = rng.below(model.len() as u64 + 1) as usize;
                        let n = rng.below((model.len() - from) as u64 + 1) as usize;
                        let mut out = vec![7];
                        q.copy_to(&mut out, from, n);
                        assert_eq!(&out[1..], &model[from..from + n]);
                    }
                }
                assert_eq!(q.len(), model.len());
                assert_eq!(q.chunks.iter().map(Bytes::len).sum::<usize>(), model.len());
            }
        }
    }

    /// Random overlapping segments against a byte-array model: same bytes
    /// out, never more held than the window, holes capped, and data that
    /// fills a hole is never refused.
    #[test]
    fn reassembly_matches_model_and_stays_bounded() {
        let mut rng = Rng(0xdead_beef_cafe_f00d);
        let mut refused = 0;
        for round in 0..400 {
            // Odd rounds: tiny segments, to hit the hole cap.
            let longest = if round % 2 == 1 { 6 } else { 700 };
            let window = 1 + rng.below(20_000) as usize;
            let truth = rng.bytes(window);
            let mut rx = Recv::default();
            let mut have = vec![false; window];
            let mut out = Vec::new();
            for _ in 0..400 {
                let off = rng.below(window as u64) as usize;
                let len = 1 + rng.below(((window - off) as u64).min(longest)) as usize;
                let end = off + len;
                let touches = off as u64 <= rx.end()
                    || have[off.saturating_sub(1)..end.min(window)]
                        .iter()
                        .any(|&h| h)
                    || have.get(end).copied().unwrap_or(false);
                if rx.insert(off as u64, &truth[off..end]) {
                    have[off..end].iter_mut().for_each(|h| *h = true);
                } else {
                    assert!(!touches, "a touching segment was refused");
                    assert!(rx.pending.len() >= MAX_HOLES, "refused below the cap");
                    refused += 1;
                }
                let held = rx.ready.len() + rx.pending.iter().map(|p| p.1.len()).sum::<usize>();
                assert!(held <= window, "held {held} > window {window}");
                assert!(rx.pending.len() <= MAX_HOLES, "holes");
                if rng.below(4) == 0 {
                    out.extend(rx.take());
                }
            }
            out.extend(rx.take());
            assert_eq!(out[..], truth[..out.len()], "in-order bytes");
            let contiguous = have.iter().take_while(|&&h| h).count();
            assert_eq!(out.len(), contiguous, "everything contiguous delivered");
        }
        assert!(refused > 0, "the cap was exercised");
    }

    pub(in super::super) fn deliver(c: &mut Conn, keys: &DirKeys, pn: &mut u64, frames: &[u8]) {
        let mut d = short_packet(keys, *pn, frames);
        *pn += 1;
        c.recv(&mut d, Instant::now());
    }

    /// A stream the reader abandons, then the peer resets: every byte the
    /// peer sent returns to the connection window, and the stream goes.
    #[test]
    fn resets_return_connection_credit() {
        let (mut c, keys) = established();
        let mut pn = 0;
        let id = c.open_bidi().expect("stream");
        c.write(id, Bytes::from_static(b"GET"), true);
        let mut f = Vec::new();
        frame::put_stream_header(&mut f, id, 0, 1000, false);
        f.extend([1u8; 1000]);
        frame::put_stream_header(&mut f, id, 5000, 1000, false);
        f.extend([2u8; 1000]);
        deliver(&mut c, &keys, &mut pn, &f);
        assert_eq!(c.rx_data_highest, 6000, "highest offset counted");
        c.reset(id, 0x10c);
        assert_eq!(c.rx_data_taken, 6000, "abandoned bytes credited");
        assert!(
            c.streams.contains_key(&id),
            "kept until the final size is known"
        );
        let mut f = Vec::new();
        frame::put_stream_header(&mut f, id, 6000, 500, false);
        f.extend([3u8; 500]);
        frame::put_simple(&mut f, 0x04, &[id, 0x10c, 9000]);
        deliver(&mut c, &keys, &mut pn, &f);
        assert!(c.closed.is_none(), "{:?}", c.closed);
        assert_eq!(
            (c.rx_data_highest, c.rx_data_taken),
            (9000, 9000),
            "final size credited"
        );
        assert!(!c.streams.contains_key(&id), "forgotten");
    }

    #[test]
    fn reset_final_size_is_checked() {
        for (final_size, ok) in [(999, false), (1000, true), (1 << 17, false)] {
            let (mut c, keys) = established();
            let mut pn = 0;
            let id = c.open_bidi().expect("stream");
            let mut f = Vec::new();
            frame::put_stream_header(&mut f, id, 0, 1000, false);
            f.extend([1u8; 1000]);
            frame::put_simple(&mut f, 0x04, &[id, 1, final_size]);
            deliver(&mut c, &keys, &mut pn, &f);
            assert_eq!(
                c.closed.is_none(),
                ok,
                "final size {final_size}: {:?}",
                c.closed
            );
        }
    }

    /// `STOP_SENDING` resets our request body but the response still arrives.
    #[test]
    fn stop_sending_keeps_the_response() {
        let (mut c, keys) = established();
        let mut pn = 0;
        let id = c.open_bidi().expect("stream");
        c.write(id, vec![0u8; 50_000].into(), false);
        let mut out = Vec::new();
        while c.poll_transmit(&mut out, Instant::now()) {}
        let mut f = Vec::new();
        frame::put_simple(&mut f, 0x05, &[id, 0x100]);
        frame::put_stream_header(&mut f, id, 0, 5, true);
        f.extend(b"hello");
        deliver(&mut c, &keys, &mut pn, &f);
        assert!(
            c.control_pending
                .iter()
                .any(|r| matches!(r, Retx::ResetStream { id: i, code: 0x100, .. } if *i == id)),
            "RESET_STREAM queued"
        );
        assert_eq!(
            c.read(id),
            (Bytes::from_static(b"hello"), true, None),
            "response delivered"
        );
        let mut f = Vec::new();
        frame::put_simple(&mut f, 0x05, &[3, 0]); // a server uni stream: receive-only
        deliver(&mut c, &keys, &mut pn, &f);
        assert_eq!(
            c.closed,
            Some(Closed::Local {
                code: 0x05,
                app: false
            }),
            "stream state"
        );
    }

    fn new_cid(seq: u64, retire: u64, cid: u8) -> Vec<u8> {
        let mut f = Vec::new();
        frame::put_simple(&mut f, 0x18, &[seq, retire]);
        f.push(4);
        f.extend([cid; 4]);
        f.extend([cid; 16]);
        f
    }

    #[test]
    fn connection_ids_rotate_and_are_limited() {
        let (mut c, keys) = established();
        c.dcid = vec![0xaa; 8];
        let mut pn = 0;
        deliver(&mut c, &keys, &mut pn, &new_cid(1, 0, 1));
        assert_eq!(c.spare_cids.len(), 1, "spare kept");
        deliver(&mut c, &keys, &mut pn, &new_cid(2, 2, 2));
        assert!(c.closed.is_none(), "{:?}", c.closed);
        assert_eq!(
            (c.dcid_seq, &c.dcid[..]),
            (2, &[2u8; 4][..]),
            "moved past the floor"
        );
        assert_eq!(c.reset_token, Some([2; 16]), "its reset token");
        let retired: Vec<u64> = c
            .control_pending
            .iter()
            .filter_map(|r| {
                if let Retx::RetireConnectionId(s) = r {
                    Some(*s)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(retired, vec![1, 0], "both older IDs retired");
        deliver(&mut c, &keys, &mut pn, &new_cid(3, 0, 3));
        assert!(c.closed.is_none(), "two active: at the limit");
        deliver(&mut c, &keys, &mut pn, &new_cid(4, 0, 4));
        assert_eq!(
            c.closed,
            Some(Closed::Local {
                code: 0x09,
                app: false
            }),
            "over the limit"
        );
    }

    #[test]
    fn stateless_reset_closes() {
        let (mut c, keys) = established();
        c.reset_token = Some([0x5a; 16]);
        let mut d = short_packet(&keys, 0, &[1]);
        let n = d.len();
        d[n - 16..].copy_from_slice(&[0x5b; 16]);
        c.recv(&mut d, Instant::now());
        assert!(c.closed.is_none(), "wrong token: dropped");
        d[n - 16..].copy_from_slice(&[0x5a; 16]);
        c.recv(&mut d, Instant::now());
        assert_eq!(c.closed, Some(Closed::Reset), "reset");
        assert_eq!(c.state, State::Closed, "silently");
    }

    #[test]
    fn version_negotiation_is_validated() {
        let cred = Arc::new(Credential::new(&crate::Config::default()).expect("credential"));
        let mut c = Conn::new(cred, "localhost", TEST_LOCAL, Instant::now()).expect("conn");
        let vn = |scid: &[u8], versions: &[u32]| {
            let mut d = vec![0x80, 0, 0, 0, 0, 0, scid.len() as u8];
            d.extend_from_slice(scid);
            for v in versions {
                d.extend_from_slice(&v.to_be_bytes());
            }
            d
        };
        let odcid = c.original_dcid.clone();
        c.recv(&mut vn(&odcid, &[0x6b33_43cf, 1]), Instant::now());
        assert!(c.closed.is_none(), "lists v1: ignored");
        c.recv(&mut vn(&[1, 2, 3], &[0x6b33_43cf]), Instant::now());
        assert!(c.closed.is_none(), "not our ID: ignored");
        let mut to_other = vn(&odcid, &[0x6b33_43cf]);
        to_other[5] = 1;
        to_other.insert(6, 9);
        c.recv(&mut to_other, Instant::now());
        assert!(c.closed.is_none(), "not to our (empty) ID: ignored");
        c.recv(&mut vn(&odcid, &[0x6b33_43cf]), Instant::now());
        assert_eq!(c.closed, Some(Closed::Version), "genuine");
    }

    /// A Retry acts once, before any server Initial; the record of one
    /// outlives the Initial keys (RFC 9001 A.4's packet).
    #[test]
    fn retry_only_before_the_server_initial() {
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let retry = hex("ff000000010008f067a5502a4262b5746f6b656e04a265ba2eff4d829058fb3f0f2496ba");
        for answered in [false, true] {
            let cred = Arc::new(Credential::new(&crate::Config::default()).expect("credential"));
            let mut c = Conn::new(cred, "localhost", TEST_LOCAL, Instant::now()).expect("conn");
            c.original_dcid = hex("8394c8f03e515708");
            c.dcid.clone_from(&c.original_dcid);
            if answered {
                // A server Initial was accepted, then its space dropped.
                c.server_scid = Some(vec![5; 8]);
                c.drop_space(Level::Initial);
            }
            c.recv(&mut retry.clone(), Instant::now());
            let took = c.dcid == hex("f067a5502a4262b5");
            assert_eq!(took, !answered, "answered: {answered}");
            assert_eq!(c.token == b"token", !answered);
        }
        // A token our Initials could not carry in a minimum datagram (with
        // room for a frame) is not a Retry to follow.
        for (len, took) in [(1080, true), (1140, false)] {
            let cred = Arc::new(Credential::new(&crate::Config::default()).expect("credential"));
            let mut c = Conn::new(cred, "localhost", TEST_LOCAL, Instant::now()).expect("conn");
            c.original_dcid = hex("8394c8f03e515708");
            c.dcid.clone_from(&c.original_dcid);
            let mut body = hex("ff000000010008f067a5502a4262b5");
            body.extend(std::iter::repeat_n(0x5a, len));
            let mut retry = crypto::retry_sealed(&c.original_dcid, &body);
            c.recv(&mut retry, Instant::now());
            assert_eq!(c.token.len() == len, took, "a {len}-byte token");
            if took {
                let mut out = Vec::new();
                assert!(
                    c.poll_transmit(&mut out, Instant::now()),
                    "the Initial goes out"
                );
                assert_eq!(out.len(), MIN_INITIAL, "within the minimum datagram");
            }
        }
    }

    /// Lost packets spanning the persistent congestion duration, with none
    /// acknowledged between them, collapse the window to the minimum (RFC
    /// 9002 §7.6), past what an ordinary recovery halves it to.
    #[test]
    fn persistent_congestion_collapses_the_window() {
        let (mut c, _) = established();
        let t0 = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .expect("uptime");
        c.smoothed_rtt = Some(Duration::from_millis(10));
        c.rttvar = Duration::from_millis(1);
        c.first_sample = Some(t0);
        c.cwnd = 40 * c.mtu as u64;
        let pns = send_data(&mut c, 9000);
        let last = *pns.last().expect("sent");
        assert!(last >= 5, "enough packets: {pns:?}");
        // One packet every 100 ms (the first ones span far more than 3
        // PTOs), the last one acknowledged 10 ms after it went.
        let now = Instant::now();
        let n = c.spaces[2].sent.len() as u32;
        for (i, s) in (0u32..).zip(c.spaces[2].sent.iter_mut()) {
            let ago = Duration::from_millis(10) + Duration::from_millis(100) * (n - 1 - i);
            s.time = now.checked_sub(ago).expect("uptime");
        }
        c.on_ack(Level::App, last, 0, &[(last, last)], now)
            .expect("ack");
        assert_eq!(c.cwnd, MIN_WINDOW, "persistent congestion");
        assert!(c.undo.is_none(), "nothing to undo");
    }

    /// A late arrival from an earlier recovery episode shows reordering,
    /// but cannot undo the cut of the current one (a real loss).
    #[test]
    fn a_reordered_packet_can_use_the_previous_key_phase() {
        let (mut c, mut keys) = established();
        let now = Instant::now();
        let mut first = short_packet(&keys, 0, &[1]);
        let mut reordered = short_packet(&keys, 1, &[1]);
        let next = keys.next_phase().unwrap();
        keys.set_phase(next);
        let mut updated = short_packet_in_phase(&keys, 2, &[1], true);
        c.recv(&mut first, now);
        c.recv(&mut updated, now);
        c.recv(&mut reordered, now);
        assert!(in_ranges(&c.spaces[Level::App as usize].rx_ranges, 1));
        assert!(c.key_phase);
        let expires = c.previous_rx.as_ref().unwrap().until;
        c.on_timeout(expires);
        assert!(c.previous_rx.is_none());
    }

    #[test]
    fn unconfirmed_close_is_readable_with_handshake_keys() {
        let (mut c, _) = established();
        c.confirmed = false;
        c.spaces[Level::Handshake as usize].tx =
            Some(DirKeys::from_secret(crypto::Suite::Aes128, &[42; 32]).unwrap());
        c.close(0x100);
        let mut datagram = Vec::new();
        assert!(c.poll_transmit(&mut datagram, Instant::now()));
        assert_eq!((datagram[0] >> 4) & 3, 2, "Handshake packet first");
        let handshake = packet::parse_header(&datagram, 0).unwrap();
        assert!(handshake.end < datagram.len(), "also a 1-RTT close");
    }

    pub(in super::super) fn exhaust_application_key(c: &mut Conn) {
        c.spaces[Level::App as usize].next_pn = AES_GCM_PACKET_LIMIT - 1;
    }

    #[test]
    fn application_ack_waits_for_second_in_order_packet() {
        let (mut conn, server) = established();
        let now = Instant::now();
        conn.recv(&mut short_packet(&server, 0, &[1]), now);
        let app = Level::App as usize;
        assert!(!conn.spaces[app].ack_pending);
        assert_eq!(conn.spaces[app].ack_deadline, Some(now + ACK_DELAY));
        conn.recv(&mut short_packet(&server, 1, &[1]), now);
        assert!(conn.spaces[app].ack_pending);

        let (mut conn, server) = established();
        conn.recv(&mut short_packet(&server, 1, &[1]), now);
        assert!(conn.spaces[app].ack_pending, "acknowledge gaps immediately");
    }

    #[test]
    fn peer_path_challenge_sends_immediately_on_the_existing_path() {
        let (mut conn, server) = established();
        let now = Instant::now();
        let rtt = Duration::from_millis(12);
        conn.smoothed_rtt = Some(rtt);
        conn.cwnd = 4 * INITIAL_WINDOW;
        let challenge = [0x1a, 1, 2, 3, 4, 5, 6, 7, 8];
        conn.recv(&mut short_packet(&server, 0, &challenge), now);
        assert!(conn.path_response.is_some());
        assert!(conn.poll_transmit(&mut Vec::new(), now));
        assert!(conn.path_response.is_none());
        assert_eq!(conn.cwnd, 4 * INITIAL_WINDOW);
        assert_eq!(conn.smoothed_rtt, Some(rtt));
    }

    #[test]
    fn packet_budget_reserves_a_close() {
        let (mut c, _) = established();
        exhaust_application_key(&mut c);
        let mut datagram = Vec::new();
        assert!(c.poll_transmit(&mut datagram, Instant::now()));
        assert!(c.is_closing());
        assert!(!c.poll_transmit(&mut datagram, Instant::now()));
    }

    #[test]
    fn pending_cid_retirements_are_coalesced() {
        let (mut c, _) = established();
        c.retire_cid(0).unwrap();
        let mut frames = Vec::new();
        c.write_control(&mut Vec::new(), 1200, &mut frames, &mut false);
        c.retire_cid(0).unwrap();
        assert!(c.control_pending.is_empty(), "already in flight");
        for _ in 0..2 {
            c.requeue(Level::App, &frames);
        }
        assert_eq!(c.control_pending.len(), 1);
    }

    #[test]
    fn retiring_peer_uni_streams_replenishes_credit() {
        let (mut c, _) = established();
        let window = TEST_LOCAL.max_streams_uni;
        for n in 0..window * 2 {
            let id = n * 4 + 3;
            c.on_stream(id, 0, b"extension", true).unwrap();
            assert!(c.read(id).1);
            assert_eq!(c.rx_max_uni, window + n + 1);
            assert!(c.streams.is_empty());
        }
        assert!(c.poll_transmit(&mut Vec::new(), Instant::now()));
        let frames = c.spaces[Level::App as usize]
            .sent
            .back()
            .unwrap()
            .frames
            .clone();
        assert!(
            frames
                .iter()
                .any(|frame| matches!(frame, Retx::MaxStreamsUni))
        );
        assert!(!c.max_streams_uni_pending);
        c.requeue(Level::App, &frames);
        assert!(c.max_streams_uni_pending);
    }

    #[test]
    fn pto_probes_the_space_that_armed_it() {
        let (mut c, _) = established();
        let now = Instant::now();
        c.confirmed = false;
        for (level, time) in [
            (Level::App, now),
            (Level::Handshake, now + Duration::from_millis(1)),
        ] {
            let space = &mut c.spaces[level as usize];
            space.last_eliciting = Some(time);
            space.sent.push_back(Sent {
                pn: 0,
                time,
                size: 1,
                frames: Vec::new(),
            });
        }
        let at = c.timeout().unwrap();
        c.on_timeout(at);
        assert_eq!(c.spaces[Level::Handshake as usize].probes, 2);
        assert_eq!(c.spaces[Level::App as usize].probes, 0);
    }

    #[test]
    fn a_late_packet_undoes_only_its_own_episode() {
        let (mut c, _) = established();
        let first = send_data(&mut c, 9000);
        assert!(first.len() >= 6, "{first:?}");
        let then = Instant::now();
        // Episode 1: packet 2 lost (it is only late).
        c.on_ack(Level::App, 5, 0, &[(3, 5), (0, 1)], then)
            .expect("ack");
        assert!(c.recovery_start.is_some(), "episode 1");
        c.spaces[2].sent.retain(|s| s.pn > 5);
        let next = then + Duration::from_millis(2);
        let id = c.open_bidi().expect("stream");
        c.write(id, vec![7u8; 9000].into(), true);
        let mut out = Vec::new();
        while c.poll_transmit(&mut out, next) {}
        let last = c.spaces[2].sent.back().expect("sent").pn;
        assert!(last >= 11, "enough packets");
        let low = c.spaces[2].sent.front().expect("sent").pn;
        // Episode 2: packet `low` lost for real.
        c.on_ack(
            Level::App,
            last,
            0,
            &[(low + 1, last), (0, 1), (3, 5)],
            next,
        )
        .expect("ack");
        let cut = c.cwnd;
        assert_eq!(c.ssthresh, cut, "episode 2");
        // Packet 2 turns up: the path reorders, episode 2 stays cut.
        c.on_ack(Level::App, last, 0, &[(low + 1, last), (0, 5)], next)
            .expect("ack");
        assert_eq!(
            (c.cwnd, c.ssthresh),
            (cut, cut),
            "a real loss is not undone"
        );
        assert!(c.reorder > PACKET_THRESHOLD, "reordering learnt");
    }

    /// The PMTU probe counts as lost once its deadline passes, though no
    /// packet after it was acknowledged.
    #[test]
    fn pmtu_probe_expires() {
        let (mut c, _) = established();
        c.peer.max_udp_payload = 1500;
        let mut out = Vec::new();
        let now = Instant::now();
        assert!(c.poll_transmit(&mut out, now), "the probe");
        let (probe, _, expires) = c.mtu_probe.expect("outstanding");
        let id = c.open_bidi().expect("stream");
        c.write(id, vec![7u8; 10].into(), true);
        assert!(c.poll_transmit(&mut out, now), "a packet after it");
        let next = probe + 1;
        c.on_ack(Level::App, next, 0, &[(next, next)], expires)
            .expect("ack");
        assert!(c.mtu_probe.is_none() && c.mtu_done, "lost");
        assert_eq!(c.mtu, MAX_DATAGRAM, "stays at the minimum");
    }

    #[test]
    fn hostile_ack_delay_does_not_overflow() {
        let (mut c, _) = established();
        c.confirmed = false;
        c.rtt_sample(Duration::from_millis(5), Duration::ZERO);
        c.rtt_sample(Duration::from_millis(5), Duration::MAX);
        c.peer.ack_delay_exponent = 20;
        let id = c.open_bidi().expect("stream");
        c.write(id, Bytes::from_static(b"x"), true);
        let mut out = Vec::new();
        while c.poll_transmit(&mut out, Instant::now()) {}
        let r = c.on_ack(Level::App, 0, (1 << 62) - 1, &[(0, 0)], Instant::now());
        assert_eq!(r, Ok(()), "acked");
    }

    /// DPLPMTUD: one PING probe at 1452 B after confirmation; acknowledged,
    /// it becomes the datagram size; lost, the size stays at 1200.
    #[test]
    fn pmtu_probe_adopts_or_stays() {
        for acked in [true, false] {
            let (mut c, keys) = established();
            let mut out = Vec::new();
            assert!(c.poll_transmit(&mut out, Instant::now()), "probe sent");
            assert_eq!(out.len(), PROBE_DATAGRAM, "probe size");
            let (probe, ..) = c.mtu_probe.expect("outstanding");
            assert!(!c.poll_transmit(&mut out, Instant::now()), "one probe");
            let id = c.open_bidi().expect("stream");
            c.write(id, vec![1u8; 5000].into(), true);
            let mut sent = Vec::new();
            while c.poll_transmit(&mut out, Instant::now()) {
                sent.push(out.len());
            }
            assert!(
                sent.iter().all(|&n| n <= MAX_DATAGRAM),
                "1200 until acknowledged: {sent:?}"
            );
            let largest = c.spaces[2].next_pn - 1;
            let mut f = Vec::new();
            let ranges: Vec<(u64, u64)> = if acked {
                vec![(0, largest)]
            } else {
                vec![(probe + 1, largest)]
            };
            frame::put_ack(&mut f, &ranges, 0);
            let mut d = short_packet(&keys, 0, &f);
            c.recv(&mut d, Instant::now());
            assert!(c.closed.is_none(), "{:?}", c.closed);
            assert_eq!(
                c.mtu,
                if acked { PROBE_DATAGRAM } else { MAX_DATAGRAM },
                "acked {acked}"
            );
            c.write(id, Bytes::new(), true);
            let id = c.open_bidi().expect("stream");
            c.write(id, vec![2u8; 5000].into(), true);
            while c.poll_transmit(&mut out, Instant::now()) {
                assert!(out.len() <= c.mtu, "within the size in use");
            }
        }
    }

    #[test]
    fn reassembly_orders_segments() {
        let mut rx = Recv::default();
        rx.insert(5, b"fgh");
        rx.insert(0, b"abc");
        assert_eq!(&rx.ready[..], b"abc", "gap stays pending");
        rx.insert(2, b"cde");
        assert_eq!(&rx.take()[..], b"abcdefgh", "joined");
        rx.insert(4, b"xx");
        assert!(rx.ready.is_empty(), "old bytes ignored");
        assert_eq!(rx.base, 8, "base");
    }

    /// Stream packets in flight (no PMTU probe): their numbers.
    fn send_data(c: &mut Conn, n: usize) -> Vec<u64> {
        c.mtu_done = true;
        let id = c.open_bidi().expect("stream");
        c.write(id, vec![7u8; n].into(), true);
        let mut out = Vec::new();
        while c.poll_transmit(&mut out, Instant::now()) {}
        c.spaces[2].sent.iter().map(|s| s.pn).collect()
    }

    /// The packet carrying a request body's FIN acknowledged before an
    /// earlier one, and the response read meanwhile: the stream (and the
    /// bytes still to retransmit) stays until those are acknowledged too.
    /// A late ACK of bytes already freed does not pin the send buffer.
    #[test]
    fn fin_acked_first_keeps_the_upload() {
        fn st(c: &Conn) -> &Stream {
            c.streams.get(&0).expect("stream")
        }
        let (mut c, keys) = established();
        let pns = send_data(&mut c, 3000);
        let id = 0;
        let last = *pns.last().expect("sent");
        assert!(last >= 2, "several packets: {pns:?}");
        let now = Instant::now();
        c.on_ack(Level::App, last, 0, &[(last, last)], now)
            .expect("ack");
        assert!(st(&c).tx_fin_acked, "FIN acknowledged");
        let mut f = Vec::new();
        frame::put_stream_header(&mut f, id, 0, 2, true);
        f.extend(b"ok");
        deliver(&mut c, &keys, &mut 0, &f);
        assert_eq!(
            c.read(id),
            (Bytes::from_static(b"ok"), true, None),
            "response read"
        );
        assert!(c.streams.contains_key(&id), "upload still owed");
        assert!(!st(&c).sent_all(), "a reset would still be due");
        c.on_ack(Level::App, last, 0, &[(0, last)], now)
            .expect("ack");
        assert!(!c.streams.contains_key(&id), "both halves done");

        let (mut c, _) = established();
        send_data(&mut c, 3000);
        c.stream_acked(id, 0, 1000, false);
        assert_eq!(st(&c).tx_base, 1000, "prefix freed");
        c.stream_acked(id, 0, 500, false); // the late copy of freed bytes
        c.stream_acked(id, 1000, 1000, false);
        assert_eq!(st(&c).tx_base, 2000, "still advances");
        assert!(st(&c).tx_acked.is_empty(), "{:?}", st(&c).tx_acked);
    }

    /// One more ack-eliciting 1-RTT packet of `size` in flight (no frames).
    fn in_flight(c: &mut Conn, size: u64) -> u64 {
        let sp = &mut c.spaces[2];
        let pn = sp.next_pn;
        sp.next_pn += 1;
        sp.sent.push_back(Sent {
            pn,
            time: Instant::now(),
            size,
            frames: Vec::new(),
        });
        c.in_flight += size;
        c.peak_flight = c.peak_flight.max(c.in_flight);
        pn
    }

    /// The window grows only while in use (RFC 9002 §7.8), and in
    /// congestion avoidance by a datagram per window acknowledged however
    /// large the window (no per-ACK increment rounding to nothing).
    #[test]
    fn window_grows_only_in_use() {
        let mtu = MAX_DATAGRAM as u64;
        let (mut c, _) = established();
        let now = Instant::now();
        for _ in 0..200 {
            let pn = in_flight(&mut c, mtu);
            c.on_ack(Level::App, pn, 0, &[(pn, pn)], now).expect("ack");
        }
        assert_eq!(
            c.cwnd, INITIAL_WINDOW,
            "one small request at a time: application-limited"
        );
        let pns: Vec<u64> = (0..10).map(|_| in_flight(&mut c, mtu)).collect();
        for pn in pns {
            c.on_ack(Level::App, pn, 0, &[(pn, pn)], now).expect("ack");
        }
        assert!(c.cwnd > INITIAL_WINDOW, "a full window grows it");

        // A window's ACKs arriving in one receive batch: each judges the
        // window as the last transmit pass left it, not as drained so far.
        let (mut c, _) = established();
        c.ssthresh = 0;
        c.cwnd = 20 * mtu;
        let pns: Vec<u64> = (0..20).map(|_| in_flight(&mut c, mtu)).collect();
        for pn in pns {
            c.on_ack(Level::App, pn, 0, &[(pn, pn)], now).expect("ack");
        }
        assert_eq!(c.cwnd, 21 * mtu, "a whole window counted");

        let (mut c, _) = established();
        c.ssthresh = 0;
        c.cwnd = 1_500_000; // where a per-ACK increment rounds to nothing
        let mut pns: VecDeque<u64> = (0..c.cwnd / mtu).map(|_| in_flight(&mut c, mtu)).collect();
        for _ in 0..=c.cwnd / mtu {
            let pn = pns.pop_front().expect("in flight");
            c.on_ack(Level::App, pn, 0, &[(pn, pn)], now).expect("ack");
            pns.push_back(in_flight(&mut c, mtu));
        }
        assert_eq!(
            c.cwnd,
            1_500_000 + mtu,
            "a window acknowledged: one datagram more"
        );
    }

    /// A packet declared lost by the packet threshold that an ACK then
    /// shows only came late: the window cut is undone and the threshold
    /// grows to the reordering seen. A real loss keeps the cut.
    #[test]
    fn reordering_undoes_the_window_cut() {
        for late in [true, false] {
            let (mut c, _) = established();
            let pns = send_data(&mut c, 9000);
            let last = *pns.last().expect("sent");
            assert!(last >= 5, "enough packets: {pns:?}");
            let now = Instant::now();
            c.on_ack(Level::App, last, 0, &[(3, last), (0, 1)], now)
                .expect("ack");
            let cut = c.cwnd;
            assert!(
                c.recovery_start.is_some() && c.ssthresh == cut,
                "packet 2 lost"
            );
            let ranges: &[(u64, u64)] = if late {
                &[(0, last)]
            } else {
                &[(3, last), (0, 1)]
            };
            c.on_ack(Level::App, last, 0, ranges, now).expect("ack");
            if late {
                assert!(
                    c.cwnd > cut && c.ssthresh == u64::MAX,
                    "undone: {} vs {cut}",
                    c.cwnd
                );
                assert_eq!(c.reorder, last - 2 + 1, "threshold follows the reordering");
            } else {
                assert_eq!((c.cwnd, c.reorder), (cut, PACKET_THRESHOLD), "a real loss");
            }
        }
    }

    /// `ACK_FREQUENCY` goes out only to a server that takes it, once per
    /// threshold step, and again if the packet carrying it is lost.
    #[test]
    fn ack_frequency_follows_the_window() {
        let wanted: Vec<u64> = [1, 10, 16, 40, 200, 10_000]
            .map(AckFrequency::wanted)
            .to_vec();
        assert_eq!(wanted, [1, 1, 3, 7, 31, 255], "steps");
        for takes in [false, true] {
            let (mut c, _) = established();
            c.peer.min_ack_delay_us = takes.then_some(1000);
            c.cwnd = 100 * c.mtu as u64;
            c.tune_ack_frequency();
            assert_eq!(c.ack_freq.pending, takes, "requested only if supported");
            assert!(c.ack_freq.threshold <= 7, "slow start needs frequent ACKs");
            send_data(&mut c, 100);
            let carried = |c: &Conn| {
                c.spaces[2]
                    .sent
                    .iter()
                    .any(|s| s.frames.iter().any(|f| matches!(f, Retx::AckFrequency)))
            };
            assert_eq!(
                (carried(&c), c.ack_freq.seq),
                (takes, u64::from(takes)),
                "sent once"
            );
            c.tune_ack_frequency();
            assert!(!c.ack_freq.pending, "same step: nothing new");
            if takes {
                let frames: Vec<Retx> = c.spaces[2]
                    .sent
                    .iter()
                    .flat_map(|s| s.frames.clone())
                    .collect();
                c.requeue(Level::App, &frames);
                assert!(c.ack_freq.pending, "lost: sent again");
                c.ssthresh = c.cwnd;
                c.tune_ack_frequency();
                assert!(c.ack_freq.threshold > 7, "congestion avoidance");
            }
        }
    }
}
