//! `harness ping` — HTTP RTT probe using [`net::Client`].

use std::process::ExitCode;
use std::time::{Duration, Instant};

use net::{Client, Method, Request};
use usage_rs::{Args, RunAsync};

/// HTTP ping a URL with the OS-native networking stack.
#[derive(Args, Debug)]
pub(crate) struct Ping {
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

    #[expect(clippy::print_stderr, reason = "CLI error output")]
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
    #[expect(clippy::print_stdout, reason = "CLI output")]
    async fn run_inner(self) -> Result<(), String> {
        if self.count == 0 {
            return Err("--count must be >= 1".into());
        }
        let method = parse_method(&self.method)?;
        let url = normalize_url(&self.url);
        let timeout = seconds("--timeout", self.timeout)?.max(Duration::from_millis(1));
        let interval = seconds("--interval", self.interval)?;

        let client = Client::builder()
            .user_agent(format!("harness-ping/{}", env!("CARGO_PKG_VERSION")))
            .timeout(timeout)
            .build()
            .map_err(|e| e.to_string())?;

        println!("PING {url} ({method})");

        let mut ok = 0u32;
        let mut min = Duration::MAX;
        let mut sum = Duration::ZERO;
        let mut max = Duration::ZERO;

        for i in 1..=self.count {
            let req = Request::new(method.clone(), url.clone());

            let start = Instant::now();
            match client.send(req).await {
                Ok(resp) => {
                    let status = resp.status;
                    let ttfb = start.elapsed();
                    // A probe counts once its whole body arrived; bytes are
                    // counted as they stream, nothing is buffered.
                    let mut body = resp.into_body();
                    let mut bytes = 0usize;
                    let mut failed = None;
                    while let Some(chunk) = body.next_chunk().await {
                        match chunk {
                            Ok(c) => bytes += c.len(),
                            Err(err) => {
                                failed = Some(err);
                                break;
                            }
                        }
                    }
                    let total = start.elapsed();
                    let shown = if method == Method::HEAD {
                        String::new()
                    } else {
                        format!(" bytes={bytes}")
                    };
                    if let Some(err) = failed {
                        println!(
                            "  {i}: status={status} ttfb={} total={}{shown} error={err}",
                            fmt_dur(ttfb),
                            fmt_dur(total),
                        );
                    } else {
                        ok += 1;
                        min = min.min(ttfb);
                        sum += ttfb;
                        max = max.max(ttfb);
                        println!(
                            "  {i}: status={status} ttfb={} total={}{shown}",
                            fmt_dur(ttfb),
                            fmt_dur(total),
                        );
                    }
                }
                Err(err) => {
                    println!("  {i}: error={err}");
                }
            }

            if i < self.count && !interval.is_zero() {
                rt::sleep(interval).await;
            }
        }

        let loss = self.count - ok;
        let count = u128::from(self.count);
        let loss_pct = fixed((1000 * u128::from(loss) + count / 2) / count, 1);
        println!("--- {url} ping statistics ---");
        println!(
            "{tx} requests transmitted, {ok} received, {loss_pct}% loss",
            tx = self.count,
        );

        if ok == 0 {
            return Err("all requests failed".into());
        }
        println!(
            "ttfb min/avg/max = {}/{}/{}",
            fmt_dur(min),
            fmt_dur(sum / ok),
            fmt_dur(max)
        );
        Ok(())
    }
}

/// A non-negative, finite number of seconds that fits a [`Duration`].
fn seconds(flag: &str, secs: f64) -> Result<Duration, String> {
    if !secs.is_finite() || secs < 0.0 {
        return Err(format!("{flag} must be a finite number of seconds >= 0"));
    }
    Duration::try_from_secs_f64(secs).map_err(|_| format!("{flag} is too large"))
}

fn parse_method(raw: &str) -> Result<Method, String> {
    let upper = raw.trim().to_ascii_uppercase();
    match Method::from_bytes(upper.as_bytes()) {
        Ok(m) if m == Method::GET || m == Method::HEAD => Ok(m),
        _ => Err(format!("unsupported method '{upper}' (use GET or HEAD)")),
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

/// Milliseconds with 3 / 2 / 1 decimals below 1 / 100 ms / above, rounded half
/// up. Integer fixed point: float `Display` would link the float formatter.
fn fmt_dur(d: Duration) -> String {
    let us = d.as_micros();
    let (scale, places) = match us {
        0..1_000 => (1, 3),
        1_000..100_000 => (10, 2),
        _ => (100, 1),
    };
    let mut s = fixed((us + scale / 2) / scale, places);
    s.push_str("ms");
    s
}

/// `n / 10^places` with exactly `places` decimals.
fn fixed(n: u128, places: u32) -> String {
    let unit = 10u128.pow(places);
    format!("{}.{:0w$}", n / unit, n % unit, w = places as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_validated_not_panicked_on() {
        assert_eq!(seconds("-W", 1.5), Ok(Duration::from_millis(1500)));
        assert_eq!(seconds("-i", 0.0), Ok(Duration::ZERO));
        for bad in [f64::INFINITY, f64::NAN, -1.0, 1e300] {
            assert!(seconds("-W", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_print_like_ping() {
        let us = Duration::from_micros;
        assert_eq!(fmt_dur(us(0)), "0.000ms");
        assert_eq!(fmt_dur(us(999)), "0.999ms");
        assert_eq!(fmt_dur(us(1_234)), "1.23ms");
        assert_eq!(fmt_dur(us(1_235)), "1.24ms");
        assert_eq!(fmt_dur(us(99_994)), "99.99ms");
        assert_eq!(fmt_dur(us(99_995)), "100.00ms");
        assert_eq!(fmt_dur(us(123_456)), "123.5ms");
        assert_eq!(fixed(333, 1), "33.3");
        assert_eq!(fixed(5, 3), "0.005");
    }
}
