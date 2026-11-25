//! HTTP/3 streams and control frames over the sans-I/O QUIC connection.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use bytes::{Buf, Bytes, BytesMut};

use super::super::{Signal, inflate};
use super::{
    conn::{Conn, Event},
    packet::{Reader, put_varint},
    qpack,
};
use crate::{
    Error, Headers, Kind, Method, Status, Url, Version,
    exchange::{self, BodySender, Head, Pushed, Sender},
};

const FRAME_DATA: u64 = 0;
const FRAME_HEADERS: u64 = 1;
const FRAME_SETTINGS: u64 = 4;
const FRAME_GOAWAY: u64 = 7;
const H3_STREAM_CREATION_ERROR: u64 = 0x103;
const H3_CLOSED_CRITICAL_STREAM: u64 = 0x104;
const H3_FRAME_UNEXPECTED: u64 = 0x105;
const H3_FRAME_ERROR: u64 = 0x106;
const H3_EXCESSIVE_LOAD: u64 = 0x107;
const H3_ID_ERROR: u64 = 0x108;
const H3_SETTINGS_ERROR: u64 = 0x109;
const H3_MISSING_SETTINGS: u64 = 0x10a;
const H3_REQUEST_REJECTED: u64 = 0x10b;
pub(super) const H3_REQUEST_CANCELLED: u64 = 0x10c;
const H3_MESSAGE_ERROR: u64 = 0x10e;
const QPACK_DECOMPRESSION_FAILED: u64 = 0x200;
const STREAM_CONTROL: u64 = 0;
const STREAM_PUSH: u64 = 1;
const STREAM_QPACK_ENCODER: u64 = 2;
const STREAM_QPACK_DECODER: u64 = 3;
const MAX_FIELD_SECTION: u64 = 64 << 10;
const READ: usize = 32 << 10;
pub(super) const UPLOAD_CHUNK: usize = 32 << 10;
const UPLOAD_WINDOW: usize = 256 << 10;

pub(in super::super) const UNPROCESSED: Error =
    Error::new(Kind::Connect, "HTTP/3 request unprocessed");
pub(super) const REPLAYABLE_LOSS: Error =
    Error::new(Kind::Connect, "HTTP/3 reused connection lost before head");
pub(super) const UPLOAD_CLOSED: Error = Error::new(Kind::Cancelled, "HTTP/3 upload");

fn protocol(context: &'static str) -> Error {
    Error::new(Kind::Protocol, context)
}

pub(super) fn frame_header(ty: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, ty);
    put_varint(&mut out, len as u64);
    out
}

#[derive(Debug, Default)]
pub(super) struct Streams {
    requests: BTreeMap<u64, Box<RequestStream>>,
    incoming: BTreeMap<u64, Uni>,
    critical: u8,
    goaway: Option<u64>,
    control: bool,
}

#[derive(Debug, Default)]
struct Uni {
    ty: Option<u64>,
    prefix: Vec<u8>,
    frames: Frames,
    settings: bool,
}

pub(super) struct RequestStream {
    /// Which unanswered requests are eligible for replay.
    pub(super) replay: Replay,
    method: Method,
    url: Url,
    id: Option<u64>,
    head_frame: Bytes,
    sink: Sink,
    upload: Option<Upload>,
    upload_closed: Option<Arc<Signal<Error>>>,
    frames: Frames,
    items: VecDeque<Item>,
    paused: bool,
    fin: bool,
}

/// When an unanswered request can be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Replay {
    Unsent,
    Unanswered,
}

/// Why the connection stopped serving streams.
#[derive(Clone, Copy, Debug)]
pub(super) enum Failure {
    PathLost(Error),
    Other(Error),
}

pub(super) struct Upload {
    pub(super) bytes: Option<Bytes>,
    pub(super) credit: Arc<Signal<Result<(), Error>>>,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upload")
            .field("len", &self.bytes.as_ref().map(Bytes::len))
            .finish_non_exhaustive()
    }
}

enum Sink {
    Head(Sender),
    Body(Download),
    Done,
}

struct Download {
    sender: BodySender,
    remaining: Option<u64>,
    compressed: Option<Compressed>,
    trailers: bool,
}

#[derive(Debug)]
struct Compressed {
    decoder: inflate::Inflater,
    input: BytesMut,
}

