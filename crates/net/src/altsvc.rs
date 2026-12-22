//! Which origins speak HTTP/3, for stacks that keep no shared Alt-Svc store
//! (`WinHTTP`, curl): a learned per-client cache (RFC 7838), with broken
//! alternatives (§2.4) remembered per network.
//!
//! The decision logic is a sans-IO [`Table`]: time (`Duration` since the
//! runtime origin), the network generation and the store's text come in as
//! arguments, so it runs unchanged under simulation and model checks.
//! [`AltSvcCache`] is the thin shell: a lock, the `rt` clock, and the file
//! loaded / saved on `rt`'s blocking lane.
//!
//! Only `h3` on the origin's own host and port counts (protocol flags dial
//! the origin authority). A valid field without usable `h3` withdraws the
//! entry, as does `clear`. A failed QUIC attempt (QUIC dialed, TCP
//! answered) penalizes the origin on that network for 5 min, doubling per
//! repeat up to `5 min << 9`; a network change voids penalties.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use http::{HeaderMap, Uri};

use crate::rtx;
use crate::util::{parse_u64, unbracket};

/// Default `ma` (RFC 7838 §3.1).
pub(crate) const DEFAULT_MAX_AGE: Duration = Duration::from_hours(24);
/// Bound on entries, withdrawn origins and broken alternatives each.
pub(crate) const CAPACITY: usize = 64;
/// File inside `ClientOptions::alt_svc_dir`.
const FILE: &str = "alt-svc.txt";
/// Largest store read.
pub(crate) const MAX_FILE: usize = 32 * 1024;
/// First penalty; doubles per repeat up to `BROKEN_BASE << BROKEN_MAX_SHIFT`.
pub(crate) const BROKEN_BASE: Duration = Duration::from_mins(5);
pub(crate) const BROKEN_MAX_SHIFT: u32 = 9;

/// What one `Alt-Svc` field value says about HTTP/3 for its origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advert {
    /// `clear`: forget all alternatives.
    Clear,
    /// `h3` on the origin's own authority, for this long.
    H3(Duration),
    /// Valid alternatives, none usable here: replaces what was known.
    Unusable,
    /// Not a valid field value: ignored.
    Invalid,
}

/// Parse one `Alt-Svc` field value for the origin `host:port`.
pub(crate) fn parse(value: &[u8], host: &str, port: u16) -> Advert {
    let value = value.trim_ascii();
    if value.eq_ignore_ascii_case(b"clear") {
        return Advert::Clear;
    }
    let mut valid = false;
    for alt in split_unquoted(value, b',') {
        let mut params = split_unquoted(alt, b';').map(<[u8]>::trim_ascii);
        let Some((proto, authority)) = params.next().and_then(split_eq) else {
            continue;
        };
        let Some((alt_host, alt_port)) = unquote(authority)
            .filter(|a| {
                a.iter()
                    .all(|&b| b.is_ascii_alphanumeric() || b"-._~%:[]".contains(&b))
            })
            .and_then(split_authority)
        else {
            continue;
        };
        // A malformed `ma` invalidates its alternative; it is not `ma=0`.
        let mut max_age = Some(DEFAULT_MAX_AGE);
        for (k, v) in params.filter_map(split_eq) {
            if k.eq_ignore_ascii_case(b"ma") {
                max_age = parse_u64(unquote(v).unwrap_or(v)).map(Duration::from_secs);
            }
        }
        let Some(max_age) =
            max_age.filter(|_| !proto.is_empty() && proto.iter().all(|&b| tchar(b)))
        else {
            continue;
        };
        valid = true;
        if proto != b"h3" || alt_port != port || !(alt_host.is_empty() || same_host(alt_host, host))
        {
            continue;
        }
        return Advert::H3(max_age);
    }
    if valid {
        Advert::Unusable
    } else {
        Advert::Invalid
    }
}

