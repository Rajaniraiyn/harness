//! Size baseline for `net-ref`: the same skeleton (argv, `rt::run`, `Instant`, formatted
//! output, a 256 KiB buffer, a spawned task and a timer) on rt + std only, so
//! `net-ref - net-ref-base` is what linking net costs.

#![expect(clippy::print_stdout, clippy::print_stderr, reason = "CLI output")]

#[cfg(any(net_test_tls, not(netref_shipping)))]
compile_error!("net-ref-base must be built from bench/netref (its .cargo/config.toml)");

use std::time::{Duration, Instant};

async fn run(urls: &[String]) -> Result<(), String> {
    let t = Instant::now();
    #[expect(clippy::cast_sign_loss, reason = "i % 251 is in 0..251")]
    let upload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    let sum = rt::spawn(async move { upload.iter().map(|&b| u64::from(b)).sum::<u64>() }).await;
    rt::sleep(Duration::from_millis(1)).await;
    for (i, url) in urls.iter().enumerate() {
        if url.is_empty() {
            return Err(format!("url {i} empty"));
        }
        println!("{i}: {url} {:?}", t.elapsed());
    }
    println!("sum {sum} in {:?}", t.elapsed());
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let urls: Vec<String> = match args.as_slice() {
        [flag] if flag == "--live" => vec!["live".to_owned(); 5],
        [_, _, _, _, _] => args,
        _ => {
            eprintln!(
                "usage: net-ref-base --live | net-ref-base <get> <post> <download> <sse> <wss>"
            );
            std::process::exit(2);
        }
    };
    if let Err(err) = rt::run(run(&urls)) {
        eprintln!("net-ref-base: {err}");
        std::process::exit(1);
    }
}
