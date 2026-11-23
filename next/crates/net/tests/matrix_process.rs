//! The process-wide checks of the matrix: what a client over the OS stack does to the
//! process, which only a process no other test shares can measure (so this file has exactly
//! one test, and `matrix.rs` does not).
//!
//! - **No library thread** (SPEC §D.3): serving requests, streaming, upgrading a WebSocket and
//!   idling adds no thread. The loopback server's threads are named `loopback-*` and do not
//!   count; libcurl's threaded resolver is the one allowed library thread, and a loopback IP
//!   literal never reaches it.
//! - **Bounded memory** (SPEC §8.3): a consumer that stops reading does not make the client
//!   queue the response; the transport stops reading and TCP holds the rest back. The
//!   server makes the 64 MiB response piece by piece as it writes it, so the resident set
//!   this process measures is the client's queue and nothing the fixture holds.
//! - A WebSocket is part of the census where the stack has one; libcurl built without
//!   WebSocket support answers `Unsupported`, which the census accepts as that answer.

#![cfg(target_os = "linux")]

#[expect(
    dead_code,
    reason = "the one loopback server serves more tests than this file runs"
)]
mod support;

use std::{
    fs,
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use futures_core::Stream;
use net::{Body, Client, Config, Kind, Proxy, Request, ws::Message};
use support::server;

/// Drives `future` on `rt::block_on`; a wedged one fails the test after a minute instead of
/// hanging it.
fn run<F: Future>(future: F) -> F::Output {
    rt::block_on(async {
        let mut future = std::pin::pin!(future);
        let mut deadline = std::pin::pin!(rt::sleep(Duration::from_secs(60)));
        poll_fn(|cx| {
            if let Poll::Ready(output) = future.as_mut().poll(cx) {
                return Poll::Ready(output);
            }
            assert!(
                deadline.as_mut().poll(cx).is_pending(),
                "the test is wedged"
            );
            Poll::Pending
        })
        .await
    })
}

fn post(url: &str, body: impl Into<Body>) -> Request {
    Request::post(url, body).expect("a valid request")
}

fn get(url: &str) -> Request {
    Request::get(url).expect("a valid request")
}

async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Threads that did not exist at `before` and are not the loopback server's.
fn strangers(before: &[u32]) -> Vec<String> {
    testkit::threads()
        .expect("a thread census")
        .into_iter()
        .filter(|tid| !before.contains(tid))
        .filter_map(|tid| fs::read_to_string(format!("/proc/self/task/{tid}/comm")).ok())
        .filter(|name| !name.starts_with("loopback"))
        .collect()
}

/// The resident set of this process, in KiB.
fn rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let line = status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .expect("VmRSS");
    line.split_whitespace()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .expect("a number of KiB")
}

#[test]
fn the_client_adds_no_thread_and_queues_a_bounded_window() {
    let server = server::start();
    let before = testkit::threads().expect("a thread census");
    run(async {
        let mut config = Config::default();
        config.proxy = Proxy::None;
        let client = Client::new(config).expect("the OS stack");

        // Serving: small and large bodies, a streamed upload, events with gaps in between.
        let res = client
            .send(get(&server.url("/small?tag=census")))
            .await
            .expect("a response");
        assert_eq!(res.status.get(), 200);
        let mut body = res.body;
        while next(&mut body).await.is_some() {}
        let upload = post(&server.url("/echo?tag=census"), vec![1u8; 1 << 20]);
        let res = client.send(upload).await.expect("a response");
        let mut body = res.body;
        while next(&mut body).await.is_some() {}
        let res = client
            .send(get(&server.url("/sse?tag=census&n=4&gap_ms=20")))
            .await
            .expect("a response");
        let mut body = res.body;
        // Mid-stream, with a response in flight and a timer pending.
        assert!(next(&mut body).await.is_some(), "the first event");
        assert_eq!(
            strangers(&before),
            Vec::<String>::new(),
            "no thread while streaming"
        );
        while next(&mut body).await.is_some() {}

        // A WebSocket, where the stack has one.
        match client.websocket(get(&server.url("/ws?tag=census"))).await {
            Ok(mut socket) => {
                socket
                    .send(Message::Text("ping".into()))
                    .await
                    .expect("sent");
                assert!(next(&mut socket).await.is_some(), "the echo");
                assert_eq!(
                    strangers(&before),
                    Vec::<String>::new(),
                    "no thread with a socket open"
                );
            }
            Err(error) => assert_eq!(error.kind, Kind::Unsupported, "{error}"),
        }

        // Memory: 64 MiB on offer, a consumer that reads one chunk and stops.
        let res = client
            .send(get(&server.url("/bytes?tag=window&n=67108864")))
            .await
            .expect("a response");
        let baseline = rss_kib(); // the server makes the response as it writes it
        let mut body = res.body;
        let first = next(&mut body).await.expect("a chunk").expect("a chunk");
        // Time to over-buffer, if the transport did: on loopback that takes milliseconds.
        rt::sleep(Duration::from_millis(500)).await;
        let held = rss_kib().saturating_sub(baseline);
        assert!(
            held < 16 * 1024,
            "{held} KiB queued behind a consumer that stopped"
        );
        let mut total = first.len();
        while let Some(chunk) = next(&mut body).await {
            total += chunk.expect("a chunk").len();
        }
        assert_eq!(
            total,
            64 << 20,
            "the whole response arrives once the consumer reads"
        );

        // Idle: nothing left running.
        rt::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            strangers(&before),
            Vec::<String>::new(),
            "no thread at idle"
        );
    });
}
