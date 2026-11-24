pub(super) mod h3;

// Shared loopback HTTP, TLS, SSE and WebSocket fixtures.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::sync::OnceLock;

use bench::{BIG_LEN, SMALL_BODY, SSE_EVENTS};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use bench::agent::{BURST, epoch_us};

struct Conn {
    id: u64,
    stream: TcpStream,
    busy: Arc<AtomicBool>,
}

static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(0);
static STALE_DROPS: AtomicU64 = AtomicU64::new(0);

/// Connections closed on a reused request by the stale-connection fixture.
pub(crate) fn stale_drops() -> u64 {
    STALE_DROPS.load(Ordering::Relaxed)
}

/// Start the server; returns `https://localhost:<port>`.
pub(crate) fn start() -> (String, String) {
    let tls = tls_config();
    let http = listen(None);
    let https = listen(Some(tls));
    (format!("http://{http}"), format!("https://{https}"))
}

fn listen(tls: Option<Arc<rustls::ServerConfig>>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback bind");
    let addr = listener.local_addr().expect("loopback address");
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let tls = tls.clone();
            std::thread::spawn(move || {
                let _ = handle(conn, tls);
            });
        }
    });
    addr
}

/// Shut down every idle kept-alive connection (FIN, no TLS `close_notify`, like a server
/// or load balancer idle timeout); returns how many.
pub(crate) fn close_idle() -> usize {
    let conns = CONNS.lock().expect("conns");
    let mut n = 0;
    for c in conns.iter().filter(|c| !c.busy.load(Ordering::Acquire)) {
        if c.stream.shutdown(Shutdown::Both).is_ok() {
            n += 1;
        }
    }
    n
}

fn handle(conn: TcpStream, tls: Option<Arc<rustls::ServerConfig>>) -> std::io::Result<()> {
    conn.set_nodelay(true)?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let busy = Arc::new(AtomicBool::new(true));
    CONNS.lock().expect("conns").push(Conn {
        id,
        stream: conn.try_clone()?,
        busy: Arc::clone(&busy),
    });
    let r = if let Some(tls) = tls {
        rustls::ServerConnection::new(tls)
            .map_err(std::io::Error::other)
            .and_then(|tls| serve(rustls::StreamOwned::new(tls, conn), &busy))
    } else {
        serve(conn, &busy)
    };
    CONNS.lock().expect("conns").retain(|c| c.id != id);
    r
}

fn query(path: &str, key: &str) -> u64 {
    path.split_once('?')
        .map_or("", |(_, q)| q)
        .split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

struct Request {
    path: String,
    body: usize,
    ws_key: Option<String>,
    close: bool,
}

fn read_request(r: &mut impl BufRead, busy: &AtomicBool) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    busy.store(false, Ordering::Release);
    line.clear();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    busy.store(true, Ordering::Release);
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    let (mut len, mut chunked, mut ws_key, mut close) = (0usize, false, None, false);
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        chunked |= lower.starts_with("transfer-encoding:") && lower.contains("chunked");
        close |= lower.starts_with("connection:") && lower.contains("close");
        if lower.starts_with("sec-websocket-key:") {
            ws_key = Some(line[18..].trim().to_owned());
        }
    }
    let body = if chunked {
        read_chunked(r)?
    } else {
        let mut b = vec![0; len];
        r.read_exact(&mut b)?;
        b.len()
    };
    Ok(Some(Request {
        path,
        body,
        ws_key,
        close,
    }))
}

fn serve(conn: impl Read + Write, busy: &AtomicBool) -> std::io::Result<()> {
    let mut r = BufReader::new(conn);
    let mut stale = false;
    loop {
        let Some(Request {
            path,
            body,
            ws_key,
            mut close,
        }) = read_request(&mut r, busy)?
        else {
            return Ok(());
        };
        if let Some(key) = ws_key {
            let accept = base64(&sha1(
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            ));
            write!(
                r.get_mut(),
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            r.get_mut().flush()?;
            return ws_echo(&mut r);
        }
        if stale {
            STALE_DROPS.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        close |= query(&path, "close") != 0;
        let route = path.split('?').next().unwrap_or("");
        let out = r.get_mut();
        match route {
            "/agent/stream" => {
                if body < 1024 {
                    out.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")?;
                } else {
                    stream(
                        out,
                        query(&path, "ttft"),
                        query(&path, "n") as usize,
                        query(&path, "gap"),
                    )?;
                }
            }
            "/v1/chat/completions"
            | "/interactive/v1/chat/completions"
            | "/v1/messages"
            | "/soak/v1/chat/completions"
            | "/soak/v1/messages"
            | "/cancel/v1/chat/completions"
            | "/cancel/v1/messages" => {
                provider_stream(out, route)?;
            }
            "/agent/tool" => {
                std::thread::sleep(Duration::from_millis(query(&path, "delay")));
                let payload = tool_body();
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                )?;
                out.write_all(payload)?;
            }
            _ => {
                let body = match route {
                    "/stale" => {
                        stale = true;
                        small()
                    }
                    "/small" => small(),
                    "/big" => big(),
                    "/sse" => sse(),
                    "/sse_large" => sse_large(),
                    _ => not_found(),
                };
                if close {
                    let eol = body.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
                    let (status, rest) = body.split_at(eol);
                    out.write_all(status)?;
                    out.write_all(b"Connection: close\r\n")?;
                    out.write_all(rest)?;
                } else {
                    out.write_all(body)?;
                }
            }
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn read_chunked(r: &mut impl BufRead) -> std::io::Result<usize> {
    let mut total = 0;
    let mut line = String::new();
    loop {
        line.clear();
        r.read_line(&mut line)?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(std::io::Error::other)?;
        if size == 0 {
            // Trailers until the blank line.
            loop {
                line.clear();
                if r.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
                    return Ok(total);
                }
            }
        }
        let mut b = vec![0; size + 2];
        r.read_exact(&mut b)?;
        total += size;
    }
}

fn tool_body() -> &'static [u8] {
    static B: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        let mut b = br#"{"results":["#.to_vec();
        for i in 0..40 {
            let _ = write!(
                b,
                r#"{{"path":"src/file_{i:03}.rs","line":{i},"text":"match"}},"#
            );
        }
        b.extend_from_slice(b"{}]}");
        b
    })
}