/// The verdict of every `Alt-Svc` line of one response: the first `H3`
/// wins; else the last valid one; all invalid → `Invalid`.
pub(crate) fn verdict<'a>(
    values: impl IntoIterator<Item = &'a [u8]>,
    host: &str,
    port: u16,
) -> Advert {
    let mut advert = Advert::Invalid;
    for v in values {
        match parse(v, host, port) {
            h3 @ Advert::H3(_) => return h3,
            Advert::Invalid => {}
            other => advert = other,
        }
    }
    advert
}

/// The serialized field value `parse` reads back (for round-trip checks).
#[cfg_attr(
    not(any(test, kani)),
    expect(dead_code, reason = "property checks only")
)]
pub(crate) fn serialize(advert: Advert, port: u16) -> Option<String> {
    match advert {
        Advert::Clear => Some("clear".into()),
        Advert::H3(ma) => Some(format!("h3=\":{port}\"; ma={}", ma.as_secs())),
        Advert::Unusable => Some(format!("h2=\":{port}\"")),
        Advert::Invalid => None,
    }
}

fn split_authority(a: &[u8]) -> Option<(&[u8], u16)> {
    let i = a.iter().rposition(|&b| b == b':')?;
    let port = parse_u64(&a[i + 1..]).and_then(|p| u16::try_from(p).ok())?;
    Some((&a[..i], port))
}

fn same_host(alt: &[u8], host: &str) -> bool {
    std::str::from_utf8(alt).is_ok_and(|alt| unbracket(alt).eq_ignore_ascii_case(unbracket(host)))
}

fn split_eq(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = s.iter().position(|&b| b == b'=')?;
    Some((s[..i].trim_ascii(), s[i + 1..].trim_ascii()))
}

/// `s` split at `sep` outside quoted strings (in which `\` escapes the
/// next byte, RFC 9110 §5.6.4).
pub(crate) fn split_unquoted(s: &[u8], sep: u8) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(s);
    std::iter::from_fn(move || {
        let s = rest?;
        let (mut quoted, mut escaped) = (false, false);
        for (i, &b) in s.iter().enumerate() {
            if escaped {
                escaped = false;
            } else if b == b'"' {
                quoted = !quoted;
            } else if quoted {
                escaped = b == b'\\';
            } else if b == sep {
                rest = Some(&s[i + 1..]);
                return Some(&s[..i]);
            }
        }
        rest = None;
        Some(s)
    })
}

fn unquote(v: &[u8]) -> Option<&[u8]> {
    v.strip_prefix(b"\"")?.strip_suffix(b"\"")
}

/// An RFC 9110 token character.
fn tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// An `https` origin: host (lowercase, IPv6 without brackets) and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    host: Box<str>,
    port: u16,
}

impl Origin {
    pub(crate) fn new(host: &str, port: u16) -> Self {
        Self {
            host: unbracket(host).to_ascii_lowercase().into(),
            port,
        }
    }

    fn is(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.eq_ignore_ascii_case(unbracket(host))
    }
}

/// `uri`'s host and port when it is an `https` origin.
pub(crate) fn https_origin(uri: &Uri) -> Option<(&str, u16)> {
    (uri.scheme_str() == Some("https")).then_some(())?;
    Some((uri.host()?, uri.port_u16().unwrap_or(443)))
}

/// A learned `h3` origin.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    origin: Origin,
    expiry: Duration,
    /// Seen advertised by this client (not only loaded): what a save asserts.
    observed: bool,
}

/// A broken alternative: penalized until `until` on `network`.
#[derive(Debug, Clone)]
struct Broken {
    origin: Origin,
    until: Duration,
    strikes: u32,
    network: u64,
}

/// When and on which network an HTTP/3 attempt began.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Attempt {
    pub(crate) network: u64,
    pub(crate) at: Duration,
}

/// The cache's decisions (sans-IO).
#[derive(Debug, Default, Clone)]
pub(crate) struct Table {
    h3: Vec<Entry>,
    withdrawn: Vec<Origin>,
    broken: Vec<Broken>,
    /// Changed since creation → written back.
    pub(crate) dirty: bool,
}

/// The penalty after `strikes` failures.
pub(crate) fn penalty(strikes: u32) -> Duration {
    BROKEN_BASE * (1 << strikes.saturating_sub(1).min(BROKEN_MAX_SHIFT))
}

