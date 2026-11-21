//! WinHTTP connection-behaviour probe (Windows): how many connections a request
//! pattern opens under which options. `bench-whprobe <base> <seq|conc> <n> <threads>
//! <opts>`, `opts` a comma list: `h2`, `h3` (per-request `ENABLE_HTTP_PROTOCOL`),
//! `sessh3` (on the session instead), `required`, `conns=K`, `queue`, `first`,
//! `keepalive=MS`, `rtt=MS`, `bg=K`, `warm` (one request before the burst),
//! `perreq` (a connect handle per request instead of one shared), `up=BYTES` (POST
//! that many bytes to `/upload`), `chunk=BYTES` (write it with `WinHttpWriteData`
//! pieces instead of in `WinHttpSendRequest`), `close` (`/small?close`: a new
//! connection per request), `autoproxy` (system proxy settings), `S<id>=<v>` /
//! `R<id>=<v>` (any DWORD option on the session / every request). Synchronous
//! session, `threads` OS threads for `conc`.
//! Prints the protocols seen, requests flagged `FIRST_REQUEST` (opened their
//! connection), distinct local endpoints, wall time, `bench::Probe` metrics,
//! `REQUEST_TIMES` phases and the last request's QUIC statistics.
//! `bench-whprobe <base> ids [from to skip,..]` probes option ids instead.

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
    use std::fmt::Write as _;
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
        /// Every request's `WINHTTP_OPTION_REQUEST_TIMES` (`rgullTimes`, 100 ns ticks).
        times: Mutex<Vec<[u64; 36]>>,
        /// The last request's `QUIC_STREAM_STATS` (202): eight `u64` blocked-us counters.
        stream: Mutex<Option<[u64; 8]>>,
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
        /// `R<id>=<v>`: DWORD options set on every request.
        raw: Vec<(u32, u32)>,
        required: bool,
    }

    /// `WINHTTP_OPTION_QUIC_STREAM_STATS` (SDK 26100; not in windows-sys 0.61).
    const QUIC_STREAM_STATS: u32 = 202;

    /// `REQUEST_TIMES` phases: (name, start entry, end entry).
    const PHASES: [(&str, usize, usize); 13] = [
        ("proxy", 0, 1),
        ("acquire_wait", 2, 3),
        ("acquire", 2, 4),
        ("dns", 5, 6),
        ("connect", 7, 8),
        ("tls1", 9, 10),
        ("tls2", 11, 12),
        ("tls3", 13, 14),
        ("stream_wait", 15, 16),
        ("send", 17, 21),
        ("headers", 22, 25),
        ("recv", 22, 27),
        ("total", 0, 27),
    ];

    /// Per-phase microseconds of one request (`None`: an entry is unset).
    fn phase_us(t: &[u64; 36], a: usize, b: usize) -> Option<f64> {
        (t[a] != 0 && t[b] != 0 && t[b] >= t[a]).then(|| (t[b] - t[a]) as f64 / 10.0)
    }

    fn print_times(seen: &Seen) {
        let times = seen.times.lock().expect("times");
        if times.is_empty() {
            println!("request_times none");
            return;
        }
        let first = &times[0];
        let base = first.iter().copied().filter(|&x| x != 0).min().unwrap_or(0);
        let rel: Vec<String> = first
            .iter()
            .enumerate()
            .filter(|(_, x)| **x != 0)
            .map(|(i, x)| format!("{i}:{:.0}", (x - base) as f64 / 10.0))
            .collect();
        println!("times_first_us {}", rel.join(" "));
        let mut line = String::new();
        for (name, a, b) in PHASES {
            let mut v: Vec<f64> = times.iter().filter_map(|t| phase_us(t, a, b)).collect();
            v.sort_by(f64::total_cmp);
            let first = phase_us(&times[0], a, b).map_or("-".to_owned(), |x| format!("{x:.0}"));
            if v.is_empty() {
                continue;
            }
            let _ = write!(
                line,
                " {name}={first}/{:.0}/{:.0}[{}]",
                v[v.len() / 2],
                v[v.len() * 99 / 100],
                v.len()
            );
        }
        println!("phases_us first/p50/p99[n]{line}");
        // Median offset of each entry from `SendRequestStart` (17): where the time
        // of a request on a pooled connection goes.
        let mut line = String::new();
        for i in 0..36 {
            let mut v: Vec<f64> = times
                .iter()
                .filter(|t| t[i] != 0 && t[17] != 0)
                .map(|t| (t[i] as f64 - t[17] as f64) / 10.0)
                .collect();
            if v.is_empty() {
                continue;
            }
            v.sort_by(f64::total_cmp);
            let _ = write!(line, " {i}:{:.0}", v[v.len() / 2]);
        }
        println!("offsets_from_send_p50_us{line}");
    }

    fn has(opts: &str, k: &str) -> bool {
        opts.split(',').any(|o| o == k)
    }
    fn val(opts: &str, k: &str) -> Option<u32> {
        opts.split(',')
            .find_map(|o| o.strip_prefix(k)?.strip_prefix('=')?.parse().ok())
    }

    /// `<prefix><id>=<v>` items of `opts`.
    fn dwords(opts: &str, prefix: char) -> Vec<(u32, u32)> {
        opts.split(',')
            .filter_map(|o| {
                let (k, v) = o.strip_prefix(prefix)?.split_once('=')?;
                Some((k.parse().ok()?, v.parse().ok()?))
            })
            .collect()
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
            assert!(
                set_u32(req, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, mask),
                "proto"
            );
        }
        for &(id, v) in &o.raw {
            assert!(set_u32(req, id, v), "request option {id}={v}");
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
                let b: [u8; 8] =
                    unsafe { std::ptr::read_unaligned((&raw const info.LocalAddress).cast()) };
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
            let mut drain = || loop {
                let mut read = 0;
                // SAFETY: writable buffer.
                let r = unsafe {
                    wh::WinHttpReadData(req, buf.as_mut_ptr().cast(), 4096, &raw mut read)
                };
                if r == 0 || read == 0 {
                    break;
                }
            };
            drain();
            // `cTimes` is an input, the entries to fill: `WinHttpRequestTimeLast`
            // (36) works, 0 (the zeroed struct) fails with
            // ERROR_INVALID_PARAMETER (87).
            let mut t = wh::WINHTTP_REQUEST_TIMES {
                cTimes: 36,
                rgullTimes: [0; 64],
            };
            let mut len = size_of_val(&t) as u32;
            // SAFETY: out buffer of `len` bytes.
            if unsafe {
                wh::WinHttpQueryOption(
                    req,
                    wh::WINHTTP_OPTION_REQUEST_TIMES,
                    (&raw mut t).cast(),
                    &raw mut len,
                )
            } != 0
            {
                let mut v = [0u64; 36];
                v.copy_from_slice(&t.rgullTimes[..36]);
                seen.times.lock().expect("times").push(v);
            } else if seen.fail.load(Ordering::Relaxed) == 0
                && seen.times.lock().expect("times").is_empty()
            {
                eprintln!(
                    "request_times: {} (len {len})",
                    std::io::Error::last_os_error()
                );
            }
            let mut ss = [0u64; 8];
            let mut len = 64u32;
            // SAFETY: out buffer of `len` bytes.
            if unsafe {
                wh::WinHttpQueryOption(req, QUIC_STREAM_STATS, ss.as_mut_ptr().cast(), &raw mut len)
            } != 0
            {
                *seen.stream.lock().expect("stream") = Some(ss);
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

    /// `WinHttpQueryOption` of `id` into a 1 KiB buffer: `Ok(bytes)` or `Err(error)`.
    fn query(h: *mut c_void, id: u32) -> Result<Vec<u8>, u32> {
        let mut buf = [0u8; 1024];
        let mut len = 1024u32;
        // SAFETY: out buffer of `len` bytes; WinHTTP validates `h` and `id`.
        if unsafe { wh::WinHttpQueryOption(h, id, buf.as_mut_ptr().cast(), &raw mut len) } != 0 {
            Ok(buf[..(len as usize).min(1024)].to_vec())
        } else {
            // SAFETY: plain thread-local read.
            Err(unsafe { windows_sys::Win32::Foundation::GetLastError() })
        }
    }

    fn show(r: &Result<Vec<u8>, u32>) -> String {
        match r {
            Ok(b) if b.len() == 4 => {
                format!("ok4={}", u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            Ok(b) => format!("ok{}", b.len()),
            Err(e) => format!("e{e}"),
        }
    }

    /// `ids`: every option id 1..=260 queried on the session, a connect handle, a
    /// request before send and one after its response (the first column that is
    /// not `INVALID_OPTION` (12009) / `INCORRECT_HANDLE_TYPE` (12018) shows where the
    /// id lives); then set with a DWORD 0 for ids the SDK does not name, on each
    /// handle kind; then `FEATURE_SUPPORTED` for feature ids 0..=120.
    /// Querying id 187 (unnamed; its feature id 68 reports supported) crashes the
    /// process inside WinHTTP on 10.0.26100.8951, so it is always skipped.
    fn ids(base: &str, from: u32, to: u32, skip: &[u32]) {
        let authority = base.split_once("://").expect("url").1;
        let (host, port) = authority.rsplit_once(':').expect("host:port");
        let (host, port) = (wide(host), port.parse::<u16>().expect("port"));
        let o = |f| {
            // SAFETY: valid agent string; no proxy.
            unsafe {
                wh::WinHttpOpen(
                    wide("whprobe").as_ptr(),
                    wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
                    null(),
                    null(),
                    f,
                )
            }
        };
        let s = o(0);
        // SAFETY: live session; NUL-terminated host.
        let c = unsafe { wh::WinHttpConnect(s, host.as_ptr(), port, 0) };
        let req = || {
            // SAFETY: live connect handle; NUL-terminated strings.
            let r = unsafe {
                wh::WinHttpOpenRequest(
                    c,
                    wide("GET").as_ptr(),
                    wide("/small").as_ptr(),
                    null(),
                    null(),
                    null(),
                    wh::WINHTTP_FLAG_SECURE,
                )
            };
            set_u32(r, wh::WINHTTP_OPTION_SECURITY_FLAGS, 0x3300);
            set_u32(r, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 3);
            r
        };
        let fresh = req();
        let done = req();
        // SAFETY: live request; synchronous session.
        let sent = unsafe {
            wh::WinHttpSendRequest(done, null(), 0, null(), 0, 0, 0) != 0
                && wh::WinHttpReceiveResponse(done, null_mut()) != 0
        };
        println!("sent {sent} proto {}", show(&query(done, 134)));
        // Ids winhttp.h (SDK 10.0.26100) names.
        let named = |i: u32| {
            matches!(
                i,
                1 | 2
                    | 3
                    | 4
                    | 5
                    | 6
                    | 7
                    | 9
                    | 12
                    | 13
                    | 21
                    | 24
                    | 31
                    | 32
                    | 34
                    | 36
                    | 38
                    | 39
                    | 41
                    | 45
                    | 47
                    | 58
                    | 59
                    | 63
                    | 68
                    | 73
                    | 74
                    | 77
                    | 78
                    | 79
                    | 80
                    | 81
                    | 82
                    | 83
                    | 84
                    | 85
                    | 86
                    | 87
                    | 88
                    | 89
                    | 90
                    | 91
                    | 92
                    | 93
                    | 94
                    | 96
                    | 97
                    | 98
                    | 99
                    | 100
                    | 101
                    | 103
                    | 104
                    | 105
                    | 106
                    | 107
                    | 108
                    | 110
                    | 111
                    | 114
                    | 115
                    | 116
                    | 118
                    | 122
                    | 123
                    | 128
                    | 131
                    | 133
                    | 134
                    | 136
                    | 137
                    | 138
                    | 139
                    | 140
                    | 141
                    | 142
                    | 143
                    | 144
                    | 145
                    | 146
                    | 147
                    | 148
                    | 150
                    | 151
                    | 152
                    | 153
                    | 154
                    | 155
                    | 158
                    | 159
                    | 160
                    | 161
                    | 162
                    | 164
                    | 165
                    | 166
                    | 167
                    | 168
                    | 169
                    | 170
                    | 171
                    | 172
                    | 173
                    | 177
                    | 178
                    | 179
                    | 183
                    | 184
                    | 185
                    | 188
                    | 189
                    | 190
                    | 191
                    | 192
                    | 193
                    | 194
                    | 195
                    | 196
                    | 199
                    | 200
                    | 202
                    | 203
                    | 204
                    | 205
                    | 206
                    | 207
                    | 208
                    | 209
                    | 210
                    | 211
                    | 212
            )
        };
        println!("id\tsession\tconnect\trequest\tresponded\tnamed");
        for id in (from..=to).filter(|i| !skip.contains(i)) {
            let r = [s, c, fresh, done].map(|h| show(&query(h, id)));
            println!(
                "{id}\t{}\t{}\t{}\t{}\t{}",
                r[0],
                r[1],
                r[2],
                r[3],
                named(id)
            );
        }
        println!("set DWORD 0 on unnamed ids (session, connect, fresh request):");
        for id in (from..=to).filter(|&i| !named(i) && !skip.contains(&i)) {
            let r = [s, c, fresh].map(|h| {
                let v = 0u32;
                // SAFETY: 4-byte input.
                if unsafe { wh::WinHttpSetOption(h, id, (&raw const v).cast(), 4) } != 0 {
                    "ok".to_owned()
                } else {
                    // SAFETY: plain thread-local read.
                    format!("e{}", unsafe {
                        windows_sys::Win32::Foundation::GetLastError()
                    })
                }
            });
            if r.iter().any(|x| x != "e12009") {
                println!("set {id}\t{}\t{}\t{}", r[0], r[1], r[2]);
            }
        }
        for f in 0..=120u32 {
            let r = [null_mut(), s].map(|h| {
                let mut v = [f, 0u32, 0, 0];
                let mut len = 8u32;
                // SAFETY: 16-byte in/out buffer.
                let ok =
                    unsafe { wh::WinHttpQueryOption(h, 184, v.as_mut_ptr().cast(), &raw mut len) }
                        != 0;
                // SAFETY: plain thread-local read.
                let e = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                if ok {
                    format!("ok{v:?}/{len}")
                } else {
                    format!("e{e}/{len}")
                }
            });
            println!("feature {f}	{}	{}", r[0], r[1]);
        }
    }

    pub(super) fn main() {
        let a: Vec<String> = std::env::args().collect();
        let base = &a[1];
        let mode = a[2].as_str();
        if mode == "ids" {
            let num = |i: usize| a.get(i).and_then(|v| v.parse().ok());
            let mut skip: Vec<u32> = a.get(5).map_or(vec![], |v| {
                v.split(',').filter_map(|x| x.parse().ok()).collect()
            });
            skip.push(187);
            ids(base, num(3).unwrap_or(1), num(4).unwrap_or(260), &skip);
            return;
        }
        let n: usize = a[3].parse().expect("n");
        let threads: usize = a[4].parse().expect("threads");
        let opts = a.get(5).map_or("", String::as_str);
        let authority = base.split_once("://").expect("url").1;
        let (host, port) = authority.rsplit_once(':').expect("host:port");
        let (host, port) = (wide(host), port.parse::<u16>().expect("port"));
        // `workers=N`: WORKER_THREAD_COUNT, process-global, on the NULL handle
        // before any session.
        if let Some(v) = val(opts, "workers") {
            println!("workers={v} set {}", set_u32(null_mut(), wh::WINHTTP_OPTION_WORKER_THREAD_COUNT, v));
        }
        // `autoproxy`: the system's proxy settings (the default build of `net`).
        let access = if has(opts, "autoproxy") {
            wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        } else {
            wh::WINHTTP_ACCESS_TYPE_NO_PROXY
        };
        // SAFETY: valid agent string; no proxy strings.
        let session = H(unsafe {
            wh::WinHttpOpen(
                wide("whprobe").as_ptr(),
                access,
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
            raw: dwords(opts, 'R'),
        };
        if has(opts, "sessh3") {
            let m = wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
            println!(
                "sessh3 {}",
                set_u32(session.0, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, m)
            );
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
        // Session options go on before the first `WinHttpConnect`: after it,
        // DISABLE_GLOBAL_POOLING, USE_SESSION_SCH_CRED and USE_LOOKASIDE (and
        // others) fail.
        for (id, v) in dwords(opts, 'S') {
            println!("S{id}={v} set {}", set_u32(session.0, id, v));
        }
        // SAFETY: live session; NUL-terminated host.
        let shared = H(unsafe { wh::WinHttpConnect(session.0, host.as_ptr(), port, 0) });
        let seen = Seen::default();
        if has(opts, "warm") {
            one(&session, &shared, &host, port, &o, &seen);
        }
        let t = Instant::now();
        let probe = bench::Probe::start();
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
        probe.finish(n);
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
        println!(
            "protocol_used_after_send {:?}",
            seen.early.lock().expect("early")
        );
        print_times(&seen);
        if let Some(b) = *seen.stream.lock().expect("stream") {
            println!(
                "stream_blocked_us sched {} pacing {} amp {} cc {} connfc {} idfc {} streamfc {} app {}",
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
            );
        }
        if let Some(q) = *seen.quic.lock().expect("quic") {
            let u32_at = |o: usize| u32::from_le_bytes(q[o..o + 4].try_into().expect("4"));
            let u64_at = |o: usize| u64::from_le_bytes(q[o..o + 8].try_into().expect("8"));
            let f = u32_at(8);
            println!(
                "quic_handshake initial_flight_us {} handshake_flight_us {} resumption_attempted {} resumed {} client1 {} server1 {} client2 {}",
                u64_at(32).saturating_sub(u64_at(24)),
                u64_at(40).saturating_sub(u64_at(24)),
                f >> 2 & 1,
                f >> 3 & 1,
                u32_at(48),
                u32_at(52),
                u32_at(56),
            );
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