impl std::fmt::Debug for RequestStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestStream")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl RequestStream {
    pub(super) fn new(method: Method, url: Url, head_frame: Bytes, sender: Sender) -> Self {
        Self {
            replay: Replay::Unsent,
            method,
            url,
            id: None,
            head_frame,
            sink: Sink::Head(sender),
            upload: None,
            upload_closed: Some(Arc::default()),
            frames: Frames::default(),
            items: VecDeque::new(),
            paused: false,
            fin: false,
        }
    }

    pub(super) fn fail(mut self, error: Error) {
        if let Some(upload) = self.upload.take() {
            upload.credit.finish(Err(error));
        }
        match self.sink {
            Sink::Head(sender) => sender.fail(error),
            Sink::Body(download) => download.sender.fail(error),
            Sink::Done => {}
        }
        if let Some(closed) = self.upload_closed.take() {
            closed.finish(error);
        }
    }

    /// An empty request ends its send half in the same write as its head.
    pub(super) fn finish_with_head(&mut self) {
        self.upload_closed = None;
    }

    /// Watch for the send half to close while the upload source is pending.
    pub(super) fn upload_closed(&self) -> Option<Arc<Signal<Error>>> {
        self.upload_closed.clone()
    }

    fn close_upload(&mut self) {
        if let Some(upload) = self.upload.take() {
            upload.credit.finish(Err(UPLOAD_CLOSED));
        }
        if let Some(closed) = self.upload_closed.take() {
            closed.finish(UPLOAD_CLOSED);
        }
    }

    fn finish(&mut self) -> Result<(), Error> {
        let Sink::Body(body) = &self.sink else {
            return Err(protocol("HTTP/3 missing response head"));
        };
        if !self.frames.at_boundary() || body.remaining.is_some_and(|n| n != 0) {
            return Err(protocol("HTTP/3 truncated response"));
        }
        if let Some(compressed) = &body.compressed {
            compressed.decoder.finish(compressed.input.len())?;
        }
        if let Sink::Body(body) = std::mem::replace(&mut self.sink, Sink::Done) {
            body.sender.end();
        }
        Ok(())
    }

    fn response_head(&mut self, status: Status, headers: Headers) -> Result<(), Error> {
        if status.get() == 101 {
            return Err(protocol("HTTP/3 switching protocols"));
        }
        if status.get() < 200 {
            return Ok(());
        }
        let none = self.method == Method::Head || matches!(status.get(), 204 | 304);
        let len = headers
            .content_length()
            .map_err(|()| protocol("content-length"))?;
        let remaining = if none { Some(0) } else { len };
        let coding = (!none).then(|| inflate::coding(&headers)).flatten();
        let head = Head {
            status,
            version: Version::Http3,
            url: self.url.clone(),
            headers,
        };
        let Sink::Head(sender) = std::mem::replace(&mut self.sink, Sink::Done) else {
            return Err(protocol("HTTP/3 unexpected response head"));
        };
        self.sink = Sink::Body(Download {
            sender: sender.head(if coding.is_some() {
                head.decoded()
            } else {
                head
            }),
            remaining,
            compressed: coding.map(|coding| Compressed {
                decoder: inflate::Inflater::new(coding),
                input: BytesMut::new(),
            }),
            trailers: false,
        });
        Ok(())
    }

    fn fields(&mut self, payload: &[u8]) -> Result<(), Fault> {
        let block = qpack::decode(payload, MAX_FIELD_SECTION as usize).map_err(Fault::from)?;
        match &mut self.sink {
            Sink::Head(_) => {
                let status = block
                    .status
                    .and_then(|status| Status::try_from(status).ok())
                    .ok_or_else(|| protocol("HTTP/3 missing status"))?;
                self.response_head(status, block.headers)?;
            }
            Sink::Body(body) if !body.trailers && block.status.is_none() => {
                body.trailers = true;
            }
            _ => return Err(protocol("HTTP/3 invalid trailers").into()),
        }
        Ok(())
    }

    fn data(&mut self, bytes: Bytes) -> Result<(), Error> {
        let Sink::Body(body) = &mut self.sink else {
            return Err(protocol("HTTP/3 DATA before head"));
        };
        if body.trailers {
            return Err(protocol("HTTP/3 DATA after trailers"));
        }
        if let Some(remaining) = &mut body.remaining {
            *remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or_else(|| protocol("HTTP/3 response exceeds content length"))?;
        }
        if let Some(compressed) = &mut body.compressed {
            compressed.input.extend_from_slice(&bytes);
        } else {
            self.paused = push(&body.sender, bytes)?;
        }
        Ok(())
    }

    fn flush_decoded(&mut self) -> Result<(), Error> {
        let Sink::Body(body) = &mut self.sink else {
            return Ok(());
        };
        let Some(compressed) = &mut body.compressed else {
            return Ok(());
        };
        loop {
            let room = body.sender.room();
            if room == 0 {
                if body.sender.stopped() {
                    self.paused = true;
                    return Ok(());
                }
                continue;
            }
            let mut out = BytesMut::new();
            let (used, _) = compressed
                .decoder
                .step(&compressed.input, room.min(READ), &mut out)?;
            compressed.input.advance(used);
            if out.is_empty() {
                return Ok(());
            }
            if push(&body.sender, out.freeze())? {
                self.paused = true;
                return Ok(());
            }
        }
    }

    fn read(&mut self, conn: &mut Conn, id: u64) -> Result<(), Fault> {
        if matches!(self.sink, Sink::Done) {
            return Ok(());
        }
        while !self.paused {
            self.flush_decoded()?;
            if self.paused {
                break;
            }
            if let Some(item) = self.items.pop_front() {
                match item {
                    Item::Headers(payload) => self.fields(&payload)?,
                    Item::Data(bytes) => self.data(bytes)?,
                    Item::Other(..) => return Err(Fault::Connection(H3_FRAME_UNEXPECTED)),
                }
            } else if self.fin {
                self.finish()?;
                break;
            } else {
                let (bytes, fin, reset) = conn.read_bounded(id, READ);
                if let Some(code) = reset {
                    if code == H3_REQUEST_REJECTED && matches!(self.sink, Sink::Head(_)) {
                        return Err(Fault::Stream(H3_REQUEST_CANCELLED, UNPROCESSED));
                    }
                    return Err(protocol("HTTP/3 stream reset").into());
                }
                self.fin = fin;
                if bytes.is_empty() && !fin {
                    break;
                }
                let mut items = Vec::new();
                self.frames.feed(&bytes, &mut items).map_err(Fault::frame)?;
                self.items.extend(items);
            }
        }
        Ok(())
    }
}

