//! Long-soak leak diagnosis for `net` (see `bench/src/agent.rs` `soak`): the same mix of
//! streamed turns, tool GETs, WebSocket cycles, stale closes and idle gaps, with each
//! kind switchable, measured from inside the process.
//!
//! `soak [turns] [mix] [sample]`, mix letters: `S` streams, `T` tool GETs every 25,
//! `W` WebSocket cycle every 40, `C` stale close every 50, `I` idle every 100
//! (`SOAK_IDLE_MS`, 2000). `SOAK_TRACK=1`: list live allocations made after the warm-up
//! (with symbolized stacks) and the sites of recent allocations >= 4 KB; `SOAK_TRACK=2`:
//! Rust's blocks go to a private heap, so the process heap holds only the OS's (WinHTTP,
//! SChannel) and each heap's commit / walk is attributable. Build with
//! `SOAK_SEGMENT_HEAP=1` for the product's manifest; `--features winsock` for the
//! Winsock stack. Prints a CSV row every `sample` turns (private bytes, handles, threads,
//! live / peak Rust bytes, heap allocated / committed), then handle-type, thread,
//! heap, region and size-class census to stderr.
//! The server runs as a child process (`soak server`).

#![allow(dead_code, clippy::all)]

mod agent_server;
mod alloc;
mod census;
mod server;

use std::collections::{BTreeMap, HashMap};
use std::future::poll_fn;
use std::io::{BufRead, BufReader, Write};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_core::Stream;

#[global_allocator]
static A: alloc::Counting = alloc::Counting;

