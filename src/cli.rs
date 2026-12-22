//! Command line. `lexopt` lexes argv (`--flag=v`, `-c4`, `--`, non-UTF-8);
//! help pages are compile-time strings; a mistyped flag gets the nearest
//! known one. Errors print in the usual shape and exit with status 2.
//!
//! Parsing is pure (argv in, [`Cli`] or [`Stop`] out); the environment is
//! read by `main`.

use std::ffi::OsString;
use std::num::NonZeroU32;
use std::time::Duration;

use lexopt::{Arg, Parser, ValueExt};

use crate::ping::Ping;

/// What to run.
#[derive(Debug)]
pub(crate) enum Cli {
    Chat(Chat),
    Ping(Ping),
}

/// The chat session's options.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Chat {
    /// `-m` / `--model`.
    pub(crate) model: Option<String>,
    /// `--endpoint`: an OpenAI-compatible server (else the local echo).
    pub(crate) endpoint: Option<String>,
    /// The first message.
    pub(crate) prompt: Option<String>,
    /// `--no-history`: neither load nor save the line history.
    pub(crate) no_history: bool,
}

macro_rules! root_usage {
    () => {
        "Usage: harness [FLAGS] [SUBCOMMAND | [--] PROMPT]"
    };
}

macro_rules! ping_usage {
    () => {
        "Usage: harness ping [FLAGS] <URL>"
    };
}

const VERSION: &str = concat!("harness ", env!("CARGO_PKG_VERSION"), "\n");

pub(crate) const ROOT_HELP: &str = concat!(
    "harness ",
    env!("CARGO_PKG_VERSION"),
    "\nA small agent harness: echo chat by default, or an OpenAI-compatible endpoint.\n\n",
    root_usage!(),
    "\n
Commands:
  ping  HTTP latency check via the OS-native net client
  help  Print this message or the help of the given subcommand

Arguments:
  [PROMPT]  First chat message (after `--` to start with `ping` or `help`)

Flags:
  -m, --model <MODEL>   Model id sent to the endpoint and shown in the banner
                        [env: HARNESS_MODEL]
      --endpoint <URL>  OpenAI-compatible chat completions server
                        (`…/v1` or a full `…/chat/completions` URL)
                        [env: HARNESS_API_KEY for the bearer token]
      --no-history      Do not load or save the line history
  -h, --help            Print help
  -V, --version         Print version
"
);

pub(crate) const PING_HELP: &str = concat!(
    "HTTP latency check via the OS-native net client\n\n",
    ping_usage!(),
    "\n
Arguments:
  <URL>  URL to ping (`https://` assumed when the scheme is omitted)

Flags:
  -c, --count <COUNT>        Number of requests
                             (default: 4)
  -i, --interval <INTERVAL>  Seconds to wait between requests
                             (default: 1)
  -W, --timeout <TIMEOUT>    Per-request timeout in seconds
                             (default: 10)
  -X, --method <METHOD>      HTTP method (`GET` or `HEAD`)
                             (default: GET)
  -h, --help                 Print help
"
);

const ROOT_LONGS: &[&str] = &["model", "endpoint", "no-history", "help", "version"];
const PING_LONGS: &[&str] = &["count", "interval", "timeout", "method", "help"];

/// Why parsing stopped short of something to run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Print(&'static str),
    Fail {
        msg: String,
        tip: Option<String>,
        usage: &'static str,
    },
}

impl Stop {
    fn fail(msg: impl Into<String>, usage: &'static str) -> Self {
        Self::Fail {
            msg: msg.into(),
            tip: None,
            usage,
        }
    }

    /// Print the page or the error; the exit status.
    #[expect(clippy::print_stdout, reason = "help and version are the CLI's stdout")]
    #[expect(clippy::print_stderr, reason = "the CLI reports its own usage errors")]
    pub(crate) fn exit(self) -> u8 {
        match self {
            Self::Print(page) => {
                print!("{page}");
                0
            }
            Self::Fail { msg, tip, usage } => {
                let tip = tip.map_or_else(String::new, |t| format!("\n  tip: {t}\n"));
                eprintln!("error: {msg}\n{tip}\n{usage}\n\nFor more information, try '--help'.");
                2
            }
        }
    }
}

