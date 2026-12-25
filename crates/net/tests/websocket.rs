//! `WebSockets` end to end on the platform's own stack, against a loopback
//! server written here (`std::net`, one thread per connection). On Linux
//! each test skips when the host's libcurl is missing or has none.
#![cfg(not(miri))]
#![expect(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    reason = "tests"
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use net::{Client, NetError, Request, WsConnection, WsMessage};

type Peer = BufReader<TcpStream>;

/// A loopback server: `handle` runs per connection on its own thread.
fn serve(handle: impl Fn(Peer) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::sync::Arc::new(handle);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let handle = std::sync::Arc::clone(&handle);
            std::thread::spawn(move || handle(BufReader::new(conn.unwrap())));
        }
    });
    format!("ws://127.0.0.1:{port}/ws")
}

/// The headers of an upgrade request.
fn read_head(r: &mut Peer) -> String {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(r.read_line(&mut head).unwrap(), 0, "a whole head");
    }
    head
}

/// Take the upgrade; the request's head.
fn accept(r: &mut Peer) -> String {
    let head = read_head(r);
    let key = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(n, _)| n.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|(_, v)| v.trim())
        .unwrap();
    let accept = ws_accept(key);
    write!(
        r.get_mut(),
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .unwrap();
    head
}

/// `None`: this host's stack has no `WebSockets`.
async fn connect(client: &Client, req: Request) -> Option<WsConnection> {
    match client.connect_ws(req).await {
        Ok(ws) => Some(ws),
        Err(NetError::Unsupported(_)) if cfg!(target_os = "linux") => None,
        Err(e) => panic!("connect: {e}"),
    }
}

/// Every data frame comes back; a close is answered.
fn echo(mut r: Peer) {
    accept(&mut r);
    while let Some((op, payload)) = read_frame(&mut r) {
        if op != 0x9 {
            let _ = write_frame(r.get_mut(), op, &payload);
        }
        if op == 0x8 {
            return;
        }
    }
}

#[test]
fn echo_and_close() {
    let (tx, rx) = mpsc::channel();
    let url = serve(move |mut r| {
        accept(&mut r);
        while let Some((op, payload)) = read_frame(&mut r) {
            if op == 0x8 {
                return tx.send(payload).unwrap();
            }
            let _ = write_frame(r.get_mut(), op, &payload);
        }
    });
    let c = Client::builder().build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        // (More than one at once: they go in order.)
        let big = "7".repeat(100_000);
        ws.send(big.clone()).unwrap();
        ws.send("hello").unwrap();
        assert_eq!(ws.recv().await.unwrap(), text(&big));
        assert_eq!(ws.recv().await.unwrap(), text("hello"));
        drop(ws);
        let close = rx.recv_timeout(Duration::from_secs(5));
        if !cfg!(target_vendor = "apple") {
            assert!(
                matches!(close.unwrap()[..], [0x03, 0xe8 | 0xe9]),
                "it says so"
            );
        }
    });
}

/// A socket at rest notices its end, and does not take part in the next
/// request then.
#[test]
fn a_resting_socket_notices_the_end() {
    let (tx, rx) = mpsc::channel::<()>();
    let rx = std::sync::Mutex::new(rx);
    let url = serve(move |mut r| {
        accept(&mut r);
        let _ = rx.lock().unwrap().recv();
        // No close frame: the connection is just gone.
    });
    let idle = Duration::from_millis(200);
    let c = Client::builder().idle_timeout(idle).build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        assert!(ws.rest(), "open");
        rt::sleep(2 * idle).await;
        assert!(ws.rest(), "rest is no silence");
        drop(tx);
        rt::sleep(2 * idle).await;
        assert!(!ws.rest(), "over");
        assert!(ws.recv().await.is_err());
    });
}

#[test]
fn a_silent_server_is_given_up() {
    let url = serve(|mut r| {
        accept(&mut r);
        let _ = read_frame(&mut r);
        std::thread::sleep(Duration::from_millis(300));
        write_frame(r.get_mut(), 0x1, b"late").unwrap();
        let _ = read_frame(&mut r);
    });
    let idle = Duration::from_millis(600);
    let c = Client::builder().idle_timeout(idle).build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        ws.send("hi").unwrap();
        assert_eq!(ws.recv().await.unwrap(), text("late"));
        let from = std::time::Instant::now();
        let silent = NetError::timeout(net::TimeoutPhase::Idle);
        assert_eq!(ws.recv().await, Err(silent));
        // (From the last message on.)
        assert!(from.elapsed() > idle * 8 / 10, "{:?}", from.elapsed());
    });
}

fn text(text: &str) -> WsMessage {
    WsMessage::Text(text.to_owned().into())
}

