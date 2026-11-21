//! WinHTTP connection-behaviour probe (Windows): how many connections a request
//! pattern opens under which options. `bench-whprobe <base> <seq|conc> <n> <threads>
//! <opts>`, `opts` a comma list: `h2`, `h3` (per-request `ENABLE_HTTP_PROTOCOL`),
//! `sessh3` (on the session instead), `required`, `conns=K`, `queue`, `first`,
//! `keepalive=MS`, `rtt=MS`, `bg=K`, `warm` (one request before the burst),
//! `perreq` (a connect handle per request instead of one shared), `up=BYTES` (POST
//! that many bytes to `/upload`), `chunk=BYTES` (write it with `WinHttpWriteData`
//! pieces instead of in `WinHttpSendRequest`). Synchronous
//! session, `threads` OS threads for `conc`.
//! Prints the protocols seen, requests flagged `FIRST_REQUEST` (opened their
//! connection), distinct local endpoints, and wall time.

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    bench::unsupported("winhttp (Windows only)");
}

#[cfg(windows)]
#[expect(clippy::print_stdout, reason = "probe output")]
#[expect(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::struct_excessive_bools,
    reason = "a throwaway-style probe: flat, one option per field"
)]
mod imp {
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use windows_sys::Win32::Networking::WinHttp as wh;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn set_u32(h: *mut c_void, option: u32, v: u32) -> bool {
        // SAFETY: live handle; `v` is a valid u32 for 4 bytes.
        unsafe { wh::WinHttpSetOption(h, option, (&raw const v).cast(), 4) != 0 }
    }

    struct H(*mut c_void);
    // SAFETY: WinHTTP handles are usable from any thread.
    unsafe impl Send for H {}
    // SAFETY: as above.
    unsafe impl Sync for H {}

    #[derive(Default)]
    struct Seen {
        proto: [AtomicU32; 4],
        first: AtomicU32,
        locals: Mutex<BTreeSet<[u8; 8]>>,
        fail: AtomicU32,
        /// The last request's `WINHTTP_OPTION_QUIC_STATS` (msquic's `QUIC_STATISTICS`).
        quic: Mutex<Option<[u8; 256]>>,
        /// `HTTP_PROTOCOL_USED` right after `WinHttpSendRequest` (result, value).
        early: Mutex<BTreeSet<(i32, u32)>>,
    }

    struct Opts {
        /// POST this many bytes to `/upload` instead of GET `/small`.
        up: usize,
        /// Write the upload with `WinHttpWriteData` in pieces of this size (0 = all in
        /// `WinHttpSendRequest`).
        chunk: usize,
        /// `?close`: the server ends the connection after the response.
        close: bool,
        h3: bool,
        h2: bool,
        perreq: bool,
        required: bool,
    }

    fn has(opts: &str, k: &str) -> bool {
        opts.split(',').any(|o| o == k)
    }
    fn val(opts: &str, k: &str) -> Option<u32> {
        opts.split(',')
            .find_map(|o| o.strip_prefix(k)?.strip_prefix('=')?.parse().ok())
    }