fn push(sender: &BodySender, bytes: Bytes) -> Result<bool, Error> {
    match sender.push(bytes) {
        Pushed::Queued => Ok(false),
        Pushed::Full => Ok(sender.stopped()),
        Pushed::Cancelled => Err(Error::new(Kind::Cancelled, "HTTP/3 response")),
    }
}

enum Fault {
    Connection(u64),
    Stream(u64, Error),
}

impl Fault {
    fn frame(code: u64) -> Self {
        if code == H3_EXCESSIVE_LOAD {
            Self::Stream(code, protocol("HTTP/3 field section too large"))
        } else {
            Self::Connection(code)
        }
    }
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        let code = if error.kind == Kind::Cancelled {
            H3_REQUEST_CANCELLED
        } else {
            H3_MESSAGE_ERROR
        };
        Self::Stream(code, error)
    }
}

impl From<qpack::Refused> for Fault {
    fn from(problem: qpack::Refused) -> Self {
        match problem {
            qpack::Refused::Compression(_) => Self::Connection(QPACK_DECOMPRESSION_FAILED),
            qpack::Refused::Malformed(error) => Self::Stream(H3_MESSAGE_ERROR, error),
            qpack::Refused::TooLarge(error) => Self::Stream(H3_EXCESSIVE_LOAD, error),
        }
    }
}

impl Streams {
    pub(super) fn start(&mut self, conn: &mut Conn) -> bool {
        if !self.control
            && conn.is_established()
            && let Some(id) = conn.open_uni()
        {
            let mut settings = Vec::new();
            put_varint(&mut settings, 6); // SETTINGS_MAX_FIELD_SECTION_SIZE
            put_varint(&mut settings, MAX_FIELD_SECTION);
            let mut frame = vec![0]; // control stream
            frame.extend(frame_header(FRAME_SETTINGS, settings.len()));
            frame.extend(settings);
            conn.write(id, frame.into(), false);
            self.control = true;
        }
        self.control
    }

    pub(super) fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    pub(super) fn accepting(&self) -> bool {
        self.goaway.is_none()
    }

    pub(super) fn request(&mut self, key: u64, req: impl Into<Box<RequestStream>>) {
        let req = req.into();
        if self.accepting() {
            self.requests.insert(key, req);
        } else {
            req.fail(UNPROCESSED);
        }
    }

    pub(super) fn next_streams(&mut self, conn: &mut Conn) {
        if !self.control || !self.accepting() {
            return;
        }
        for req in self.requests.values_mut().filter(|req| req.id.is_none()) {
            let Some(id) = conn.open_bidi() else { break };
            req.id = Some(id);
            conn.write(
                id,
                std::mem::take(&mut req.head_frame),
                req.upload_closed.is_none(),
            );
            Self::send_pending(conn, req);
        }
    }

    pub(super) fn upload(&mut self, conn: &mut Conn, key: u64, upload: Upload) {
        if let Some(req) = self.requests.get_mut(&key) {
            req.upload = Some(upload);
            Self::send_pending(conn, req);
        } else {
            upload.credit.finish(Err(UPLOAD_CLOSED));
        }
        self.retire(conn, key);
    }

    fn send_pending(conn: &mut Conn, req: &mut RequestStream) {
        let Some(id) = req.id else { return };
        if !conn.upload_open(id) {
            req.close_upload();
        } else if conn.send_buffered(id) < UPLOAD_WINDOW
            && let Some(upload) = req.upload.take()
        {
            if let Some(bytes) = upload.bytes {
                conn.write(id, frame_header(FRAME_DATA, bytes.len()).into(), false);
                conn.write(id, bytes, false);
            } else {
                conn.write(id, Bytes::new(), true);
                req.upload_closed = None;
            }
            upload.credit.finish(Ok(()));
        }
    }

    pub(super) fn stop_upload(&mut self, conn: &mut Conn, key: u64) {
        if let Some(req) = self.requests.get_mut(&key) {
            req.close_upload();
            if let Some(id) = req.id {
                conn.stop_upload(id, H3_REQUEST_CANCELLED);
            }
        }
        self.retire(conn, key);
    }

    pub(super) fn control(&mut self, conn: &mut Conn, key: u64, event: exchange::Event) {
        let Some(req) = self.requests.get_mut(&key) else {
            return;
        };
        match event {
            exchange::Event::Cancel => self.abort(
                conn,
                key,
                H3_REQUEST_CANCELLED,
                Error::new(Kind::Cancelled, "HTTP/3 response"),
            ),
            exchange::Event::Resume => {
                req.paused = false;
                if let Some(id) = req.id {
                    self.receive(conn, key, id);
                }
            }
        }
    }