/// One request after another on one connection, each answered by many
/// messages, with a pause longer than the client's idle limit in between:
/// that limit runs only while an answer is awaited.
#[test]
fn streams_one_answer_after_another() {
    const DELTAS: usize = 200;
    let url = serve(|mut r| {
        let head = accept(&mut r);
        assert!(head.contains("Bearer k"), "{head}");
        while let Some((0x1, ask)) = read_frame(&mut r) {
            for i in 0..DELTAS {
                let delta = format!("{}:{i}", String::from_utf8_lossy(&ask));
                write_frame(r.get_mut(), 0x1, delta.as_bytes()).unwrap();
            }
        }
    });
    let idle = Duration::from_secs(1);
    let c = Client::builder().idle_timeout(idle).build().unwrap();
    rt::run(async {
        let req = Request::get(url).header("authorization", "Bearer k");
        let Some(mut ws) = connect(&c, req.unwrap()).await else {
            return;
        };
        for turn in 0..3 {
            if turn == 2 {
                rt::sleep(Duration::from_secs(6)).await;
            }
            ws.send(format!("t{turn}")).unwrap();
            for i in 0..DELTAS {
                let got = ws.recv().await.unwrap();
                assert_eq!(got, text(&format!("t{turn}:{i}")));
            }
        }
    });
}

/// A receive that is given up loses nothing: the next one gets the message.
#[test]
fn a_dropped_receive_loses_no_message() {
    let url = serve(echo);
    let c = Client::builder().build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        let short = Duration::from_millis(50);
        assert!(rt::timeout(short, ws.recv()).await.is_err(), "quiet");
        for t in ["a", "b"] {
            ws.send(t).unwrap();
        }
        for t in ["a", "b"] {
            assert_eq!(ws.recv().await.unwrap(), text(t));
        }
    });
}

#[test]
fn the_peer_closes() {
    let url = serve(|mut r| {
        accept(&mut r);
        write_frame(r.get_mut(), 0x1, b"last").unwrap();
        write_frame(r.get_mut(), 0x8, b"\x0f\xa0limit").unwrap();
        let _ = read_frame(&mut r);
    });
    let c = Client::builder().build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        assert_eq!(ws.recv().await.unwrap(), text("last"));
        let close = WsMessage::Close(Some((4000, "limit".into())));
        assert_eq!(ws.recv().await.unwrap(), close);
        assert!(ws.recv().await.is_err(), "nothing follows a close");
    });
}

#[test]
fn a_message_over_the_cap_fails_the_socket() {
    let url = serve(|mut r| {
        accept(&mut r);
        let _ = write_frame(r.get_mut(), 0x2, &[0; 5000]);
        while read_frame(&mut r).is_some() {}
    });
    let c = Client::builder().max_ws_message(4096).build().unwrap();
    rt::run(async {
        let Some(mut ws) = connect(&c, Request::get(url)).await else {
            return;
        };
        let got = ws.recv().await;
        if cfg!(target_vendor = "apple") {
            assert!(got.is_err(), "NSURLSession has an error of its own");
        } else {
            assert!(matches!(got, Err(NetError::BodyLimit(4096))), "{got:?}");
        }
    });
}

/// A peer that takes the connection and never answers: giving up (the
/// client itself does after a minute) closes it.
#[test]
fn an_upgrade_given_up_is_closed() {
    let (tx, rx) = mpsc::channel();
    let url = serve(move |mut r| {
        read_head(&mut r);
        tx.send(false).unwrap();
        let _ = r.read(&mut [0]); // the end, or a reset
        tx.send(true).unwrap();
    });
    let c = Client::builder().build().unwrap();
    let connect = rt::spawn(async move { c.connect_ws(Request::get(url)).await });
    let wait = Duration::from_secs(20);
    match rx.recv_timeout(wait) {
        Ok(false) => connect.abort(),
        _ if cfg!(target_os = "linux") && connect.is_finished() => return, // it has none
        other => panic!("never asked: {other:?}"),
    }
    assert!(rx.recv_timeout(wait).unwrap(), "closed");
}

/// One client frame (masked): opcode and unmasked payload.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h).ok()?;
    let mut len = u64::from(h[1] & 0x7f);
    if len == 126 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).ok()?;
        len = u64::from(u16::from_be_bytes(b));
    } else if len == 127 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        len = u64::from_be_bytes(b);
    }
    let mut mask = [0u8; 4];
    if h[1] & 0x80 != 0 {
        r.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; usize::try_from(len).ok()?];
    r.read_exact(&mut payload).ok()?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Some((h[0] & 0x0f, payload))
}

fn write_frame(w: &mut impl Write, op: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut head = vec![0x80 | op];
    match payload.len() {
        n @ 0..=125 => head.push(n as u8),
        n @ 126..=0xffff => {
            head.push(126);
            head.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            head.push(127);
            head.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    w.write_all(&head)?;
    w.write_all(payload)
}

/// `Sec-`WebSocket`-Accept` for `key` (RFC 6455 §4.2.2).
fn ws_accept(key: &str) -> String {
    let digest = sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    base64(&digest)
}

#[expect(clippy::many_single_char_names, reason = "FIPS 180-4 names")]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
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
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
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

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn sha1_and_base64_match_rfc6455_example() {
    assert_eq!(
        ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}
