//! The RFC 6455 WebSocket codec, sans I/O: the opening handshake's key and checks, frame heads,
//! masking, and the [`Reader`] that turns received bytes into [`Event`]s (fragment reassembly,
//! control frames, the 16 MiB receive cap). The connection itself belongs to the link layer.
//!
//! Server frames are validated strictly: unmasked, no reserved bits, minimal lengths, control
//! frames of at most 125 bytes and unfragmented, text that is UTF-8, close codes a peer may
//! send. A violation is a [`Fail`]: the close code to send before dropping the connection, and
//! the error to report.

use std::num::NonZeroU16;

use bytes::{Buf, Bytes, BytesMut};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

use super::{
    auth::base64,
    h1::{has_token, tokens},
};
use crate::{
    Error, Headers, Kind, Text,
    ws::{Close, Message},
};

/// The largest message accepted, in payload bytes (the same cap `ws::Receiver` enforces).
const MAX_MESSAGE: usize = 16 << 20;
/// RFC 6455 §1.3: appended to the key before hashing.
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const PROTOCOL: NonZeroU16 = NonZeroU16::new(1002).expect("1002 is not zero");
const INVALID_DATA: NonZeroU16 = NonZeroU16::new(1007).expect("1007 is not zero");
const TOO_BIG: NonZeroU16 = NonZeroU16::new(1009).expect("1009 is not zero");

/// A frame the connection must fail on: close with `code` (best effort), then report `error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fail {
    /// The RFC 6455 §7.4 status to send (1002 protocol error, 1007 invalid data, 1009 too big).
    pub(crate) code: NonZeroU16,
    /// What the receiver reports.
    pub(crate) error: Error,
}

const fn protocol(ctx: &'static str) -> Fail {
    Fail {
        code: PROTOCOL,
        error: Error::new(Kind::Protocol, ctx),
    }
}

// ---------------------------------------------------------------- handshake

/// OS randomness (`BCryptGenRandom`, the system-preferred RNG).
fn random(buf: &mut [u8]) -> Result<(), Error> {
    // SAFETY: `buf` is writable for its length; a null algorithm handle with
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG selects the system RNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(Error {
            code: crate::Code::Os(status),
            ..Error::new(Kind::Io, "bcrypt random")
        })
    }
}

/// A fresh `Sec-WebSocket-Key`: 16 random bytes in base64.
///
/// # Errors
/// [`Kind::Io`] when the OS RNG fails.
pub(crate) fn request_key() -> Result<String, Error> {
    let mut nonce = [0; 16];
    random(&mut nonce)?;
    Ok(base64(&nonce))
}

/// The `Sec-WebSocket-Accept` for `key`: `base64(SHA-1(key + GUID))` (RFC 6455 §4.2.2).
pub(crate) fn accept_key(key: &str) -> String {
    base64(&sha1(&[key.as_bytes(), GUID].concat()))
}

/// SHA-1 (FIPS 180-4). Only the handshake's echo of a nonce needs it; nothing relies on its
/// strength.
#[expect(clippy::many_single_char_names, reason = "the names of FIPS 180-4")]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [
        0x6745_2301u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let t = (a.rotate_left(5))
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            (a, b, c, d, e) = (t, a, b.rotate_left(30), c, d);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut digest = [0; 20];
    for (out, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *out = word.to_be_bytes();
    }
    digest
}

