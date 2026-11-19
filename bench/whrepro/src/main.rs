//! Minimal async WinHTTP repro: POSTs to a loopback server that answers one
//! request per connection (kept alive) and closes 5 ms later without reading.
//! Counts requests that get no completion within 3 s after WinHttpSendRequest.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Networking::WinHttp::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
static STATS: Mutex<std::collections::BTreeMap<(usize, u32), usize>> =
    Mutex::new(std::collections::BTreeMap::new());
struct Ctx {
    t0: std::time::Instant,
    first: Mutex<Option<std::time::Duration>>,
    tx: mpsc::Sender<Result<(), String>>,
    trace: Mutex<Vec<u32>>,
    buf: [u8; 64],
}

unsafe extern "system" fn cb(
    h: *mut core::ffi::c_void,
    ctx: usize,
    status: u32,
    info: *mut core::ffi::c_void,
    len: u32,
) {
    if ctx == 0 {
        return;
    }
    let c = unsafe { &mut *(ctx as *mut Ctx) };
    c.trace.lock().unwrap().push(status);
    {
        let mut f = c.first.lock().unwrap();
        if f.is_none() {
            *f = Some(c.t0.elapsed());
        }
    }
    unsafe {
        match status {
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => {
                if WinHttpReceiveResponse(h, std::ptr::null_mut()) == 0 {
                    let _ = c.tx.send(Err(format!("recv {}", GetLastError())));
                }
            }
            WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => {
                if WinHttpReadData(h, c.buf.as_mut_ptr().cast(), 64, std::ptr::null_mut()) == 0 {
                    let _ = c.tx.send(Err("read".into()));
                }
            }
            WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
                if len == 0 {
                    let _ = c.tx.send(Ok(()));
                } else if WinHttpReadData(h, c.buf.as_mut_ptr().cast(), 64, std::ptr::null_mut())
                    == 0
                {
                    let _ = c.tx.send(Err("read2".into()));
                }
            }
            WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
                let r = &*(info as *const WINHTTP_ASYNC_RESULT);
                let _ =
                    c.tx.send(Err(format!("err api {} code {}", r.dwResult, r.dwError)));
            }
            _ => {}
        }
    }
}

