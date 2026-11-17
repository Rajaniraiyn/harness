//! WinHTTP backend: one lazily opened async session per client; every
//! request and WebSocket is driven by WinHTTP's own callbacks (no threads).
//!
//! - [`transfer`] — request / response / streamed body with backpressure + cancel.
//! - [`ws`] — async WebSocket on the same session (proxy, UA, TLS policy).
//! - [`ffi`] — handles, close gate, option setters, header marshalling, errors.
#![allow(clippy::multiple_unsafe_ops_per_block)]

mod ffi;
mod transfer;
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Networking::WinHttp::*;

use self::ffi::{Handle, Hinternet};
use crate::buffer::BufferPool;
use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, ProxyOptions, WinAutologon};
use crate::reactor::StreamLimits;
use crate::request::Request;
use crate::response::Response;
use crate::ws::WsConnection;

pub use self::ws::PlatformWebSocket;

/// The WinHTTP session handle. Each transfer holds an `Arc`, so the session
/// outlives every request even if the client is dropped mid-transfer.
pub(super) struct Session(Handle);

impl Session {
    #[inline]
    fn raw(&self) -> Hinternet {
        self.0.raw()
    }
}

pub struct PlatformClient {
    /// `WinHttpOpen` deferred until the first `send` / `connect_ws`.
    session: OnceLock<Result<Arc<Session>, NetError>>,
    limits: StreamLimits,
    options: ClientOptions,
    /// Read slabs, allocated on demand (nothing preallocated per client).
    pool: BufferPool,
}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        Ok(Self {
            session: OnceLock::new(),
            limits: StreamLimits::from(options),
            options: options.clone(),
            pool: BufferPool::default(),
        })
    }

    fn session(&self) -> Result<&Arc<Session>, NetError> {
        self.session
            .get_or_init(|| open_session(&self.options).map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let (meta_rx, body) = transfer::start(self.session()?, &req, &self.options, self.limits, &self.pool)?;
        // Dropping this future drops `body`, which cancels the transfer.
        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body,
        })
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let socket = ws::connect(self.session()?, &req, &self.options).await?;
        Ok(WsConnection::new(socket))
    }
}

/// WinHTTP named-proxy list: `http=…;https=…` when both are given.
fn proxy_list(http: Option<&str>, https: Option<&str>) -> Option<String> {
    match (http, https) {
        (Some(h), Some(s)) if h != s => Some(format!("http={h};https={s}")),
        (Some(p), _) | (None, Some(p)) => Some(p.to_owned()),
        (None, None) => None,
    }
}

/// QUIC handshake budget when HTTP/3 is explicitly requested.
const H3_HANDSHAKE_TIMEOUT_MS: u32 = 2_000;

