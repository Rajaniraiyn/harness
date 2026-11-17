//! Cross-cutting fixture matrix — no network.
//!
//! Shows consumer-owned [`Format`] (`serde_json` lives only in *this* test crate,
//! not in `net`).

use bytes::Bytes;
use net::{
    ClientOptions, Format, FrameDecoder, HttpVersionPref, IntoBody, NetError, ProxyOptions,
    Redirects, Request, RequestOptions, SseDecoder, Text, WsMessage, parse_sse_bytes,
};
use serde::{Deserialize, Serialize};

/// Example consumer format — would live in the app, not in `net`.
struct AppJson;

impl Format for AppJson {
    fn content_type(&self) -> Option<&'static str> {
        Some("application/json")
    }

    fn to_bytes<T: Serialize + ?Sized>(&self, value: &T) -> Result<Bytes, NetError> {
        serde_json::to_vec(value)
            .map(Bytes::from)
            .map_err(|e| NetError::Protocol(e.to_string()))
    }

    fn from_slice<'de, T: Deserialize<'de>>(&self, slice: &'de [u8]) -> Result<T, NetError> {
        serde_json::from_slice(slice).map_err(|e| NetError::Protocol(e.to_string()))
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
    assert_eq!(opts.body_high_water, 256 * 1024);
}

#[test]
fn request_options_builder_portable() {
    let opts = RequestOptions::new()
        .redirects(Redirects::NONE)
        .skip_cookies(true)
        .timeout(std::time::Duration::from_secs(1));
    assert_eq!(opts.redirects, Some(Redirects::NONE));
    assert!(opts.skip_cookies);
    assert_eq!(opts.timeouts.total, Some(std::time::Duration::from_secs(1)));
}

#[test]
fn sse_fixture_matrix() {
    let raw = Bytes::from_static(b"event: x\ndata: one\ndata: two\n\n:comment\n\ndata: z\n\n");
    let events = parse_sse_bytes(&raw).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event.as_deref(), Some("x"));
    assert_eq!(events[0].data_str().unwrap(), "one\ntwo");
    assert_eq!(events[1].data_str().unwrap(), "z");

    let mut dec = SseDecoder::default();
    let frames = dec.push(raw).unwrap();
    assert_eq!(frames.len(), 2);
}

#[test]
fn text_and_ws_codec_fixture() {
    let t = Text::from_static("hi");
    let msg = WsMessage::text(t);
    match &msg {
        WsMessage::Text(b) => assert_eq!(b.as_ref(), b"hi"),
        _ => panic!("expected text"),
    }
    let round = msg.as_text().unwrap();
    assert_eq!(round.as_str(), "hi");

    let bin = WsMessage::binary(Bytes::from_static(b"\x00\x01"));
    assert!(matches!(bin, WsMessage::Binary(_)));
}

#[test]
fn request_text_and_into_body() {
    let req = Request::post("https://example.com/x").text("body");
    assert_eq!(
        req.headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(req.body.as_deref(), Some(b"body".as_slice()));

    let (bytes, ct) = Text::from_static("z").into_body().unwrap();
    assert_eq!(bytes.as_ref(), b"z");
    assert!(ct.is_some());
}

#[test]
fn consumer_format_plugs_into_request_and_ws() {
    let msg = Msg {
        id: 9,
        body: "ok".into(),
    };
    let req = Request::post("https://example.com")
        .serialized(&msg, AppJson)
        .unwrap();
    assert!(
        req.headers
            .get(http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let back: Msg = AppJson.from_bytes(req.body.unwrap()).unwrap();
    assert_eq!(back, msg);

    let frame = WsMessage::encode_text(&msg, &AppJson).unwrap();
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
    let events = parse_sse_bytes(&raw).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data_str().unwrap(), "a\nb");
    assert_eq!(events[0].id.as_deref(), Some("1"));
    assert_eq!(events[1].retry, Some(10));
    assert_eq!(events[1].event_type(), "message");
}
