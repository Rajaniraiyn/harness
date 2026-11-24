//! Command line. `lexopt` lexes argv (`--flag=v`, `-c4`, `--`, non-UTF-8); help pages are
//! compile-time strings; a mistyped flag gets the nearest known one. Errors print in the
//! usual shape and exit with status 2. Nothing here opens a terminal or reads the
//! environment.

use std::{fmt, num::NonZeroU32, process::ExitCode, str::FromStr, time::Duration};

use harness::net::{Method, Url};
use lexopt::{Arg, Parser, ValueExt};

use crate::cli::ping::Ping;

/// What to run.
#[derive(Debug)]
pub(crate) enum Cli {
    Chat(Chat),
    Ping(Ping),
}

/// The chat: interactive on a terminal, one prompt per input line otherwise.
#[derive(Debug)]
pub(crate) struct Chat {
    pub(crate) model: Model,
    /// The API base of a gateway or a local server; `None` is the provider's own.
    pub(crate) base: Option<Url>,
    /// The first message; without a terminal it is the only one.
    pub(crate) prompt: Option<String>,
}

/// Which provider answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    /// Offline: the model repeats the prompt.
    Echo,
    #[cfg(feature = "anthropic")]
    Anthropic,
    #[cfg(feature = "openai")]
    OpenAi,
}

/// `echo`, or `<provider>:<name>` such as `anthropic:claude-sonnet-4-5`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    pub(crate) provider: Provider,
    pub(crate) name: String,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            provider: Provider::Echo,
            name: String::new(),
        }
    }
}

impl FromStr for Model {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (provider, name) = raw.split_once(':').unwrap_or((raw, ""));
        let provider = match provider {
            "echo" if name.is_empty() => return Ok(Self::default()),
            #[cfg(feature = "anthropic")]
            "anthropic" => Provider::Anthropic,
            #[cfg(feature = "openai")]
            "openai" => Provider::OpenAi,
            _ => return Err("expected `echo` or `<provider>:<model>`"),
        };
        if name.is_empty() {
            return Err("the provider needs a model name after the colon");
        }
        Ok(Self {
            provider,
            name: name.to_owned(),
        })
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.provider {
            Provider::Echo => f.write_str("echo"),
            #[cfg(feature = "anthropic")]
            Provider::Anthropic => write!(f, "anthropic:{}", self.name),
            #[cfg(feature = "openai")]
            Provider::OpenAi => write!(f, "openai:{}", self.name),
        }
    }
}

macro_rules! root_usage {
    () => {
        "Usage: harness [-m --model <MODEL>] [--base <URL>] [SUBCOMMAND | [--] PROMPT]"
    };
}

macro_rules! ping_usage {
    () => {
        "Usage: harness ping [FLAGS] <URL>"
    };
}

const VERSION: &str = concat!("harness ", env!("CARGO_PKG_VERSION"), "\n");

const ROOT_HELP: &str = concat!(
    "harness ",
    env!("CARGO_PKG_VERSION"),
    "\nA small Rust harness: chat with a model that can run commands and edit files.\n\n",
    root_usage!(),
    "\n
Commands:
  ping  HTTP latency check via the OS-native net client
  help  Print this message or the help of the given subcommand

Arguments:
  [PROMPT]  First chat message (after `--` to start with `ping` or `help`).
            Without a terminal it is the only one; with no PROMPT, every line
            of standard input is one.

Flags:
  -m, --model <MODEL>  `echo`, `anthropic:<model>` or `openai:<model>`
                       (default: echo)
      --base <URL>     API base URL: a gateway, or a local OpenAI-compatible
                       server (no key is sent to a loopback address)
  -h, --help           Print help
  -V, --version        Print version

The API key is read when a request is made, from ANTHROPIC_API_KEY or
OPENAI_API_KEY. No other environment variable is read.
"
);

