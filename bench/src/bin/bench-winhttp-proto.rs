//! Raw synchronous `WinHTTP` with the HTTP version forced by flavor (`h1` / `h2` /
//! `h3`), for the `h3` group: one session, `ENABLE_HTTP_PROTOCOL` on it, and the
//! protocol actually used (`WINHTTP_OPTION_HTTP_PROTOCOL_USED`) reported as `proto`
//! (1 / 2 / 3, last request). `handshake` asks the server to end the connection
//! (`?close`: h1 `Connection: close`, h2 / h3 GOAWAY). Windows only.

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
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use bench::{Header, ns_since, report};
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
        fn new(h: *mut c_void, what: &str) -> Self {
            assert!(!h.is_null(), "{what}: {}", std::io::Error::last_os_error());
            Self(h)
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: owned, non-null handle, closed once.
            unsafe { wh::WinHttpCloseHandle(self.0) };
        }
    }

    fn ok(r: i32, what: &str) {
        assert!(r != 0, "{what}: {}", std::io::Error::last_os_error());
    }

    fn set_u32(h: *mut c_void, option: u32, v: u32, what: &str) {
        // SAFETY: live handle; `v` is a valid u32 for 4 bytes.
        ok(
            unsafe { wh::WinHttpSetOption(h, option, (&raw const v).cast(), 4) },
            what,
        );
    }

    struct Client {
        connect: Handle,
        _session: Handle,
        proto: AtomicU32,
    }

    impl Client {
        fn new(base: &str, flavor: &str) -> Self {
            let authority = base.split_once("://").expect("base url").1;
            let (host, port) = authority.rsplit_once(':').expect("host:port");
            // SAFETY: valid NUL-terminated agent string; null proxy strings with NO_PROXY.
            let session = Handle::new(
                unsafe {
                    wh::WinHttpOpen(
                        wide("bench-winhttp-proto").as_ptr(),
                        wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
                        null(),
                        null(),
                        0,
                    )
                },
                "WinHttpOpen",
            );
            let flags = match flavor {
                "h2" => wh::WINHTTP_PROTOCOL_FLAG_HTTP2,
                "h3" => wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3,
                _ => 0,
            };
            if flags != 0 {
                set_u32(
                    session.0,
                    wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
                    flags,
                    "ENABLE_HTTP_PROTOCOL",
                );
            }
            // SAFETY: live session; valid NUL-terminated host.
            let connect = Handle::new(
                unsafe {
                    wh::WinHttpConnect(
                        session.0,
                        wide(host).as_ptr(),
                        port.parse().expect("port"),
                        0,
                    )
                },
                "WinHttpConnect",
            );
            Self {
                connect,
                _session: session,
                proto: AtomicU32::new(0),
            }
        }
    }

    impl bench::blocking::Client for Client {
        fn get(&self, url: &str, header: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
            let t = Instant::now();
            let path = url
                .split_once("://")
                .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
                .unwrap_or("/");
            let path = if header.is_some() {
                format!("{path}?close")
            } else {
                path.to_owned()
            };
            // SAFETY: live connect handle; NUL-terminated verb and path; null = defaults.
            let req = Handle::new(
                unsafe {
                    wh::WinHttpOpenRequest(
                        self.connect.0,
                        wide("GET").as_ptr(),
                        wide(&path).as_ptr(),
                        null(),
                        null(),
                        null(),
                        wh::WINHTTP_FLAG_SECURE,
                    )
                },
                "WinHttpOpenRequest",
            );
            let ignore: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
                | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
            set_u32(
                req.0,
                wh::WINHTTP_OPTION_SECURITY_FLAGS,
                ignore,
                "SECURITY_FLAGS",
            );
            // SAFETY: live request; no headers, no body.
            ok(
                unsafe { wh::WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) },
                "WinHttpSendRequest",
            );
            // SAFETY: live request whose send completed (synchronous session).
            ok(
                unsafe { wh::WinHttpReceiveResponse(req.0, null_mut()) },
                "WinHttpReceiveResponse",
            );
            let (mut status, mut size) = (0u32, 4u32);
            // SAFETY: live request; `status` is a 4-byte out buffer of `size`.
            ok(
                unsafe {
                    wh::WinHttpQueryHeaders(
                        req.0,
                        wh::WINHTTP_QUERY_STATUS_CODE | wh::WINHTTP_QUERY_FLAG_NUMBER,
                        null(),
                        (&raw mut status).cast(),
                        &raw mut size,
                        null_mut(),
                    )
                },
                "status",
            );
            assert_eq!(status, 200, "status");
            let (mut used, mut len) = (0u32, 4u32);
            // SAFETY: live request; `used` is a 4-byte out buffer of `len`.
            let r = unsafe {
                wh::WinHttpQueryOption(
                    req.0,
                    wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED,
                    (&raw mut used).cast(),
                    &raw mut len,
                )
            };
            let proto = match used {
                _ if r == 0 => 0,
                u if u & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 => 3,
                u if u & wh::WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 => 2,
                _ => 1,
            };
            self.proto.store(proto, Ordering::Relaxed);
            let ttfb = ns_since(t);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let mut read = 0;
                // SAFETY: live request; `buf` is writable for `buf.len()` bytes.
                ok(
                    unsafe {
                        wh::WinHttpReadData(
                            req.0,
                            buf.as_mut_ptr().cast(),
                            buf.len() as u32,
                            &raw mut read,
                        )
                    },
                    "WinHttpReadData",
                );
                if read == 0 {
                    return ttfb;
                }
                sink(&buf[..read as usize]);
            }
        }
    }

    pub(super) fn main() {
        let t0 = Instant::now();
        let mut args = bench::Args::parse();
        args.scenario = bench_scenario(&args.scenario);
        let client = Client::new(&args.arg, &args.flavor);
        bench::blocking::run(t0, &args, &client);
        if args.scenario != "noop" {
            report("proto", f64::from(client.proto.load(Ordering::Relaxed)));
        }
    }

    /// `loss_big` / `rebind_big` run `big` against the relay front the driver passed.
    fn bench_scenario(s: &str) -> String {
        s.trim_start_matches("loss_")
            .trim_start_matches("rebind_")
            .to_owned()
    }
}
