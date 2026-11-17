//! Network smoke tests — ignored by default (requires network).

#![cfg(target_vendor = "apple")]

use futures_util::StreamExt;
use net::{Client, ClientBuilder, HttpVersionPref, Request};

#[test]
#[ignore = "requires network"]
fn get_example_com() {
    rt::run(async {
        let client = ClientBuilder::new()
            .http_version(HttpVersionPref::Auto)
            .build()
            .expect("client");
        let response = client
            .send(Request::get("https://example.com"))
            .await
            .expect("send");
        assert!(response.status.is_success());

        let mut body = response.into_body();
        let mut total = 0usize;
        while let Some(chunk) = body.next().await {
            total += chunk.expect("chunk").len();
        }
        assert!(total > 0, "expected non-empty body");
    });
}

#[test]
#[ignore = "requires network"]
fn sse_httpbin_stream() {
    rt::run(async {
        let client = Client::new().expect("client");
        // httpbin streams lines; decoder tolerates non-SSE frames.
        let response = client
            .send(Request::get("https://httpbin.org/stream/3"))
            .await
            .expect("send");
        assert!(response.status.is_success());
        let mut events = response.events();
        // Not a true SSE endpoint — just ensure the helper is wired and stream ends.
        while let Some(ev) = events.next().await {
            let _ = ev;
        }
    });
}