impl Table {
    /// `host:port` serves a penalty measured on `network`.
    pub(crate) fn penalized(&self, host: &str, port: u16, now: Duration, network: u64) -> bool {
        self.broken
            .iter()
            .any(|b| b.until > now && b.network == network && b.origin.is(host, port))
    }

    /// An unexpired `h3` advertisement, not penalized on `network`.
    /// Expired entries are dropped on the way.
    pub(crate) fn knows_h3(&mut self, host: &str, port: u16, now: Duration, network: u64) -> bool {
        if self.penalized(host, port, now, network) {
            return false;
        }
        let Some(i) = self.h3.iter().position(|e| e.origin.is(host, port)) else {
            return false;
        };
        if self.h3[i].expiry > now {
            return true;
        }
        self.h3.swap_remove(i);
        self.dirty = true;
        false
    }

    /// Something is learned (lookups can skip the lock while not).
    pub(crate) fn is_empty(&self) -> bool {
        self.h3.is_empty()
    }

    /// Apply a response's verdict for `host:port`. `remember_withdrawals`:
    /// a withdrawal of an origin not in the table is still recorded (a
    /// file merge must not bring it back).
    pub(crate) fn observe(
        &mut self,
        host: &str,
        port: u16,
        advert: Advert,
        now: Duration,
        remember_withdrawals: bool,
    ) {
        let known = self.h3.iter().position(|e| e.origin.is(host, port));
        match advert {
            Advert::Invalid => {}
            Advert::H3(ma) if !ma.is_zero() => {
                let expiry = now
                    .checked_add(ma)
                    .or_else(|| now.checked_add(DEFAULT_MAX_AGE))
                    .unwrap_or(now);
                self.withdrawn.retain(|o| !o.is(host, port));
                let seen = Entry {
                    origin: Origin::new(host, port),
                    expiry,
                    observed: true,
                };
                match known {
                    Some(i) => self.h3[i] = seen,
                    None => insert(&mut self.h3, seen),
                }
                self.dirty = true;
            }
            _ => {
                if let Some(i) = known {
                    self.h3.swap_remove(i);
                } else if !remember_withdrawals {
                    return;
                }
                if !self.withdrawn.iter().any(|o| o.is(host, port)) {
                    if self.withdrawn.len() >= CAPACITY {
                        self.withdrawn.remove(0);
                    }
                    self.withdrawn.push(Origin::new(host, port));
                }
                self.dirty = true;
            }
        }
    }

    /// QUIC carried a response on the attempt's network: its penalty there ends.
    pub(crate) fn h3_worked(&mut self, host: &str, port: u16, attempt: Attempt) {
        self.broken
            .retain(|b| b.network != attempt.network || !b.origin.is(host, port));
    }

    /// The attempt fell back to TCP. Counts only on the network it began
    /// on (= `network`, the current one), and a repeat strike only for an
    /// attempt that began once the previous penalty was over.
    pub(crate) fn h3_failed(
        &mut self,
        host: &str,
        port: u16,
        attempt: Attempt,
        now: Duration,
        network: u64,
    ) {
        if network != attempt.network {
            return;
        }
        self.broken.retain(|b| b.network == network);
        if let Some(b) = self.broken.iter_mut().find(|b| b.origin.is(host, port)) {
            if b.until <= attempt.at {
                b.strikes = b.strikes.saturating_add(1);
                b.until = now.saturating_add(penalty(b.strikes));
            }
            return;
        }
        if self.broken.len() >= CAPACITY
            && let Some(oldest) = (0..self.broken.len()).min_by_key(|&i| self.broken[i].until)
        {
            self.broken.swap_remove(oldest);
        }
        self.broken.push(Broken {
            origin: Origin::new(host, port),
            until: now.saturating_add(penalty(1)),
            strikes: 1,
            network,
        });
    }

    /// Merge a finished load: what this client learned or withdrew wins.
    pub(crate) fn settle(&mut self, on_disk: Vec<Entry>) {
        fill(&mut self.h3, &self.withdrawn, on_disk);
    }