/// Parse `args` (without the program name).
pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, Stop> {
    root(&mut Parser::from_args(args))
}

fn root(p: &mut Parser) -> Result<Cli, Stop> {
    const USAGE: &str = root_usage!();
    let mut chat = Chat::default();
    loop {
        // After `--` every word is the prompt's, even `ping` or `help`.
        if let Some(mut raw) = p.try_raw_args()
            && raw.peek().is_some_and(|a| a == "--")
        {
            raw.next();
            for v in raw {
                if chat.prompt.is_some() {
                    return Err(unexpected(&Arg::Value(v), ROOT_LONGS, USAGE));
                }
                chat.prompt = Some(v.string().map_err(|e| Stop::fail(e.to_string(), USAGE))?);
            }
            break;
        }
        let Some(arg) = p.next().map_err(|e| Stop::fail(e.to_string(), USAGE))? else {
            break;
        };
        match arg {
            Arg::Short('m') | Arg::Long("model") => chat.model = Some(string(p, "--model", USAGE)?),
            Arg::Long("endpoint") => {
                let raw = string(p, "--endpoint", USAGE)?;
                let url = raw.trim();
                if url.is_empty() || url.ends_with("://") {
                    return Err(invalid("--endpoint", &raw, &"expected a URL", USAGE));
                }
                chat.endpoint = Some(with_scheme(url));
            }
            Arg::Long("no-history") => chat.no_history = true,
            Arg::Short('h') | Arg::Long("help") => return Err(Stop::Print(ROOT_HELP)),
            Arg::Short('V') | Arg::Long("version") => return Err(Stop::Print(VERSION)),
            Arg::Value(v) if chat.prompt.is_none() && v == "ping" => return ping(p).map(Cli::Ping),
            Arg::Value(v) if chat.prompt.is_none() && v == "help" => return Err(help(p)),
            Arg::Value(v) if chat.prompt.is_none() => {
                chat.prompt = Some(v.string().map_err(|e| Stop::fail(e.to_string(), USAGE))?);
            }
            other => return Err(unexpected(&other, ROOT_LONGS, USAGE)),
        }
    }
    Ok(Cli::Chat(chat))
}

/// `help [SUBCOMMAND]`: that subcommand's page, or the root one.
fn help(p: &mut Parser) -> Stop {
    const USAGE: &str = "Usage: harness help [SUBCOMMAND]";
    let mut page = None;
    loop {
        match p.next() {
            Ok(None) => return Stop::Print(page.unwrap_or(ROOT_HELP)),
            Ok(Some(Arg::Value(v))) if page.is_none() && v == "ping" => page = Some(PING_HELP),
            Ok(Some(Arg::Value(v))) if page.is_none() && v == "help" => page = Some(ROOT_HELP),
            Ok(Some(other)) => return unexpected(&other, &[], USAGE),
            Err(e) => return Stop::fail(e.to_string(), USAGE),
        }
    }
}

fn ping(p: &mut Parser) -> Result<Ping, Stop> {
    const USAGE: &str = ping_usage!();
    let mut url = None;
    let mut ping = Ping {
        url: String::new(),
        count: NonZeroU32::MIN.saturating_add(3),
        interval: Duration::from_secs(1),
        timeout: Duration::from_secs(10),
        method: net::Method::GET,
    };
    while let Some(arg) = p.next().map_err(|e| Stop::fail(e.to_string(), USAGE))? {
        match arg {
            Arg::Short('c') | Arg::Long("count") => {
                let raw = string(p, "--count", USAGE)?;
                ping.count = raw
                    .parse()
                    .map_err(|e| invalid("--count", &raw, &e, USAGE))?;
            }
            Arg::Short('i') | Arg::Long("interval") => {
                ping.interval = duration(p, "--interval", USAGE)?;
            }
            Arg::Short('W') | Arg::Long("timeout") => {
                let raw = string(p, "--timeout", USAGE)?;
                // At least a millisecond, and a deadline the clock can hold
                // (past it the client would run with none).
                ping.timeout = seconds(&raw)
                    .filter(|t| {
                        *t >= Duration::from_millis(1) && rt::now().checked_add(*t).is_some()
                    })
                    .ok_or_else(|| {
                        invalid(
                            "--timeout",
                            &raw,
                            &"expected seconds, at least 0.001",
                            USAGE,
                        )
                    })?;
            }
            Arg::Short('X') | Arg::Long("method") => {
                let raw = string(p, "--method", USAGE)?;
                ping.method = method(&raw)
                    .ok_or_else(|| invalid("--method", &raw, &"use GET or HEAD", USAGE))?;
            }
            Arg::Short('h') | Arg::Long("help") => return Err(Stop::Print(PING_HELP)),
            Arg::Value(v) if url.is_none() => {
                url = Some(v.string().map_err(|e| Stop::fail(e.to_string(), USAGE))?);
            }
            other => return Err(unexpected(&other, PING_LONGS, USAGE)),
        }
    }
    // A blank URL or a bare scheme names no host: as good as none.
    let url = url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty() && !u.ends_with("://"))
        .ok_or_else(|| {
            Stop::fail(
                "the following required arguments were not provided:\n  <URL>",
                USAGE,
            )
        })?;
    ping.url = with_scheme(url);
    Ok(ping)
}

