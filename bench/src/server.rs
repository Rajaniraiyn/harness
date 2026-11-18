//! Local HTTP/1.1 keep-alive server (thread per connection) so the net
//! scenarios measure the client stack, not the network. Plaintext and TLS
//! (rustls, in-memory self-signed cert; clients skip verification).
//!
//! `/small` 13 B, `/big` 10 MiB (Content-Length), `/sse` 100k events (chunked),
//! `/ws` WebSocket echo (RFC 6455, unfragmented frames — what clients send).
//! A request with `Connection: close` gets the same header back, then a close.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, OnceLock};

use bench::{BIG_LEN, SMALL_BODY, SSE_EVENTS};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

/// Serve `http://` and `https://` on `127.0.0.1` in the background; returns both base URLs.
pub(crate) fn start() -> (String, String) {
    let tls = tls_config();
    let http = listen(serve);
    let https = listen(move |conn| {
        let tls = rustls::ServerConnection::new(Arc::clone(&tls)).map_err(std::io::Error::other)?;
        serve(rustls::StreamOwned::new(tls, conn))
    });
    (format!("http://{http}"), format!("https://{https}"))
}

/// Accept on an ephemeral port, one thread per connection running `f`.
fn listen<F>(f: F) -> SocketAddr
where
    F: Fn(TcpStream) -> std::io::Result<()> + Clone + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let f = f.clone();
            std::thread::spawn(move || {
                // Client hang-ups end the connection; nothing to report.
                let _ = conn.set_nodelay(true).and_then(|()| f(conn));
            });
        }
    });
    addr
}

/// Self-signed `127.0.0.1` / `localhost` cert; HTTP/1.1 only (no ALPN).
pub(crate) fn tls_config() -> Arc<rustls::ServerConfig> {
    let ck = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned(), "localhost".to_owned()])
        .expect("self-signed cert");
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![ck.cert.der().clone()], key)
        .expect("server cert");
    Arc::new(config)
}

fn response(head: &str, body: &[u8]) -> Vec<u8> {
    let mut r = head.as_bytes().to_vec();
    r.extend_from_slice(body);
    r
}

fn small() -> &'static [u8] {
    static R: OnceLock<Vec<u8>> = OnceLock::new();
    R.get_or_init(|| {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
            SMALL_BODY.len()
        );
        response(&head, SMALL_BODY)
    })
}

fn big() -> &'static [u8] {
    static R: OnceLock<Vec<u8>> = OnceLock::new();
    R.get_or_init(|| {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {BIG_LEN}\r\n\r\n"
        );
        response(&head, &vec![b'x'; BIG_LEN])
    })
}

/// 100k `data:` events in 64 KiB chunks.
fn sse() -> &'static [u8] {
    static R: OnceLock<Vec<u8>> = OnceLock::new();
    R.get_or_init(|| {
        let mut events = Vec::new();
        for i in 0..SSE_EVENTS {
            events.extend_from_slice(format!("id: {i}\ndata: event {i}\n\n").as_bytes());
        }
        let mut r = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for chunk in events.chunks(64 * 1024) {
            r.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            r.extend_from_slice(chunk);
            r.extend_from_slice(b"\r\n");
        }
        r.extend_from_slice(b"0\r\n\r\n");
        r
    })
}

fn not_found() -> &'static [u8] {
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
}

/// Keep-alive loop: read a request head, write the canned response. GET only.
fn serve(conn: impl Read + Write) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        let mut close = false;
        let mut ws_key = None;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            close |= lower.starts_with("connection: close");
            if lower.starts_with("sec-websocket-key:") {
                ws_key = Some(line[18..].trim().to_owned());
            }
        }
        if let Some(key) = ws_key {
            let accept = base64(&sha1(
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            ));
            write!(
                reader.get_mut(),
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            return ws_echo(&mut reader);
        }
        let body = match path.split('?').next().unwrap_or("") {
            "/small" => small(),
            "/big" => big(),
            "/sse" => sse(),
            _ => not_found(),
        };
        let out = reader.get_mut();
        if close {
            // Status line, then the header that tells the client not to reuse.
            let eol = body.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
            let (status, rest) = body.split_at(eol);
            out.write_all(&[status, b"Connection: close\r\n", rest].concat())?;
            return out.flush();
        }
        out.write_all(body)?;
        out.flush()?;
    }
}

/// Echo frames until close: unmask client frames, answer pings, mirror close.
pub(crate) fn ws_echo<S: Read + Write>(r: &mut BufReader<S>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        let mut h = [0u8; 2];
        r.read_exact(&mut h)?;
        let (op, masked) = (h[0] & 0x0f, h[1] & 0x80 != 0);
        let len = match h[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b)?;
                u64::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                u64::from_be_bytes(b)
            }
            n => u64::from(n),
        };
        let mut mask = [0u8; 4];
        if masked {
            r.read_exact(&mut mask)?;
        }
        buf.resize(len as usize, 0);
        r.read_exact(&mut buf)?;
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        let reply_op = if op == 0x9 { 0xA } else { op };
        let mut frame = vec![0x80 | reply_op];
        match buf.len() {
            n @ 0..=125 => frame.push(n as u8),
            n @ 126..=0xffff => {
                frame.push(126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&buf);
        r.get_mut().write_all(&frame)?;
        r.get_mut().flush()?;
        if op == 0x8 {
            return Ok(());
        }
    }
}

/// SHA-1 (handshake only).
#[expect(clippy::many_single_char_names, reason = "FIPS 180-4 names")]
pub(crate) fn sha1(msg: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut data = msg.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());
    for block in data.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() {
                char::from(T[(n >> (18 - 6 * i)) as usize & 63])
            } else {
                '='
            });
        }
    }
    s
}
