//! Policy checks every backend must pass, against plain loopback servers
//! (std sockets, no fixtures from the crate): the stack under test is
//! whichever the build selects (WinHTTP, the Winsock stack, curl).

#![cfg(any(windows, target_os = "linux"))]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use net::{Client, NetError, ProxyOptions, Request};

/// A server answering every connection with `reply(request head)`; the port.
fn serve(reply: impl Fn(&str) -> String + Send + Clone + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let reply = reply.clone();
            std::thread::spawn(move || answer(conn, &reply));
        }
    });
    port
}

/// Read request heads off `conn` and answer each (keep-alive).
fn answer(conn: TcpStream, reply: &impl Fn(&str) -> String) {
    let mut out = conn.try_clone().expect("clone");
    let mut lines = BufReader::new(conn);
    loop {
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if lines.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        if out.write_all(reply(&head).as_bytes()).is_err() {
            return;
        }
    }
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
        body.len()
    )
}

fn client() -> Client {
    Client::builder()
        .proxy(ProxyOptions::None)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client")
}

/// The request head the redirect target saw, after one redirect from
/// `from` with credentials on the request.
fn seen_after_redirect(location: String) -> String {
    let from = serve(move |_| {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
        )
    });
    let req = Request::get(format!("http://127.0.0.1:{from}/start"))
        .header("authorization", "Bearer s3cret")
        .and_then(|r| r.header("cookie", "session=s3cret"))
        .and_then(|r| r.header("x-api-key", "s3cret"))
        .and_then(|r| r.header("x-keep", "visible"))
        .expect("headers");
    let c = client();
    rt::run(async {
        let resp = c.send(req).await.expect("send");
        assert_eq!(resp.status, 200, "the redirect target answers");
        String::from_utf8(resp.bytes().await.expect("body").to_vec()).expect("utf-8")
    })
}

/// Credentials never follow a redirect to another origin (here: another
/// port on the same host), on any backend or curl version; other headers
/// do, and a same-origin redirect keeps them all.
#[test]
fn credentials_stay_on_their_origin() {
    let echo = serve(|head| ok(&head.to_ascii_lowercase()));
    let seen = seen_after_redirect(format!("http://127.0.0.1:{echo}/landed"));
    assert!(seen.starts_with("get /landed"), "{seen}");
    assert!(
        !seen.contains("s3cret"),
        "a credential crossed origins:\n{seen}"
    );
    assert!(seen.contains("x-keep: visible"), "{seen}");

    // Same origin: the redirect stays on the echo server.
    let same = serve(move |head| {
        if head.starts_with("GET /start") {
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: /landed\r\nContent-Length: 0\r\n\r\n"
                .into()
        } else {
            ok(&head.to_ascii_lowercase())
        }
    });
    let req = Request::get(format!("http://127.0.0.1:{same}/start"))
        .header("x-api-key", "s3cret")
        .expect("header");
    let c = client();
    let seen = rt::run(async {
        let resp = c.send(req).await.expect("send");
        String::from_utf8(resp.bytes().await.expect("body").to_vec()).expect("utf-8")
    });
    assert!(seen.contains("x-api-key: s3cret"), "{seen}");
}

/// A server that takes the upgrade request and never answers it cannot
/// park `connect_ws` past its connect deadline (no total deadline, no idle
/// one).
#[test]
fn a_stalled_websocket_upgrade_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().flatten().collect();
        drop(held);
    });
    let c = Client::builder()
        .proxy(ProxyOptions::None)
        .connect_timeout(Duration::from_secs(1))
        .build()
        .expect("client");
    let t0 = Instant::now();
    let r = rt::run(c.connect_ws(Request::get(format!("ws://127.0.0.1:{port}/"))));
    if matches!(r, Err(NetError::Unsupported(_))) {
        return; // a libcurl without WebSocket support
    }
    assert!(
        matches!(r, Err(NetError::Timeout { .. })),
        "{:?}",
        r.map(|_| ())
    );
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
}