fn server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || serve(c));
        }
    });
    port
}
fn serve(mut c: TcpStream) {
    let mut head = Vec::new();
    let mut b = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        if c.read(&mut b).unwrap_or(0) != 1 {
            return;
        }
        head.push(b[0]);
    }
    let h = String::from_utf8_lossy(&head).to_ascii_lowercase();
    SEEN.lock()
        .unwrap()
        .push(h.split(' ').nth(1).unwrap_or("").to_string());
    let n: u64 = h
        .lines()
        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0);
    let _ = std::io::copy(&mut (&mut c).take(n), &mut std::io::sink());
    let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let end = std::time::Instant::now() + Duration::from_millis(5);
    let mut late = Vec::new();
    loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let _ = c.set_read_timeout(Some(left));
        match c.read(&mut b) {
            Ok(1) => late.push(b[0]),
            _ => break,
        }
    }
    // keep reading briefly what was already in flight before the close
    let _ = c.set_read_timeout(Some(Duration::from_millis(1)));
    let mut more = [0u8; 4096];
    if let Ok(n) = c.read(&mut more) {
        late.extend_from_slice(&more[..n]);
    }
    if !late.is_empty() {
        let l = String::from_utf8_lossy(&late).to_string();
        if let Some(p) = l.split(' ').nth(1) {
            SEEN.lock().unwrap().push(format!("late{p}"));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let threads: usize = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(8);
    let turns: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(1500);
    let mode = args.get(3).cloned().unwrap_or_default();
    let session = unsafe {
        WinHttpOpen(
            std::ptr::null(),
            if mode.contains("auto") {
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
            } else {
                WINHTTP_ACCESS_TYPE_NO_PROXY
            },
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_ASYNC,
        )
    } as usize;
    if mode.contains("fcr") {
        let v = WINHTTP_FAILED_CONNECTION_RETRIES {
            dwMaxRetries: 3,
            dwAllowedRetryConditions: WINHTTP_CONNECTION_RETRY_CONDITION_STALE_CONNECTION,
        };
        let ok = unsafe {
            WinHttpSetOption(
                session as _,
                WINHTTP_OPTION_FAILED_CONNECTION_RETRIES,
                (&raw const v).cast(),
                size_of::<WINHTTP_FAILED_CONNECTION_RETRIES>() as u32,
            )
        };
        eprintln!("fcr set: {ok} err {}", unsafe { GetLastError() });
    }
    let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let errs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hs: Vec<_> = (0..threads).map(|t| { let lost = lost.clone(); let errs = errs.clone(); let mode = mode.clone(); std::thread::spawn(move || {
        let session = if mode.contains("own") { unsafe { WinHttpOpen(std::ptr::null(), WINHTTP_ACCESS_TYPE_NO_PROXY, std::ptr::null(), std::ptr::null(), WINHTTP_FLAG_ASYNC) as usize } } else { session };
        let port = server();
        let host = wide("127.0.0.1");
        for i in 0..turns {
            unsafe {
                let conn = WinHttpConnect(session as _, host.as_ptr(), port, 0);
                let path = wide(&format!("/t{t}-{i}"));
                let req = WinHttpOpenRequest(conn, wide(if mode.contains("get") { "GET" } else { "POST" }).as_ptr(), path.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0);
                if mode.contains("timeouts") { WinHttpSetTimeouts(req, 30000, 30000, 0, 0); }
                if mode.contains("nka") { let v: u32 = WINHTTP_DISABLE_KEEP_ALIVE; WinHttpSetOption(req, WINHTTP_OPTION_DISABLE_FEATURE, (&raw const v).cast(), 4); }
                if mode.contains("sendto") { WinHttpSetTimeouts(req, 30000, 30000, 2000, 0); }
                if mode.contains("recvto") { WinHttpSetTimeouts(req, 30000, 30000, 0, 2000); }
                let (tx, rx) = mpsc::channel();
                let ctx = Box::into_raw(Box::new(Ctx { t0: std::time::Instant::now(), first: Mutex::new(None), tx, trace: Mutex::default(), buf: [0; 64] }));
                WinHttpSetStatusCallback(req, Some(cb), WINHTTP_CALLBACK_FLAG_ALL_NOTIFICATIONS, 0);
                let body = [b'x'; 64];
                let n: u32 = if mode.contains("get") { 0 } else { 64 }; let ok = WinHttpSendRequest(req, std::ptr::null(), 0, if n == 0 { std::ptr::null() } else { body.as_ptr().cast() }, n, n, ctx as usize);
                let err = GetLastError(); (*ctx).trace.lock().unwrap().push(0xFFFF_FFFF);
                if ok == 0 && err != ERROR_IO_PENDING { eprintln!("send failed {err}"); }
                { let tr = (*ctx).trace.lock().unwrap(); let pos = tr.iter().position(|&x| x == 0xFFFF_FFFF).unwrap(); let first = tr.first().copied(); STATS.lock().unwrap().entry((pos, first.unwrap_or(0))).and_modify(|n: &mut usize| *n += 1).or_insert(1); }
                match rx.recv_timeout(Duration::from_secs(3)) {
                    Ok(r) if (*ctx).trace.lock().unwrap().first() == Some(&0xFFFF_FFFF) => { eprintln!("t{t} i{i}: DEFERRED ok={} first callback after {:?} trace={:x?}", r.is_ok(), (*ctx).first.lock().unwrap(), (*ctx).trace.lock().unwrap()); }
                    Ok(Ok(())) => { if mode.contains("sample") && i % 500 == 3 { eprintln!("t{t} i{i}: ok trace={:x?}", (*ctx).trace.lock().unwrap()); } }
                    Ok(Err(e)) => { errs.fetch_add(1, std::sync::atomic::Ordering::Relaxed); if mode.contains("v") { eprintln!("t{t} i{i}: {e}"); } }
                    Err(_) => { lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed); std::thread::sleep(Duration::from_millis(50)); let p = format!("/t{t}-{i}"); { let seen = SEEN.lock().unwrap(); eprintln!("server saw lost {p}: fresh={} on-stale-conn={}", seen.iter().any(|x| *x == p), seen.iter().any(|x| *x == format!("late{p}"))); } if mode.contains("kick") { let c2 = WinHttpConnect(session as _, host.as_ptr(), port, 0); let p2 = wide("/kick"); let r2 = WinHttpOpenRequest(c2, wide("GET").as_ptr(), p2.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0); let (tx2, rx2) = mpsc::channel(); let k = Box::into_raw(Box::new(Ctx { t0: std::time::Instant::now(), first: Mutex::new(None), tx: tx2, trace: Mutex::default(), buf: [0; 64] })); WinHttpSetStatusCallback(r2, Some(cb), WINHTTP_CALLBACK_FLAG_ALL_NOTIFICATIONS, 0); WinHttpSendRequest(r2, std::ptr::null(), 0, std::ptr::null(), 0, 0, k as usize); let kr = rx2.recv_timeout(Duration::from_secs(3)); eprintln!("  kick request: {kr:?} trace={:x?}", (*k).trace.lock().unwrap()); }
                let t0 = std::time::Instant::now(); let later = rx.recv_timeout(Duration::from_secs(if mode.contains("long") { 90 } else { 1 })); eprintln!("t{t} i{i}: LOST; then after +{:?}: {later:?} trace={:x?}", t0.elapsed(), (*ctx).trace.lock().unwrap()); }
                }
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(conn);
                // Leak ctx (callbacks may still arrive; repro only).
                std::thread::sleep(Duration::from_micros(4_000 + 500 * (i as u64 % 4)));
            }
        }
    })}).collect();
    for h in hs {
        h.join().unwrap();
    }
    println!(
        "before-return (callbacks seen before WinHttpSendRequest returned, first status) -> count: {:x?}",
        STATS.lock().unwrap()
    );
    println!(
        "late requests seen on stale conns: {}",
        SEEN.lock()
            .unwrap()
            .iter()
            .filter(|x| x.starts_with("late"))
            .count()
    );
    println!(
        "mode=[{mode}] lost {} errors {} of {}",
        lost.load(std::sync::atomic::Ordering::Relaxed),
        errs.load(std::sync::atomic::Ordering::Relaxed),
        threads * turns
    );
}