fn open_session(options: &ClientOptions) -> Result<Session, NetError> {
    let agent = ffi::wide(options.user_agent.as_deref().unwrap_or(crate::DEFAULT_USER_AGENT));
    let (access, proxy, bypass) = match &options.proxy {
        ProxyOptions::System => (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None),
        ProxyOptions::None => (WINHTTP_ACCESS_TYPE_NO_PROXY, None, None),
        ProxyOptions::Custom { http, https, bypass } => {
            let list = proxy_list(http.as_deref(), https.as_deref())
                .ok_or_else(|| NetError::Invalid("custom proxy requires http or https".into()))?;
            (
                WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                Some(ffi::wide(&list)),
                bypass.as_deref().map(ffi::wide),
            )
        }
    };
    let ptr_of = |w: &Option<Vec<u16>>| w.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    // SAFETY: NUL-terminated strings that outlive the call.
    let session = Session(Handle::new(
        unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                access,
                ptr_of(&proxy),
                ptr_of(&bypass),
                WINHTTP_FLAG_ASYNC,
            )
        },
        "WinHttpOpen",
    )?);
    let h = session.raw();

    if options.platform.enable_http2 {
        let protocols = match options.http_version {
            HttpVersionPref::Http1 => 0,
            // Not H3 for Auto: with the H3 flag WinHTTP tries QUIC first even
            // for hosts that never advertised it, and only falls back to TCP
            // after the QUIC handshake times out (measured ~50 s against a
            // UDP-dropping host on build 26340).
            HttpVersionPref::Http2 | HttpVersionPref::Auto => WINHTTP_PROTOCOL_FLAG_HTTP2,
            HttpVersionPref::Http3 => WINHTTP_PROTOCOL_FLAG_HTTP2 | WINHTTP_PROTOCOL_FLAG_HTTP3,
        };
        if protocols & WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
            // Bound the QUIC attempt so non-H3 hosts fall back to TCP quickly.
            ffi::tune(h, WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT, H3_HANDSHAKE_TIMEOUT_MS);
        }
        // Builds before HTTP/3 support reject the whole mask: retry with HTTP/2.
        if protocols != 0
            && ffi::set_option(h, WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, &protocols).is_err()
            && protocols != WINHTTP_PROTOCOL_FLAG_HTTP2
        {
            ffi::tune(h, WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, WINHTTP_PROTOCOL_FLAG_HTTP2);
        }
    }

    // Parity with curl (`ACCEPT_ENCODING ""`) / NSURLSession: transparent gzip + deflate.
    if options.platform.automatic_decompression {
        ffi::tune(
            h,
            WINHTTP_OPTION_DECOMPRESSION,
            WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE,
        );
    }

    let autologon = match options.platform.autologon_policy {
        WinAutologon::SecurityLevelMedium => WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
        WinAutologon::Never => WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        WinAutologon::Always => WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
    };
    ffi::tune(h, WINHTTP_OPTION_AUTOLOGON_POLICY, autologon);

    // Latency knobs; each is ignored (ERROR_WINHTTP_INVALID_OPTION) on builds
    // that predate it. BOOL-typed options take a 4-byte TRUE.
    ffi::tune(h, WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1u32);
    ffi::tune(h, WINHTTP_OPTION_TCP_FAST_OPEN, 1u32);
    ffi::tune(h, WINHTTP_OPTION_TLS_FALSE_START, 1u32);
    // Our callbacks only lock briefly and wake wakers: let WinHTTP run them
    // inline on its I/O threads instead of handing off to another thread.
    ffi::tune(h, WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1u32);

    Ok(session)
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PlatformClient>();
    assert_send_sync::<PlatformWebSocket>();
};