    /// The store to write: the file as it is now (`on_disk`) with this
    /// client's evidence applied.
    pub(crate) fn merged_for_save(&self, on_disk: Vec<Entry>) -> Vec<Entry> {
        let mut h3: Vec<Entry> = self.h3.iter().filter(|e| e.observed).cloned().collect();
        fill(&mut h3, &self.withdrawn, on_disk);
        h3
    }

    /// Structural invariants.
    ///
    /// # Panics
    /// When one does not hold.
    #[cfg_attr(
        not(any(test, kani)),
        expect(dead_code, reason = "tests and simulation call it")
    )]
    pub(crate) fn check(&self) {
        assert!(self.h3.len() <= CAPACITY, "entries bounded");
        assert!(self.withdrawn.len() <= CAPACITY, "withdrawn bounded");
        assert!(self.broken.len() <= CAPACITY, "broken bounded");
        for (i, e) in self.h3.iter().enumerate() {
            assert!(
                !self.h3[..i].iter().any(|p| p.origin == e.origin),
                "one entry per origin"
            );
        }
        for (i, b) in self.broken.iter().enumerate() {
            assert!(
                !self.broken[..i].iter().any(|p| p.origin == b.origin),
                "one penalty per origin"
            );
            assert!(b.strikes >= 1);
        }
    }
}

/// Add `entry`; when full, evict the soonest-expiring entry among those
/// only loaded, else among all.
fn insert(h3: &mut Vec<Entry>, entry: Entry) {
    if h3.len() >= CAPACITY
        && let Some(oldest) = (0..h3.len()).min_by_key(|&i| (h3[i].observed, h3[i].expiry))
    {
        h3.swap_remove(oldest);
    }
    h3.push(entry);
}

/// Add `on_disk` entries neither known nor withdrawn, into free slots only.
fn fill(h3: &mut Vec<Entry>, withdrawn: &[Origin], on_disk: Vec<Entry>) {
    for e in on_disk {
        if h3.len() >= CAPACITY {
            return;
        }
        if !withdrawn.contains(&e.origin) && !h3.iter().any(|k| k.origin == e.origin) {
            h3.push(e);
        }
    }
}

/// Parse a store: `https://host:port unix-expiry-secs` per line; bad,
/// expired or duplicate lines skipped; at most [`CAPACITY`] entries.
/// `now` is the runtime clock, `wall` the Unix time in seconds.
pub(crate) fn load_text(text: &[u8], now: Duration, wall: u64) -> Vec<Entry> {
    let mut out = Vec::new();
    if text.len() > MAX_FILE {
        return out;
    }
    let Ok(text) = std::str::from_utf8(text) else {
        return out;
    };
    for line in text.lines() {
        let Some((origin, secs)) = line.split_once(' ') else {
            continue;
        };
        let Some((host, port)) = origin
            .strip_prefix("https://")
            .and_then(|a| a.rsplit_once(':'))
            .and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?)))
        else {
            continue;
        };
        if host.is_empty() {
            continue;
        }
        if let Some(expiry) = parse_u64(secs.as_bytes())
            .and_then(|s| s.checked_sub(wall))
            .filter(|&left| left > 0)
            .and_then(|left| now.checked_add(Duration::from_secs(left)))
            && !out.iter().any(|e: &Entry| e.origin.is(host, port))
        {
            insert(
                &mut out,
                Entry {
                    origin: Origin::new(host, port),
                    expiry,
                    observed: false,
                },
            );
        }
    }
    out
}

/// Render a store (entries with time left).
pub(crate) fn render(h3: &[Entry], now: Duration, wall: u64) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for Entry {
        origin: Origin { host, port },
        expiry,
        ..
    } in h3
    {
        let left = expiry.saturating_sub(now).as_secs();
        if left > 0 {
            let at = wall.saturating_add(left);
            let _ = if host.contains(':') {
                writeln!(text, "https://[{host}]:{port} {at}")
            } else {
                writeln!(text, "https://{host}:{port} {at}")
            };
        }
    }
    text
}

