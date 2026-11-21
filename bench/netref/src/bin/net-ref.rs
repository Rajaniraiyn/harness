//! Size reference: the network surface a CLI client ships, on net's default backend with
//! normal certificate validation (a shipping build: no `net_test_tls`).
//!
//! `net-ref` prints usage and exits; `net-ref --live` runs every step against public
//! endpoints; `net-ref <get> <post> <download> <sse> <wss>` against your own. Steps:
//! HTTPS GET (collected), POST upload (256 KiB body), streamed download ([`net::BodyStream`]
//! chunk by chunk), SSE (first [`SSE_MAX`] events), WebSocket (send / recv / close).
//! `net-ref-base` is this skeleton without net; the size difference is net's.

#![expect(clippy::print_stdout, clippy::print_stderr, reason = "CLI output")]

#[cfg(any(net_test_tls, not(netref_shipping)))]
compile_error!(
    "net-ref must be a shipping build: build it from bench/netref (its .cargo/config.toml)"
);

use std::future::poll_fn;
use std::pin::Pin;
use std::time::Instant;

use futures_core::Stream;

const LIVE: [&str; 5] = [
    "https://example.com/",
    "https://httpbin.org/post",
    "https://httpbin.org/stream-bytes/262144",
    "https://stream.wikimedia.org/v2/stream/recentchange",
    "wss://echo.websocket.org",
];

/// SSE events read before the stream is dropped (public test streams never end).
const SSE_MAX: usize = 3;

async fn next<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *s).poll_next(cx)).await
}

fn check(res: &net::Response) -> Result<(), String> {
    if res.status.is_success() {
        Ok(())
    } else {
        Err(format!("status {}", res.status))
    }
}

async fn run(urls: &[String]) -> Result<(), String> {
    let client = net::Client::new().map_err(|e| e.to_string())?;
    let e = |e: net::NetError| e.to_string();

    let t = Instant::now();
    let res = client.send(net::Request::get(&urls[0])).await.map_err(e)?;
    check(&res)?;
    let version = res.version();
    let body = res.bytes().await.map_err(e)?;
    println!("get: {} B {version:?} in {:?}", body.len(), t.elapsed());

    let t = Instant::now();
    #[expect(clippy::cast_sign_loss, reason = "i % 251 is in 0..251")]
    let upload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    let req = net::Request::post(&urls[1])
        .header("content-type", "application/octet-stream")
        .expect("valid header")
        .body(upload);
    let res = client.send(req).await.map_err(e)?;
    check(&res)?;
    let text = res.text().await.map_err(e)?;
    println!("post: {} B reply in {:?}", text.len(), t.elapsed());

    let t = Instant::now();
    let res = client.send(net::Request::get(&urls[2])).await.map_err(e)?;
    check(&res)?;
    let mut body = res.body;
    let (mut n, mut chunks) = (0, 0);
    while let Some(chunk) = next(&mut body).await {
        n += chunk.map_err(e)?.len();
        chunks += 1;
    }
    println!("download: {n} B in {chunks} chunks in {:?}", t.elapsed());

    let t = Instant::now();
    let req = net::Request::get(&urls[3])
        .header("accept", "text/event-stream")
        .expect("valid header");
    let res = client.send(req).await.map_err(e)?;
    check(&res)?;
    let mut events = res.events();
    let mut seen = 0;
    while seen < SSE_MAX {
        let Some(ev) = next(&mut events).await else {
            break;
        };
        let ev = ev.map_err(e)?;
        println!(
            "sse: {} id={:?} {}",
            ev.event_type(),
            ev.id(),
            ev.data_str().map_err(e)?
        );
        seen += 1;
    }
    println!("sse: {seen} events in {:?}", t.elapsed());

    let t = Instant::now();
    let ws = client
        .connect_ws(net::Request::get(&urls[4]))
        .await
        .map_err(e)?;
    let msg = net::WsMessage::text("net-ref");
    ws.send(msg.clone()).await.map_err(e)?;
    // Some echo servers greet first: read until the echo (or a few messages).
    for _ in 0..4 {
        if ws.recv().await.map_err(e)? == msg {
            break;
        }
    }
    ws.send(net::WsMessage::binary(vec![1u8, 2, 3]))
        .await
        .map_err(e)?;
    let back = ws.recv().await.map_err(e)?;
    ws.close(1000, "done").await.map_err(e)?;
    println!("ws: echo ok, {back:?} in {:?}", t.elapsed());
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let urls: Vec<String> = match args.as_slice() {
        [flag] if flag == "--live" => LIVE.iter().map(|s| (*s).to_owned()).collect(),
        [_, _, _, _, _] => args,
        _ => {
            eprintln!("usage: net-ref --live | net-ref <get> <post> <download> <sse> <wss>");
            std::process::exit(2);
        }
    };
    if let Err(err) = rt::run(run(&urls)) {
        eprintln!("net-ref: {err}");
        std::process::exit(1);
    }
}