    fn one(session: &H, shared: &H, host: &[u16], port: u16, o: &Opts, seen: &Seen) {
        // SAFETY: live session; NUL-terminated host.
        let own = o
            .perreq
            .then(|| H(unsafe { wh::WinHttpConnect(session.0, host.as_ptr(), port, 0) }));
        let connect = own.as_ref().unwrap_or(shared);
        // SAFETY: live connect handle; NUL-terminated strings.
        let req = unsafe {
            wh::WinHttpOpenRequest(
                connect.0,
                wide(if o.up > 0 { "POST" } else { "GET" }).as_ptr(),
                wide(match (o.up > 0, o.close) {
                    (true, _) => "/upload",
                    (false, true) => "/small?close",
                    (false, false) => "/small",
                })
                .as_ptr(),
                null(),
                null(),
                null(),
                wh::WINHTTP_FLAG_SECURE,
            )
        };
        assert!(!req.is_null(), "open request");
        set_u32(
            req,
            wh::WINHTTP_OPTION_SECURITY_FLAGS,
            wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
                | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE,
        );
        let mut mask = 0;
        if o.h2 {
            mask |= wh::WINHTTP_PROTOCOL_FLAG_HTTP2;
        }
        if o.h3 {
            mask |= wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
        }
        if mask != 0 {
            assert!(set_u32(req, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, mask), "proto");
        }
        if o.required {
            set_u32(req, wh::WINHTTP_OPTION_HTTP_PROTOCOL_REQUIRED, 1);
        }
        let body = vec![b'x'; o.up];
        let total = o.up as u32;
        let first: &[u8] = if o.chunk == 0 { &body } else { &[] };
        // SAFETY: live request; `first` outlives the synchronous call.
        let ok = unsafe {
            wh::WinHttpSendRequest(req, null(), 0, first.as_ptr().cast(), first.len() as u32, total, 0)
        } != 0
            && {
                let (mut used, mut len) = (0u32, 4u32);
                // SAFETY: 4-byte out buffer.
                let r = unsafe {
                    wh::WinHttpQueryOption(
                        req,
                        wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED,
                        (&raw mut used).cast(),
                        &raw mut len,
                    )
                };
                seen.early.lock().expect("early").insert((r, used));
                true
            }
            && (o.chunk == 0
                || body.chunks(o.chunk).all(|c| {
                    let mut n = 0;
                    // SAFETY: live request; `c` outlives the synchronous call.
                    unsafe { wh::WinHttpWriteData(req, c.as_ptr().cast(), c.len() as u32, &raw mut n) != 0 }
                }))
            // SAFETY: live request whose send completed.
            && unsafe { wh::WinHttpReceiveResponse(req, null_mut()) } != 0;
        if ok {
            let (mut used, mut len) = (0u32, 4u32);
            // SAFETY: 4-byte out buffer.
            unsafe {
                wh::WinHttpQueryOption(
                    req,
                    wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED,
                    (&raw mut used).cast(),
                    &raw mut len,
                )
            };
            let p = if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
                3
            } else if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 {
                2
            } else {
                1
            };
            seen.proto[p].fetch_add(1, Ordering::Relaxed);
            let mut stats = wh::WINHTTP_REQUEST_STATS::default();
            let mut len = size_of_val(&stats) as u32;
            // SAFETY: out buffer of `len` bytes.
            if unsafe {
                wh::WinHttpQueryOption(
                    req,
                    wh::WINHTTP_OPTION_REQUEST_STATS,
                    (&raw mut stats).cast(),
                    &raw mut len,
                )
            } != 0
                && stats.ullFlags & u64::from(wh::WINHTTP_REQUEST_STAT_FLAG_FIRST_REQUEST) != 0
            {
                seen.first.fetch_add(1, Ordering::Relaxed);
            }
            // SAFETY: a plain C struct of integers; all-zero is valid.
            let mut info: wh::WINHTTP_CONNECTION_INFO = unsafe { std::mem::zeroed() };
            info.cbSize = size_of_val(&info) as u32;
            let mut len = info.cbSize;
            // SAFETY: out buffer of `len` bytes.
            if unsafe {
                wh::WinHttpQueryOption(
                    req,
                    wh::WINHTTP_OPTION_CONNECTION_INFO,
                    (&raw mut info).cast(),
                    &raw mut len,
                )
            } != 0
            {
                // SAFETY: SOCKADDR_STORAGE viewed as bytes (family, port, v4 address).
                let b: [u8; 8] = unsafe {
                    std::ptr::read_unaligned((&raw const info.LocalAddress).cast())
                };
                seen.locals.lock().expect("locals").insert(b);
            }
            let mut q = [0u8; 256];
            let mut len = 256u32;
            // SAFETY: out buffer of `len` bytes.
            if unsafe {
                wh::WinHttpQueryOption(
                    req,
                    wh::WINHTTP_OPTION_QUIC_STATS,
                    q.as_mut_ptr().cast(),
                    &raw mut len,
                )
            } != 0
            {
                *seen.quic.lock().expect("quic") = Some(q);
            }
            let mut buf = [0u8; 4096];
            loop {
                let mut read = 0;
                // SAFETY: writable buffer.
                let r = unsafe {
                    wh::WinHttpReadData(req, buf.as_mut_ptr().cast(), 4096, &raw mut read)
                };
                if r == 0 || read == 0 {
                    break;
                }
            }
        } else if seen.fail.fetch_add(1, Ordering::Relaxed) < 3 {
            eprintln!("request failed: {}", std::io::Error::last_os_error());
        }
        // SAFETY: owned request handle.
        unsafe { wh::WinHttpCloseHandle(req) };
        if let Some(c) = own {
            // SAFETY: owned connect handle.
            unsafe { wh::WinHttpCloseHandle(c.0) };
        }
    }

    pub(super) fn main() {
        let a: Vec<String> = std::env::args().collect();
        let base = &a[1];
        let mode = a[2].as_str();
        let n: usize = a[3].parse().expect("n");
        let threads: usize = a[4].parse().expect("threads");
        let opts = a.get(5).map_or("", String::as_str);
        let authority = base.split_once("://").expect("url").1;
        let (host, port) = authority.rsplit_once(':').expect("host:port");
        let (host, port) = (wide(host), port.parse::<u16>().expect("port"));
        // SAFETY: valid agent string; no proxy.
        let session = H(unsafe {
            wh::WinHttpOpen(
                wide("whprobe").as_ptr(),
                wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
                null(),
                null(),
                0,
            )
        });
        let o = Opts {
            up: val(opts, "up").unwrap_or(0) as usize,
            chunk: val(opts, "chunk").unwrap_or(0) as usize,
            close: has(opts, "close"),
            h3: has(opts, "h3"),
            h2: has(opts, "h2") || has(opts, "h3"),
            perreq: has(opts, "perreq"),
            required: has(opts, "required"),
        };
        if has(opts, "sessh3") {
            let m = wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
            println!("sessh3 {}", set_u32(session.0, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, m));
        }
        for (k, opt) in [
            ("conns", wh::WINHTTP_OPTION_MAX_CONNS_PER_SERVER),
            ("keepalive", wh::WINHTTP_OPTION_HTTP3_KEEPALIVE),
            ("rtt", wh::WINHTTP_OPTION_HTTP3_INITIAL_RTT),
            ("bg", wh::WINHTTP_OPTION_BACKGROUND_CONNECTIONS),
            ("hs", wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT),
        ] {
            if let Some(v) = val(opts, k) {
                println!("{k}={v} set {}", set_u32(session.0, opt, v));
            }
        }
        for (k, opt) in [
            ("queue", wh::WINHTTP_OPTION_DISABLE_STREAM_QUEUE),
            ("first", wh::WINHTTP_OPTION_FIRST_AVAILABLE_CONNECTION),
            ("noglobal", wh::WINHTTP_OPTION_DISABLE_GLOBAL_POOLING),
        ] {
            if has(opts, k) {
                println!("{k} set {}", set_u32(session.0, opt, 1));
            }
        }
        // SAFETY: live session; NUL-terminated host.
        let shared = H(unsafe { wh::WinHttpConnect(session.0, host.as_ptr(), port, 0) });
        let seen = Seen::default();
        if has(opts, "warm") {
            one(&session, &shared, &host, port, &o, &seen);
        }
        let t = Instant::now();
        match mode {
            "seq" => (0..n).for_each(|_| one(&session, &shared, &host, port, &o, &seen)),
            _ => std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| {
                        for _ in 0..n / threads {
                            one(&session, &shared, &host, port, &o, &seen);
                        }
                    });
                }
            }),
        }
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let p = |i: usize| seen.proto[i].load(Ordering::Relaxed);
        println!(
            "h1 {} h2 {} h3 {} first_request {} local_endpoints {} failed {} wall_ms {ms:.1}",
            p(1),
            p(2),
            p(3),
            seen.first.load(Ordering::Relaxed),
            seen.locals.lock().expect("locals").len(),
            seen.fail.load(Ordering::Relaxed),
        );
        println!("protocol_used_after_send {:?}", seen.early.lock().expect("early"));
        if let Some(q) = *seen.quic.lock().expect("quic") {
            let u32_at = |o: usize| u32::from_le_bytes(q[o..o + 4].try_into().expect("4"));
            let u64_at = |o: usize| u64::from_le_bytes(q[o..o + 8].try_into().expect("8"));
            println!(
                "quic rtt_us {} min {} max {} mtu {} sent {} lost {} spurious {} congestion {} recv {} dropped {} dup {} acks {}",
                u32_at(12),
                u32_at(16),
                u32_at(20),
                u16::from_le_bytes([q[64], q[65]]),
                u64_at(72),
                u64_at(88),
                u64_at(96),
                u32_at(120),
                u64_at(128),
                u64_at(144),
                u64_at(152),
                u64_at(184),
            );
        }
    }
}