    pub(super) fn event(&mut self, conn: &mut Conn, event: Event) {
        match event {
            Event::NewUni(id) => {
                self.incoming.entry(id).or_default();
            }
            Event::Readable(id) if id % 4 == 3 => {
                if let Err(code) = self.uni_data(conn, id) {
                    conn.close(code);
                }
            }
            Event::Readable(id) => {
                if let Some(key) = self.key(id) {
                    self.receive(conn, key, id);
                }
            }
            Event::Writable(id) => {
                if let Some(key) = self.key(id)
                    && let Some(req) = self.requests.get_mut(&key)
                {
                    Self::send_pending(conn, req);
                    self.retire(conn, key);
                }
            }
            Event::HandshakeComplete | Event::StreamsAvailable => {}
        }
    }

    fn key(&self, id: u64) -> Option<u64> {
        self.requests
            .iter()
            .find_map(|(&key, req)| (req.id == Some(id)).then_some(key))
    }

    fn receive(&mut self, conn: &mut Conn, key: u64, id: u64) {
        let Some(req) = self.requests.get_mut(&key) else {
            return;
        };
        match req.read(conn, id) {
            Err(Fault::Connection(code)) => conn.close(code),
            Err(Fault::Stream(code, error)) => self.abort(conn, key, code, error),
            Ok(()) => self.retire(conn, key),
        }
    }

    fn retire(&mut self, conn: &Conn, key: u64) {
        if self.requests.get(&key).is_some_and(|req| {
            matches!(req.sink, Sink::Done) && req.id.is_some_and(|id| !conn.upload_open(id))
        }) {
            self.requests.remove(&key);
        }
    }

    fn abort(&mut self, conn: &mut Conn, key: u64, code: u64, error: Error) {
        if let Some(req) = self.requests.remove(&key) {
            if let Some(id) = req.id {
                conn.reset(id, code);
            }
            req.fail(error);
        }
    }

    pub(super) fn fail(&mut self, conn: &Conn, failure: Failure) {
        let (error, path_lost) = match failure {
            Failure::PathLost(error) => (error, true),
            Failure::Other(error) => (error, false),
        };
        for (_, req) in std::mem::take(&mut self.requests) {
            let error = match req.id {
                None => UNPROCESSED,
                Some(id)
                    if path_lost
                        && req.replay == Replay::Unanswered
                        && matches!(req.sink, Sink::Head(_))
                        && !conn.response_started(id) =>
                {
                    REPLAYABLE_LOSS
                }
                Some(_) => error,
            };
            req.fail(error);
        }
    }

    fn uni_data(&mut self, conn: &mut Conn, id: u64) -> Result<(), u64> {
        let (mut data, fin, reset) = conn.read(id);
        let Some(uni) = self.incoming.get_mut(&id) else {
            return Ok(());
        };
        if uni.ty.is_none() {
            uni.prefix.extend_from_slice(&data);
            let mut reader = Reader::new(&uni.prefix);
            let Some(ty) = reader.varint() else {
                if fin || reset.is_some() {
                    self.incoming.remove(&id);
                }
                return Ok(());
            };
            data = Bytes::from(uni.prefix.split_off(reader.at));
            uni.prefix.clear();
            uni.ty = Some(ty);
            uni.frames.expect_settings = ty == STREAM_CONTROL;
            if matches!(
                ty,
                STREAM_CONTROL | STREAM_QPACK_ENCODER | STREAM_QPACK_DECODER
            ) {
                if self.critical & (1 << ty) != 0 {
                    return Err(H3_STREAM_CREATION_ERROR);
                }
                self.critical |= 1 << ty;
            }
        }
        match uni.ty {
            Some(STREAM_CONTROL) => {
                let mut items = Vec::new();
                uni.frames.feed(&data, &mut items)?;
                for item in items {
                    match item {
                        Item::Other(FRAME_SETTINGS, payload) if !uni.settings => {
                            check_settings(&payload)?;
                            uni.settings = true;
                        }
                        _ if !uni.settings => return Err(H3_MISSING_SETTINGS),
                        Item::Other(FRAME_GOAWAY, payload) => {
                            let mut reader = Reader::new(&payload);
                            let last = reader
                                .varint()
                                .filter(|_| reader.left() == 0)
                                .ok_or(H3_FRAME_ERROR)?;
                            if last % 4 != 0 || self.goaway.is_some_and(|old| last > old) {
                                return Err(H3_ID_ERROR);
                            }
                            self.goaway = Some(last);
                            let rejected: Vec<_> = self
                                .requests
                                .iter()
                                .filter_map(|(&key, req)| {
                                    (matches!(req.sink, Sink::Head(_))
                                        && req.id.is_none_or(|stream| stream >= last))
                                    .then_some(key)
                                })
                                .collect();
                            for key in rejected {
                                if let Some(req) = self.requests.remove(&key) {
                                    if let Some(id) = req.id {
                                        conn.reset(id, H3_REQUEST_CANCELLED);
                                    }
                                    req.fail(UNPROCESSED);
                                }
                            }
                        }
                        _ => return Err(H3_FRAME_UNEXPECTED),
                    }
                }
            }
            Some(STREAM_QPACK_ENCODER) if data.iter().any(|&byte| byte != 0x20) => {
                return Err(0x201);
            }
            Some(STREAM_QPACK_ENCODER | STREAM_QPACK_DECODER) => {}
            Some(STREAM_PUSH) => return Err(H3_ID_ERROR),
            _ => {
                conn.reset(id, H3_STREAM_CREATION_ERROR);
                self.incoming.remove(&id);
                return Ok(());
            }
        }
        if fin || reset.is_some() {
            return Err(H3_CLOSED_CRITICAL_STREAM);
        }
        Ok(())
    }
}

