//! Time loading a work tree's git index and a typing session of queries.
//!
//! `cargo run --release -p find --example bench -- <dir> [query]`

use std::path::PathBuf;
use std::time::Instant;

#[expect(clippy::print_stdout, reason = "benchmark report")]
fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let query = args.next().unwrap_or_else(|| "srcmain".to_owned());
    if query.is_empty() {
        println!("the query must not be empty");
        return;
    }

    let t = Instant::now();
    let Some(mut files) = find::Files::open(&dir) else {
        println!("no git index under {}", dir.display());
        return;
    };
    println!("open: {:?} for {} candidates", t.elapsed(), files.len());
    if query == "--check" {
        check(&dir, &files);
        return;
    }

    // Each prefix as if typed, a character at a time (first keystroke is a
    // full scan, later ones narrow), then retyped from scratch (served by the
    // recent-query cache).
    let typed: Vec<&str> = query
        .char_indices()
        .map(|(i, c)| &query[..i + c.len_utf8()])
        .collect();
    for round in ["typed", "retyped"] {
        let mut times = Vec::new();
        for prefix in &typed {
            let t = Instant::now();
            files.search(prefix, 50);
            times.push(t.elapsed());
        }
        let total: std::time::Duration = times.iter().sum();
        println!(
            "{round} {query:?}: total {total:?}, first key {:?}, slowest {:?}",
            times[0],
            times.iter().max().copied().unwrap_or_default()
        );
    }
    // The same results again (served by the cache), with and without the
    // match positions a mention list highlights.
    let t = Instant::now();
    let n = files.search(&query, 50).paths().count();
    let plain = t.elapsed();
    let t = Instant::now();
    let marked = files.search(&query, 50).marked().count();
    println!(
        "marks for {marked} results: {:?} (without: {plain:?} for {n})",
        t.elapsed()
    );
    for hit in files.search(&query, 5).paths() {
        println!("  {hit}");
    }
}

/// Compare the listed files with `git ls-files` (cached, minus sparse-checkout
/// skips): same set, same order.
#[expect(clippy::print_stdout, reason = "benchmark report")]
fn check(dir: &std::path::Path, files: &find::Files) {
    let out = std::process::Command::new("git")
        .args(["ls-files", "-z", "--cached", "-t"])
        .current_dir(dir)
        .output()
        .expect("git runs");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut want: Vec<&str> = text
        .split_terminator('\0')
        .filter(|l| !l.starts_with("S "))
        .map(|l| &l[2..])
        .collect();
    want.dedup();
    let got: Vec<&str> = files.iter().filter(|p| !p.ends_with('/')).collect();
    let same = got == want;
    println!(
        "check: {} files, git {} files, identical: {same}",
        got.len(),
        want.len()
    );
    if !same {
        let first = got.iter().zip(&want).position(|(a, b)| a != b);
        println!("first difference at {first:?}");
    }
}
