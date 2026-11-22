//! Which origins speak HTTP/3, where the OS stack keeps no shared Alt-Svc
//! store: a learned per-client cache (RFC 7838).
//!
//! Windows and Linux consult this cache for `HttpVersionPref::Auto`.
//! `HttpVersionPref::Http3` tries QUIC even without an advertisement.
//! An origin serving a penalty stays on TCP in either mode.
//!
//! | OS | Alt-Svc store | Here |
//! |---|---|---|
//! | Apple | `CFNetwork` discovers + remembers Alt-Svc per session | nothing |
//! | Android | `HttpEngine` (Cronet) tracks Alt-Svc / broken QUIC, persisted under `setStoragePath` | nothing |
//! | Windows | none: WinHTTP never reads `Alt-Svc` (`WINHTTP_PROTOCOL_FLAG_HTTP3` is per request) | learned + optional file |
//! | Linux | curl's cache is per *easy handle*, not shareable via `CURLSH`, re-read on every `CURLOPT_ALTSVC` set and written on every `curl_easy_cleanup` | learned + optional file |
//!
//! WinHTTP's HTTP/3 flag, the Winsock build's QUIC client and curl's
//! `CURL_HTTP_VERSION_3` dial the origin's own host and port. Record alternatives at that address for
//! the origin that answered after redirects. A valid field without usable
//! `h3` withdraws the previous entry, as does `clear` (RFC 7838 §3).
//!
//! # Broken alternatives (RFC 7838 §2.4)
//!
//! An origin keeps advertising `h3` on a network that drops UDP, so a
//! failed QUIC attempt is remembered: no HTTP/3 for that origin for 5 min,
//! doubling each time the retry after a penalty fails again. Only evidence
//! of a failed attempt counts ([`AltSvcCache::h3_failed`]): a response that
//! arrived over TCP although QUIC was dialed for it. `WinHTTP` dials QUIC
//! for every request that allows HTTP/3, pooled TCP connection or not
//! (measured: the handshake budget is paid per request), so any other
//! version is a failure; curl reuses a pooled HTTP/2 connection without
//! trying, which is no evidence (`Connection::Pooled`). A redirected
//! exchange reports its last hop only and is not counted.
//!
//! A penalty describes the network it was measured on and ends with it:
//! it records the [`crate::network`] generation, whose signals (Windows:
//! registered with the first penalty) cost no idle wakeup.
//!
//! Entries are host and port pairs for `https` origins. The optional file
//! loads at client creation and saves on drop, both on `rt`'s blocking
//! lane. Lookups can miss while the load is in flight. A load fills only
//! free slots (what the client learned meanwhile stays), and a save writes
//! the file as it is then plus this client's own evidence: what it saw
//! advertised and what it saw withdrawn. An entry it only loaded is the
//! file's to keep or drop, so a client holding a stale copy never brings
//! back what another one withdrew. Saves in one process are serialized;
//! across processes the last rename wins.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};

use http::{HeaderMap, Uri};

use crate::options::ClientOptions;
use crate::util::{parse_u64, unbracket};

/// The stack keeps no shared Alt-Svc store of its own, so core learns.
pub(crate) const LEARNS: bool = cfg!(any(windows, target_os = "linux"));
/// Default `ma` (RFC 7838 §3.1).
const DEFAULT_MAX_AGE: Duration = Duration::from_hours(24);
/// Bounded: the oldest entry is evicted beyond this.
const CAPACITY: usize = 64;
/// File inside `ClientOptions::alt_svc_dir`.
const FILE: &str = "alt-svc.txt";
/// First penalty for an origin whose QUIC attempt fell back to TCP; it
/// doubles per repeat, up to `BROKEN_BASE << BROKEN_MAX_SHIFT` (~43 h).
#[cfg(any(not(target_os = "android"), test))]
const BROKEN_BASE: Duration = Duration::from_mins(5);
#[cfg(any(not(target_os = "android"), test))]
const BROKEN_MAX_SHIFT: u32 = 9;

/// What one `Alt-Svc` field value says about HTTP/3 for its origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advert {
    /// `clear`: forget all alternatives.
    Clear,
    /// `h3` on the origin's own authority, offered for this long.
    H3(Duration),
    /// Valid alternatives, none usable here (no `h3`, or `h3` elsewhere):
    /// replaces what was known.
    Unusable,
    /// Not a valid field value: ignored.
    Invalid,
}

