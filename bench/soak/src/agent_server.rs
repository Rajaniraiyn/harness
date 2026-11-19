//! The `agent` group's LLM-API stand-in: HTTPS on `localhost` (listening on both
//! `127.0.0.1` and `[::1]`, same port, so name resolution order costs nothing), keep-alive,
//! request bodies read (Content-Length or chunked). See `bench::agent` for the routes.
//! [`close_idle`] shuts down every kept-alive connection that is between requests: a
//! server idle timeout, on demand.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bench::agent::{BURST, epoch_us};

struct Conn {
    id: u64,
    stream: TcpStream,
    busy: Arc<AtomicBool>,
}

static CONNS: Mutex<Vec<Conn>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Start the server; returns `https://localhost:<port>`.
pub(crate) fn start() -> String {
    let tls = crate::server::tls_config();
    // A port free on both loopbacks.
    let (v4, v6) = (0..100)
        .find_map(|_| {
            let v4 = TcpListener::bind("127.0.0.1:0").ok()?;
            let port = v4.local_addr().ok()?.port();
            let v6 = TcpListener::bind(("::1", port)).ok()?;
            Some((v4, v6))
        })
        .expect("bind a loopback port on 127.0.0.1 and ::1");
    let port = v4.local_addr().expect("addr").port();
    for l in [v4, v6] {
        let tls = Arc::clone(&tls);
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                let tls = Arc::clone(&tls);
                std::thread::spawn(move || {
                    let _ = handle(conn, &tls);
                });
            }
        });
    }
    format!("https://localhost:{port}")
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

fn handle(conn: TcpStream, tls: &Arc<rustls::ServerConfig>) -> std::io::Result<()> {
    conn.set_nodelay(true)?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let busy = Arc::new(AtomicBool::new(true));
    CONNS.lock().expect("conns").push(Conn {
        id,
        stream: conn.try_clone()?,
        busy: Arc::clone(&busy),
    });
    let tls = rustls::ServerConnection::new(Arc::clone(tls)).map_err(std::io::Error::other)?;
    let r = serve(rustls::StreamOwned::new(tls, conn), &busy);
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

fn serve(conn: impl Read + Write, busy: &AtomicBool) -> std::io::Result<()> {
    let mut r = BufReader::new(conn);
    let mut line = String::new();
    loop {
        busy.store(false, Ordering::Release);
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(());
        }
        busy.store(true, Ordering::Release);
        let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        let (mut len, mut chunked, mut ws_key, mut close) = (0usize, false, None, false);
        loop {
            line.clear();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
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
            read_chunked(&mut r)?
        } else {
            let mut b = vec![0; len];
            r.read_exact(&mut b)?;
            b.len()
        };
        if let Some(key) = ws_key {
            let accept = crate::server::base64(&crate::server::sha1(
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            ));
            write!(
                r.get_mut(),
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            r.get_mut().flush()?;
            return crate::server::ws_echo(&mut r);
        }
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
            _ => out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?,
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
        write!(out, "{:x}\r\n", buf.len())?;
        out.write_all(&buf)?;
        out.write_all(b"\r\n")?;
        out.flush()?;
        if gap > 0 && i < n {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    if n == 0 {
        write!(out, "e\r\ndata: [DONE]\n\n\r\n")?;
    }
    out.write_all(b"0\r\n\r\n")
}
