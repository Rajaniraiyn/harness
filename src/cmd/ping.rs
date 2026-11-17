//! `harness ping` — HTTP RTT probe using [`net::Client`].

use std::process::ExitCode;
use std::time::{Duration, Instant};

use net::{Client, Method, Request, RequestOptions};
use usage_rs::{Args, RunAsync};

/// HTTP ping a URL with the OS-native networking stack.
#[derive(Args, Debug)]
pub struct Ping {
    /// URL to ping (`https://` assumed when the scheme is omitted)
    url: String,

    /// Number of requests
    #[usage(short = 'c', long, default = "4")]
    count: u32,

    /// Seconds to wait between requests
    #[usage(short = 'i', long, default = "1")]
    interval: f64,

    /// Per-request timeout in seconds
    #[usage(short = 'W', long, default = "10")]
    timeout: f64,

    /// HTTP method (`GET` or `HEAD`)
    #[usage(short = 'X', long, default = "GET")]
    method: String,
}

impl RunAsync for Ping {
    type Output = ExitCode;

    async fn run_async(self) -> Self::Output {
        match self.run_inner().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("harness ping: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

impl Ping {
    async fn run_inner(self) -> Result<(), String> {
        if self.count == 0 {
            return Err("--count must be >= 1".into());
        }
        let method = parse_method(&self.method)?;
        let url = normalize_url(&self.url);
        let timeout = Duration::from_secs_f64(self.timeout.max(0.001));
        let interval = Duration::from_secs_f64(self.interval.max(0.0));

        let client = Client::builder()
            .user_agent(format!("harness-ping/{}", env!("CARGO_PKG_VERSION")))
            .request_timeout(timeout)
            .follow_redirects(true)
            .build()
            .map_err(|e| e.to_string())?;

        println!("PING {url} ({method})");

        let mut ok = 0u32;
        let mut rtts = Vec::with_capacity(self.count as usize);

        for i in 1..=self.count {
            let req = Request::new(method.clone(), url.clone()).options(RequestOptions {
                timeout: Some(timeout),
                ..RequestOptions::default()
            });

            let start = Instant::now();
            match client.send(req).await {
                Ok(resp) => {
                    let status = resp.status;
                    let ttfb = start.elapsed();
                    let bytes = if method == Method::HEAD {
                        0
                    } else {
                        resp.bytes().await.map(|b| b.len()).unwrap_or(0)
                    };
                    let total = start.elapsed();
                    ok += 1;
                    rtts.push(ttfb);
                    if method == Method::HEAD {
                        println!(
                            "  {i}: status={status} ttfb={} total={}",
                            fmt_dur(ttfb),
                            fmt_dur(total),
                        );
                    } else {
                        println!(
                            "  {i}: status={status} ttfb={} total={} bytes={bytes}",
                            fmt_dur(ttfb),
                            fmt_dur(total),
                        );
                    }
                }
                Err(err) => {
                    println!("  {i}: error={}", err);
                }
            }

            if i < self.count && !interval.is_zero() {
                rt::sleep(interval).await;
            }
        }

        let loss = self.count.saturating_sub(ok);
        let loss_pct = 100.0 * f64::from(loss) / f64::from(self.count);
        println!("--- {url} ping statistics ---");
        println!(
            "{tx} requests transmitted, {ok} received, {loss_pct:.1}% loss",
            tx = self.count,
        );

        if let Some((min, avg, max)) = rtt_stats(&rtts) {
            println!(
                "ttfb min/avg/max = {}/{}/{}",
                fmt_dur(min),
                fmt_dur(avg),
                fmt_dur(max)
            );
        }

        if ok == 0 {
            Err("all requests failed".into())
        } else {
            Ok(())
        }
    }
}

fn parse_method(raw: &str) -> Result<Method, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(Method::GET),
        "HEAD" => Ok(Method::HEAD),
        other => Err(format!("unsupported method '{other}' (use GET or HEAD)")),
    }
}

fn normalize_url(url: &str) -> String {
    let url = url.trim();
    if url.contains("://") {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

fn fmt_dur(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 1.0 {
        format!("{:.3}ms", ms)
    } else if ms < 100.0 {
        format!("{:.2}ms", ms)
    } else {
        format!("{:.1}ms", ms)
    }
}

fn rtt_stats(samples: &[Duration]) -> Option<(Duration, Duration, Duration)> {
    let first = *samples.first()?;
    let mut min = first;
    let mut max = first;
    let mut sum = Duration::ZERO;
    for &s in samples {
        min = min.min(s);
        max = max.max(s);
        sum += s;
    }
    let avg = sum / samples.len() as u32;
    Some((min, avg, max))
}