const PING_HELP: &str = concat!(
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

const ROOT_LONGS: &[&str] = &["model", "base", "help", "version"];
const PING_LONGS: &[&str] = &["count", "interval", "timeout", "method", "help"];

/// Why parsing stopped short of something to run.
#[derive(Debug)]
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

    #[expect(clippy::print_stdout, reason = "help and version are the CLI's stdout")]
    #[expect(clippy::print_stderr, reason = "the CLI reports its own usage errors")]
    fn exit(self) -> ExitCode {
        match self {
            Self::Print(page) => {
                print!("{page}");
                ExitCode::SUCCESS
            }
            Self::Fail { msg, tip, usage } => {
                let tip = tip.map_or_else(String::new, |t| format!("\n  tip: {t}\n"));
                eprintln!("error: {msg}\n{tip}\n{usage}\n\nFor more information, try '--help'.");
                ExitCode::from(2)
            }
        }
    }
}

/// Parses `std::env::args_os`; `Err` carries the exit status of a help page, the version or
/// a usage error (already printed).
pub(crate) fn parse() -> Result<Cli, ExitCode> {
    root(&mut Parser::from_env()).map_err(Stop::exit)
}

fn root(p: &mut Parser) -> Result<Cli, Stop> {
    const USAGE: &str = root_usage!();
    let mut model = None;
    let mut base = None;
    let mut prompt = None;
    loop {
        // After `--` every word is the prompt's, even `ping` or `help`.
        if let Some(mut raw) = p.try_raw_args()
            && raw.peek().is_some_and(|a| a == "--")
        {
            raw.next();
            for v in raw {
                if prompt.is_some() {
                    return Err(unexpected(&Arg::Value(v), ROOT_LONGS, USAGE));
                }
                prompt = Some(v.string().map_err(|e| Stop::fail(e.to_string(), USAGE))?);
            }
            break;
        }
        let Some(arg) = p.next().map_err(|e| Stop::fail(e.to_string(), USAGE))? else {
            break;
        };
        match arg {
            Arg::Short('m') | Arg::Long("model") => {
                let raw = string(p, "--model", USAGE)?;
                model = Some(
                    raw.parse::<Model>()
                        .map_err(|e| invalid("--model", &raw, &e, USAGE))?,
                );
            }
            Arg::Long("base") => {
                let raw = string(p, "--base", USAGE)?;
                base = Some(
                    raw.parse::<Url>()
                        .map_err(|e| invalid("--base", &raw, &e, USAGE))?,
                );
            }
            Arg::Short('h') | Arg::Long("help") => return Err(Stop::Print(ROOT_HELP)),
            Arg::Short('V') | Arg::Long("version") => return Err(Stop::Print(VERSION)),
            Arg::Value(v) if prompt.is_none() && v == "ping" => return ping(p).map(Cli::Ping),
            Arg::Value(v) if prompt.is_none() && v == "help" => return Err(help(p)),
            Arg::Value(v) if prompt.is_none() => {
                prompt = Some(v.string().map_err(|e| Stop::fail(e.to_string(), USAGE))?);
            }
            other => return Err(unexpected(&other, ROOT_LONGS, USAGE)),
        }
    }
    let model: Model = model.unwrap_or_default();
    if base.is_some() && model.provider == Provider::Echo {
        return Err(Stop::fail(
            "--base needs an `anthropic:` or `openai:` model",
            USAGE,
        ));
    }
    Ok(Cli::Chat(Chat {
        model,
        base,
        prompt,
    }))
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
        method: Method::Get,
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
                        *t >= Duration::from_millis(1)
                            && std::time::Instant::now().checked_add(*t).is_some()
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
fn method(raw: &str) -> Option<Method> {
    let raw = raw.trim();
    [Method::Get, Method::Head]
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

fn invalid(flag: &str, raw: &str, why: &dyn fmt::Display, usage: &'static str) -> Stop {
    Stop::fail(format!("invalid value '{raw}' for '{flag}': {why}"), usage)
}

/// Decimal seconds (`2`, `0.5`, `.25`; up to nanoseconds) as a [`Duration`];
/// `None` for anything else (signs, exponents, `inf`, overflow).
fn seconds(s: &str) -> Option<Duration> {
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

    #[test]
    fn ping_values_are_checked_where_parsed() {
        let parse = |argv: &[&str]| match root(&mut Parser::from_args(argv)) {
            Ok(Cli::Ping(p)) => Some((p.url, p.method, p.count.get())),
            _ => None,
        };
        assert_eq!(
            parse(&["ping", "-X", "head", "-c", "2", " example.com "]),
            Some(("https://example.com".to_owned(), Method::Head, 2)),
            "scheme added, method in any case"
        );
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
    }

    #[test]
    fn dashdash_makes_command_names_a_prompt() {
        let prompt = |argv: &[&str]| match root(&mut Parser::from_args(argv)) {
            Ok(Cli::Chat(chat)) => chat.prompt,
            _ => None,
        };
        assert_eq!(prompt(&["--", "ping"]).as_deref(), Some("ping"));
        assert_eq!(
            prompt(&["-m", "echo", "--", "help"]).as_deref(),
            Some("help")
        );
        assert_eq!(prompt(&["--", "-V"]).as_deref(), Some("-V"));
        assert_eq!(prompt(&["hi", "--"]).as_deref(), Some("hi"));
        assert!(prompt(&["hi", "--", "there"]).is_none(), "one prompt");
        assert!(matches!(
            root(&mut Parser::from_args(&["ping", "h"])),
            Ok(Cli::Ping(_))
        ));
    }

    #[test]
    fn help_names_one_known_subcommand() {
        let page = |argv: &[&str]| match root(&mut Parser::from_args(argv)) {
            Err(Stop::Print(page)) => Some(page),
            _ => None,
        };
        assert_eq!(page(&["help"]), Some(ROOT_HELP));
        assert_eq!(page(&["help", "ping"]), Some(PING_HELP));
        assert_eq!(page(&["help", "nope"]), None, "unknown subcommand");
        assert_eq!(page(&["help", "ping", "x"]), None, "one subcommand");
        assert_eq!(page(&["-h"]), Some(ROOT_HELP));
        assert_eq!(page(&["-V"]), Some(VERSION));
    }

    #[test]
    fn help_names_no_environment_knob_but_the_keys() {
        assert!(!ROOT_HELP.contains("HARNESS_MODEL"), "the old knob is gone");
        assert!(ROOT_HELP.contains("ANTHROPIC_API_KEY"));
        assert!(ROOT_HELP.contains("OPENAI_API_KEY"));
    }

    #[test]
    fn ping_needs_a_host_and_a_holdable_timeout() {
        let ok = |argv: &[&str]| matches!(root(&mut Parser::from_args(argv)), Ok(Cli::Ping(_)));
        assert!(!ok(&["ping", " "]), "blank");
        assert!(!ok(&["ping", "https://"]), "scheme only");
        assert!(
            !ok(&["ping", "-W", "18446744073709551615", "h"]),
            "past the clock"
        );
        assert!(ok(&["ping", "-W", "86400", "h"]));
    }

    #[test]
    fn models_are_echo_or_provider_and_name() {
        assert_eq!("echo".parse(), Ok(Model::default()));
        assert!("echo:x".parse::<Model>().is_err(), "echo has no name");
        assert!(
            "gpt".parse::<Model>().is_err(),
            "a bare name has no provider"
        );
        assert!("nope:x".parse::<Model>().is_err(), "unknown provider");
        #[cfg(feature = "anthropic")]
        {
            let model: Model = "anthropic:claude-x".parse().unwrap();
            assert_eq!(
                (model.provider, model.name.as_str()),
                (Provider::Anthropic, "claude-x")
            );
            assert_eq!(model.to_string(), "anthropic:claude-x");
            assert!("anthropic:".parse::<Model>().is_err(), "a name is needed");
        }
        #[cfg(feature = "openai")]
        {
            let model: Model = "openai:llama3:8b".parse().unwrap();
            assert_eq!(model.name, "llama3:8b", "only the first colon splits");
        }
    }

    #[cfg(all(feature = "anthropic", feature = "openai"))]
    #[test]
    fn base_belongs_to_a_remote_provider() {
        let chat = |argv: &[&str]| match root(&mut Parser::from_args(argv)) {
            Ok(Cli::Chat(chat)) => Some(chat),
            _ => None,
        };
        let parsed = chat(&["-m", "openai:m", "--base", "http://localhost:8080/v1"]).unwrap();
        assert_eq!(parsed.base.unwrap().host(), "localhost");
        assert!(chat(&["--base", "http://h/"]).is_none(), "echo has no API");
        assert!(
            chat(&["-m", "openai:m", "--base", "nope"]).is_none(),
            "a URL"
        );
        assert!(chat(&["-m", "bare"]).is_none());
    }

    #[test]
    fn seconds_are_decimal_and_bounded() {
        let ms = Duration::from_millis;
        assert_eq!(seconds("1.5"), Some(ms(1500)), "decimal");
        assert_eq!(seconds("0"), Some(Duration::ZERO), "zero");
        assert_eq!(seconds(".25"), Some(ms(250)), "leading dot");
        assert_eq!(seconds("2."), Some(ms(2000)), "trailing dot");
        assert_eq!(
            seconds("0.000000001"),
            Some(Duration::from_nanos(1)),
            "nanos"
        );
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

    /// xorshift64: deterministic, so a failure names a reproducible input.
    fn rng(mut s: u64) -> impl FnMut() -> u64 {
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    /// Any argv parses to a command or a usage stop without panicking, and a parsed ping
    /// always has its URL.
    #[test]
    fn any_argv_parses_or_stops() {
        const ARGS: &[&str] = &[
            "ping",
            "help",
            "-m",
            "--model",
            "--model=echo",
            "--base",
            "--base=http://h/",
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
            "\u{e9}",
            "",
        ];
        let mut rnd = rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..20_000 {
            let argv: Vec<&str> = (0..rnd() % 7)
                .map(|_| ARGS[(rnd() % ARGS.len() as u64) as usize])
                .collect();
            if let Ok(Cli::Ping(ping)) = root(&mut Parser::from_args(&argv)) {
                assert!(!ping.url.ends_with("://"), "{argv:?}");
            }
        }
    }

    /// What `seconds` accepts prints back (`secs.nanos`) to the same value, and every plain
    /// digit string up to `u64::MAX` is accepted.
    #[test]
    fn seconds_round_trip() {
        let mut rnd = rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..20_000 {
            let s: String = (0..rnd() % 24)
                .map(|_| b"0123456789.-+e "[(rnd() % 15) as usize] as char)
                .collect();
            if let Some(d) = seconds(&s) {
                let back = format!("{}.{:09}", d.as_secs(), d.subsec_nanos());
                assert_eq!(seconds(&back), Some(d), "{s:?}");
            }
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                assert_eq!(seconds(&s).is_some(), s.parse::<u64>().is_ok(), "{s:?}");
            }
        }
    }

    #[test]
    fn typos_get_the_nearest_flag() {
        assert_eq!(distance("modle", "model"), 1, "swap is one edit");
        assert_eq!(distance("cont", "count"), 1, "one deletion");
        assert_eq!(distance("", "help"), 4, "empty");
        assert_eq!(distance("help", "help"), 0, "same");
        assert_eq!(distance("intervl", "interval"), 1, "one insertion");
        assert_eq!(distance("tiemout", "timeout"), 1, "swap");
        assert_eq!(distance("method", "count"), 6, "far");
        let tip = |longs, name| match unexpected(&Arg::Long(name), longs, "") {
            Stop::Fail { tip, .. } => tip,
            Stop::Print(_) => None,
        };
        assert_eq!(
            tip(PING_LONGS, "cont").as_deref(),
            Some("a similar argument exists: '--count'"),
            "near"
        );
        assert_eq!(
            tip(ROOT_LONGS, "modle").as_deref(),
            Some("a similar argument exists: '--model'"),
        );
        assert_eq!(tip(PING_LONGS, "zzzzzz"), None, "nothing near");
    }
}
