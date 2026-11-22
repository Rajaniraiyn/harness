//! PGO training workload, run by `mise run build-pgo` between the instrumented
//! and the optimized build. It drives the hot paths the shipped binary runs:
//! `net` + `rt` against a loopback HTTP/1.1 server (sequential, 64-way
//! concurrent, large, chunked, SSE, POST, redirects, timeouts, refused
//! connections), `rt` scheduling and timers, `find` typing sessions over this
//! repository's git index, then the `harness` binary itself (help, usage
//! errors, `ping`, the REPL fed through a pipe, and the REPL typed at in a
//! terminal of its own: keys, painting, history, pastes and `@` mentions).
//! Code it never reaches is what profile-guided optimization treats as cold
//! and optimizes for size, so every run must do what it expects: a step
//! that fails or skips fails the training.

use std::fmt::Write as _;
use std::future::poll_fn;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::time::Duration;

use futures_core::Stream;

const BIG: usize = 4 << 20;
const SSE_EVENTS: usize = 2000;

#[expect(clippy::print_stderr, reason = "phase timings double as a benchmark")]
fn main() {
    let base = format!("http://{}", serve());
    let phase = |name: &str, f: &mut dyn FnMut()| {
        let t = std::time::Instant::now();
        f();
        eprintln!("{name:8} {:>9.2} ms", t.elapsed().as_secs_f64() * 1e3);
    };
    phase("net", &mut || rt::run(train_net(&base)));
    phase("rt", &mut || rt::run(train_rt()));
    phase("find", &mut train_find);
    phase("harness", &mut || train_harness(&base));
}

/// Loopback HTTP/1.1 server, keep-alive, one thread per connection.
fn serve() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || connection(stream));
        }
    });
    addr
}

fn connection(stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let Ok(read) = stream.try_clone() else { return };
    let mut r = BufReader::new(read);
    let mut w = stream;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split(' ').nth(1).unwrap_or("/").to_owned();
        let (mut len, mut close) = (0, false);
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close") {
                    close = true;
                }
            }
        }
        let mut body = vec![0; len];
        if r.read_exact(&mut body).is_err() || respond(&mut w, &path, &body).is_err() || close {
            return;
        }
    }
}

fn respond(w: &mut TcpStream, path: &str, body: &[u8]) -> std::io::Result<()> {
    let head = |w: &mut TcpStream, status: &str, extra: &str, len: usize| {
        write!(
            w,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {len}\r\n\r\n"
        )
    };
    match path {
        "/small" => {
            head(w, "200 OK", "Content-Type: text/plain\r\n", 13)?;
            w.write_all(b"hello, world\n")
        }
        "/big" => {
            head(
                w,
                "200 OK",
                "Content-Type: application/octet-stream\r\n",
                BIG,
            )?;
            let chunk = vec![b'x'; 64 << 10];
            (0..BIG / chunk.len()).try_for_each(|_| w.write_all(&chunk))
        }
        "/chunked" => {
            write!(w, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")?;
            let part = [b'y'; 1024];
            for _ in 0..200 {
                write!(w, "400\r\n")?;
                w.write_all(&part)?;
                w.write_all(b"\r\n")?;
            }
            w.write_all(b"0\r\n\r\n")
        }
        "/sse" => {
            let events = (0..SSE_EVENTS).fold(String::new(), |mut s, i| {
                let _ = write!(
                    s,
                    "event: delta\ndata: {{\"i\":{i},\"text\":\"token \"}}\n\n"
                );
                s
            });
            head(
                w,
                "200 OK",
                "Content-Type: text/event-stream\r\n",
                events.len(),
            )?;
            w.write_all(events.as_bytes())
        }
        "/echo" => {
            head(
                w,
                "200 OK",
                "Content-Type: application/json\r\n",
                body.len(),
            )?;
            w.write_all(body)
        }
        "/redirect" => head(w, "302 Found", "Location: /small\r\n", 0),
        "/slow" => {
            std::thread::sleep(Duration::from_millis(50));
            head(w, "200 OK", "", 0)
        }
        _ => head(w, "404 Not Found", "", 0),
    }
}

async fn drain(res: net::Response) -> usize {
    let mut body = res.body;
    let mut n = 0;
    while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        n += chunk.map_or(0, |c| c.len());
    }
    n
}