/// Adds the upgrade fields to a request's `headers` (replacing any of the same names) and
/// returns the `Sec-WebSocket-Key` to check the answer against ([`check_upgrade`]).
///
/// # Errors
/// [`Kind::Io`] when the OS RNG fails.
pub(crate) fn upgrade_headers(headers: &mut Headers) -> Result<String, Error> {
    let key = request_key()?;
    for (name, value) in [
        ("upgrade", "websocket"),
        ("connection", "Upgrade"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", &key),
    ] {
        headers.insert(name, value)?;
    }
    Ok(key)
}

/// Checks the `101` response's `response` fields against the request's `sent` fields and `key`
/// (RFC 6455 §4.1): `Upgrade`, `Connection`, the accept hash, no extension (none is offered),
/// and a subprotocol only if one of the offered.
///
/// # Errors
/// [`Kind::Protocol`] for any mismatch.
pub(crate) fn check_upgrade(response: &Headers, sent: &Headers, key: &str) -> Result<(), Error> {
    let bad = |ctx| Err(Error::new(Kind::Protocol, ctx));
    let upgrade =
        (response.get("upgrade")).is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if !upgrade || !has_token(response, "connection", "upgrade") {
        return bad("websocket upgrade response without Upgrade: websocket");
    }
    if response.get("sec-websocket-accept") != Some(accept_key(key).as_str()) {
        return bad("websocket bad Sec-WebSocket-Accept");
    }
    if response.get("sec-websocket-extensions").is_some() {
        return bad("websocket extension that was not offered");
    }
    // The subprotocol must be one we offered, matched exactly.
    if let Some(chosen) = response.get("sec-websocket-protocol")
        && !tokens(sent, "sec-websocket-protocol").any(|offered| offered == chosen)
    {
        return bad("websocket subprotocol that was not offered");
    }
    Ok(())
}

// ---------------------------------------------------------------- frames

/// A frame opcode (RFC 6455 §5.2), as its wire value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Op {
    Continuation = 0,
    Text = 1,
    Binary = 2,
    Close = 8,
    Ping = 9,
    Pong = 10,
}

impl Op {
    const fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Continuation,
            1 => Self::Text,
            2 => Self::Binary,
            8 => Self::Close,
            9 => Self::Ping,
            10 => Self::Pong,
            _ => return None,
        })
    }

    const fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// A frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameHead {
    /// The final frame of its message.
    pub(crate) fin: bool,
    pub(crate) op: Op,
    /// The masking key: set on every client frame, on no server frame.
    pub(crate) mask: Option<[u8; 4]>,
    /// The payload length.
    pub(crate) len: u64,
}

/// Parses a frame header at the front of `b`: `Ok(None)` needs more bytes, otherwise the head
/// and its length in bytes (the payload follows).
///
/// # Errors
/// [`Kind::Protocol`] for reserved bits, an unknown opcode, a control frame that is
/// fragmented or over 125 bytes, a non-minimal length, or one past 63 bits.
pub(crate) fn parse_head(b: &[u8]) -> Result<Option<(FrameHead, usize)>, Error> {
    let bad = |ctx| Error::new(Kind::Protocol, ctx);
    let [b0, b1, rest @ ..] = b else {
        return Ok(None);
    };
    if b0 & 0x70 != 0 {
        return Err(bad("websocket reserved bits set"));
    }
    let op = Op::from_bits(b0 & 0x0f).ok_or(bad("websocket unknown opcode"))?;
    let fin = b0 & 0x80 != 0;
    let (len, rest) = match b1 & 0x7f {
        126 => {
            let Some((n, rest)) = rest.split_first_chunk() else {
                return Ok(None);
            };
            match u64::from(u16::from_be_bytes(*n)) {
                n if n < 126 => return Err(bad("websocket non-minimal length")),
                n => (n, rest),
            }
        }
        127 => {
            let Some((n, rest)) = rest.split_first_chunk() else {
                return Ok(None);
            };
            match u64::from_be_bytes(*n) {
                n if n >> 63 != 0 => return Err(bad("websocket length overflow")),
                n if n <= 0xffff => return Err(bad("websocket non-minimal length")),
                n => (n, rest),
            }
        }
        n => (u64::from(n), rest),
    };
    if op.is_control() && (!fin || len > 125) {
        return Err(bad("websocket invalid control frame"));
    }
    let mask = if b1 & 0x80 == 0 {
        None
    } else {
        let Some((key, _)) = rest.split_first_chunk() else {
            return Ok(None);
        };
        Some(*key)
    };
    let used = b.len() - rest.len() + if mask.is_some() { 4 } else { 0 };
    Ok(Some((FrameHead { fin, op, mask, len }, used)))
}

