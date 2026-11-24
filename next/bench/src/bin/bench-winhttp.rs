//! Fully-OS baseline: raw synchronous `WinHTTP` (no runtime, one session and
//! connect handle; `conc` = 64 OS threads; `ws` = the `WinHttpWebSocket*` API
//! with one reused receive buffer, the floor for any `WinHTTP` WebSocket).
//! Windows only.

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    bench::unsupported("winhttp (Windows only)");
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::time::Instant;

    use bench::{
        CLOSE, CONC_CLIENTS, Probe, Sizes, SseParser, WS_MSG, ns_since, percentiles, report,
    };
    use windows_sys::Win32::Networking::WinHttp as wh;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Owned `HINTERNET`.
    struct Handle(*mut c_void);

    // SAFETY: WinHTTP handles may be used and closed from any thread.
    unsafe impl Send for Handle {}
    // SAFETY: as above; concurrent requests on one connect handle are supported.
    unsafe impl Sync for Handle {}

    impl Handle {
        fn new(h: *mut c_void) -> Self {
            assert!(!h.is_null(), "winhttp: {}", std::io::Error::last_os_error());
            Self(h)
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: owned, non-null handle, closed once.
            unsafe { wh::WinHttpCloseHandle(self.0) };
        }
    }

    fn ok(r: i32) {
        assert!(r != 0, "winhttp: {}", std::io::Error::last_os_error());
    }

    struct Client {
        connect: Handle,
        secure: bool,
        /// Keeps the session alive for `connect`; dropped after it.
        _session: Handle,
    }

    impl Client {
        /// Session + connect handle for `http(s)://host:port`.
        fn new(base: &str, flavor: &str) -> Self {
            let (scheme, authority) = base.split_once("://").expect("base url");
            let (host, port) = authority.rsplit_once(':').expect("host:port");
            // SAFETY: valid NUL-terminated agent string; null proxy strings with NO_PROXY.
            let session = Handle::new(unsafe {
                wh::WinHttpOpen(
                    wide("bench-winhttp").as_ptr(),
                    wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
                    null(),
                    null(),
                    0,
                )
            });
            if flavor == "retry" {
                let options = wh::WINHTTP_FAILED_CONNECTION_RETRIES {
                    dwMaxRetries: 3,
                    dwAllowedRetryConditions:
                        wh::WINHTTP_CONNECTION_RETRY_CONDITION_STALE_CONNECTION,
                };
                // SAFETY: live session and the documented options structure.
                let ok = unsafe {
                    wh::WinHttpSetOption(
                        session.0,
                        wh::WINHTTP_OPTION_FAILED_CONNECTION_RETRIES,
                        (&raw const options).cast(),
                        std::mem::size_of_val(&options) as u32,
                    )
                };
                if ok == 0 {
                    bench::unsupported("WinHTTP failed-connection retries");
                }
            }
            // SAFETY: live session; valid NUL-terminated host.
            let connect = Handle::new(unsafe {
                wh::WinHttpConnect(
                    session.0,
                    wide(host).as_ptr(),
                    port.parse().expect("port"),
                    0,
                )
            });
            Self {
                connect,
                secure: scheme == "https",
                _session: session,
            }
        }

        /// GET `path` plus extra `headers` (both NUL-terminated UTF-16), feed
        /// the body to `sink`; returns (time to headers ns, body bytes).
        fn get(
            &self,
            path: &[u16],
            headers: &[u16],
            buf: &mut [u8],
            mut sink: impl FnMut(&[u8]),
        ) -> (u64, usize) {
            let t = Instant::now();
            let req = self.open(path);
            // SAFETY: live request; `headers` holds `len - 1` UTF-16 units plus NUL; no body.
            ok(unsafe {
                wh::WinHttpSendRequest(
                    req.0,
                    headers.as_ptr(),
                    headers.len() as u32 - 1,
                    null(),
                    0,
                    0,
                    0,
                )
            });
            assert_eq!(receive(&req), 200, "status");
            let ttfb = ns_since(t);
            let mut n = 0;
            loop {
                let mut read = 0;
                // SAFETY: live request; `buf` is writable for `buf.len()` bytes.
                ok(unsafe {
                    wh::WinHttpReadData(
                        req.0,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &raw mut read,
                    )
                });
                if read == 0 {
                    return (ttfb, n);
                }
                sink(&buf[..read as usize]);
                n += read as usize;
            }
        }

        fn stale_get(&self, path: &[u16]) -> bool {
            let req = self.open(path);
            // SAFETY: live request, no optional headers or body.
            let sent = unsafe { wh::WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) };
            if sent == 0 {
                return false;
            }
            // SAFETY: live request and the reserved pointer is null.
            let received = unsafe { wh::WinHttpReceiveResponse(req.0, null_mut()) };
            if received == 0 {
                return false;
            }
            let mut body = [0; 64];
            let mut len = 0;
            // SAFETY: the buffer is writable up to its length, and len is an output pointer.
            let read = unsafe {
                wh::WinHttpReadData(
                    req.0,
                    body.as_mut_ptr().cast(),
                    body.len() as u32,
                    &raw mut len,
                )
            };
            read != 0 && body.get(..len as usize) == Some(bench::SMALL_BODY)
        }

        /// `GET path` request (verification skipped for the self-signed cert).
        fn open(&self, path: &[u16]) -> Handle {
            let flags = if self.secure {
                wh::WINHTTP_FLAG_SECURE
            } else {
                0
            };
            // SAFETY: live connect handle; NUL-terminated verb and path; null = defaults.
            let req = Handle::new(unsafe {
                wh::WinHttpOpenRequest(
                    self.connect.0,
                    wide("GET").as_ptr(),
                    path.as_ptr(),
                    null(),
                    null(),
                    null(),
                    flags,
                )
            });
            if self.secure {
                // Self-signed loopback cert: skip verification like every other system.
                let ignore: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
                    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
                // SAFETY: live request; `ignore` is a valid u32 for 4 bytes.
                ok(unsafe {
                    wh::WinHttpSetOption(
                        req.0,
                        wh::WINHTTP_OPTION_SECURITY_FLAGS,
                        (&raw const ignore).cast(),
                        4,
                    )
                });
            }
            req
        }

        /// `n` echo round trips of [`WS_MSG`] over `WinHttpWebSocketSend` /
        /// `Receive` into one stack buffer; the upgrade request is closed right
        /// after `WinHttpWebSocketCompleteUpgrade`.
        fn ws(&self, n: usize) {
            let req = self.open(&wide("/ws"));
            // SAFETY: live request; this option takes no buffer.
            ok(unsafe {
                wh::WinHttpSetOption(req.0, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, null(), 0)
            });
            // SAFETY: live request; no headers, no body.
            ok(unsafe { wh::WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) });
            assert_eq!(receive(&req), 101, "upgrade status");
            // SAFETY: live request that received a 101.
            let ws = Handle::new(unsafe { wh::WinHttpWebSocketCompleteUpgrade(req.0, 0) });
            drop(req);
            let mut buf = [0u8; 64];
            let mut lat = Vec::with_capacity(n);
            let p = Probe::start();
            for _ in 0..n {
                let t = Instant::now();
                // SAFETY: live socket; WinHTTP only reads `WS_MSG` (the API takes `PVOID`).
                let rc = unsafe {
                    wh::WinHttpWebSocketSend(
                        ws.0,
                        wh::WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE,
                        WS_MSG.as_ptr().cast_mut().cast(),
                        WS_MSG.len() as u32,
                    )
                };
                assert_eq!(rc, 0, "WinHttpWebSocketSend");
                let (mut read, mut ty) = (0u32, 0);
                // SAFETY: live socket; `buf` is writable for its length.
                let rc = unsafe {
                    wh::WinHttpWebSocketReceive(
                        ws.0,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &raw mut read,
                        &raw mut ty,
                    )
                };
                assert_eq!(rc, 0, "WinHttpWebSocketReceive");
                assert_eq!(ty, wh::WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE);
                assert_eq!(&buf[..read as usize], WS_MSG, "echo");
                lat.push(ns_since(t) / 1000);
            }
            p.finish(n);
            percentiles("rtt_us", &mut lat);
        }
    }

    /// Receive the response head of `req` (synchronous session); returns the status.
    fn receive(req: &Handle) -> u32 {
        // SAFETY: live request whose send completed (synchronous session).
        ok(unsafe { wh::WinHttpReceiveResponse(req.0, null_mut()) });
        let (mut status, mut size) = (0u32, 4u32);
        // SAFETY: live request; `status` is a 4-byte out buffer of `size`.
        ok(unsafe {
            wh::WinHttpQueryHeaders(
                req.0,
                wh::WINHTTP_QUERY_STATUS_CODE | wh::WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &raw mut size,
                null_mut(),
            )
        });
        status
    }

    pub(super) fn main() {
        let t0 = Instant::now();
        let args = bench::Args::parse();
        let sizes = Sizes::from_args();
        let client = Client::new(&args.arg, &args.flavor);
        let (small, big, sse) = (wide("/small"), wide("/big"), wide("/sse"));
        let mut buf = vec![0; 64 * 1024];
        match args.scenario.as_str() {
            "noop" => {}
            "cold" => bench::report_cold(t0, client.get(&small, &[0], &mut buf, |_| {}).1),
            "seq" | "handshake" => {
                let close = args.scenario == "handshake";
                let n = if close { sizes.handshake } else { sizes.seq };
                let headers = if close {
                    wide(&format!("{}: {}", CLOSE.0, CLOSE.1))
                } else {
                    vec![0]
                };
                client.get(&small, &headers, &mut buf, |_| {});
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    client.get(&small, &headers, &mut buf, |_| {});
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(n);
                percentiles("lat_us", &mut lat);
            }
            "conc" => {
                let per = sizes.conc / CONC_CLIENTS;
                let p = Probe::start();
                std::thread::scope(|s| {
                    for _ in 0..CONC_CLIENTS {
                        s.spawn(|| {
                            let mut buf = [0; 4096];
                            for _ in 0..per {
                                client.get(&small, &[0], &mut buf, |_| {});
                            }
                        });
                    }
                });
                p.finish(per * CONC_CLIENTS);
                bench::settled_memory();
            }
            "big" => {
                let p = Probe::start();
                let mut bytes = 0;
                for _ in 0..sizes.big {
                    bytes += client.get(&big, &[0], &mut buf, |_| {}).1;
                }
                assert_eq!(bytes, sizes.big * bench::BIG_LEN, "short body");
                report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(sizes.big);
            }
            "sse" => {
                client.get(&small, &[0], &mut buf, |_| {}); // warm-up: cold has its own row
                let p = Probe::start();
                let mut parser = SseParser::default();
                client.get(&sse, &[0], &mut buf, |c| parser.feed(c));
                assert_eq!(parser.events, bench::SSE_EVENTS, "event count");
                p.finish(parser.events);
            }
            "stale_resend" => {
                let stale = wide("/stale");
                let mut ok = 0;
                let n = sizes.handshake;
                let p = Probe::start();
                for _ in 0..n {
                    client.get(&stale, &[0], &mut buf, |_| {});
                    ok += usize::from(client.stale_get(&small));
                }
                p.finish(n);
                report("resend_ok", ok as f64 / n as f64);
            }
            "ws" => client.ws(sizes.ws),
            other => bench::unsupported(other),
        }
    }
}