/// Parse one `Alt-Svc` field value for the origin `host:port`. Only `h3`
/// on that same host and port counts (`h3=":443"`, `h3="host:443"`); draft
/// versions (`h3-29`) are other protocols.
fn parse(value: &[u8], host: &str, port: u16) -> Advert {
    let value = value.trim_ascii();
    if value.eq_ignore_ascii_case(b"clear") {
        return Advert::Clear;
    }
    let mut valid = false;
    for alt in split_unquoted(value, b',') {
        let mut params = split_unquoted(alt, b';').map(<[u8]>::trim_ascii);
        let Some((proto, authority)) = params.next().and_then(|p| split_eq(p)) else {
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
        // A malformed `ma` invalidates its alternative: it is not `ma=0`,
        // which withdraws.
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

/// `host:port` / `:port` (`[v6]:port` too) → (host, port).
fn split_authority(a: &[u8]) -> Option<(&[u8], u16)> {
    let i = memchr::memrchr(b':', a)?;
    let port = parse_u64(&a[i + 1..]).and_then(|p| u16::try_from(p).ok())?;
    Some((&a[..i], port))
}

/// Case-insensitive host match, IPv6 brackets ignored on both sides.
fn same_host(alt: &[u8], host: &str) -> bool {
    std::str::from_utf8(alt).is_ok_and(|alt| unbracket(alt).eq_ignore_ascii_case(unbracket(host)))
}

fn split_eq(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = memchr::memchr(b'=', s)?;
    Some((s[..i].trim_ascii(), s[i + 1..].trim_ascii()))
}

/// `s` split at `sep` outside quoted strings (in which `\` escapes the next
/// byte, RFC 9110 §5.6.4): a parameter's quoted value may hold `,` or `;`.
fn split_unquoted(s: &[u8], sep: u8) -> impl Iterator<Item = &[u8]> {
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

/// The inside of a `"quoted"` value (an authority never needs escapes).
fn unquote(v: &[u8]) -> Option<&[u8]> {
    v.strip_prefix(b"\"")?.strip_suffix(b"\"")
}

/// An RFC 9110 token character (a protocol ID is a token).
fn tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// An `https` origin: host (lowercase, IPv6 without brackets) and port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    host: Box<str>,
    port: u16,
}

impl Origin {
    fn is(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.eq_ignore_ascii_case(unbracket(host))
    }

    fn new(host: &str, port: u16) -> Self {
        Self {
            host: unbracket(host).to_ascii_lowercase().into(),
            port,
        }
    }
}

/// `uri`'s host and port when it is an `https` origin.
fn https_origin(uri: &Uri) -> Option<(&str, u16)> {
    (uri.scheme_str() == Some("https")).then_some(())?;
    Some((uri.host()?, uri.port_u16().unwrap_or(443)))
}

/// Learned origins that speak HTTP/3.
#[derive(Debug, Default)]
pub(crate) struct AltSvcCache {
    learned: Mutex<Learned>,
    /// Something may be known (an entry, or a load in flight): lookups
    /// skip the lock while `false`.
    any: AtomicBool,
    /// Persistent store (`LEARNS` targets with `alt_svc_dir`).
    file: Option<PathBuf>,
}

/// A learned `h3` origin.
#[derive(Debug)]
struct Entry {
    origin: Origin,
    expiry: Instant,
    /// Seen advertised by this client, not only loaded: what a save
    /// asserts over the file.
    observed: bool,
}

type Entries = Vec<Entry>;

/// A broken alternative (RFC 7838 §2.4): penalized until `until` on the
/// network it failed on; `strikes` doubles the next penalty.
#[cfg(any(not(target_os = "android"), test))]
#[derive(Debug)]
struct Broken {
    origin: Origin,
    until: Instant,
    strikes: u32,
    /// [`crate::network::current`] when the attempt failed.
    network: u64,
}

#[derive(Debug, Default)]
struct Learned {
    /// At most [`CAPACITY`]; a linear scan beats hashing at this size.
    h3: Entries,
    /// Origins whose advertisement was withdrawn here: a merge with the
    /// file must not bring them back (bounded like `h3`, oldest forgotten).
    withdrawn: Vec<Origin>,
    /// Origins whose HTTP/3 attempt failed: not tried again until the
    /// penalty ends or the network changes (in memory only — the next
    /// process may be on another network). Bounded like `h3`.
    #[cfg(any(not(target_os = "android"), test))]
    broken: Vec<Broken>,
    /// The file being read on the blocking lane.
    loading: Option<rt::JoinHandle<Entries>>,
    /// Changed since creation → written back on drop.
    dirty: bool,
}

impl Learned {
    /// Merge a finished load: what this client learned or withdrew wins.
    fn settle(&mut self) {
        let Some(task) = self.loading.as_mut().filter(|t| t.is_finished()) else {
            return;
        };
        let Poll::Ready(on_disk) = Pin::new(task).poll(&mut Context::from_waker(Waker::noop()))
        else {
            return;
        };
        self.loading = None;
        fill(&mut self.h3, &self.withdrawn, on_disk);
    }

    /// `host:port` serves a penalty measured on the current network.
    #[cfg(any(not(target_os = "android"), test))]
    fn penalized(&self, host: &str, port: u16, now: Instant) -> bool {
        let network = crate::network::current();
        self.broken
            .iter()
            .any(|b| b.until > now && b.network == network && b.origin.is(host, port))
    }
}

impl AltSvcCache {
    /// Start reading the store of `options` (if any) on the blocking lane.
    pub(crate) fn new(options: &ClientOptions) -> Self {
        let file = LEARNS
            .then(|| options.alt_svc_dir.as_deref().and_then(app_cache_dir))
            .flatten()
            .map(|d| d.join(FILE));
        let loading = file.clone().map(|f| rt::spawn_blocking(move || load(&f)));
        Self {
            any: AtomicBool::new(loading.is_some()),
            learned: Mutex::new(Learned {
                loading,
                ..Learned::default()
            }),
            file,
        }
    }

    fn learned(&self) -> MutexGuard<'_, Learned> {
        let mut l = crate::util::lock(&self.learned);
        l.settle();
        l
    }

    /// `true` for an `https` origin with an unexpired `h3` advertisement.
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn knows_h3(&self, uri: &Uri) -> bool {
        if !LEARNS || !self.any.load(Ordering::Relaxed) {
            return false;
        }
        let Some((host, port)) = https_origin(uri) else {
            return false;
        };
        let now = Instant::now();
        let mut l = self.learned();
        if l.penalized(host, port, now) {
            return false;
        }
        let Some(i) = l.h3.iter().position(|e| e.origin.is(host, port)) else {
            if l.h3.is_empty() && l.loading.is_none() {
                self.any.store(false, Ordering::Relaxed); // nothing to look up
            }
            return false;
        };
        if l.h3[i].expiry > now {
            return true;
        }
        l.h3.swap_remove(i);
        l.dirty = true;
        false
    }

    /// `uri`'s origin is serving an HTTP/3 penalty on this network: also
    /// what keeps `HttpVersionPref::Http3` on TCP there.
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn h3_penalized(&self, uri: &Uri) -> bool {
        if !LEARNS {
            return false;
        }
        https_origin(uri)
            .is_some_and(|(host, port)| self.learned().penalized(host, port, Instant::now()))
    }

    /// Record the `Alt-Svc` fields of a response that `uri`'s origin sent
    /// (the effective URL after redirects). Free without an `Alt-Svc` field.
    pub(crate) fn observe(&self, uri: &Uri, headers: &HeaderMap) {
        if !LEARNS {
            return;
        }
        let mut values = headers.get_all(http::header::ALT_SVC).iter().peekable();
        if values.peek().is_none() {
            return;
        }
        let Some((host, port)) = https_origin(uri) else {
            return; // HTTP/3 is for `https` origins only
        };
        let mut advert = Advert::Invalid;
        for v in values {
            match parse(v.as_bytes(), host, port) {
                h3 @ Advert::H3(_) => {
                    advert = h3;
                    break;
                }
                Advert::Invalid => {}
                other => advert = other,
            }
        }
        if advert == Advert::Invalid {
            return;
        }
        let mut l = self.learned();
        let known = l.h3.iter().position(|e| e.origin.is(host, port));
        match advert {
            Advert::H3(ma) if !ma.is_zero() => {
                let now = Instant::now();
                let expiry = now
                    .checked_add(ma)
                    .or_else(|| now.checked_add(DEFAULT_MAX_AGE))
                    .unwrap_or(now);
                l.withdrawn.retain(|o| !o.is(host, port));
                let seen = Entry {
                    origin: Origin::new(host, port),
                    expiry,
                    observed: true,
                };
                match known {
                    Some(i) => l.h3[i] = seen,
                    None => insert(&mut l.h3, seen),
                }
                l.dirty = true;
                self.any.store(true, Ordering::Relaxed);
            }
            _ => {
                if let Some(i) = known {
                    l.h3.swap_remove(i);
                } else if self.file.is_none() {
                    return; // nothing to forget, nothing to keep out of a file
                }
                if !l.withdrawn.iter().any(|o| o.is(host, port)) {
                    if l.withdrawn.len() >= CAPACITY {
                        l.withdrawn.remove(0);
                    }
                    l.withdrawn.push(Origin::new(host, port));
                }
                l.dirty = true;
            }
        }
    }

    /// QUIC carried a response from `uri`'s origin on the attempt's
    /// network: a penalty measured there is over (one measured on another
    /// network stands; this success says nothing about it).
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn h3_worked(&self, uri: &Uri, attempt: Attempt) {
        if LEARNS && let Some((host, port)) = https_origin(uri) {
            self.learned()
                .broken
                .retain(|b| b.network != attempt.network || !b.origin.is(host, port));
        }
    }

    /// The HTTP/3 `attempt` to `uri`'s origin failed: QUIC was dialed, TCP
    /// answered. That starts a penalty, and doubles it when this was the
    /// retry after one (it began once the penalty was over), so a network
    /// that drops UDP pays the QUIC handshake budget once per penalty, not
    /// once per request. Attempts that began before the penalty ended add
    /// nothing, however late they fail, and one that outlived its network
    /// says nothing about this one.
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn h3_failed(&self, uri: &Uri, attempt: Attempt) {
        if !LEARNS {
            return;
        }
        let Some((host, port)) = https_origin(uri) else {
            return;
        };
        // Watched from the first penalty on: until then no change can matter.
        #[cfg(windows)]
        crate::platform::watch_network();
        let network = crate::network::current();
        if network != attempt.network {
            return;
        }
        let mut l = self.learned();
        l.broken.retain(|b| b.network == network);
        if let Some(b) = l.broken.iter_mut().find(|b| b.origin.is(host, port)) {
            if b.until <= attempt.at {
                b.strikes = b.strikes.saturating_add(1);
                b.until = penalty_end(b.strikes);
            }
            return;
        }
        if l.broken.len() >= CAPACITY
            && let Some(oldest) = (0..l.broken.len()).min_by_key(|&i| l.broken[i].until)
        {
            l.broken.swap_remove(oldest);
        }
        l.broken.push(Broken {
            origin: Origin::new(host, port),
            until: penalty_end(1),
            strikes: 1,
            network,
        });
    }

    /// Write what changed back on the blocking lane (merged with what
    /// other clients saved meanwhile); `None` when nothing is to be written.
    fn persist(&mut self) -> Option<rt::JoinHandle<()>> {
        let file = self.file.take()?;
        let l = std::mem::take(self.learned.get_mut().unwrap_or_else(|e| e.into_inner()));
        // A load still in flight is redundant: `save` reads the file anyway.
        l.dirty.then(|| {
            rt::spawn_blocking(move || {
                let _ = save(&file, l); // best effort: a stale store only costs discovery
            })
        })
    }
}

impl Drop for AltSvcCache {
    fn drop(&mut self) {
        // Detached: the write finishes on the blocking lane. A process that
        // exits right away may skip it; the next run then rediscovers.
        drop(self.persist());
    }
}

/// When and on which network an HTTP/3 attempt began: its outcome is
/// evidence about that network only, and only against penalties that had
/// ended by then.
#[cfg(any(not(target_os = "android"), test))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Attempt {
    network: u64,
    at: Instant,
}

#[cfg(any(not(target_os = "android"), test))]
impl Attempt {
    pub(crate) fn start() -> Self {
        Self {
            network: crate::network::current(),
            at: Instant::now(),
        }
    }
}

#[cfg(any(not(target_os = "android"), test))]
fn penalty_end(strikes: u32) -> Instant {
    let penalty = BROKEN_BASE * (1 << (strikes - 1).min(BROKEN_MAX_SHIFT));
    let now = Instant::now();
    now.checked_add(penalty).unwrap_or(now)
}

/// Add `entry`; when full, evict the entry that expires first among those
/// only loaded, else among all.
fn insert(h3: &mut Entries, entry: Entry) {
    if h3.len() >= CAPACITY
        && let Some(oldest) = (0..h3.len()).min_by_key(|&i| (h3[i].observed, h3[i].expiry))
    {
        h3.swap_remove(oldest);
    }
    h3.push(entry);
}

/// Add `on_disk` entries this client neither knows nor withdrew, into free
/// slots only: what `h3` holds is never evicted for them (at a load, what
/// the client learned meanwhile; at a save, what it saw advertised).
fn fill(h3: &mut Entries, withdrawn: &[Origin], on_disk: Entries) {
    for e in on_disk {
        if h3.len() >= CAPACITY {
            return;
        }
        if !withdrawn.contains(&e.origin) && !h3.iter().any(|k| k.origin == e.origin) {
            h3.push(e);
        }
    }
}

/// Largest store read: [`CAPACITY`] lines of the longest host fit well
/// inside; anything longer was not written by [`save`].
const MAX_FILE: u64 = 32 * 1024;

/// Absolute `dir` as is; a relative one under the per-user cache directory
/// (`%LOCALAPPDATA%`, `$XDG_CACHE_HOME` or `~/.cache`).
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

/// One `https://host:port unix-expiry-secs` per line; bad or expired lines
/// are skipped.
fn load(file: &Path) -> Entries {
    let mut out = Entries::new();
    // Larger than any store `save` writes: not read at all.
    if std::fs::metadata(file).map_or(true, |m| m.len() > MAX_FILE) {
        return out;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return out;
    };
    let (now, wall) = (Instant::now(), unix_now());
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
        if let Some(expiry) = parse_u64(secs.as_bytes())
            .and_then(|s| s.checked_sub(wall))
            .filter(|&left| left > 0)
            .and_then(|left| now.checked_add(Duration::from_secs(left)))
            && !out.iter().any(|e| e.origin.is(host, port))
        {
            let origin = Origin::new(host, port);
            insert(
                &mut out,
                Entry {
                    origin,
                    expiry,
                    observed: false,
                },
            );
        }
    }
    out
}