const N: usize = 200;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("server") {
        return serve();
    }
    let turns: usize = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(2000);
    let mix = args.get(2).cloned().unwrap_or_else(|| "STWCI".into());
    let every: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(100);
    let idle_ms: u64 = std::env::var("SOAK_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000);
    let warm: usize = std::env::var("SOAK_WARM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(turns / 10);

    let mut child = Command::new(std::env::current_exe().expect("exe"))
        .arg("server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("server");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("base");
    let base = line.trim().to_owned();
    let ctl = Mutex::new((child.stdin.take().expect("stdin"), out));
    let stale = || {
        let mut g = ctl.lock().expect("ctl");
        writeln!(g.0, "stale").expect("ctl write");
        g.0.flush().expect("flush");
        let mut l = String::new();
        g.1.read_line(&mut l).expect("ctl read");
    };

    let runtime = rt::Runtime::new();
    let client = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .accept_invalid_certs(true)
        .build()
        .expect("client");
    let url = format!("{base}/agent/stream?ttft=0&n={N}&gap=0");
    let tool = format!("{base}/agent/tool?delay=0");
    let ws = bench::ws_target(&base).0;
    let has = |c: char| mix.contains(c);

    let mut syms = census::Symbols::new();
    println!(
        "turn,private_kb,ws_kb,handles,threads,rust_live_kb,rust_peak_kb,heap_alloc_kb,heap_commit_kb,heaps,heaps_alloc_kb,heaps_commit_kb,other_commit_kb,secs"
    );
    let t0 = Instant::now();
    let row = |i: usize| {
        let c = census::counters();
        println!(
            "{i},{},{},{},{},{},{},{},{},{},{},{},{},{:.1}",
            c.private / 1024,
            c.ws / 1024,
            c.handles,
            c.threads,
            alloc::LIVE_BYTES.load(std::sync::atomic::Ordering::Relaxed) / 1024,
            alloc::take_peak() / 1024,
            c.heap_alloc / 1024,
            c.heap_commit / 1024,
            c.heaps,
            c.heaps_alloc / 1024,
            c.heaps_commit / 1024,
            c.other_commit / 1024,
            t0.elapsed().as_secs_f64()
        );
        c
    };
    let mut warm_state = None;
    let mut end_seq = 0;
    let mut fails = 0;
    runtime.block_on(async {
        row(0);
        for i in 1..=turns {
            if has('S')
                && let Err(e) = stream(&client, &url).await
            {
                fails += 1;
                if fails < 10 {
                    eprintln!("turn {i}: stream: {e}");
                }
            }
            if has('T') && i % 25 == 0 {
                let gets = (0..4).map(|_| get(&client, &tool)).collect();
                for r in bench::agent::join_all(gets).await {
                    if let Err(e) = r {
                        fails += 1;
                        if fails < 10 {
                            eprintln!("turn {i}: tool: {e}");
                        }
                    }
                }
            }
            if has('W')
                && i % 40 == 0
                && let Err(e) = ws_cycle(&client, &ws).await
            {
                fails += 1;
                if fails < 10 {
                    eprintln!("turn {i}: ws: {e}");
                }
            }
            if has('C') && i % 50 == 0 {
                rt::sleep(Duration::from_millis(5)).await;
                stale();
            }
            if has('I') && i % 100 == 0 {
                rt::sleep(Duration::from_millis(idle_ms)).await;
            }
            if i == warm {
                warm_state = Some((
                    alloc::SEQ.load(std::sync::atomic::Ordering::Relaxed),
                    census::handles(),
                    census::threads(),
                    census::private_regions(),
                    census::heaps(),
                ));
            }
            if i == turns - turns / 20 {
                end_seq = alloc::SEQ.load(std::sync::atomic::Ordering::Relaxed);
            }
            if i % every == 0 {
                row(i);
            }
        }
        // Let everything settle like an idle agent would.
        rt::sleep(Duration::from_millis(500)).await;
    });
    eprintln!("fails {fails}");
    eprintln!(
        "== default heap walk at end\n{}",
        census::heap_walk(std::ptr::null_mut())
    );
    let ph = alloc::PRIV.load(std::sync::atomic::Ordering::Acquire);
    if !ph.is_null() {
        eprintln!("== Rust (private) heap walk at end\n{}", census::heap_walk(ph));
    }
    let Some((seq0, h0, t0s, r0, hp0)) = warm_state else {
        return;
    };
    let h1 = census::handles();
    let names = census::type_names(&h1);
    let mut names0 = census::type_names(&h0);
    names0.extend(names.clone());
    let count = |h: &BTreeMap<usize, u16>| {
        let mut m: BTreeMap<String, i64> = BTreeMap::new();
        for t in h.values() {
            *m.entry(names0.get(t).cloned().unwrap_or_else(|| format!("#{t}")))
                .or_default() += 1;
        }
        m
    };
    let (c0, c1) = (count(&h0), count(&h1));
    eprintln!("== handles by type (warm {} -> end {})", h0.len(), h1.len());
    let mut keys: Vec<&String> = c0.keys().chain(c1.keys()).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
        let (a, b) = (c0.get(k).copied().unwrap_or(0), c1.get(k).copied().unwrap_or(0));
        eprintln!("  {k:24} {a:5} -> {b:5} ({:+})", b - a);
    }
    syms.refresh();
    let t1s = census::threads();
    eprintln!("== threads (warm {} -> end {})", t0s.len(), t1s.len());
    for (tid, (start, name)) in &t1s {
        let tag = if t0s.contains_key(tid) { " " } else { "+" };
        eprintln!("  {tag} {tid:6} {:40} {}", syms.name(*start), name);
    }
    for (tid, (start, name)) in &t0s {
        if !t1s.contains_key(tid) {
            eprintln!("  - {tid:6} {:40} {}", syms.name(*start), name);
        }
    }
    let hp1 = census::heaps();
    eprintln!("== heaps (handle alloc_kb commit_kb): warm -> end");
    for (h, a, c) in &hp1 {
        let before = hp0.iter().find(|x| x.0 == *h);
        eprintln!(
            "  {h:#x} {:>8} {:>8} -> {:>8} {:>8}",
            before.map_or(0, |b| b.1 / 1024),
            before.map_or(0, |b| b.2 / 1024),
            a / 1024,
            c / 1024
        );
    }
    let r1 = census::private_regions();
    let heap_bases: Vec<usize> = hp1.iter().map(|h| h.0).collect();
    let mut grew: Vec<(i64, usize, usize, u32)> = Vec::new();
    for (b, (sz, prot)) in &r1 {
        let before = r0.get(b).map_or(0, |x| x.0);
        if *sz != before {
            grew.push((*sz as i64 - before as i64, *b, *sz, *prot));
        }
    }
    for (b, (sz, prot)) in &r0 {
        if !r1.contains_key(b) {
            grew.push((-(*sz as i64), *b, 0, *prot));
        }
    }
    grew.sort_by_key(|g| -g.0.abs());
    let total: i64 = grew.iter().map(|g| g.0).sum();
    eprintln!("== private committed regions changed: net {:+} KB", total / 1024);
    for g in grew.iter().take(25) {
        let heap = if heap_bases.contains(&g.1) { "heap" } else { "" };
        eprintln!(
            "  {:#14x} {:+8} KB now {:8} KB prot {:#x} {heap}",
            g.1,
            g.0 / 1024,
            g.2 / 1024,
            g.3
        );
    }
    if alloc::tracking() {
        let live = alloc::live_between(seq0, end_seq);
        let total: usize = live.iter().map(|l| l.size).sum();
        eprintln!(
            "== live Rust blocks allocated between warm-up and end-5%: {} blocks, {} KB",
            live.len(),
            total / 1024
        );
        let mut groups: HashMap<Vec<String>, (usize, usize)> = HashMap::new();
        for l in &live {
            let e = groups.entry(site(&mut syms, &l.frames)).or_default();
            e.0 += l.size;
            e.1 += 1;
        }
        let mut g: Vec<_> = groups.into_iter().collect();
        g.sort_by_key(|x| std::cmp::Reverse(x.1.0));
        for (fr, (bytes, n)) in g.iter().take(25) {
            eprintln!("-- {bytes} B in {n} blocks");
            for f in fr {
                eprintln!("     {f}");
            }
        }
        let n = alloc::RING_AT.load(std::sync::atomic::Ordering::Relaxed).min(alloc::RING);
        let mut big: HashMap<Vec<String>, (usize, usize)> = HashMap::new();
        for i in 0..n {
            // SAFETY: racy read of a diagnostic ring after the run.
            let (size, frames) = unsafe { (*(&raw const alloc::RING_LOG))[i] };
            let e = big.entry(site(&mut syms, &frames)).or_default();
            e.0 += size;
            e.1 += 1;
        }
        let mut g: Vec<_> = big.into_iter().collect();
        g.sort_by_key(|x| std::cmp::Reverse(x.1.1));
        eprintln!("== last {n} allocations >= {} B by site", alloc::BIG);
        for (fr, (bytes, n)) in g.iter().take(20) {
            eprintln!("-- {n} allocs, {} KB", bytes / 1024);
            for f in fr {
                eprintln!("     {f}");
            }
        }
    }
    eprintln!("== allocations per turn by size class (count, KB)");
    for c in 0..40 {
        let n = alloc::HIST[c].load(std::sync::atomic::Ordering::Relaxed);
        if n > 0 {
            let b = alloc::HIST_BYTES[c].load(std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "  <{:>9} B: {:>10.1}/turn {:>10.1} KB/turn",
                1u64 << c,
                n as f64 / turns as f64,
                b as f64 / 1024.0 / turns as f64
            );
        }
    }
    let _ = child.kill();
}

fn site(syms: &mut census::Symbols, frames: &[usize]) -> Vec<String> {
    let mut fr = Vec::new();
    let mut started = false;
    for &a in frames.iter().filter(|&&a| a != 0) {
        let s = syms.name(a);
        let plumbing = s.starts_with("alloc::")
            || s.starts_with("soak::alloc")
            || s.starts_with("__rust")
            || s.starts_with("core::")
            || s.contains("raw_vec")
            || s.starts_with("hashbrown::")
            || s.contains("GlobalAlloc")
            || s.starts_with("std::alloc")
            || s.starts_with("bytes::");
        if !started && plumbing {
            continue;
        }
        started = true;
        fr.push(s);
        if fr.len() == 8 {
            break;
        }
    }
    fr
}

async fn stream(client: &net::Client, url: &str) -> Result<usize, String> {
    let req = net::Request::post(url.to_owned())
        .header("content-type", "application/json")
        .and_then(|r| r.header("accept", "text/event-stream"))
        .expect("valid headers")
        .body(bench::agent::body());
    let res = client.send(req).await.map_err(|e| e.to_string())?;
    if !res.status.is_success() {
        return Err(format!("status {}", res.status));
    }
    let mut events = res.events();
    let mut n = 0;
    while let Some(ev) = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)).await {
        std::hint::black_box(ev.map_err(|e| e.to_string())?.data());
        n += 1;
    }
    if n != N + 1 {
        return Err(format!("short stream {n}"));
    }
    Ok(n)
}

