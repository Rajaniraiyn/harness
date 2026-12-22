//! Typing benchmark over a synthetic ~120k-entry index.
//!
//! `cargo run --release -p find --features testing --example bench [files]`
//!
//! Generates a deterministic tree, writes it as a v2 index, parses it, then
//! types each query character by character (narrowing as a user would),
//! types it again (recent cache), and reports per-keystroke times.
#![expect(clippy::print_stdout, reason = "a benchmark reports on stdout")]
#![expect(
    clippy::disallowed_methods,
    reason = "a benchmark reads the wall clock and its arguments"
)]

use std::time::{Duration, Instant};

const WORDS: [&str; 40] = [
    "src", "lib", "core", "util", "net", "http", "server", "client", "config", "test", "tests",
    "docs", "api", "model", "view", "render", "paint", "input", "main", "index", "registry",
    "sources", "git", "cache", "store", "auth", "user", "session", "parser", "lexer", "token",
    "ast", "types", "codegen", "runtime", "task", "queue", "timer", "io", "fs",
];
const EXTS: [&str; 8] = [".rs", ".md", ".toml", ".json", ".ts", ".py", ".txt", ".c"];

fn main() {
    let files: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(110_000);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as usize
    };
    // A tree like a large monorepo: folders grow out of earlier folders,
    // files land in random folders (about 1 folder per 12 files).
    let mut dirs: Vec<String> = vec![String::new()];
    while dirs.len() < files / 12 {
        let parent = dirs[next() % dirs.len()].clone();
        if parent.matches('/').count() >= 6 {
            continue;
        }
        let mut d = parent;
        d.push_str(WORDS[next() % WORDS.len()]);
        if next() % 3 == 0 {
            d.push('_');
            d.push_str(WORDS[next() % WORDS.len()]);
        }
        d.push('/');
        dirs.push(d);
    }
    let mut paths = Vec::with_capacity(files);
    while paths.len() < files {
        let mut p = dirs[next() % dirs.len()].clone();
        p.push_str(WORDS[next() % WORDS.len()]);
        p.push_str(&(next() % 700).to_string());
        p.push_str(EXTS[next() % EXTS.len()]);
        paths.push(p);
    }
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let t = Instant::now();
    let data = find::testing::index(&refs);
    let write = t.elapsed();
    let t = Instant::now();
    let mut f = find::Files::parse(&data, find::Hash::Sha1, "").expect("valid index");
    let parse = t.elapsed();
    println!(
        "index {} KiB, {} candidates: write {write:?}, parse {parse:?}",
        data.len() / 1024,
        f.len()
    );
    let queries = [
        "mainrs",
        "src/main",
        "registryindex",
        "cfgtoml",
        "paintview",
        "ttq",
        "README",
    ];
    // Machine baseline: one byte-compare pass over every candidate path
    // (what any scan must at least cost here; CPU frequency scaling shows up).
    let t = Instant::now();
    let n = f
        .iter()
        .filter(|p| std::hint::black_box(p.as_bytes()).contains(&b'R'))
        .count();
    println!("baseline byte scan of all paths: {:.2?} ({n})", t.elapsed());
    let mut all = Vec::new();
    for q in queries {
        let mut times = Vec::new();
        let mut hits = 0;
        for end in q.char_indices().map(|(i, c)| i + c.len_utf8()) {
            let t = Instant::now();
            hits = f.search(&q[..end], 50).len();
            times.push(t.elapsed());
        }
        let t = Instant::now();
        for end in q.char_indices().map(|(i, c)| i + c.len_utf8()) {
            std::hint::black_box(f.search(&q[..end], 50));
        }
        let cached = t.elapsed() / q.len() as u32;
        let first = times[0];
        let max = times.iter().max().copied().unwrap_or_default();
        let mean = times.iter().sum::<Duration>() / times.len() as u32;
        println!(
            "{q:>14}: first key {first:>10.2?}  mean {mean:>10.2?}  max {max:>10.2?}  retyped {cached:>8.2?}  ({hits} hits)"
        );
        all.extend(times);
        // Leave the query, as a user accepting a mention would.
        f.search("", 50);
    }
    all.sort();
    println!(
        "per keystroke over {} keys: median {:.2?}, p90 {:.2?}, max {:.2?}",
        all.len(),
        all[all.len() / 2],
        all[all.len() * 9 / 10],
        all[all.len() - 1]
    );
}