async fn get(client: &net::Client, url: &str) -> usize {
    match client.send(net::Request::get(url)).await {
        Ok(res) => drain(res).await,
        Err(_) => 0,
    }
}

/// Elapsed time of the last step, printed as a sub-phase of the net phase.
struct Lap(std::time::Instant);

impl Lap {
    #[expect(clippy::print_stderr, reason = "phase timings double as a benchmark")]
    fn lap(&mut self, name: &str) {
        eprintln!(
            "  {name:9} {:>8.2} ms",
            self.0.elapsed().as_secs_f64() * 1e3
        );
        self.0 = std::time::Instant::now();
    }
}

async fn train_net(base: &str) {
    let mut t = Lap(std::time::Instant::now());
    let client = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .build()
        .expect("client");
    let small = format!("{base}/small");
    for _ in 0..300 {
        get(&client, &small).await;
    }
    t.lap("seq");
    let joins: Vec<_> = (0..64)
        .map(|_| {
            let (c, u) = (client.clone(), small.clone());
            rt::spawn(async move {
                for _ in 0..40 {
                    get(&c, &u).await;
                }
            })
        })
        .collect();
    for j in joins {
        j.await;
    }
    t.lap("conc");
    for _ in 0..8 {
        assert_eq!(get(&client, &format!("{base}/big")).await, BIG, "big body");
    }
    t.lap("big");
    for _ in 0..20 {
        get(&client, &format!("{base}/chunked")).await;
    }
    t.lap("chunked");
    for _ in 0..5 {
        let res = client
            .send(net::Request::get(format!("{base}/sse")))
            .await
            .expect("sse");
        let mut events = res.events();
        let mut n = 0;
        while let Some(ev) = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)).await {
            n += usize::from(ev.is_ok_and(|e| !e.data().is_empty()));
        }
        assert_eq!(n, SSE_EVENTS, "sse events");
    }
    t.lap("sse");
    let payload =
        br#"{"model":"echo","messages":[{"role":"user","content":"hello"}],"stream":true}"#;
    for _ in 0..100 {
        let req = net::Request::post(format!("{base}/echo"))
            .header("content-type", "application/json")
            .expect("valid header")
            .body(&payload[..]);
        if let Ok(res) = client.send(req).await {
            drain(res).await;
        }
    }
    t.lap("post");
    for _ in 0..50 {
        get(&client, &format!("{base}/redirect")).await;
    }
    t.lap("redirect");
    let hasty = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .timeout(Duration::from_millis(5))
        .build()
        .expect("client");
    for _ in 0..10 {
        get(&hasty, &format!("{base}/slow")).await;
    }
    // A refused connect costs ~2 s of SYN retries on Windows: two cover the path.
    for _ in 0..2 {
        get(&client, "http://127.0.0.1:9/").await;
    }
    t.lap("errors");
}