/// The file as it is now with this client's evidence applied (what it saw
/// withdrawn leaves, what it saw advertised is set), then write-then-rename
/// through a unique temporary file, so a concurrent reader never sees a
/// torn file and two writers never share one. Writers in one process are
/// serialized.
fn save(file: &Path, l: Learned) -> std::io::Result<()> {
    use std::fmt::Write as _;
    static WRITING: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let _writing = crate::util::lock(&WRITING);
    let Learned {
        mut h3, withdrawn, ..
    } = l;
    h3.retain(|e| e.observed);
    fill(&mut h3, &withdrawn, load(file));
    let (now, wall) = (Instant::now(), unix_now());
    let mut text = String::new();
    for Entry {
        origin: Origin { host, port },
        expiry,
        ..
    } in &h3
    {
        let left = expiry.saturating_duration_since(now).as_secs();
        if left > 0 {
            let at = wall.saturating_add(left);
            let _ = if host.contains(':') {
                writeln!(text, "https://[{host}]:{port} {at}")
            } else {
                writeln!(text, "https://{host}:{port} {at}")
            };
        }
    }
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

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc_forms() {
        let p = |v: &[u8]| parse(v, "a.example", 443);
        assert_eq!(p(b"clear"), Advert::Clear);
        assert_eq!(
            p(b"h3=\":443\"; ma=60"),
            Advert::H3(Duration::from_secs(60))
        );
        assert_eq!(
            p(b"h3-29=\":443\", h3=\":443\""),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(p(b"h3=\"A.example:443\""), Advert::H3(DEFAULT_MAX_AGE));
        assert_eq!(p(b"h2=\":443\"; ma=60"), Advert::Unusable);
        assert_eq!(p(b"h3=\"alt.example:443\""), Advert::Unusable);
        // Another port: not reachable through a protocol flag.
        assert_eq!(p(b"h3=\":8443\""), Advert::Unusable);
        assert_eq!(
            parse(b"h3=\":8443\"", "a.example", 8443),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(
            parse(b"h3=\"[::1]:443\"", "[::1]", 443),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        // Malformed parameters: invalid, not `ma=0` (a withdrawal).
        assert_eq!(p(b"h3=\":443\"; ma=x"), Advert::Invalid);
        assert_eq!(p(b"h3=\":443\"; ma=0"), Advert::H3(Duration::ZERO));
        assert_eq!(
            p(b"h3=\":443\"; ma=\"60\""),
            Advert::H3(Duration::from_secs(60))
        );
        assert_eq!(
            p(b"h 3=\":443\""),
            Advert::Invalid,
            "a protocol ID is a token"
        );
        assert_eq!(p(b"h3=\"a b:443\""), Advert::Invalid);
        // Separators inside a quoted value split nothing.
        assert_eq!(
            p(b"h3=\":443\"; ma=60; x=\"a;ma=0\""),
            Advert::H3(Duration::from_secs(60))
        );
        assert_eq!(
            p(b"h2=\":443\"; x=\"q\\\", h3=\\\":443\""),
            Advert::Unusable,
            "an escaped quote stays inside"
        );
        assert_eq!(p(b""), Advert::Invalid);
        assert_eq!(p(b"h3=:443"), Advert::Invalid, "unquoted authority");
        assert_eq!(p(b"h3=\":99999\""), Advert::Invalid);
    }

    /// Arbitrary field values and store files never panic; an `H3` verdict
    /// always names `h3` on the origin's own port, and a loaded store keeps
    /// one entry per origin, bounded like a learned one.
    #[test]
    fn parse_and_load_are_total() {
        const TOKENS: &[&[u8]] = &[
            b"h3",
            b"h3-29",
            b"h2",
            b"=",
            b"\"",
            b":",
            b"443",
            b"8443",
            b"99999",
            b";",
            b",",
            b" ",
            b"ma",
            b"=60",
            b"persist=1",
            b"clear",
            b"a.example",
            b"[::1]",
            b"\xff",
            b"https://",
            b"\n",
            b"18446744073709551615",
        ];
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let dir = std::env::temp_dir().join(format!("net-altsvc-fuzz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(FILE);
        for i in 0..20_000 {
            let raw: Vec<u8> = (0..rnd() % 12)
                .flat_map(|_| {
                    TOKENS[(rnd() % TOKENS.len() as u64) as usize]
                        .iter()
                        .copied()
                })
                .collect();
            if let Advert::H3(_) = parse(&raw, "a.example", 443) {
                let text = String::from_utf8_lossy(&raw);
                assert!(text.contains("h3=") && text.contains(":443"), "{text:?}");
            }
            if i % 20 == 0 {
                std::fs::write(&file, &raw).unwrap();
                let entries = load(&file);
                assert!(entries.len() <= CAPACITY, "bounded");
                for (n, e) in entries.iter().enumerate() {
                    assert!(
                        !entries[..n].iter().any(|p| p.origin == e.origin),
                        "one entry per origin"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn h3_headers(v: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(http::header::ALT_SVC, http::HeaderValue::from_static(v));
        h
    }

    /// A network change is simulated by aging the penalty's generation:
    /// the real one is process-wide (parallel tests share it).
    #[test]
    fn failed_h3_is_broken_until_it_works_or_the_network_changes() {
        use crate::network::current as network;
        if !LEARNS {
            return;
        }
        let cache = AltSvcCache::default();
        let u = uri("https://a.example/");
        let now = Attempt::start;
        let earlier = || Attempt {
            network: network().wrapping_sub(1),
            at: Instant::now(),
        };
        let strikes = |c: &AltSvcCache| c.learned().broken[0].strikes;
        let expire = |c: &AltSvcCache| c.learned().broken[0].until = Instant::now();
        cache.observe(&u, &h3_headers("h3=\":443\"; ma=3600"));
        assert!(cache.knows_h3(&u));
        assert!(!cache.h3_penalized(&u));
        let before = now();
        cache.h3_failed(&u, now());
        assert!(!cache.knows_h3(&u), "broken after a failed attempt");
        assert!(cache.h3_penalized(&u), "`Http3` stays on TCP too");
        // Re-advertised while broken: still not tried.
        cache.observe(&u, &h3_headers("h3=\":443\"; ma=3600"));
        assert!(!cache.knows_h3(&u));
        // An attempt that was in flight when the penalty began: no new evidence.
        cache.h3_failed(&u, now());
        assert_eq!(strikes(&cache), 1);
        // One that began before the penalty ended adds nothing either,
        // even when it fails after the end.
        expire(&cache);
        cache.h3_failed(&u, before);
        assert_eq!(strikes(&cache), 1, "a late failure of an old attempt");
        // The retry after the penalty fails too: the penalty doubles.
        assert!(cache.knows_h3(&u), "penalty over: retried");
        cache.h3_failed(&u, now());
        assert_eq!(strikes(&cache), 2);
        assert!(!cache.knows_h3(&u));
        // A success that began on another network clears nothing here.
        cache.h3_worked(&u, earlier());
        assert!(!cache.knows_h3(&u), "evidence from another network");
        cache.h3_worked(&u, now());
        assert!(cache.knows_h3(&u), "QUIC worked: penalty cleared");

        // A penalty ends with the network it was measured on.
        cache.h3_failed(&u, now());
        assert!(!cache.knows_h3(&u));
        cache.learned().broken[0].network = earlier().network;
        assert!(cache.knows_h3(&u), "another network: tried again");
        assert!(!cache.h3_penalized(&u));
        // An attempt that began on the previous network says nothing here.
        cache.h3_failed(&u, earlier());
        assert!(cache.knows_h3(&u));
        // A failure here starts over at one strike.
        cache.h3_failed(&u, now());
        assert!(!cache.knows_h3(&u));
        assert_eq!(strikes(&cache), 1);
        assert_eq!(cache.learned().broken.len(), 1);
        assert!(penalty_end(u32::MAX) > Instant::now());
    }

    fn uri(s: &str) -> Uri {
        s.parse().expect("uri")
    }

    #[test]
    fn cache_learns_and_clears() {
        let cache = AltSvcCache::default();
        let (u, o) = (uri("https://a/x"), uri("https://A:443/other"));
        assert!(!cache.knows_h3(&o));
        cache.observe(&u, &h3_headers("h3=\":443\"; ma=3600"));
        assert_eq!(
            cache.knows_h3(&o),
            LEARNS,
            "learns only without an OS store"
        );
        assert!(!cache.knows_h3(&uri("http://a:443/")), "https only");
        cache.observe(&u, &h3_headers("clear"));
        assert!(!cache.knows_h3(&o));
        // A valid replacement without usable h3 withdraws it too.
        cache.observe(&u, &h3_headers("h3=\":443\""));
        cache.observe(&u, &h3_headers("h3=\":8443\", h2=\":443\""));
        assert!(!cache.knows_h3(&o), "stale entry cleared");
        // Garbage changes nothing; plain http never learns.
        cache.observe(&u, &h3_headers("h3=\":443\""));
        cache.observe(&u, &h3_headers("nonsense"));
        assert_eq!(cache.knows_h3(&o), LEARNS);
        cache.observe(&uri("http://b/"), &h3_headers("h3=\":80\""));
        assert!(!cache.knows_h3(&uri("http://b/")));
        // IPv6 literals match with or without brackets.
        cache.observe(&uri("https://[::1]/"), &h3_headers("h3=\":443\""));
        assert_eq!(cache.knows_h3(&uri("https://[::1]:443/")), LEARNS);
    }

    #[test]
    fn cache_is_bounded() {
        let cache = AltSvcCache::default();
        let h = h3_headers("h3=\":443\"");
        for i in 0..CAPACITY * 2 {
            cache.observe(&uri(&format!("https://h{i}/")), &h);
        }
        let want = if LEARNS { CAPACITY } else { 0 };
        assert_eq!(cache.learned().h3.len(), want, "bounded");
    }

    /// A cache over `opts` once its file load landed.
    fn loaded(opts: &ClientOptions) -> AltSvcCache {
        let cache = AltSvcCache::new(opts);
        let t0 = Instant::now();
        while cache.learned().loading.is_some() {
            assert!(t0.elapsed() < Duration::from_secs(10), "load never landed");
            std::thread::yield_now();
        }
        cache
    }

    fn saved(mut cache: AltSvcCache) {
        if let Some(write) = cache.persist() {
            rt::run(write);
        }
    }

    #[test]
    fn store_round_trips() {
        let dir = std::env::temp_dir().join(format!("net-altsvc-{}", std::process::id()));
        let opts = ClientOptions::new().alt_svc_dir(&dir);
        let (a, b) = (uri("https://a/"), uri("https://b/"));
        // Two clients on one store: both advertisements survive.
        let one = loaded(&opts);
        let two = loaded(&opts);
        one.observe(&a, &h3_headers("h3=\":443\"; ma=3600"));
        two.observe(&b, &h3_headers("h3=\":443\"; ma=3600"));
        two.observe(&uri("https://[::1]/"), &h3_headers("h3=\":443\""));
        saved(one);
        saved(two);
        let cache = loaded(&opts);
        assert_eq!(cache.knows_h3(&a), LEARNS, "persisted");
        assert_eq!(cache.knows_h3(&b), LEARNS, "merged, not overwritten");
        assert_eq!(cache.knows_h3(&uri("https://[::1]/")), LEARNS, "v6");
        // A withdrawal is not undone by the merge.
        cache.observe(&a, &h3_headers("clear"));
        saved(cache);
        assert!(!loaded(&opts).knows_h3(&a));
        // Absurd expiries in the file are never a panic.
        std::fs::create_dir_all(&dir).expect("create temp alt-svc dir");
        std::fs::write(dir.join(FILE), "https://c:443 9999999999999999999\n")
            .expect("write alt-svc fixture");
        let _ = loaded(&opts).knows_h3(&uri("https://c/"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client that loaded an entry and later saves something unrelated
    /// does not bring back what another client withdrew meanwhile; a full
    /// table of fresh entries is not evicted for the file's.
    #[test]
    fn stale_copies_never_win() {
        if !LEARNS {
            return;
        }
        let dir = std::env::temp_dir().join(format!("net-altsvc-stale-{}", std::process::id()));
        let opts = ClientOptions::new().alt_svc_dir(&dir);
        let (a, b) = (uri("https://a/"), uri("https://b/"));
        let seed = loaded(&opts);
        seed.observe(&a, &h3_headers("h3=\":443\"; ma=3600"));
        saved(seed);
        let stale = loaded(&opts);
        let withdraws = loaded(&opts);
        assert_eq!(stale.knows_h3(&a), LEARNS);
        withdraws.observe(&a, &h3_headers("clear"));
        saved(withdraws);
        stale.observe(&b, &h3_headers("h3=\":443\"; ma=3600"));
        saved(stale);
        let after = loaded(&opts);
        assert!(!after.knows_h3(&a), "withdrawal undone by a stale copy");
        assert_eq!(after.knows_h3(&b), LEARNS);
        drop(after);

        // A full file loading into a full live table changes nothing live.
        let filled = AltSvcCache::new(&opts);
        let h = h3_headers("h3=\":443\"; ma=3600");
        for i in 0..CAPACITY {
            filled.observe(&uri(&format!("https://live{i}/")), &h);
        }
        let mut l = filled.learned();
        let on_disk = (0..CAPACITY)
            .map(|i| Entry {
                origin: Origin::new(&format!("disk{i}"), 443),
                expiry: Instant::now() + Duration::from_secs(7200),
                observed: false,
            })
            .collect();
        fill(&mut l.h3, &[], on_disk);
        assert!(l.h3.iter().all(|e| e.observed), "a live entry was evicted");
        drop(l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_dir_is_under_user_cache() {
        let d = app_cache_dir(Path::new("app")).expect("cache base in test env");
        assert!(d.is_absolute() && d.ends_with("app"), "{d:?}");
    }
}

#[cfg(kani)]
mod verify {
    /// Arbitrary short header values never panic.
    #[kani::proof]
    #[kani::unwind(10)]
    fn parse_total() {
        let v: [u8; 8] = kani::any();
        let _ = super::parse(&v, "a", 443);
    }
}
