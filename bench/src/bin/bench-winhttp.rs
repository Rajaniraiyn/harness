//! Fully-OS baseline: raw synchronous `WinHTTP` (no runtime, one session and
//! connect handle; `conc` = 64 OS threads). Windows only.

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

    use bench::{CLOSE, CONC_CLIENTS, Probe, Sizes, SseParser, ns_since, percentiles, report};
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
        fn new(base: &str) -> Self {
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
            assert_eq!(status, 200, "status");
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
    }

    pub(super) fn main() {
        let t0 = Instant::now();
        let args = bench::Args::parse();
        let sizes = Sizes::from_env();
        let client = Client::new(&args.arg);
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
            other => bench::unsupported(other),
        }
    }
}