/// Appends `head` in its shortest form.
pub(crate) fn encode_head(head: &FrameHead, out: &mut Vec<u8>) {
    let masked = if head.mask.is_some() { 0x80 } else { 0 };
    out.push(if head.fin { 0x80 } else { 0 } | head.op as u8);
    match head.len {
        0..=125 => out.push(masked | head.len as u8),
        126..=0xffff => {
            out.push(masked | 0x7e);
            out.extend_from_slice(&(head.len as u16).to_be_bytes());
        }
        _ => {
            out.push(masked | 0x7f);
            out.extend_from_slice(&head.len.to_be_bytes());
        }
    }
    if let Some(key) = head.mask {
        out.extend_from_slice(&key);
    }
}

/// XORs `data` with `mask`, as if it sat `offset` bytes into the payload (so a payload can be
/// masked in pieces). Masking twice restores it.
pub(crate) fn apply_mask(data: &mut [u8], mask: [u8; 4], offset: usize) {
    let key = [0, 1, 2, 3].map(|i| mask[(offset + i) & 3]);
    for chunk in data.chunks_mut(4) {
        for (byte, k) in chunk.iter_mut().zip(key) {
            *byte ^= k;
        }
    }
}

/// Appends one unfragmented client frame: the head, then `payload` masked with `mask`.
pub(crate) fn encode_frame(op: Op, payload: &[u8], mask: [u8; 4], out: &mut Vec<u8>) {
    let head = FrameHead {
        fin: true,
        op,
        mask: Some(mask),
        len: payload.len() as u64,
    };
    encode_head(&head, out);
    let start = out.len();
    out.extend_from_slice(payload);
    apply_mask(&mut out[start..], mask, 0);
}

/// Appends `message` as one client frame (a close carries its status and reason).
pub(crate) fn encode_message(message: &Message, mask: [u8; 4], out: &mut Vec<u8>) {
    match message {
        Message::Text(text) => encode_frame(Op::Text, text.as_bytes(), mask, out),
        Message::Binary(data) => encode_frame(Op::Binary, data, mask, out),
        Message::Close(close) => {
            let payload = close.iter().fold(Vec::new(), |mut p, c| {
                p.extend_from_slice(&c.code.get().to_be_bytes());
                p.extend_from_slice(c.reason.as_bytes());
                p
            });
            encode_frame(Op::Close, &payload, mask, out);
        }
    }
}

/// Mask keys drawn from the OS RNG 64 at a time.
#[derive(Debug)]
pub(crate) struct Masks {
    pool: [u8; 256],
    next: usize,
}

impl Masks {
    /// An empty pool; the first [`next`](Self::next) fills it.
    pub(crate) const fn new() -> Self {
        Self {
            pool: [0; 256],
            next: 256,
        }
    }

    /// The next masking key.
    ///
    /// # Errors
    /// [`Kind::Io`] when the OS RNG fails.
    pub(crate) fn next(&mut self) -> Result<[u8; 4], Error> {
        if self.next == self.pool.len() {
            random(&mut self.pool)?;
            self.next = 0;
        }
        let key = [0, 1, 2, 3].map(|i| self.pool[self.next + i]);
        self.next += 4;
        Ok(key)
    }
}

// ---------------------------------------------------------------- receiving

/// What the [`Reader`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A complete message; a close is the last.
    Message(Message),
    /// A ping: the link layer answers with a pong of the same payload.
    Ping(Bytes),
    /// A pong (unsolicited ones are legal).
    Pong(Bytes),
}

/// A close code that may be on the wire, in either direction (RFC 6455 §7.4.1, §7.4.2).
pub(crate) const fn valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// A close frame's payload: no status, or a valid code and a UTF-8 reason (§5.5.1).
fn parse_close(payload: &[u8]) -> Result<Option<Close>, Fail> {
    let [hi, lo, reason @ ..] = payload else {
        return if payload.is_empty() {
            Ok(None)
        } else {
            Err(protocol("websocket close payload of one byte"))
        };
    };
    let code = u16::from_be_bytes([*hi, *lo]);
    let code = NonZeroU16::new(code).filter(|_| valid_close_code(code));
    let code = code.ok_or(protocol("websocket invalid close code"))?;
    let reason = Text::try_from(Bytes::copy_from_slice(reason)).map_err(|_| Fail {
        code: INVALID_DATA,
        error: Error::new(Kind::Protocol, "websocket close reason is not UTF-8"),
    })?;
    Ok(Some(Close { code, reason }))
}