async fn get(client: &net::Client, url: &str) -> Result<usize, String> {
    let res = client
        .send(net::Request::get(url.to_owned()))
        .await
        .map_err(|e| e.to_string())?;
    let mut body = res.body;
    let mut n = 0;
    while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        n += chunk.map_err(|e| e.to_string())?.len();
    }
    Ok(n)
}

async fn ws_cycle(client: &net::Client, url: &str) -> Result<(), String> {
    let ws = client
        .connect_ws(net::Request::get(url.to_owned()))
        .await
        .map_err(|e| e.to_string())?;
    let msg = net::WsMessage::binary(bench::WS_MSG);
    for _ in 0..bench::agent::WS_ROUNDS {
        ws.send(msg.clone()).await.map_err(|e| e.to_string())?;
        if ws.recv().await.map_err(|e| e.to_string())? != msg {
            return Err("bad echo".to_owned());
        }
    }
    ws.close(1000, "").await.map_err(|e| e.to_string())
}

/// Server child: prints the base URL, then `stale` lines on stdin close idle connections.
fn serve() {
    let base = agent_server::start();
    println!("{base}");
    std::io::stdout().flush().expect("flush");
    for line in std::io::stdin().lines() {
        let Ok(l) = line else { break };
        if l.trim() == "stale" {
            let n = agent_server::close_idle();
            println!("closed {n}");
            std::io::stdout().flush().expect("flush");
        }
    }
}