/// `GET` or `HEAD`, in any case.
fn method(raw: &str) -> Option<net::Method> {
    let raw = raw.trim();
    [net::Method::GET, net::Method::HEAD]
        .into_iter()
        .find(|m| m.as_str().eq_ignore_ascii_case(raw))
}

/// `url` with `https://` in front when it names no scheme.
fn with_scheme(url: &str) -> String {
    if url.contains("://") {
        url.to_owned()
    } else {
        format!("https://{url}")
    }
}

/// The flag's value as UTF-8.
fn string(p: &mut Parser, flag: &str, usage: &'static str) -> Result<String, Stop> {
    p.value()
        .and_then(ValueExt::string)
        .map_err(|e| Stop::fail(format!("{flag}: {e}"), usage))
}

fn duration(p: &mut Parser, flag: &str, usage: &'static str) -> Result<Duration, Stop> {
    let raw = string(p, flag, usage)?;
    seconds(&raw).ok_or_else(|| invalid(flag, &raw, &"expected seconds, e.g. 1 or 0.5", usage))
}

fn invalid(flag: &str, raw: &str, why: &dyn std::fmt::Display, usage: &'static str) -> Stop {
    Stop::fail(format!("invalid value '{raw}' for '{flag}': {why}"), usage)
}

/// Decimal seconds (`2`, `0.5`, `.25`; up to nanoseconds) as a [`Duration`];
/// `None` for anything else (signs, exponents, `inf`, overflow).
pub(crate) fn seconds(s: &str) -> Option<Duration> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if (int.is_empty() && frac.is_empty()) || !digits(int) || !digits(frac) || frac.len() > 9 {
        return None;
    }
    let secs = if int.is_empty() { 0 } else { int.parse().ok()? };
    let nanos = frac
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0, |n, b| n * 10 + u32::from(b - b'0'));
    Some(Duration::new(secs, nanos))
}

/// `unexpected argument` with the nearest known long flag as a tip.
fn unexpected(arg: &Arg<'_>, longs: &[&str], usage: &'static str) -> Stop {
    let (shown, tip) = match arg {
        Arg::Long(name) => {
            let near = longs
                .iter()
                .map(|known| (distance(name, known), known))
                .filter(|&(d, known)| d <= 2 && d < known.len())
                .min_by_key(|&(d, _)| d);
            let tip = near.map(|(_, known)| format!("a similar argument exists: '--{known}'"));
            (format!("--{name}"), tip)
        }
        Arg::Short(c) => (format!("-{c}"), None),
        Arg::Value(v) => (v.to_string_lossy().into_owned(), None),
    };
    Stop::Fail {
        msg: format!("unexpected argument '{shown}' found"),
        tip,
        usage,
    }
}