/// Incremental HTTP/3 frame reader for one stream. DATA payloads are
/// sliced out of the bytes fed (never copied); only a frame header split
/// across reads, and the payload of a HEADERS / control frame, buffer.
#[derive(Debug, Default)]
struct Frames {
    expect_settings: bool,
    /// A partial frame header, or the payload of the frame `keep` names.
    buf: Vec<u8>,
    /// Bytes left in the current DATA frame (streamed, not buffered).
    data_left: u64,
    /// Bytes left in a skipped frame.
    skip_left: u64,
    /// A HEADERS / SETTINGS / GOAWAY frame being collected in `buf`: its
    /// type and the payload bytes still due.
    keep: Option<(u64, u64)>,
}

#[derive(Debug)]
enum Item {
    Headers(Vec<u8>),
    Data(Bytes),
    Other(u64, Vec<u8>),
}

/// The longest frame header: two 8-byte varints.
const MAX_FRAME_HEAD: usize = 16;

impl Frames {
    /// Feed stream bytes; emit complete HEADERS / other frames and DATA
    /// payload pieces.
    fn feed(&mut self, data: &Bytes, out: &mut Vec<Item>) -> Result<(), u64> {
        let mut at = 0;
        while at < data.len() {
            let rest = data.len() - at;
            if self.data_left > 0 {
                let n = (self.data_left as usize).min(rest);
                out.push(Item::Data(data.slice(at..at + n)));
                self.data_left -= n as u64;
                at += n;
                continue;
            }
            if self.skip_left > 0 {
                let n = (self.skip_left as usize).min(rest);
                self.skip_left -= n as u64;
                at += n;
                continue;
            }
            if let Some((ty, left)) = &mut self.keep {
                let n = (*left as usize).min(rest);
                self.buf.extend_from_slice(&data[at..at + n]);
                *left -= n as u64;
                at += n;
                if *left == 0 {
                    let ty = *ty;
                    self.keep = None;
                    out.push(Self::kept(ty, std::mem::take(&mut self.buf)));
                }
                continue;
            }
            // A frame header: what an earlier read left in `buf`, then at
            // most enough of `data` to complete it.
            let had = self.buf.len();
            let n = rest.min(MAX_FRAME_HEAD - had);
            self.buf.extend_from_slice(&data[at..at + n]);
            let mut r = Reader::new(&self.buf);
            let (Some(ty), Some(len)) = (r.varint(), r.varint()) else {
                at += n; // incomplete: the rest of `data` was all header
                continue;
            };
            at += r.at - had;
            self.buf.clear();
            if std::mem::take(&mut self.expect_settings) && ty != FRAME_SETTINGS {
                return Err(H3_MISSING_SETTINGS);
            }
            match ty {
                // HTTP/2 frame types with no HTTP/3 meaning (§7.2.8),
                // and MAX_PUSH_ID, which only clients send.
                0x02 | 0x06 | 0x08 | 0x09 | 0x0d => return Err(H3_FRAME_UNEXPECTED),
                // Push is never enabled (no MAX_PUSH_ID sent).
                0x03 | 0x05 => return Err(H3_ID_ERROR),
                FRAME_DATA => self.data_left = len,
                FRAME_HEADERS | FRAME_SETTINGS | FRAME_GOAWAY => {
                    if len > MAX_FIELD_SECTION {
                        return Err(H3_EXCESSIVE_LOAD);
                    }
                    if len == 0 {
                        out.push(Self::kept(ty, Vec::new()));
                    } else {
                        self.keep = Some((ty, len));
                    }
                }
                // Unknown / reserved frame types are skipped (RFC 9114 §9).
                _ => self.skip_left = len,
            }
        }
        Ok(())
    }

    /// Between frames: a stream may end only here (RFC 9114 §7.1).
    fn at_boundary(&self) -> bool {
        self.buf.is_empty() && self.data_left == 0 && self.skip_left == 0 && self.keep.is_none()
    }

    fn kept(ty: u64, payload: Vec<u8>) -> Item {
        if ty == FRAME_HEADERS {
            Item::Headers(payload)
        } else {
            Item::Other(ty, payload)
        }
    }
}