/// The shell: a [`Table`] behind a lock, on the `rt` clock, with an
/// optional file.
#[derive(Debug, Default)]
pub(crate) struct AltSvcCache {
    learns: bool,
    table: Mutex<Shell>,
    /// Something may be known (an entry, or a load in flight).
    any: AtomicBool,
    file: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct Shell {
    table: Table,
    loading: Option<rtx::JoinHandle<Vec<Entry>>>,
}

impl AltSvcCache {
    /// A cache that learns when `learns`; starts loading `dir`'s store.
    pub(crate) fn new(learns: bool, dir: Option<&Path>) -> Self {
        let file = learns
            .then(|| dir.and_then(app_cache_dir))
            .flatten()
            .map(|d| d.join(FILE));
        let loading = file.clone().map(|f| rtx::spawn_blocking(move || load(&f)));
        Self {
            learns,
            any: AtomicBool::new(loading.is_some()),
            table: Mutex::new(Shell {
                table: Table::default(),
                loading,
            }),
            file,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shell> {
        let mut s = crate::util::lock(&self.table);
        if let Some(task) = s.loading.as_mut().filter(|t| t.is_finished())
            && let Poll::Ready(on_disk) =
                Pin::new(task).poll(&mut Context::from_waker(Waker::noop()))
        {
            s.loading = None;
            s.table.settle(on_disk);
        }
        s
    }

    fn now() -> Duration {
        rtx::now().since_origin()
    }

    /// The core learns for this stack.
    pub(crate) fn learns(&self) -> bool {
        self.learns
    }

    /// An attempt starting now.
    pub(crate) fn attempt() -> Attempt {
        Attempt {
            network: crate::network::current(),
            at: Self::now(),
        }
    }

    /// `uri` is an `https` origin with a usable `h3` advertisement.
    pub(crate) fn knows_h3(&self, uri: &Uri) -> bool {
        if !self.learns || !self.any.load(Ordering::Relaxed) {
            return false;
        }
        let Some((host, port)) = https_origin(uri) else {
            return false;
        };
        let mut s = self.lock();
        let known = s
            .table
            .knows_h3(host, port, Self::now(), crate::network::current());
        if !known && s.table.is_empty() && s.loading.is_none() {
            self.any.store(false, Ordering::Relaxed);
        }
        known
    }

    /// `uri`'s origin serves an HTTP/3 penalty on this network.
    pub(crate) fn h3_penalized(&self, uri: &Uri) -> bool {
        self.learns
            && https_origin(uri).is_some_and(|(host, port)| {
                self.lock()
                    .table
                    .penalized(host, port, Self::now(), crate::network::current())
            })
    }

    /// Record a response's `Alt-Svc` fields from `uri`'s origin.
    pub(crate) fn observe(&self, uri: &Uri, headers: &HeaderMap) {
        if !self.learns {
            return;
        }
        let mut values = headers.get_all(http::header::ALT_SVC).iter().peekable();
        if values.peek().is_none() {
            return;
        }
        let Some((host, port)) = https_origin(uri) else {
            return;
        };
        let advert = verdict(values.map(http::HeaderValue::as_bytes), host, port);
        if advert == Advert::Invalid {
            return;
        }
        let mut s = self.lock();
        s.table
            .observe(host, port, advert, Self::now(), self.file.is_some());
        if !s.table.is_empty() {
            self.any.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn h3_worked(&self, uri: &Uri, attempt: Attempt) {
        if let Some((host, port)) = https_origin(uri) {
            self.lock().table.h3_worked(host, port, attempt);
        }
    }

    pub(crate) fn h3_failed(&self, uri: &Uri, attempt: Attempt) {
        let Some((host, port)) = https_origin(uri) else {
            return;
        };
        #[cfg(windows)]
        crate::platform::watch_network();
        let network = crate::network::current();
        self.lock()
            .table
            .h3_failed(host, port, attempt, Self::now(), network);
        self.any.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn loading(&self) -> bool {
        self.lock().loading.is_some()
    }

    /// Write what changed back on the blocking lane.
    pub(crate) fn persist(&mut self) -> Option<rtx::JoinHandle<()>> {
        let file = self.file.take()?;
        let shell = std::mem::take(&mut *crate::util::lock(&self.table));
        shell.table.dirty.then(|| {
            rtx::spawn_blocking(move || {
                let _ = save(&file, &shell.table); // best effort
            })
        })
    }
}

impl Drop for AltSvcCache {
    fn drop(&mut self) {
        // Detached: a process exiting right away may skip it.
        drop(self.persist());
    }
}

/// Absolute `dir` as is; a relative one under the per-user cache.
fn app_cache_dir(dir: &Path) -> Option<PathBuf> {
    if dir.is_absolute() {
        return Some(dir.to_owned());
    }
    let env = |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env("LOCALAPPDATA")
    } else {
        env("XDG_CACHE_HOME").or_else(|| env("HOME").map(|h| h.join(".cache")))
    };
    Some(base?.join(dir))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_store(file: &Path) -> Vec<u8> {
    match std::fs::metadata(file) {
        Ok(m) if m.len() <= MAX_FILE as u64 => std::fs::read(file).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn load(file: &Path) -> Vec<Entry> {
    load_text(&read_store(file), rtx::now().since_origin(), unix_now())
}

/// Write-then-rename through a unique temporary file, serialized within
/// the process; across processes the last rename wins.
fn save(file: &Path, table: &Table) -> std::io::Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let _writing = crate::util::lock(&WRITING);
    let (now, wall) = (rtx::now().since_origin(), unix_now());
    let h3 = table.merged_for_save(load_text(&read_store(file), now, wall));
    let text = render(&h3, now, wall);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = file.with_extension(format!("{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn parses_rfc_forms() {
        let p = |v: &[u8]| parse(v, "a.example", 443);
        assert_eq!(p(b"clear"), Advert::Clear);
        assert_eq!(p(b"h3=\":443\"; ma=60"), Advert::H3(S(60)));
        assert_eq!(
            p(b"h3-29=\":443\", h3=\":443\""),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(p(b"h3=\"A.example:443\""), Advert::H3(DEFAULT_MAX_AGE));
        assert_eq!(p(b"h2=\":443\"; ma=60"), Advert::Unusable);
        assert_eq!(p(b"h3=\"alt.example:443\""), Advert::Unusable);
        assert_eq!(p(b"h3=\":8443\""), Advert::Unusable);
        assert_eq!(
            parse(b"h3=\":8443\"", "a.example", 8443),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(
            parse(b"h3=\"[::1]:443\"", "[::1]", 443),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(p(b"h3=\":443\"; ma=x"), Advert::Invalid);
        assert_eq!(p(b"h3=\":443\"; ma=0"), Advert::H3(Duration::ZERO));
        assert_eq!(p(b"h3=\":443\"; ma=\"60\""), Advert::H3(S(60)));
        assert_eq!(
            p(b"h 3=\":443\""),
            Advert::Invalid,
            "a protocol ID is a token"
        );
        assert_eq!(p(b"h3=\"a b:443\""), Advert::Invalid);
        assert_eq!(p(b"h3=\":443\"; ma=60; x=\"a;ma=0\""), Advert::H3(S(60)));
        assert_eq!(
            p(b"h2=\":443\"; x=\"q\\\", h3=\\\":443\""),
            Advert::Unusable
        );
        assert_eq!(p(b""), Advert::Invalid);
        assert_eq!(p(b"h3=:443"), Advert::Invalid, "unquoted authority");
        assert_eq!(p(b"h3=\":99999\""), Advert::Invalid);
    }

    #[test]
    fn verdict_across_lines() {
        let v = |lines: &[&[u8]]| verdict(lines.iter().copied(), "a", 443);
        assert_eq!(
            v(&[b"h2=\":443\"", b"h3=\":443\""]),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(
            v(&[b"h3=\":443\"", b"clear"]),
            Advert::H3(DEFAULT_MAX_AGE),
            "first H3 wins"
        );
        assert_eq!(v(&[b"clear", b"junk"]), Advert::Clear, "last valid");
        assert_eq!(v(&[b"junk"]), Advert::Invalid);
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one scenario, step by step")]
    fn failed_h3_is_broken_until_it_works_or_the_network_changes() {
        let mut t = Table::default();
        let (h, p, net) = ("a.example", 443, 7);
        let mut now = S(1000);
        t.observe(h, p, Advert::H3(S(3600 * 24 * 365)), now, false);
        assert!(t.knows_h3(h, p, now, net));
        let before = Attempt {
            network: net,
            at: now,
        };
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
            now,
            net,
        );
        assert!(!t.knows_h3(h, p, now, net) && t.penalized(h, p, now, net));
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
            now,
            net,
        );
        assert_eq!(t.broken[0].strikes, 1, "an in-flight attempt adds nothing");
        now += penalty(1);
        t.h3_failed(h, p, before, now, net);
        assert_eq!(t.broken[0].strikes, 1, "a late failure of an old attempt");
        assert!(t.knows_h3(h, p, now, net), "penalty over: retried");
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
            now,
            net,
        );
        assert_eq!(t.broken[0].strikes, 2);
        assert_eq!(t.broken[0].until, now + penalty(2));
        t.h3_worked(
            h,
            p,
            Attempt {
                network: net - 1,
                at: now,
            },
        );
        assert!(!t.knows_h3(h, p, now, net), "evidence from another network");
        t.h3_worked(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
        );
        assert!(t.knows_h3(h, p, now, net), "QUIC worked: penalty cleared");
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
            now,
            net,
        );
        assert!(
            t.knows_h3(h, p, now, net + 1),
            "another network: tried again"
        );
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net,
                at: now,
            },
            now,
            net + 1,
        );
        assert!(
            t.knows_h3(h, p, now, net + 1),
            "an attempt from the old network says nothing"
        );
        t.h3_failed(
            h,
            p,
            Attempt {
                network: net + 1,
                at: now,
            },
            now,
            net + 1,
        );
        assert_eq!(t.broken.len(), 1, "old-network penalties dropped");
        assert_eq!(t.broken[0].strikes, 1);
        assert_eq!(penalty(u32::MAX), BROKEN_BASE * 512);
        t.check();
    }

    #[test]
    fn cache_learns_and_clears() {
        let c = AltSvcCache::new(true, None);
        let h = |v: &'static str| {
            let mut m = HeaderMap::new();
            m.insert(http::header::ALT_SVC, http::HeaderValue::from_static(v));
            m
        };
        let (u, o): (Uri, Uri) = (
            "https://a/x".parse().unwrap(),
            "https://A:443/other".parse().unwrap(),
        );
        assert!(!c.knows_h3(&o));
        c.observe(&u, &h("h3=\":443\"; ma=3600"));
        assert!(c.knows_h3(&o));
        assert!(!c.knows_h3(&"http://a:443/".parse().unwrap()), "https only");
        c.observe(&u, &h("clear"));
        assert!(!c.knows_h3(&o));
        c.observe(&u, &h("h3=\":443\""));
        c.observe(&u, &h("h3=\":8443\", h2=\":443\""));
        assert!(!c.knows_h3(&o), "a valid replacement withdraws");
        c.observe(&u, &h("h3=\":443\""));
        c.observe(&u, &h("nonsense"));
        assert!(c.knows_h3(&o), "garbage changes nothing");
        c.observe(&"https://[::1]/".parse().unwrap(), &h("h3=\":443\""));
        assert!(c.knows_h3(&"https://[::1]:443/".parse().unwrap()));
        let off = AltSvcCache::new(false, None);
        off.observe(&u, &h("h3=\":443\""));
        assert!(
            !off.knows_h3(&o),
            "a stack with its own store: core learns nothing"
        );
    }

    #[test]
    fn cache_is_bounded() {
        let mut t = Table::default();
        for i in 0..CAPACITY * 2 {
            t.observe(&format!("h{i}"), 443, Advert::H3(S(60)), S(0), true);
            t.observe(&format!("w{i}"), 443, Advert::Clear, S(0), true);
        }
        assert_eq!(t.h3.len(), CAPACITY);
        assert_eq!(t.withdrawn.len(), CAPACITY);
        t.check();
    }

    #[test]
    fn store_round_trips_and_stale_copies_never_win() {
        let now = S(100);
        let wall = 1_000_000;
        let mut one = Table::default();
        one.observe("a", 443, Advert::H3(S(3600)), now, true);
        one.observe("::1", 443, Advert::H3(S(3600)), now, true);
        let text = render(&one.merged_for_save(Vec::new()), now, wall);
        assert!(text.contains("https://[::1]:443"), "{text}");
        let loaded = load_text(text.as_bytes(), now, wall);
        assert_eq!(loaded.len(), 2);
        let mut two = Table::default();
        two.settle(loaded.clone());
        assert!(two.knows_h3("a", 443, now, 0) && two.knows_h3("[::1]", 443, now, 0));
        // A withdrawal is not undone by a merge with an older file.
        let mut stale = Table::default();
        stale.settle(loaded.clone());
        let mut withdraws = Table::default();
        withdraws.settle(loaded.clone());
        withdraws.observe("a", 443, Advert::Clear, now, true);
        let after_withdraw = render(&withdraws.merged_for_save(loaded), now, wall);
        stale.observe("b", 443, Advert::H3(S(3600)), now, true);
        let after = load_text(
            render(
                &stale.merged_for_save(load_text(after_withdraw.as_bytes(), now, wall)),
                now,
                wall,
            )
            .as_bytes(),
            now,
            wall,
        );
        let mut check = Table::default();
        check.settle(after);
        assert!(
            !check.knows_h3("a", 443, now, 0),
            "withdrawal undone by a stale copy"
        );
        assert!(check.knows_h3("b", 443, now, 0));
        // Absurd and malformed lines: never a panic, never a duplicate.
        let junk = b"https://c:443 9999999999999999999\nhttps://c:443 2000000\nhttps://c:443 2000001\nhttp://d:1 5\nhttps://:1 99999999\n";
        let l = load_text(junk, now, wall);
        assert_eq!(l.len(), 1);
        assert!(
            load_text(&vec![b'x'; MAX_FILE + 1], now, wall).is_empty(),
            "oversized store ignored"
        );
    }

    #[test]
    fn live_entries_never_evicted_for_loaded_ones() {
        let mut t = Table::default();
        for i in 0..CAPACITY {
            t.observe(&format!("live{i}"), 443, Advert::H3(S(60)), S(0), true);
        }
        let disk = (0..CAPACITY).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "https://disk{i}:443 9000000");
            s
        });
        t.settle(load_text(disk.as_bytes(), S(0), 1));
        assert!(t.h3.iter().all(|e| e.observed));
    }

    #[test]
    fn file_store_round_trips() {
        let dir = std::env::temp_dir().join(format!("net-altsvc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = AltSvcCache::new(true, Some(&dir));
        while a.loading() {
            std::thread::yield_now();
        }
        let mut h = HeaderMap::new();
        h.insert(
            http::header::ALT_SVC,
            http::HeaderValue::from_static("h3=\":443\"; ma=3600"),
        );
        a.observe(&"https://a/".parse().unwrap(), &h);
        if let Some(job) = a.persist() {
            rtx::run(job);
        }
        let b = AltSvcCache::new(true, Some(&dir));
        while b.loading() {
            std::thread::yield_now();
        }
        assert!(b.knows_h3(&"https://a/".parse().unwrap()), "persisted");
        let _ = std::fs::remove_dir_all(&dir);
        let rel = app_cache_dir(Path::new("app"));
        assert!(rel.is_none_or(|d| d.is_absolute() && d.ends_with("app")));
    }

    #[test]
    fn serialize_round_trips() {
        for adv in [
            Advert::Clear,
            Advert::H3(S(60)),
            Advert::H3(Duration::ZERO),
            Advert::Unusable,
        ] {
            let s = serialize(adv, 443).unwrap();
            assert_eq!(parse(s.as_bytes(), "a", 443), adv, "{s}");
        }
    }
}