/// Optimal string alignment distance: edits, with an adjacent swap as one.
fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    // Rows i-2, i-1, i of the edit matrix; after each row it moves to `rows[1]`.
    let mut rows = [
        vec![0; b.len() + 1],
        (0..=b.len()).collect(),
        vec![0; b.len() + 1],
    ];
    for i in 1..=a.len() {
        let [two, one, cur] = &mut rows;
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (one[j] + 1).min(cur[j - 1] + 1).min(one[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cur[j] = cur[j].min(two[j - 2] + 1);
            }
        }
        rows.rotate_left(1);
    }
    rows[1][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(argv: &[&str]) -> Result<Cli, Stop> {
        root(&mut Parser::from_args(argv))
    }

    fn chat(argv: &[&str]) -> Option<Chat> {
        match run(argv) {
            Ok(Cli::Chat(c)) => Some(c),
            _ => None,
        }
    }

    #[test]
    fn chat_flags() {
        assert_eq!(chat(&[]), Some(Chat::default()));
        assert_eq!(
            chat(&[
                "-m",
                "gpt",
                "--endpoint",
                "localhost:8080/v1",
                "--no-history",
                "hi"
            ]),
            Some(Chat {
                model: Some("gpt".into()),
                endpoint: Some("https://localhost:8080/v1".into()),
                prompt: Some("hi".into()),
                no_history: true,
            })
        );
        assert_eq!(
            chat(&["--model=x", "--endpoint=http://h/"]).map(|c| (c.model, c.endpoint)),
            Some((Some("x".into()), Some("http://h/".into())))
        );
        assert!(chat(&["--endpoint", " "]).is_none(), "blank endpoint");
        assert!(chat(&["--endpoint"]).is_none(), "missing value");
        assert!(chat(&["a", "b"]).is_none(), "one prompt");
    }

    #[test]
    fn ping_values_are_checked_where_parsed() {
        let parse = |argv: &[&str]| match run(argv) {
            Ok(Cli::Ping(p)) => Some((p.url, p.method, p.count.get())),
            _ => None,
        };
        assert_eq!(
            parse(&["ping", "-X", "head", "-c", "2", " example.com "]),
            Some(("https://example.com".to_owned(), net::Method::HEAD, 2)),
            "scheme added, method in any case"
        );
        assert_eq!(parse(&["ping", "h"]).map(|p| p.2), Some(4), "default count");
        assert_eq!(
            parse(&["ping", "http://h/"]).map(|p| p.0),
            Some("http://h/".to_owned())
        );
        assert_eq!(
            parse(&["ping", "-X", "POST", "h"]),
            None,
            "GET or HEAD only"
        );
        assert_eq!(
            parse(&["ping", "-c", "0", "h"]),
            None,
            "at least one request"
        );
        assert_eq!(
            parse(&["ping", "-W", "0", "h"]),
            None,
            "a timeout that can pass"
        );
        assert!(
            parse(&["ping", "-W", "0.001", "h"]).is_some(),
            "1 ms is enough"
        );
        assert!(parse(&["ping", " "]).is_none(), "blank");
        assert!(parse(&["ping", "https://"]).is_none(), "scheme only");
        assert!(
            parse(&["ping", "-W", "18446744073709551615", "h"]).is_none(),
            "past the clock"
        );
        assert!(parse(&["ping", "-W", "86400", "h"]).is_some());
    }

    #[test]
    fn dashdash_makes_command_names_a_prompt() {
        let prompt = |argv: &[&str]| chat(argv).and_then(|c| c.prompt);
        assert_eq!(prompt(&["--", "ping"]).as_deref(), Some("ping"));
        assert_eq!(prompt(&["-m", "x", "--", "help"]).as_deref(), Some("help"));
        assert_eq!(prompt(&["--", "-V"]).as_deref(), Some("-V"));
        assert_eq!(prompt(&["hi", "--"]).as_deref(), Some("hi"));
        assert!(prompt(&["hi", "--", "there"]).is_none(), "one prompt");
        assert!(matches!(run(&["ping", "h"]), Ok(Cli::Ping(_))));
    }

    #[test]
    fn help_and_version() {
        let page = |argv: &[&str]| match run(argv) {
            Err(Stop::Print(page)) => Some(page),
            _ => None,
        };
        assert_eq!(page(&["help"]), Some(ROOT_HELP));
        assert_eq!(page(&["--help"]), Some(ROOT_HELP));
        assert_eq!(page(&["help", "ping"]), Some(PING_HELP));
        assert_eq!(page(&["ping", "-h"]), Some(PING_HELP));
        assert_eq!(page(&["-V"]), Some(VERSION));
        assert_eq!(page(&["help", "nope"]), None, "unknown subcommand");
        assert_eq!(page(&["help", "ping", "x"]), None, "one subcommand");
    }

    #[test]
    fn seconds_are_decimal_and_bounded() {
        let ms = Duration::from_millis;
        assert_eq!(seconds("1.5"), Some(ms(1500)));
        assert_eq!(seconds("0"), Some(Duration::ZERO));
        assert_eq!(seconds(".25"), Some(ms(250)));
        assert_eq!(seconds("2."), Some(ms(2000)));
        assert_eq!(seconds("0.000000001"), Some(Duration::from_nanos(1)));
        for bad in [
            "",
            ".",
            "-1",
            "+1",
            "1e3",
            "inf",
            "NaN",
            "1.2.3",
            "0.0000000001",
            "99999999999999999999",
        ] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn typos_get_the_nearest_flag() {
        assert_eq!(distance("modle", "model"), 1, "swap is one edit");
        assert_eq!(distance("cont", "count"), 1, "one deletion");
        assert_eq!(distance("", "help"), 4, "empty");
        assert_eq!(distance("help", "help"), 0, "same");
        assert_eq!(distance("intervl", "interval"), 1, "one insertion");
        assert_eq!(distance("method", "count"), 6, "far");
        let tip = |argv: &[&str]| match run(argv) {
            Err(Stop::Fail { tip, .. }) => tip,
            _ => None,
        };
        assert_eq!(
            tip(&["--modle"]).as_deref(),
            Some("a similar argument exists: '--model'")
        );
        assert_eq!(
            tip(&["--endpiont", "x"]).as_deref(),
            Some("a similar argument exists: '--endpoint'")
        );
        assert_eq!(
            tip(&["--no-histroy"]).as_deref(),
            Some("a similar argument exists: '--no-history'")
        );
        assert_eq!(
            tip(&["ping", "--cont", "1"]).as_deref(),
            Some("a similar argument exists: '--count'")
        );
        assert_eq!(tip(&["--zzzzzz"]), None, "nothing near");
    }

    /// Words the argv harness draws from.
    const ARGS: &[&str] = &[
        "ping",
        "help",
        "-m",
        "--model",
        "--model=x",
        "--endpoint",
        "--endpoint=h",
        "--no-history",
        "-h",
        "--help",
        "-V",
        "-c",
        "-c4",
        "--count",
        "--count=0",
        "-i",
        "-i0.5",
        "--interval",
        "-W",
        "--timeout=.25",
        "-X",
        "--method",
        "HEAD",
        "--",
        "-",
        "--modle",
        "--x=",
        "1",
        "99999999999999999999",
        "1e3",
        "https://h/",
        "://",
        "\u{e9}",
        "",
    ];

    /// Any argv parses to a command or a usage stop without panicking; a
    /// parsed ping always has its URL, a parsed endpoint is never blank.
    #[test]
    fn any_argv_parses_or_stops() {
        bolero::check!().with_type::<Vec<u8>>().for_each(|picks| {
            let argv: Vec<&str> = picks
                .iter()
                .take(8)
                .map(|&i| ARGS[usize::from(i) % ARGS.len()])
                .collect();
            match run(&argv) {
                Ok(Cli::Ping(p)) => assert!(!p.url.ends_with("://"), "{argv:?}"),
                Ok(Cli::Chat(c)) => {
                    assert!(
                        c.endpoint
                            .is_none_or(|e| !e.trim().is_empty() && !e.ends_with("://"))
                    );
                }
                Err(_) => {}
            }
        });
    }

    /// Arbitrary strings as argv, too.
    #[test]
    fn any_strings_parse_or_stop() {
        bolero::check!()
            .with_type::<Vec<String>>()
            .for_each(|argv| {
                let _ = root(&mut Parser::from_args(argv.iter()));
            });
    }

    /// What `seconds` accepts prints back (`secs.nanos`) to the same value,
    /// and every plain digit string up to `u64::MAX` is accepted.
    #[test]
    fn seconds_round_trip() {
        bolero::check!().with_type::<String>().for_each(|s| {
            if let Some(d) = seconds(s) {
                let back = format!("{}.{:09}", d.as_secs(), d.subsec_nanos());
                assert_eq!(seconds(&back), Some(d), "{s:?}");
            }
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                assert_eq!(seconds(s).is_some(), s.parse::<u64>().is_ok(), "{s:?}");
            }
        });
    }
}
