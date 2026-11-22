//! PGO training workload, run by `mise run build-pgo` between the instrumented
//! and the optimized build. It drives the hot paths the shipped binary runs:
//! `net` + `rt` against a loopback HTTP/1.1 server (sequential, 64-way
//! concurrent, large, chunked, SSE, POST, redirects, timeouts, refused
//! connections), `rt` scheduling and timers, `find` typing sessions over this
//! repository's git index, then the `harness` binary itself (help, usage
//! errors, `ping`, the REPL fed through a pipe). Code it never reaches is
//! what profile-guided optimization treats as cold and optimizes for size.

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
    let Some(mut files) = find::Files::open(&workspace()) else {
        return;
    };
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
    let run = |args: &[&str]| {
        let _ = Command::new(&harness)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    for args in [
        &["--help"][..],
        &["--version"],
        &["help", "ping"],
        &["--modle", "x"],
        &["ping", "--cont", "3"],
        &["ping", "-c", "abc", "x"],
        &["ping", "-i", "-1", "x"],
        &["ping"],
    ] {
        run(args);
    }
    let small = format!("{base}/small");
    let big = format!("{base}/big");
    run(&["ping", "-c", "50", "-i", "0", &small]);
    run(&["ping", "-c", "4", "-i", "0", "-X", "HEAD", &small]);
    run(&["ping", "-c", "3", "-i", "0", &big]);
    run(&[
        "ping",
        "-c",
        "1",
        "-i",
        "0",
        "-W",
        "0.5",
        "http://127.0.0.1:9",
    ]);
    if let Ok(mut repl) = Command::new(&harness)
        .args(["-m", "train", "first message"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(stdin) = repl.stdin.as_mut() {
            for i in 0..200 {
                let _ = writeln!(
                    stdin,
                    "line {i}: héllo wörld 你好 with @src/main.rs and more text"
                );
            }
        }
        drop(repl.stdin.take());
        let _ = repl.wait();
    }
}
