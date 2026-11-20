//! Cross-cutting fixture matrix — no network.
//!
//! Shows a consumer-owned codec (`serde_json` lives only in *this* test crate,
//! not in `net`).

use bytes::Bytes;
use net::{
    ClientOptions, Decode, Encode, HttpVersionPref, NetError, ProxyOptions, Redirects, Request,
    RequestOptions, SseDecoder, Text, WsMessage, parse_sse_bytes,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Example consumer format — would live in the app, not in `net`.
struct AppJson;

impl<T: Serialize + ?Sized> Encode<T> for AppJson {
    fn content_type(&self) -> Option<&'static str> {
        Some("application/json")
    }

    fn encode(&self, value: &T) -> Result<Bytes, NetError> {
        serde_json::to_vec(value)
            .map(Bytes::from)
            .map_err(|e| NetError::Protocol(e.to_string()))
    }
}

impl<T: DeserializeOwned> Decode<T> for AppJson {
    fn decode(&self, bytes: Bytes) -> Result<T, NetError> {
        serde_json::from_slice(&bytes).map_err(|e| NetError::Protocol(e.to_string()))
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Msg {
    id: u32,
    body: String,
}

#[test]
fn options_shared_http_version_default() {
    let opts = ClientOptions::default();
    assert_eq!(opts.http_version, HttpVersionPref::Auto);
    assert!(matches!(opts.proxy, ProxyOptions::System));
}

#[test]
fn request_options_builder_portable() {
    let opts = RequestOptions::default()
        .redirects(Redirects::NONE)
        .cookies(net::CookiePolicy::Skip)
        .timeout(std::time::Duration::from_secs(1));
    assert_eq!(opts.redirects, Some(Redirects::NONE));
    assert_eq!(opts.cookies, net::CookiePolicy::Skip);
    assert_eq!(opts.timeouts.total, Some(std::time::Duration::from_secs(1)));
}

#[test]
fn sse_fixture_matrix() {
    let raw = Bytes::from_static(b"event: x\ndata: one\ndata: two\n\n:comment\n\ndata: z\n\n");
    let events = parse_sse_bytes(raw.clone()).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event(), Some("x"));
    assert_eq!(events[0].data_str().unwrap(), "one\ntwo");
    assert_eq!(events[1].data_str().unwrap(), "z");

    let mut dec = SseDecoder::default();
    dec.feed(raw);
    let mut frames = 0;
    while dec.next_event().unwrap().is_some() {
        frames += 1;
    }
    assert_eq!(frames, 2);
}

#[test]
fn text_and_ws_codec_fixture() {
    let t = Text::from_static("hi");
    let msg = WsMessage::text(t);
    match &msg {
        WsMessage::Text(b) => assert_eq!(b.as_ref(), b"hi"),
        _ => panic!("expected text"),
    }
    let round = msg.into_text().unwrap();
    assert_eq!(round.as_str(), "hi");

    let bin = WsMessage::binary(Bytes::from_static(b"\x00\x01"));
    assert!(matches!(bin, WsMessage::Binary(_)));
}

#[test]
fn request_text_body() {
    let req = Request::post("https://example.com/x").text("body");
    assert_eq!(
        req.headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(req.body.as_deref(), Some(b"body".as_slice()));
}

#[test]
fn consumer_format_plugs_into_request_and_ws() {
    let msg = Msg {
        id: 9,
        body: "ok".into(),
    };
    let req = Request::post("https://example.com").encoded(&msg, AppJson);
    assert!(req.validate().is_ok());
    assert!(
        req.headers
            .get(http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let back: Msg = AppJson.decode(req.body.unwrap()).unwrap();
    assert_eq!(back, msg);

    let frame = WsMessage::Binary(AppJson.encode(&msg).unwrap());
    let decoded: Msg = frame.decode(&AppJson).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn client_build_validates_headers_and_base_url() {
    use net::Client;
    let bad = Client::builder().default_header("bad name", "v").build();
    assert!(matches!(bad, Err(NetError::Invalid(_))));
    let bad = Client::builder().user_agent("a\nb").build();
    assert!(matches!(bad, Err(NetError::Invalid(_))));
    let bad = Client::builder().base_url("relative/path").build();
    assert!(matches!(bad, Err(NetError::Invalid(_))));
}

#[test]
fn invalid_request_header_fails_send_without_io() {
    use net::Client;
    let client = Client::new().expect("client");
    let req = Request::get("https://example.invalid/").header("bad name", "v");
    let res = rt::run(client.send(req));
    assert!(matches!(res, Err(NetError::Invalid(_))));
    let res = rt::run(client.send(Request::get("ftp://example.invalid/")));
    assert!(matches!(res, Err(NetError::Invalid(_))));
}

#[test]
fn empty_body_stream_ends() {
    use futures_util::StreamExt;
    let mut body = net::BodyStream::empty();
    assert!(rt::run(body.next()).is_none());
}

#[test]
fn sse_whatwg_line_endings() {
    let raw =
        Bytes::from_static(b"\xEF\xBB\xBFid: 1\rdata: a\r\ndata: b\n\nretry: 10\ndata: c\r\r");
    let events = parse_sse_bytes(raw).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data_str().unwrap(), "a\nb");
    assert_eq!(events[0].id(), Some("1"));
    assert_eq!(events[1].retry(), Some(10));
    assert_eq!(events[1].event_type(), "message");
}