/// SSE head, `ttft` ms, then `n` stamped events in bursts of [`BURST`] every `gap` ms.
fn stream(out: &mut impl Write, ttft: u64, n: usize, gap: u64) -> std::io::Result<()> {
    out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n")?;
    out.flush()?;
    std::thread::sleep(Duration::from_millis(ttft));
    let mut buf = Vec::with_capacity(BURST * 80);
    let mut i = 0;
    while i < n {
        buf.clear();
        let ts = epoch_us();
        for _ in 0..BURST.min(n - i) {
            let _ = write!(
                buf,
                "data: {{\"i\":{i},\"ts\":{ts},\"d\":\"tok{:05}\"}}\n\n",
                i % 100_000
            );
            i += 1;
        }
        if i == n {
            buf.extend_from_slice(b"data: [DONE]\n\n");
        }
        sse_chunk(out, &buf)?;
        if gap > 0 && i < n {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    if n == 0 {
        write!(out, "e\r\ndata: [DONE]\n\n\r\n")?;
    }
    out.write_all(b"0\r\n\r\n")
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

fn sse_large() -> &'static [u8] {
    static R: OnceLock<Vec<u8>> = OnceLock::new();
    R.get_or_init(|| {
        let mut body = Vec::new();
        let line = "x".repeat(8192);
        for i in 0..1024 {
            write!(body, "id: {i}\ndata: {line}\n\n").expect("memory write");
        }
        response(
            &format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
            &body,
        )
    })
}

fn not_found() -> &'static [u8] {
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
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

fn provider_stream(out: &mut impl Write, route: &str) -> std::io::Result<()> {
    use std::fmt::Write as _;
    const START: &str = concat!(
        "event: message_start\ndata: ",
        r#"{"type":"message_start","message":{"id":"bench","type":"message","role":"assistant","content":[],"model":"bench-1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":20,"output_tokens":0}}}"#,
        "\n\nevent: content_block_start\ndata: ",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        "\n\n"
    );
    const STOP: &str = concat!(
        "event: content_block_stop\ndata: ",
        r#"{"type":"content_block_stop","index":0}"#,
        "\n\nevent: message_delta\ndata: ",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":20}}"#,
        "\n\nevent: message_stop\ndata: ",
        r#"{"type":"message_stop"}"#,
        "\n\n"
    );
    out.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
    )?;
    let count = match route.split('/').nth(1) {
        Some("cancel") => BURST,
        Some("soak") => 12,
        Some("interactive") => 240,
        _ => 48,
    };
    let anthropic = route.ends_with("/messages");
    if anthropic {
        sse_chunk(out, START.as_bytes())?;
    }
    let mut burst = String::new();

    for i in 0..count {
        let stamp = epoch_us();
        if anthropic {
            write!(burst, "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"stamp:{stamp} \"}}}}\n\n").expect("format");
        } else {
            write!(burst, "data: {{\"id\":\"bench\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"stamp:{stamp} \"}},\"finish_reason\":null}}]}}\n\n").expect("format");
        }
        if (i + 1) % BURST == 0 {
            sse_chunk(out, burst.as_bytes())?;
            burst.clear();
            if count > 12 && i + 1 < count {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
    // The cancellation fixture publishes text without ending the response.
    // The connection reader then waits for the client to drop the pending turn.
    if route.starts_with("/cancel/") {
        return Ok(());
    }
    let end = if anthropic {
        STOP
    } else {
        concat!(
            "data: ",
            r#"{"id":"bench","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "\n\ndata: [DONE]\n\n"
        )
    };
    sse_chunk(out, end.as_bytes())?;
    out.write_all(b"0\r\n\r\n")
}

fn sse_chunk(out: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    write!(out, "{:x}\r\n", bytes.len())?;
    out.write_all(bytes)?;
    out.write_all(b"\r\n")?;
    out.flush()
}