/// A SETTINGS payload: identifier / value pairs, none of HTTP/2's, no
/// defined identifier twice (RFC 9114 §7.2.4; reserved / unknown ones,
/// which we ignore, are not tracked). We act on none of them.
fn check_settings(p: &[u8]) -> Result<(), u64> {
    let mut r = Reader::new(p);
    let mut seen = 0u64;
    while r.left() > 0 {
        let (Some(id), Some(_)) = (r.varint(), r.varint()) else {
            return Err(H3_FRAME_ERROR);
        };
        if (0x02..=0x05).contains(&id) || (id < 64 && seen & (1 << id) != 0) {
            return Err(H3_SETTINGS_ERROR);
        }
        if id < 64 {
            seen |= 1 << id;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ty: u64, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        put_varint(&mut b, ty);
        put_varint(&mut b, payload.len() as u64);
        b.extend_from_slice(payload);
        b
    }

    /// Frames split at every byte boundary still come out whole (HEADERS)
    /// or as the same bytes (DATA); unknown frames are skipped.
    #[test]
    fn frames_reassemble_across_splits() {
        let mut wire = frame(FRAME_HEADERS, b"hdrs");
        wire.extend(frame(0x21, b"grease"));
        wire.extend(frame(FRAME_DATA, b"hello world"));
        wire.extend(frame(FRAME_HEADERS, b"trailer"));
        for cut in 1..wire.len() {
            let mut f = Frames::default();
            let mut items = Vec::new();
            f.feed(&Bytes::copy_from_slice(&wire[..cut]), &mut items)
                .expect("feed");
            f.feed(&Bytes::copy_from_slice(&wire[cut..]), &mut items)
                .expect("feed");
            let mut headers = Vec::new();
            let mut data = Vec::new();
            for i in items {
                match i {
                    Item::Headers(h) => headers.push(h),
                    Item::Data(d) => data.extend_from_slice(&d),
                    Item::Other(..) => panic!("unknown frames are skipped"),
                }
            }
            assert_eq!(
                headers,
                vec![b"hdrs".to_vec(), b"trailer".to_vec()],
                "cut {cut}"
            );
            assert_eq!(data, b"hello world", "cut {cut}");
        }
    }

    /// Random frame streams in random splits: no panic, partial frames
    /// buffer at most one field section, DATA passes through unbuffered.
    #[test]
    fn hostile_frame_streams_are_bounded() {
        let mut rng = super::super::fuzz::Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3_000 {
            let mut wire = Vec::new();
            for _ in 0..rng.below(8) {
                let ty = [0x00, 0x01, 0x04, 0x07, 0x21, 0x02, 0x05, 0x3f][rng.below(8) as usize];
                let len = rng.below(3000) as usize;
                put_varint(&mut wire, ty);
                if rng.below(20) == 0 {
                    put_varint(&mut wire, rng.next() >> 2); // absurd length
                } else {
                    put_varint(&mut wire, len as u64);
                    wire.extend(rng.bytes(len));
                }
            }
            let mut f = Frames::default();
            let mut at = 0;
            while at < wire.len() {
                let n = (1 + rng.below(1500) as usize).min(wire.len() - at);
                let mut items = Vec::new();
                if f.feed(&Bytes::copy_from_slice(&wire[at..at + n]), &mut items)
                    .is_err()
                {
                    break;
                }
                assert!(
                    f.buf.len() <= MAX_FIELD_SECTION as usize + 1500 + 16,
                    "buffered {}",
                    f.buf.len()
                );
                at += n;
            }
        }
        let mut rng = super::super::fuzz::Rng(7);
        for _ in 0..20_000 {
            let _ = check_settings(&rng.some(24));
        }
        assert_eq!(
            check_settings(&[0x06, 0x01, 0x06, 0x02]),
            Err(H3_SETTINGS_ERROR),
            "duplicate"
        );
        assert_eq!(
            check_settings(&[0x02, 0x00]),
            Err(H3_SETTINGS_ERROR),
            "HTTP/2 setting"
        );
        assert_eq!(
            check_settings(&[0x21, 0x00, 0x06, 0x40, 0x00]),
            Ok(()),
            "grease + size"
        );
    }
    #[test]
    fn frames_end_only_on_a_boundary() {
        let mut frames = Frames::default();
        let mut items = Vec::new();
        let data = frame(FRAME_DATA, b"abc");
        frames
            .feed(&Bytes::copy_from_slice(&data[..3]), &mut items)
            .unwrap();
        assert!(!frames.at_boundary());
        frames
            .feed(&Bytes::copy_from_slice(&data[3..]), &mut items)
            .unwrap();
        assert!(frames.at_boundary());
    }

    #[test]
    fn oversized_field_sections_are_refused_before_buffering() {
        let mut frames = Frames::default();
        let data = frame_header(FRAME_HEADERS, MAX_FIELD_SECTION as usize + 1);
        assert_eq!(
            frames.feed(&data.into(), &mut Vec::new()),
            Err(H3_EXCESSIVE_LOAD)
        );
        assert_eq!(frames.buf, [] as [u8; 0]);
    }

    fn stream_frame(id: u64, data: &[u8]) -> Vec<u8> {
        use super::super::frame::put_stream_header;
        let mut out = Vec::new();
        put_stream_header(&mut out, id, 0, data.len(), false);
        out.extend_from_slice(data);
        out
    }

    fn drain_events(streams: &mut Streams, conn: &mut Conn) {
        let events: Vec<_> = conn.events().collect();
        for event in events {
            streams.event(conn, event);
        }
    }

    fn response(mut pending: exchange::Pending) -> crate::Response {
        use std::{
            future::Future as _,
            pin::Pin,
            task::{Context, Poll, Waker},
        };

        let Poll::Ready(head) =
            Pin::new(&mut pending).poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("response head was not delivered");
        };
        head.unwrap()
    }

    #[test]
    fn push_streams_are_connection_errors() {
        use super::super::conn::tests::{deliver, established};
        let (mut conn, keys) = established();
        let mut streams = Streams::default();
        deliver(
            &mut conn,
            &keys,
            &mut 0,
            &stream_frame(3, &[STREAM_PUSH as u8]),
        );
        drain_events(&mut streams, &mut conn);
        assert_eq!(conn.closing_code(), Some(H3_ID_ERROR));
    }

    #[test]
    fn qpack_errors_are_scoped() {
        use super::super::conn::tests::{deliver, established};
        for (fields, close) in [
            (&[0, 0, 0xd9, 0xd9][..], None),
            (&[1, 0][..], Some(QPACK_DECOMPRESSION_FAILED)),
        ] {
            let (mut conn, keys) = established();
            let mut streams = Streams::default();
            assert!(streams.start(&mut conn));
            let (sender, _) = exchange::channel(Method::Get, |_| {});
            let url = Url::try_from("https://example.test/").unwrap();
            streams.request(
                0,
                RequestStream::new(Method::Get, url, Bytes::new(), sender),
            );
            streams.next_streams(&mut conn);
            let data = stream_frame(0, &frame(FRAME_HEADERS, fields));
            deliver(&mut conn, &keys, &mut 0, &data);
            drain_events(&mut streams, &mut conn);
            assert_eq!(conn.closing_code(), close);
        }
    }

    #[test]
    fn control_frames_check_the_first_type_before_skipping_extensions() {
        let extension = Bytes::from(frame(0x21, b"extension"));
        let mut frames = Frames {
            expect_settings: true,
            ..Frames::default()
        };
        let mut items = Vec::new();
        assert_eq!(frames.feed(&extension.slice(..1), &mut items), Ok(()));
        assert_eq!(
            frames.feed(&extension.slice(1..), &mut items),
            Err(H3_MISSING_SETTINGS)
        );
        let mut frames = Frames {
            expect_settings: true,
            ..Frames::default()
        };
        frames
            .feed(&Bytes::from(frame(FRAME_SETTINGS, &[])), &mut items)
            .unwrap();
        frames.feed(&extension, &mut items).unwrap();
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn a_lost_path_retries_only_unsent_or_replay_safe_unanswered_requests() {
        use super::super::conn::tests::{deliver, established};
        use std::{
            pin::Pin,
            task::{Context, Poll, Waker},
        };
        let error = Error::new(Kind::Connect, "lost path");
        for (id, replay_safe, response, expected) in [
            (None, false, false, UNPROCESSED),
            (Some(0), true, false, REPLAYABLE_LOSS),
            (Some(0), false, false, error),
            (Some(0), true, true, error),
        ] {
            let (mut conn, keys) = established();
            assert_eq!(conn.open_bidi(), Some(0));
            if response {
                deliver(
                    &mut conn,
                    &keys,
                    &mut 0,
                    &stream_frame(0, &[FRAME_HEADERS as u8]),
                );
            }
            let mut streams = Streams::default();
            let (sender, mut pending) = exchange::channel(Method::Get, |_| {});
            let url = Url::try_from("https://example.test/").unwrap();
            let mut req = RequestStream::new(Method::Get, url, Bytes::new(), sender);
            req.id = id;
            req.replay = if replay_safe {
                Replay::Unanswered
            } else {
                Replay::Unsent
            };
            streams.request(0, req);
            streams.fail(&conn, Failure::PathLost(error));
            assert!(matches!(
                Pin::new(&mut pending).poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Err(actual)) if expected == actual
            ));
        }
    }

    #[test]
    fn goaway_excludes_the_request_at_its_cutoff() {
        use super::super::conn::tests::{deliver, established};
        use std::{
            future::Future as _,
            pin::Pin,
            task::{Context, Poll, Waker},
        };

        let (mut conn, keys) = established();
        let mut streams = Streams::default();
        assert!(streams.start(&mut conn));
        let (sender, mut pending) = exchange::channel(Method::Get, |_| {});
        let url = Url::try_from("https://example.test/").unwrap();
        streams.request(
            0,
            RequestStream::new(Method::Get, url, Bytes::new(), sender),
        );
        streams.next_streams(&mut conn);
        let mut control = vec![0];
        control.extend(frame(FRAME_SETTINGS, &[]));
        control.extend(frame(FRAME_GOAWAY, &[0]));
        deliver(&mut conn, &keys, &mut 0, &stream_frame(3, &control));
        drain_events(&mut streams, &mut conn);
        assert!(matches!(
            Pin::new(&mut pending).poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(error)) if error == UNPROCESSED
        ));
    }

    #[test]
    fn successful_response_fin_leaves_the_upload_open() {
        use super::super::conn::tests::{deliver, established};

        let (mut conn, keys) = established();
        let mut streams = Streams::default();
        assert!(streams.start(&mut conn));
        let (sender, pending) = exchange::channel(Method::Post, |_| {});
        let url = Url::try_from("https://example.test/").unwrap();
        streams.request(
            0,
            RequestStream::new(Method::Post, url, Bytes::new(), sender),
        );
        streams.next_streams(&mut conn);

        let fields = frame(FRAME_HEADERS, &[0, 0, 0xd9]);
        let mut wire = Vec::new();
        super::super::frame::put_stream_header(&mut wire, 0, 0, fields.len(), true);
        wire.extend(fields);
        deliver(&mut conn, &keys, &mut 0, &wire);
        drain_events(&mut streams, &mut conn);
        assert_eq!(response(pending).status.get(), 200);
        assert!(conn.upload_open(0));

        for bytes in [Some(Bytes::from_static(b"upload chunk")), None] {
            let credit = Arc::new(Signal::default());
            streams.upload(
                &mut conn,
                0,
                Upload {
                    bytes,
                    credit: Arc::clone(&credit),
                },
            );
            assert_eq!(rt::block_on(credit.wait()), Ok(()));
        }
        assert!(streams.requests.is_empty());
        assert!(!conn.upload_open(0));
    }

    #[test]
    fn dropping_the_response_cancels_the_live_stream() {
        use super::super::conn::tests::{deliver, established};
        use std::sync::atomic::{AtomicBool, Ordering};

        let (mut conn, keys) = established();
        let mut streams = Streams::default();
        assert!(streams.start(&mut conn));
        let cancelled = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&cancelled);
        let (sender, pending) = exchange::channel(Method::Get, move |event| {
            if event == exchange::Event::Cancel {
                observed.store(true, Ordering::Release);
            }
        });
        let url = Url::try_from("https://example.test/").unwrap();
        streams.request(
            0,
            RequestStream::new(Method::Get, url, Bytes::new(), sender),
        );
        streams.next_streams(&mut conn);
        let data = stream_frame(0, &frame(FRAME_HEADERS, &[0, 0, 0xd9]));
        deliver(&mut conn, &keys, &mut 0, &data);
        drain_events(&mut streams, &mut conn);
        let response = response(pending);
        drop(response);
        assert!(cancelled.load(Ordering::Acquire));
        streams.control(&mut conn, 0, exchange::Event::Cancel);
        assert!(streams.requests.is_empty());
        assert!(!conn.is_closing());
    }

    #[test]
    fn decoded_body_fin_waits_for_exchange_credit() {
        use super::super::conn::tests::{deliver, established};
        use futures_core::Stream as _;
        use std::{
            pin::Pin,
            sync::atomic::{AtomicBool, Ordering},
            task::{Context, Poll, Waker},
        };

        // One gzip member containing 280 KiB of zero bytes.
        const GZIP: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 237, 193, 49, 1, 0, 0, 0, 194, 160, 245, 79, 109, 9,
            79, 160, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 183, 1, 207, 83, 201,
            231, 0, 96, 4, 0,
        ];
        let (mut conn, keys) = established();
        let mut streams = Streams::default();
        assert!(streams.start(&mut conn));
        let resumed = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&resumed);
        let (sender, pending) = exchange::channel(Method::Get, move |event| {
            if event == exchange::Event::Resume {
                observed.store(true, Ordering::Release);
            }
        });
        let url = Url::try_from("https://example.test/").unwrap();
        streams.request(
            0,
            RequestStream::new(Method::Get, url, Bytes::new(), sender),
        );
        streams.next_streams(&mut conn);

        let mut data = frame(FRAME_HEADERS, &[0, 0, 0xd9, 0xc0 | 0x2b]);
        streams.upload(
            &mut conn,
            0,
            Upload {
                bytes: None,
                credit: Arc::default(),
            },
        );
        data.extend(frame(FRAME_DATA, GZIP));
        let mut wire = Vec::new();
        super::super::frame::put_stream_header(&mut wire, 0, 0, data.len(), true);
        wire.extend(data);
        deliver(&mut conn, &keys, &mut 0, &wire);
        drain_events(&mut streams, &mut conn);
        assert!(streams.requests.get(&0).unwrap().paused);
        let response = response(pending);
        assert!(response.headers.get("content-encoding").is_none());
        let mut body = response.body;
        let mut cx = Context::from_waker(Waker::noop());
        let mut seen = 0;
        loop {
            match Pin::new(&mut body).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    assert!(bytes.iter().all(|&byte| byte == 0));
                    seen += bytes.len();
                }
                Poll::Ready(Some(Err(error))) => panic!("{error}"),
                Poll::Ready(None) => break,
                Poll::Pending => {
                    assert!(resumed.swap(false, Ordering::AcqRel), "credit edge");
                    streams.control(&mut conn, 0, exchange::Event::Resume);
                }
            }
        }
        assert_eq!(seen, 280 << 10);
        assert!(streams.requests.is_empty());
    }
}
