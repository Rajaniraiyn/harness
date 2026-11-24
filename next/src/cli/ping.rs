//! `harness ping`: an HTTP round-trip probe on the public `net` contract.

use std::{
    borrow::Cow,
    num::NonZeroU32,
    time::{Duration, Instant},
};

use harness::{
    net::{Client, Config, Method, Request, Timeouts, Url},
    next, rt,
};

/// HTTP ping a URL with the OS-native networking stack (parsed in [`crate::cli::args`]).
#[derive(Debug)]
pub(crate) struct Ping {
    /// URL to ping (with a scheme: the CLI adds `https://`).
    pub(crate) url: String,
    /// Number of requests.
    pub(crate) count: NonZeroU32,
    /// Wait between requests.
    pub(crate) interval: Duration,
    /// Per-request timeout: the head deadline, and the longest the body may stall.
    pub(crate) timeout: Duration,
    /// `GET` or `HEAD`.
    pub(crate) method: Method,
}

impl Ping {
    /// Sends the probes and prints the summary.
    ///
    /// # Errors
    ///
    /// A URL or client that cannot be built, or every request failing.
    #[expect(clippy::print_stdout, reason = "ping's report is the CLI's stdout")]
    pub(crate) async fn run(self) -> Result<(), String> {
        let Self {
            url,
            method,
            count,
            interval,
            timeout,
        } = self;
        let count = count.get();
        let target: Url = url.parse().map_err(|e| format!("{url}: {e}"))?;
        let mut config = Config::default();
        config.user_agent = Cow::Borrowed(concat!("harness-ping/", env!("CARGO_PKG_VERSION")));
        let client = Client::new(config).map_err(|e| e.to_string())?;
        let timeouts = Timeouts {
            head: timeout,
            idle: Some(timeout),
        };

        println!("PING {url} ({})", method.as_str());

        let mut ok = 0u32;
        let mut min = Duration::MAX;
        let mut sum = Duration::ZERO;
        let mut max = Duration::ZERO;

        for i in 1..=count {
            let request = Request::new(method, target.clone()).timeouts(timeouts);
            let start = Instant::now();
            match client.send(request).await {
                Ok(response) => {
                    let ttfb = start.elapsed();
                    // A probe counts once its whole body arrived; bytes are counted as
                    // they stream, nothing is buffered.
                    let mut body = response.body;
                    let mut bytes = 0usize;
                    let mut failed = None;
                    while let Some(chunk) = next(&mut body).await {
                        match chunk {
                            Ok(chunk) => bytes += chunk.len(),
                            Err(error) => {
                                failed = Some(error);
                                break;
                            }
                        }
                    }
                    let total = start.elapsed();
                    let shown = if method == Method::Head {
                        String::new()
                    } else {
                        format!(" bytes={bytes}")
                    };
                    let error = failed.map_or_else(String::new, |e| format!(" error={e}"));
                    if error.is_empty() {
                        ok += 1;
                        min = min.min(ttfb);
                        sum += ttfb;
                        max = max.max(ttfb);
                    }
                    println!(
                        "  {i}: status={} ttfb={} total={}{shown}{error}",
                        response.status,
                        fmt_dur(ttfb),
                        fmt_dur(total),
                    );
                }
                Err(error) => println!("  {i}: error={error}"),
            }

            if i < count && !interval.is_zero() {
                rt::sleep(interval).await;
            }
        }

        let sent = u64::from(count);
        let loss_pct = fixed((1000 * u64::from(count - ok) + sent / 2) / sent, 1);
        println!("--- {url} ping statistics ---");
        println!("{count} requests transmitted, {ok} received, {loss_pct}% loss");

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

/// Milliseconds with 3 / 2 / 1 decimals below 1 / 100 ms / above, rounded half up. Integer
/// fixed point: float `Display` would link the float formatter, and `u128` its own formatter
/// and division helpers.
fn fmt_dur(d: Duration) -> String {
    let us = u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    let (scale, places) = match us {
        0..1_000 => (1, 3),
        1_000..100_000 => (10, 2),
        _ => (100, 1),
    };
    let mut s = fixed(us.saturating_add(scale / 2) / scale, places);
    s.push_str("ms");
    s
}

/// `n / 10^places` with exactly `places` decimals.
fn fixed(n: u64, places: u32) -> String {
    let unit = 10u64.pow(places);
    format!("{}.{:0w$}", n / unit, n % unit, w = places as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(fmt_dur(Duration::MAX), "18446744073709551.6ms", "saturates");
        assert_eq!(fixed(333, 1), "33.3");
        assert_eq!(fixed(5, 3), "0.005");
    }
}