/// Live [`transfer::Transfer`] / WebSocket contexts — proves leases are reclaimed.
#[cfg(test)]
static LIVE_TRANSFERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static LIVE_WS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_list_forms() {
        assert_eq!(proxy_list(None, None), None);
        assert_eq!(proxy_list(Some("p:1"), None).as_deref(), Some("p:1"));
        assert_eq!(proxy_list(None, Some("s:2")).as_deref(), Some("s:2"));
        assert_eq!(proxy_list(Some("p:1"), Some("p:1")).as_deref(), Some("p:1"));
        assert_eq!(
            proxy_list(Some("p:1"), Some("s:2")).as_deref(),
            Some("http=p:1;https=s:2")
        );
    }

    #[test]
    fn crack_url_rejects_bad_input() {
        assert!(matches!(ffi::crack_url("ftp://x/"), Err(NetError::Invalid(_))));
        assert!(matches!(ffi::crack_url("not a url"), Err(NetError::Invalid(_))));
        let t = ffi::crack_url("https://example.com:8443/a?b=c").unwrap();
        assert!(t.secure);
        assert_eq!(t.port, 8443);
        assert_eq!(String::from_utf16_lossy(&t.path[..t.path.len() - 1]), "/a?b=c");
        let t = ffi::crack_url("http://example.com").unwrap();
        assert_eq!(String::from_utf16_lossy(&t.path[..t.path.len() - 1]), "/");
    }

    #[test]
    fn error_mapping() {
        assert_eq!(ffi::map_error("x", ERROR_WINHTTP_TIMEOUT), NetError::Timeout);
        assert_eq!(ffi::map_error("x", ERROR_WINHTTP_OPERATION_CANCELLED), NetError::Cancelled);
        assert!(matches!(ffi::map_error("x", ERROR_WINHTTP_NAME_NOT_RESOLVED), NetError::Dns(_)));
        assert!(matches!(ffi::map_error("x", ERROR_WINHTTP_SECURE_FAILURE), NetError::Tls(_)));
        match ffi::map_error("x", ERROR_WINHTTP_CONNECTION_ERROR) {
            NetError::Io(e) => assert_eq!(e.raw_os_error(), Some(ERROR_WINHTTP_CONNECTION_ERROR as i32)),
            other => panic!("{other:?}"),
        }
        match ffi::secure_failure(WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA) {
            NetError::Tls(m) => assert!(m.contains("untrusted")),
            other => panic!("{other:?}"),
        }
    }

    /// Real-network checks (`cargo test -p net -- --ignored live`). They share
    /// the live counters, so they run one at a time.
    mod live {
        use std::future::{Future, poll_fn};
        use std::pin::{Pin, pin};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll, Wake, Waker};
        use std::time::{Duration, Instant};

        use bytes::Bytes;
        use futures_core::Stream;

        use super::super::{LIVE_TRANSFERS, LIVE_WS};
        use crate::{Client, NetError, Request, WsMessage};

        static SERIAL: Mutex<()> = Mutex::new(());

        /// Minimal executor (no dependency on `rt`): park until woken. A lost
        /// wakeup in the backend shows up as a hang, not as a hidden retry.
        fn block_on<F: Future>(f: F) -> F::Output {
            struct Unpark(std::thread::Thread);
            impl Wake for Unpark {
                fn wake(self: Arc<Self>) {
                    self.0.unpark();
                }
            }
            let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
            let mut cx = Context::from_waker(&waker);
            let mut f = pin!(f);
            loop {
                if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                    return v;
                }
                std::thread::park();
            }
        }

        async fn next(body: &mut crate::BodyStream) -> Option<Result<Bytes, NetError>> {
            poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)).await
        }

        fn wait_zero(counter: &AtomicUsize, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while counter.load(Ordering::SeqCst) != 0 {
                assert!(Instant::now() < deadline, "{what} still alive: {}", counter.load(Ordering::SeqCst));
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn client() -> Client {
            Client::builder()
                .request_timeout(Duration::from_secs(30))
                .build()
                .unwrap()
        }

        #[test]
        #[ignore = "network"]
        fn live_get_head_post() {
            let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let c = client();
            let t0 = Instant::now();
            block_on(async {
                let r = c.send(Request::get("https://example.com/")).await.unwrap();
                eprintln!("[{:?}] GET headers", t0.elapsed());
                assert!(r.status.is_success(), "{}", r.status);
                eprintln!("GET example.com: {} {:?} {:?}", r.status, r.version, r.headers);
                assert!(r.headers.contains_key("content-type"));
                let text = r.bytes().await.unwrap();
                assert!(String::from_utf8_lossy(&text).contains("Example Domain"));
                eprintln!("[{:?}] GET body", t0.elapsed());

                let r = c
                    .send(Request::new(crate::Method::HEAD, "https://example.com/"))
                    .await
                    .unwrap();
                assert!(r.status.is_success());
                assert!(r.bytes().await.unwrap().is_empty());
                eprintln!("[{:?}] HEAD", t0.elapsed());

                let r = c
                    .send(
                        Request::post("https://httpbin.org/post")
                            .header("content-type", "application/json")
                            .body(r#"{"hello":"winhttp"}"#),
                    )
                    .await;
                match r {
                    Ok(r) => {
                        let status = r.status;
                        let body = String::from_utf8_lossy(&r.bytes().await.unwrap()).into_owned();
                        eprintln!("[{:?}] POST httpbin: {status}", t0.elapsed());
                        assert!(status.is_success());
                        assert!(body.contains("winhttp"), "{body}");
                    }
                    Err(e) => eprintln!("POST httpbin.org unreachable: {e}"),
                }

                // Non-ASCII (UTF-8) request header bytes are sent, not dropped.
                let mut req = Request::get("https://httpbin.org/headers");
                req.headers.insert(
                    "x-net-test",
                    crate::HeaderValue::from_bytes("caf\u{e9}".as_bytes()).unwrap(),
                );
                if let Ok(r) = c.send(req).await {
                    let body = String::from_utf8_lossy(&r.bytes().await.unwrap()).into_owned();
                    eprintln!("httpbin /headers: {}", body.replace('\n', " "));
                    assert!(body.contains("X-Net-Test"), "{body}");
                }
            });
            wait_zero(&LIVE_TRANSFERS, "transfers");
        }

        #[test]
        #[ignore = "network"]
        fn live_timeout_maps_to_timeout() {
            let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let c = client();
            let req = Request::get("https://httpbin.org/delay/10")
                .options(crate::RequestOptions::new().timeout(Duration::from_secs(2)));
            let start = Instant::now();
            let r = block_on(c.send(req));
            eprintln!("delay/10 with 2s timeout: {:?} after {:?}", r.as_ref().map(|r| r.status), start.elapsed());
            assert!(matches!(r, Err(NetError::Timeout)), "{r:?}");
            assert!(start.elapsed() < Duration::from_secs(8));
            wait_zero(&LIVE_TRANSFERS, "transfers");
        }

        const BIG: &str = "https://speed.cloudflare.com/__down?bytes=10000000";

        #[test]
        #[ignore = "network"]
        fn live_streaming_cancel_frees_transfer() {
            let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let c = client();
            block_on(async {
                // 1. Drop mid-body.
                let r = c.send(Request::get(BIG)).await.unwrap();
                let mut body = r.into_body();
                let mut got = 0usize;
                while got < 1_000_000 {
                    got += next(&mut body).await.unwrap().unwrap().len();
                }
                let t = Instant::now();
                drop(body);
                eprintln!("dropped after {got} bytes");
                wait_zero(&LIVE_TRANSFERS, "transfer after body drop");
                eprintln!("transfer freed {:?} after drop", t.elapsed());

                // 2. Drop a response that was never read (backend paused at high water).
                let r = c.send(Request::get(BIG)).await.unwrap();
                std::thread::sleep(Duration::from_millis(500));
                drop(r);
                wait_zero(&LIVE_TRANSFERS, "transfer after paused response drop");

                // 3. Drop the send future before headers arrive.
                {
                    let mut fut = pin!(c.send(Request::get(BIG)));
                    let _ = poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
                }
                wait_zero(&LIVE_TRANSFERS, "transfer after send-future drop");
            });
        }

        #[test]
        #[ignore = "network"]
        fn live_backpressure_full_download() {
            let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let c = Client::builder()
                .body_high_water(64 * 1024)
                .body_low_water(16 * 1024)
                .build()
                .unwrap();
            let start = Instant::now();
            let total = block_on(async {
                let r = c.send(Request::get(BIG)).await.unwrap();
                eprintln!("10MB: {} {:?}", r.status, r.version);
                let mut body = r.into_body();
                let (mut total, mut chunks) = (0usize, 0usize);
                while let Some(chunk) = next(&mut body).await {
                    total += chunk.unwrap().len();
                    chunks += 1;
                    if chunks % 64 == 0 {
                        // Slow consumer: forces pause / resume cycles.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                total
            });
            eprintln!("10MB with 64K high-water: {total} bytes in {:?}", start.elapsed());
            assert_eq!(total, 10_000_000);
            wait_zero(&LIVE_TRANSFERS, "transfers");
        }

        #[test]
        #[ignore = "network"]
        fn live_websocket_echo() {
            let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let c = client();
            block_on(async {
                let ws = c.connect_ws(Request::get("wss://echo.websocket.org/")).await.unwrap();
                // Client speaks first: must not wait for any inbound message.
                ws.send(WsMessage::text("hello-1")).await.unwrap();

                // A receive in flight must not block a concurrent send.
                let echoed = |want: &'static str| {
                    let ws = &ws;
                    async move {
                        loop {
                            match ws.recv().await.unwrap() {
                                WsMessage::Text(t) if t == want.as_bytes() => return,
                                other => eprintln!("ws skip: {other:?}"),
                            }
                        }
                    }
                };
                {
                    let mut recv = pin!(echoed("hello-2"));
                    assert!(poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx).is_pending())).await);
                    ws.send(WsMessage::text("hello-2")).await.unwrap();
                    recv.await;
                }

                // 100 KiB binary → arrives in several receive fragments.
                let big = Bytes::from((0..100 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>());
                ws.send(WsMessage::Binary(big.clone())).await.unwrap();
                loop {
                    match ws.recv().await.unwrap() {
                        WsMessage::Binary(b) => {
                            assert_eq!(b, big);
                            break;
                        }
                        other => eprintln!("ws skip: {other:?}"),
                    }
                }

                ws.close(1000, "bye").await.unwrap();
                let after = ws.recv().await;
                eprintln!("recv after close: {after:?}");
                drop(ws);
                wait_zero(&LIVE_WS, "websocket after close");

                // Drop with a receive pending and no close handshake.
                let ws = c.connect_ws(Request::get("wss://echo.websocket.org/")).await.unwrap();
                {
                    let mut r = pin!(ws.recv());
                    let _ = poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx))).await;
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx))).await;
                }
                drop(ws);
                wait_zero(&LIVE_WS, "websocket after drop with pending recv");
            });
            wait_zero(&LIVE_TRANSFERS, "transfers");
        }
    }
}