/// A data message being reassembled from fragments.
#[derive(Debug)]
struct Partial {
    text: bool,
    data: BytesMut,
}

/// Turns received bytes into events: reassembles fragmented messages (control frames may come
/// between fragments), validates frames and text, and bounds a message to 16 MiB before its
/// bytes are buffered.
#[derive(Debug)]
pub(crate) struct Reader {
    partial: Option<Partial>,
    max: usize,
}

impl Reader {
    /// A reader with the 16 MiB message cap.
    pub(crate) const fn new() -> Self {
        Self {
            partial: None,
            max: MAX_MESSAGE,
        }
    }

    /// The next event at the front of `input`, which is consumed through it: `Ok(None)` needs
    /// more bytes (a partial frame stays in `input`). An unfragmented message is split off
    /// `input` without a copy. Call until `None`.
    ///
    /// # Errors
    /// A [`Fail`] for a frame the server may not send, a message over the cap (1009), or text
    /// that is not UTF-8 (1007). After one, the reader is not to be used again.
    pub(crate) fn next(&mut self, input: &mut BytesMut) -> Result<Option<Event>, Fail> {
        loop {
            let parsed = parse_head(input).map_err(|error| Fail {
                code: PROTOCOL,
                error,
            })?;
            let Some((head, used)) = parsed else {
                return Ok(None);
            };
            if head.mask.is_some() {
                return Err(protocol("websocket masked frame from the server"));
            }
            if !head.op.is_control() {
                let buffered = self.partial.as_ref().map(|p| p.data.len());
                match (head.op, buffered) {
                    (Op::Continuation, None) => {
                        return Err(protocol("websocket continuation without a message"));
                    }
                    (Op::Text | Op::Binary, Some(_)) => {
                        return Err(protocol("websocket new message inside a fragmented one"));
                    }
                    _ => {}
                }
                if buffered.unwrap_or(0) as u64 + head.len > self.max as u64 {
                    return Err(Fail {
                        code: TOO_BIG,
                        error: Error::new(Kind::BodyLimit, "websocket message over 16 MiB"),
                    });
                }
            }
            // The length is the peer's claim: the buffer grows as bytes arrive, never ahead.
            let len = usize::try_from(head.len).unwrap_or(usize::MAX);
            if input.len() < used.saturating_add(len) {
                return Ok(None);
            }
            input.advance(used);
            let payload = input.split_to(len);
            match head.op {
                Op::Ping => return Ok(Some(Event::Ping(payload.freeze()))),
                Op::Pong => return Ok(Some(Event::Pong(payload.freeze()))),
                Op::Close => {
                    return Ok(Some(Event::Message(Message::Close(parse_close(&payload)?))));
                }
                Op::Text | Op::Binary | Op::Continuation => {}
            }
            let (text, data) = match self.partial.take() {
                Some(Partial { text, mut data }) => {
                    data.extend_from_slice(&payload);
                    (text, data)
                }
                None => (head.op == Op::Text, payload),
            };
            if !head.fin {
                self.partial = Some(Partial { text, data });
                continue;
            }
            let data = data.freeze();
            return Ok(Some(Event::Message(if text {
                let utf8 = Text::try_from(data).map_err(|_| Fail {
                    code: INVALID_DATA,
                    error: Error::new(Kind::Protocol, "websocket text message is not UTF-8"),
                })?;
                Message::Text(utf8)
            } else {
                Message::Binary(data)
            })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

    /// A server frame: unmasked.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "a test helper: the flag is the frame's FIN"
    )]
    fn server(fin: bool, op: Op, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_head(
            &FrameHead {
                fin,
                op,
                mask: None,
                len: payload.len() as u64,
            },
            &mut out,
        );
        out.extend_from_slice(payload);
        out
    }

    fn drain(reader: &mut Reader, input: &mut BytesMut) -> Result<Vec<Event>, Fail> {
        let mut events = Vec::new();
        while let Some(event) = reader.next(input)? {
            events.push(event);
        }
        Ok(events)
    }

    fn text(s: &'static str) -> Event {
        Event::Message(Message::Text(Text::from_static(s)))
    }

    fn close(code: u16, reason: &'static str) -> Event {
        let code = NonZeroU16::new(code).expect("code");
        Event::Message(Message::Close(Some(Close {
            code,
            reason: Text::from_static(reason),
        })))
    }

    #[test]
    fn sha1_vectors() {
        let hex = |d: [u8; 20]| {
            d.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .concat()
        };
        assert_eq!(
            hex(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        let two_blocks = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            hex(sha1(two_blocks)),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(sha1(&[b'a'; 1000])),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn handshake_key_and_accept() {
        // RFC 6455 §1.3.
        assert_eq!(accept_key(KEY), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let (a, b) = (request_key().expect("rng"), request_key().expect("rng"));
        assert!(a.len() == 24 && a.ends_with("==") && a != b, "{a} {b}");
        let mut headers = Headers::new();
        headers.insert("Sec-WebSocket-Key", "stale").expect("valid");
        let key = upgrade_headers(&mut headers).expect("rng");
        assert_eq!(headers.get("sec-websocket-key"), Some(key.as_str()));
        assert_eq!(headers.get_all("sec-websocket-key").count(), 1);
        assert_eq!(
            (
                headers.get("upgrade"),
                headers.get("connection"),
                headers.get("sec-websocket-version")
            ),
            (Some("websocket"), Some("Upgrade"), Some("13"))
        );
    }

    #[test]
    fn upgrade_response_is_checked() {
        let response = |extra: &[(&str, &str)]| {
            let mut h = Headers::try_from(extra).expect("headers");
            h.insert("upgrade", "WebSocket").expect("valid");
            h.insert("connection", "keep-alive, Upgrade")
                .expect("valid");
            h.insert("sec-websocket-accept", &accept_key(KEY))
                .expect("valid");
            h
        };
        let none = Headers::new();
        assert!(check_upgrade(&response(&[]), &none, KEY).is_ok());
        assert!(
            check_upgrade(&response(&[]), &none, "other-key").is_err(),
            "wrong accept"
        );
        let mut no_upgrade = response(&[]);
        no_upgrade.remove("upgrade");
        assert!(check_upgrade(&no_upgrade, &none, KEY).is_err());
        let mut no_connection = response(&[]);
        no_connection
            .insert("connection", "keep-alive")
            .expect("valid");
        assert!(check_upgrade(&no_connection, &none, KEY).is_err());
        assert!(
            check_upgrade(
                &response(&[("sec-websocket-extensions", "permessage-deflate")]),
                &none,
                KEY
            )
            .is_err(),
            "not offered"
        );
        let chat = response(&[("sec-websocket-protocol", "chat")]);
        assert!(check_upgrade(&chat, &none, KEY).is_err(), "none requested");
        let sent = Headers::try_from(&[("sec-websocket-protocol", "superchat, chat")][..])
            .expect("headers");
        assert!(check_upgrade(&chat, &sent, KEY).is_ok());
        let wrong_case = response(&[("sec-websocket-protocol", "Chat")]);
        assert!(
            check_upgrade(&wrong_case, &sent, KEY).is_err(),
            "exact match"
        );
    }

    #[test]
    fn frame_heads() {
        let head = |b: &[u8]| parse_head(b).expect("ok").expect("complete");
        let (h, used) = head(&[0x81, 0x05]);
        assert_eq!(
            (h.fin, h.op, h.mask, h.len, used),
            (true, Op::Text, None, 5, 2)
        );
        let (h, used) = head(&[0x02, 126, 0x01, 0x00]);
        assert_eq!((h.fin, h.op, h.len, used), (false, Op::Binary, 256, 4));
        let (h, used) = head(&[0x82, 0x80 | 3, 1, 2, 3, 4, 9, 9]);
        assert_eq!((h.mask, h.len, used), (Some([1, 2, 3, 4]), 3, 6));
        let (h, used) = head(&[0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!((h.len, used), (65536, 10));
        assert_eq!(
            parse_head(&[0x82, 127, 0, 0]).expect("ok"),
            None,
            "incomplete"
        );
        assert_eq!(
            parse_head(&[0x82, 0x80 | 3, 1, 2]).expect("ok"),
            None,
            "mask incomplete"
        );
        for bad in [
            &[0xc1u8, 0x00][..],                        // RSV1
            &[0xa1, 0x00],                              // RSV2
            &[0x91, 0x00],                              // RSV3
            &[0x83, 0x00],                              // opcode 3
            &[0x8f, 0x00],                              // opcode 15
            &[0x09, 0x00],                              // fragmented ping
            &[0x08, 0x00],                              // fragmented close
            &[0x89, 126, 0, 126],                       // ping over 125
            &[0x82, 126, 0, 5],                         // non-minimal
            &[0x82, 127, 0, 0, 0, 0, 0, 0, 0xff, 0xff], // non-minimal
            &[0x82, 127, 0x80, 0, 0, 0, 0, 0, 0, 0],    // 64-bit length
            &[0x82, 127, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ] {
            assert!(parse_head(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn heads_round_trip() {
        for len in [0, 1, 125, 126, 127, 65_535, 65_536, 1 << 32, (1 << 63) - 1] {
            for mask in [None, Some([9, 8, 7, 6])] {
                let head = FrameHead {
                    fin: len % 2 == 0,
                    op: Op::Binary,
                    mask,
                    len,
                };
                let mut out = Vec::new();
                encode_head(&head, &mut out);
                assert_eq!(
                    parse_head(&out).expect("ok"),
                    Some((head, out.len())),
                    "{len}"
                );
                assert_eq!(
                    out.len(),
                    2 + [0, 2, 8][usize::from(len > 125) + usize::from(len > 65_535)]
                        + 4 * usize::from(mask.is_some())
                );
                for cut in 0..out.len() {
                    assert_eq!(
                        parse_head(&out[..cut]).expect("a prefix is not an error"),
                        None,
                        "{len} cut {cut}"
                    );
                }
            }
        }
    }

    #[test]
    fn masking() {
        let src = b"payload bytes";
        let mask = [9, 8, 7, 6];
        let mut whole = src.to_vec();
        apply_mask(&mut whole, mask, 0);
        assert_ne!(&whole, src);
        let mut pieces = src.to_vec();
        for (offset, piece) in [(0, 3), (3, 5), (8, 5)] {
            apply_mask(&mut pieces[offset..offset + piece], mask, offset);
        }
        assert_eq!(pieces, whole, "masked in pieces");
        apply_mask(&mut whole, mask, 0);
        assert_eq!(&whole, src, "twice restores");
        let mut out = Vec::new();
        encode_frame(Op::Text, b"hi", [1, 2, 3, 4], &mut out);
        assert_eq!(out, [0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2]);
    }

    #[test]
    fn masks_are_fresh() {
        let mut masks = Masks::new();
        let keys: Vec<_> = (0..130).map(|_| masks.next().expect("rng")).collect();
        let distinct = keys.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(distinct > 120, "{distinct} distinct of 130 across a refill");
    }

    /// Client frames parse back (their payload unmasked) to the message sent.
    #[test]
    fn messages_encode_as_client_frames() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let cases = [
            (
                Message::Text(Text::from_static("Hello")),
                Op::Text,
                b"Hello".to_vec(),
            ),
            (
                Message::Binary(Bytes::from_static(&[1, 2, 3])),
                Op::Binary,
                vec![1, 2, 3],
            ),
            (
                Message::Binary(Bytes::from(vec![7; 70_000])),
                Op::Binary,
                vec![7; 70_000],
            ),
            (Message::Close(None), Op::Close, vec![]),
            (
                Message::Close(Some(Close {
                    code: NonZeroU16::new(1000).expect("code"),
                    reason: Text::from_static("bye"),
                })),
                Op::Close,
                [&[3, 232][..], b"bye"].concat(),
            ),
        ];
        for (message, op, payload) in cases {
            let mut out = Vec::new();
            encode_message(&message, mask, &mut out);
            let (head, used) = parse_head(&out).expect("ok").expect("complete");
            assert_eq!(
                (head.fin, head.op, head.mask, head.len),
                (true, op, Some(mask), payload.len() as u64)
            );
            let mut body = out[used..].to_vec();
            apply_mask(&mut body, mask, 0);
            assert_eq!(body, payload);
        }
        // RFC 6455 §5.7: the masked "Hello".
        let mut out = Vec::new();
        encode_frame(Op::Text, b"Hello", mask, &mut out);
        assert_eq!(
            out,
            [
                0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58
            ]
        );
    }

    #[test]
    fn reads_messages_and_control_frames() {
        let mut wire = Vec::new();
        wire.extend(server(true, Op::Text, b"one"));
        wire.extend(server(true, Op::Binary, &[1, 2]));
        wire.extend(server(true, Op::Ping, b"p"));
        wire.extend(server(true, Op::Pong, b""));
        wire.extend(server(true, Op::Text, b""));
        wire.extend(server(true, Op::Close, &[3, 232, b'o', b'k']));
        let mut input = BytesMut::from(&wire[..]);
        let events = drain(&mut Reader::new(), &mut input).expect("read");
        assert_eq!(
            events,
            [
                text("one"),
                Event::Message(Message::Binary(Bytes::from_static(&[1, 2]))),
                Event::Ping(Bytes::from_static(b"p")),
                Event::Pong(Bytes::new()),
                text(""),
                close(1000, "ok"),
            ]
        );
        assert!(input.is_empty());
    }

    #[test]
    fn fragments_reassemble_around_control_frames() {
        let mut wire = Vec::new();
        wire.extend(server(false, Op::Text, b"h"));
        wire.extend(server(true, Op::Ping, b"mid"));
        wire.extend(server(false, Op::Continuation, &"h\u{e9}".as_bytes()[1..2]));
        wire.extend(server(true, Op::Continuation, &"h\u{e9}".as_bytes()[2..]));
        wire.extend(server(false, Op::Binary, &[1]));
        wire.extend(server(true, Op::Continuation, &[2]));
        let want = [
            Event::Ping(Bytes::from_static(b"mid")),
            Event::Message(Message::Text(Text::from_static("h\u{e9}"))),
            Event::Message(Message::Binary(Bytes::from_static(&[1, 2]))),
        ];
        assert_eq!(
            drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).expect("read"),
            want
        );
    }

    /// Fed a byte at a time, the reader yields the same events as fed whole, and consumes
    /// each frame exactly when it is complete.
    #[test]
    fn reader_split_at_every_byte() {
        let mut wire = Vec::new();
        for frame in [
            server(false, Op::Text, b"ab"),
            server(true, Op::Ping, &[9; 125]),
            server(true, Op::Continuation, b"cd"),
            server(true, Op::Binary, &[5; 300]),
            server(true, Op::Close, &[3, 233]),
        ] {
            wire.extend(frame);
        }
        let whole = drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).expect("read");
        assert_eq!(whole.len(), 4);
        let (mut reader, mut input, mut events) = (Reader::new(), BytesMut::new(), Vec::new());
        for byte in &wire {
            input.extend_from_slice(&[*byte]);
            events.extend(drain(&mut reader, &mut input).expect("read"));
        }
        assert_eq!(events, whole);
        assert!(input.is_empty());
    }

    #[test]
    fn violations_carry_their_close_code() {
        let masked = {
            let mut out = Vec::new();
            encode_frame(Op::Text, b"x", [1, 2, 3, 4], &mut out);
            out
        };
        let cases = [
            (masked, 1002),
            (server(true, Op::Continuation, b"x"), 1002),
            (
                [server(false, Op::Text, b"a"), server(true, Op::Text, b"b")].concat(),
                1002,
            ),
            (
                [
                    server(false, Op::Text, b"a"),
                    server(true, Op::Binary, b"b"),
                ]
                .concat(),
                1002,
            ),
            (vec![0xc1, 0], 1002),
            (vec![0x83, 0], 1002),
            (server(true, Op::Text, &[0xff, 0xfe]), 1007),
            (
                [
                    server(false, Op::Text, &[0xe2, 0x82]),
                    server(true, Op::Continuation, &[0x28]),
                ]
                .concat(),
                1007,
            ),
            (server(true, Op::Close, &[3]), 1002),
            (server(true, Op::Close, &[3, 237]), 1002), // 1005 must not be sent
            (server(true, Op::Close, &[0, 0]), 1002),
            (server(true, Op::Close, &[0x13, 0x88, 0xff]), 1002), // 5000: the code is read first
            (server(true, Op::Close, &[3, 232, 0xff]), 1007),
        ];
        for (n, (wire, code)) in cases.into_iter().enumerate() {
            let fail =
                drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).expect_err("violation");
            assert_eq!(fail.code.get(), code, "case {n}: {fail:?}");
            assert_eq!(fail.error.kind, Kind::Protocol, "case {n}");
        }
    }

    #[test]
    fn close_codes() {
        for code in [
            1000, 1001, 1002, 1003, 1007, 1008, 1009, 1010, 1011, 1012, 1013, 1014, 3000, 4999,
        ] {
            let wire = server(true, Op::Close, &u16::to_be_bytes(code));
            let events = drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).expect("valid");
            assert_eq!(events, [close(code, "")], "{code}");
        }
        for code in [0, 1, 999, 1004, 1005, 1006, 1015, 1016, 2999, 5000, 65_535] {
            let wire = server(true, Op::Close, &u16::to_be_bytes(code));
            assert!(
                drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).is_err(),
                "{code}"
            );
        }
        let wire = server(true, Op::Close, &[]);
        assert_eq!(
            drain(&mut Reader::new(), &mut BytesMut::from(&wire[..])).expect("none"),
            [Event::Message(Message::Close(None))]
        );
    }

    /// The cap is checked on the head, before a byte of the payload is buffered.
    #[test]
    fn the_message_cap_stops_a_claim_before_its_bytes() {
        let mut huge = Vec::new();
        encode_head(
            &FrameHead {
                fin: true,
                op: Op::Binary,
                mask: None,
                len: MAX_MESSAGE as u64 + 1,
            },
            &mut huge,
        );
        let fail =
            drain(&mut Reader::new(), &mut BytesMut::from(&huge[..])).expect_err("over the cap");
        assert_eq!((fail.code, fail.error.kind), (TOO_BIG, Kind::BodyLimit));
        let mut at_cap = Vec::new();
        encode_head(
            &FrameHead {
                fin: true,
                op: Op::Binary,
                mask: None,
                len: MAX_MESSAGE as u64,
            },
            &mut at_cap,
        );
        assert_eq!(
            drain(&mut Reader::new(), &mut BytesMut::from(&at_cap[..])).expect("waits"),
            []
        );
        // Fragments count together; control frames do not count.
        let mut small = Reader {
            max: 8,
            ..Reader::new()
        };
        let mut input = BytesMut::new();
        for frame in [
            server(false, Op::Binary, &[0; 4]),
            server(true, Op::Ping, &[0; 100]),
            server(false, Op::Continuation, &[0; 4]),
        ] {
            input.extend_from_slice(&frame);
        }
        assert_eq!(
            drain(&mut small, &mut input).expect("at the cap").len(),
            1,
            "only the ping"
        );
        input.extend_from_slice(&server(true, Op::Continuation, &[0]));
        assert_eq!(
            drain(&mut small, &mut input).expect_err("over").code,
            TOO_BIG
        );
    }

    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..50_000 {
            let bytes: Vec<u8> = (0..rnd() % 24)
                .map(|_| (rnd() % 8) as u8 * 0x21 + (rnd() % 3) as u8)
                .collect();
            if let Ok(Some((_, used))) = parse_head(&bytes) {
                assert!(used <= bytes.len() && used <= 14);
            }
            let mut reader = Reader {
                max: 64,
                ..Reader::new()
            };
            let mut input = BytesMut::from(&bytes[..]);
            let _ = drain(&mut reader, &mut input);
        }
    }
}