async fn train_rt() {
    for _ in 0..20 {
        let joins: Vec<_> = (0..2000u64)
            .map(|i| rt::spawn(async move { i * 2 }))
            .collect();
        let mut sum = 0;
        for j in joins {
            sum += j.await;
        }
        std::hint::black_box(sum);
    }
    let timers: Vec<_> = (0..2000u64)
        .map(|i| rt::spawn(rt::sleep(Duration::from_micros(i % 500))))
        .collect();
    for t in timers {
        t.await;
    }
    for i in 0..200u64 {
        let _ = rt::timeout(
            Duration::from_micros(50),
            rt::sleep(Duration::from_millis(i % 3)),
        )
        .await;
    }
    let blocking: Vec<_> = (0..200u64)
        .map(|i| rt::spawn_blocking(move || i + 1))
        .collect();
    for b in blocking {
        std::hint::black_box(b.await);
    }
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn train_find() {
    let mut files = find::Files::open(&workspace()).expect("training runs in a git work tree");
    for query in [
        "srcmain",
        "cargotoml",
        "rtlib",
        "netwin",
        "inputpaint",
        "findscore",
        "readme",
    ] {
        for end in 1..=query.len() {
            for (path, marks) in files.search(&query[..end], 50).marked().take(8) {
                std::hint::black_box((path, marks));
            }
        }
        let first = files.search(query, 50).paths().next().map(str::to_owned);
        if let Some(first) = first {
            files.boost(&first);
        }
    }
    // A reload, as after git rewrote its index.
    if let Some(newer) = files.index().load() {
        files.update(newer);
    }
}

/// The shipped binary: `harness(.exe)` next to `examples/`.
fn train_harness(base: &str) {
    let exe = std::env::current_exe().expect("current exe");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    let harness = dir.join(format!("harness{}", std::env::consts::EXE_SUFFIX));
    // Each run must end as expected: a run that fails early trains nothing.
    let run = |args: &[&str], ok: bool| {
        let status = Command::new(&harness)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("harness runs");
        assert_eq!(status.success(), ok, "harness {args:?}: {status}");
    };
    for (args, ok) in [
        (&["--help"][..], true),
        (&["--version"], true),
        (&["help", "ping"], true),
        (&["--modle", "x"], false),
        (&["ping", "--cont", "3"], false),
        (&["ping", "-c", "abc", "x"], false),
        (&["ping", "-i", "-1", "x"], false),
        (&["ping"], false),
    ] {
        run(args, ok);
    }
    let small = format!("{base}/small");
    let big = format!("{base}/big");
    run(&["ping", "-c", "50", "-i", "0", &small], true);
    run(&["ping", "-c", "4", "-i", "0", "-X", "HEAD", &small], true);
    run(&["ping", "-c", "3", "-i", "0", &big], true);
    let refused = [
        "ping",
        "-c",
        "1",
        "-i",
        "0",
        "-W",
        "0.5",
        "http://127.0.0.1:9",
    ];
    run(&refused, false);

    // The REPL over a pipe: plain lines. (A first message as an argument
    // would make it print that and exit without reading any.)
    let mut repl = Command::new(&harness)
        .args(["-m", "train"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("harness runs");
    let mut stdin = repl.stdin.take().expect("piped stdin");
    for i in 0..200 {
        writeln!(
            stdin,
            "line {i}: héllo wörld 你好 with @src/main.rs and more text"
        )
        .expect("the REPL reads its stdin");
    }
    drop(stdin);
    let status = repl.wait().expect("harness runs");
    assert!(status.success(), "piped REPL: {status}");

    // The REPL in a terminal: the line editor, as a user drives it.
    let screen = pty::type_into(&harness, &workspace(), &session())
        .expect("a pseudo terminal")
        .expect("the REPL in a terminal exits cleanly");
    // The placeholder: only the line editor paints it.
    assert!(
        screen.windows(7).any(|w| w == b"message"),
        "the REPL in a terminal did not edit interactively"
    );
}

/// Keys for the REPL in a terminal: typing, motion, word and line edits,
/// history, a bracketed paste, `@` mentions (Tab into a folder, Enter to
/// attach, Esc to dismiss), then `exit`.
fn session() -> Vec<&'static [u8]> {
    let mut keys: Vec<&'static [u8]> = Vec::new();
    let typed = |keys: &mut Vec<&'static [u8]>, s: &'static str| {
        keys.extend(
            s.char_indices()
                .map(|(i, c)| &s.as_bytes()[i..i + c.len_utf8()]),
        );
    };
    for _ in 0..20 {
        typed(&mut keys, "hello wörld 你好 e\u{301}");
        keys.extend([
            &b"\x1b[D"[..],
            b"\x1b[D",
            b"\x1b[C",
            b"\x1b[1;5D",
            b"\x1b[H",
            b"\x1b[F",
            b"\x17",
            b"\x7f",
            b"\r",
        ]);
        typed(&mut keys, "see @src/");
        keys.push(b"\t");
        typed(&mut keys, "ma");
        keys.push(b"\r");
        typed(&mut keys, " and @RE");
        // A lone Esc: the editor waits out its gap before it dismisses.
        keys.extend([&b"\x1b"[..], b"x\r"]);
        keys.extend([
            &b"\x1b[200~pasted\r\nlines\twith a tab\x1b[201~"[..],
            b"\r",
            b"\x1b[A",
            b"\x1b[A",
            b"\x1b[B",
            b"\x15",
            b"\r",
        ]);
    }
    keys.push(b"exit\r");
    keys
}

/// The REPL in a pseudo terminal of its own (a Windows pseudo console, a
/// Unix pty), typed at
/// one key per write; what it paints is read and dropped.
mod pty {
    use std::io::{self, Read, Write};
    use std::path::Path;
    use std::time::Duration;

    /// Between keys; after a lone `Esc`, longer than the editor's gap.
    fn pause(key: &[u8]) -> Duration {
        Duration::from_millis(if key == b"\x1b" { 60 } else { 2 })
    }

    /// Type `keys` into `exe` started in `dir`: what it painted, if it
    /// exited successfully within a minute of the last key.
    #[cfg(unix)]
    pub(super) fn type_into(exe: &Path, dir: &Path, keys: &[&[u8]]) -> io::Result<Option<Vec<u8>>> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let check = |rc: libc::c_int| {
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(rc)
            }
        };
        // SAFETY: plain call; a valid result is a new fd we take ownership of.
        let master = check(unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) })?;
        // SAFETY: just opened, owned by nothing else.
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let fd = master.as_raw_fd();
        // SAFETY: `fd` is an open pty master.
        check(unsafe { libc::grantpt(fd) })?;
        // SAFETY: as above.
        check(unsafe { libc::unlockpt(fd) })?;
        // SAFETY: as above; the name is copied before any other pty call.
        let name = unsafe { libc::ptsname(fd) };
        if name.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a NUL-terminated string owned by libc until the next call.
        let name = unsafe { std::ffi::CStr::from_ptr(name) };
        let name = std::ffi::OsStr::from_bytes(name.to_bytes()).to_owned();
        let size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `fd` is a pty master; `size` is a valid winsize.
        check(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &raw const size) })?;
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)?;
        let mut child = std::process::Command::new(exe)
            .current_dir(dir)
            .stdin(tty.try_clone()?)
            .stdout(tty.try_clone()?)
            .stderr(tty)
            .spawn()?;
        let mut screen = std::fs::File::from(master);
        let mut input = screen.try_clone()?;
        // Read until the last terminal end closes (EIO).
        let drain = std::thread::spawn(move || {
            let mut painted = Vec::new();
            let _ = screen.read_to_end(&mut painted);
            painted
        });
        for key in keys {
            input.write_all(key)?;
            std::thread::sleep(pause(key));
        }
        let mut waited = Duration::ZERO;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if waited > Duration::from_secs(60) {
                child.kill()?;
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
            waited += Duration::from_millis(20);
        };
        drop(input);
        let painted = drain.join().unwrap_or_default();
        Ok(status.is_some_and(|s| s.success()).then_some(painted))
    }

    /// Type `keys` into `exe` started in `dir`: what it painted, if it
    /// exited successfully within a minute of the last key.
    #[cfg(windows)]
    pub(super) fn type_into(exe: &Path, dir: &Path, keys: &[&[u8]]) -> io::Result<Option<Vec<u8>>> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Console::{
            COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
        };

        let (keys_in, mut typing) = io::pipe()?;
        let (mut screen, painted) = io::pipe()?;
        let mut pc: HPCON = 0;
        let size = COORD { X: 80, Y: 24 };
        // SAFETY: open pipe ends; `pc` is an out-param. The console
        // duplicates the handles it keeps.
        let hr = unsafe {
            CreatePseudoConsole(
                size,
                keys_in.as_raw_handle(),
                painted.as_raw_handle(),
                0,
                &raw mut pc,
            )
        };
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        drop((keys_in, painted));
        let child = spawn_attached(pc, exe, dir);
        let drain = std::thread::spawn(move || {
            let mut painted = Vec::new();
            let _ = screen.read_to_end(&mut painted);
            painted
        });
        let result = child.and_then(|process| {
            for key in keys {
                typing.write_all(key)?;
                std::thread::sleep(pause(key));
            }
            let h = process.as_raw_handle();
            // SAFETY: a live process handle.
            let exited = unsafe { WaitForSingleObject(h, 60_000) } == WAIT_OBJECT_0;
            if !exited {
                // SAFETY: as above.
                unsafe { TerminateProcess(h, 1) };
            }
            let mut code = 1;
            // SAFETY: as above; `code` is an out-param.
            unsafe { GetExitCodeProcess(h, &raw mut code) };
            Ok(exited && code == 0)
        });
        drop(typing);
        // SAFETY: created above; closing it ends the output pipe.
        unsafe { ClosePseudoConsole(pc) };
        let painted = drain.join().unwrap_or_default();
        Ok(result?.then_some(painted))
    }

    /// Start `exe` in `dir` attached to pseudo console `pc`.
    #[cfg(windows)]
    fn spawn_attached(
        pc: windows_sys::Win32::System::Console::HPCON,
        exe: &Path,
        dir: &Path,
    ) -> io::Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Console::HPCON;
        use windows_sys::Win32::System::Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
            InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
        };

        // The attribute list: its size first, then the list itself.
        let mut len = 0;
        // SAFETY: a size query (null list) only writes `len`.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &raw mut len) };
        let mut list = vec![0usize; len.div_ceil(size_of::<usize>())];
        let attrs = list.as_mut_ptr().cast();
        // SAFETY: `attrs` has `len` writable bytes, aligned.
        if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &raw mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: an initialized list; the value is the console handle itself.
        let set = unsafe {
            UpdateProcThreadAttribute(
                attrs,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                pc as *const std::ffi::c_void,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        // SAFETY: zeroed STARTUPINFOEXW is valid (no handles, no strings).
        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = attrs;
        // No standard handles of ours: the child's are the console's.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        let mut cmd: Vec<u16> = format!("\"{}\"", exe.display())
            .encode_utf16()
            .chain([0])
            .collect();
        let cwd: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: zeroed PROCESS_INFORMATION is an out-param.
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let made = set != 0
            // SAFETY: NUL-terminated command line and directory; `si`
            // and its list live across the call; `pi` is an out-param.
            && unsafe {
                CreateProcessW(
                    std::ptr::null(),
                    cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT,
                    std::ptr::null(),
                    cwd.as_ptr(),
                    &raw const si.StartupInfo,
                    &raw mut pi,
                )
            } != 0;
        let err = io::Error::last_os_error();
        // SAFETY: initialized above, no longer used.
        unsafe { DeleteProcThreadAttributeList(attrs) };
        if !made {
            return Err(err);
        }
        // SAFETY: handles CreateProcessW returned, owned by nothing else.
        drop(unsafe { OwnedHandle::from_raw_handle(pi.hThread) });
        // SAFETY: as above.
        Ok(unsafe { OwnedHandle::from_raw_handle(pi.hProcess) })
    }
}
