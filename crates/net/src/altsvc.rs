//! Which origins speak HTTP/3: user hints + (where the OS stack keeps no
//! shared Alt-Svc store) a learned per-client cache (RFC 7838).
//!
//! `HttpVersionPref::Auto` only tries QUIC for origins known here, so a
//! network that drops UDP never costs a QUIC handshake timeout on first
//! contact. Backends read the answer as `Prepared::h3`.
//!
//! | OS | Alt-Svc store | Here |
//! |---|---|---|
//! | Apple | `CFNetwork` discovers + remembers Alt-Svc per session | hints only |
//! | Android | `HttpEngine` (Cronet) tracks Alt-Svc / broken QUIC, persisted under `setStoragePath` | hints only (backend passes `addQuicHint`) |
//! | Windows | none: WinHTTP never reads `Alt-Svc` (`WINHTTP_PROTOCOL_FLAG_HTTP3` is per request) | hints + learned + optional file |
//! | Linux | curl's cache is per *easy handle*, not shareable via `CURLSH`, re-read on every `CURLOPT_ALTSVC` set and written on every `curl_easy_cleanup` | hints + learned + optional file |
//!
//! On Apple / Android [`LEARNS`] is `false`, so the learning and persistence
//! code is constant-folded away.
//!
//! Learned against the origin that answered (the backend reports the URL
//! after redirects), and only for alternatives the learning backends can
//! dial: WinHTTP's per-request HTTP/3 flag and curl's `CURL_HTTP_VERSION_3`
//! both open QUIC to the origin's own host and port, so `h3` on another
//! port or host is not usable here. A valid field without a usable `h3`
//! replaces what was known (RFC 7838 §3), like `clear`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use http::{HeaderMap, Uri};

use crate::options::ClientOptions;
use crate::policy;

/// The stack keeps no shared Alt-Svc store of its own, so core learns.
pub(crate) const LEARNS: bool = cfg!(any(
    windows,
    all(target_os = "linux", not(target_os = "android"))
));
/// Default `ma` (RFC 7838 §3.1).
const DEFAULT_MAX_AGE: Duration = Duration::from_hours(24);
/// Bounded: the oldest entry is evicted beyond this.
const CAPACITY: usize = 64;
/// File inside `ClientOptions::alt_svc_dir`.
const FILE: &str = "alt-svc.txt";

/// What one `Alt-Svc` field value says about HTTP/3 for its origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advert {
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
pub(crate) fn parse(value: &[u8], host: &str, port: u16) -> Advert {
    let value = value.trim_ascii();
    if value.eq_ignore_ascii_case(b"clear") {
        return Advert::Clear;
    }
    let mut valid = false;
    for alt in value.split(|&b| b == b',') {
        let mut params = alt.split(|&b| b == b';').map(<[u8]>::trim_ascii);
        let Some((proto, authority)) = params.next().and_then(|p| split_eq(p)) else {
            continue;
        };
        let Some((alt_host, alt_port)) = authority
            .strip_prefix(b"\"")
            .and_then(|a| a.strip_suffix(b"\""))
            .and_then(split_authority)
        else {
            continue;
        };
        valid = true;
        if proto != b"h3" || alt_port != port || !(alt_host.is_empty() || same_host(alt_host, host))
        {
            continue;
        }
        let mut max_age = DEFAULT_MAX_AGE;
        for (k, v) in params.filter_map(split_eq) {
            if k.eq_ignore_ascii_case(b"ma") {
                max_age = Duration::from_secs(parse_u64(v).unwrap_or(0));
            }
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
    fn strip(h: &[u8]) -> &[u8] {
        h.strip_prefix(b"[")
            .and_then(|h| h.strip_suffix(b"]"))
            .unwrap_or(h)
    }
    strip(alt).eq_ignore_ascii_case(strip(host.as_bytes()))
}

fn split_eq(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = memchr::memchr(b'=', s)?;
    Some((s[..i].trim_ascii(), s[i + 1..].trim_ascii()))
}

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() || s.len() > 19 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(s.iter().fold(0u64, |n, &d| n * 10 + u64::from(d - b'0')))
}

/// `ClientOptions::h3_hints` as URIs (a bare `host[:port]` means `https`);
/// unparsable entries are skipped.
pub(crate) fn hint_uris(hints: &[String]) -> impl Iterator<Item = Uri> + '_ {
    hints.iter().filter_map(|h| {
        if h.contains("://") {
            h.parse().ok()
        } else {
            format!("https://{h}").parse().ok()
        }
    })
}

/// Hints + learned origins (`scheme://host:port`) that speak HTTP/3.
#[derive(Debug, Default)]
pub(crate) struct AltSvcCache {
    /// User hints; never expire.
    hints: Box<[Box<str>]>,
    learned: Mutex<Learned>,
    /// Persistent store (`LEARNS` targets with `alt_svc_dir`).
    file: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct Learned {
    h3: HashMap<Box<str>, Instant>,
    /// Origins whose advertisement was withdrawn here: a merge on save must
    /// not bring them back from the file (bounded like `h3`).
    withdrawn: HashSet<Box<str>>,
    /// `file` read (lazily, on first use — never at `Client::new`).
    loaded: bool,
    /// Changed since load → write back on drop.
    dirty: bool,
}

impl AltSvcCache {
    /// Hints and store from `options`; nothing touches the disk yet.
    pub(crate) fn new(options: &ClientOptions) -> Self {
        Self {
            hints: hint_uris(&options.h3_hints)
                .filter_map(|u| policy::origin_key(&u))
                .collect(),
            learned: Mutex::default(),
            file: if LEARNS {
                options
                    .alt_svc_dir
                    .as_deref()
                    .and_then(app_cache_dir)
                    .map(|d| d.join(FILE))
            } else {
                None
            },
        }
    }

    fn learned(&self) -> MutexGuard<'_, Learned> {
        let mut l = self.learned.lock().expect("alt-svc lock poisoned");
        if !l.loaded {
            l.loaded = true;
            if let Some(file) = &self.file {
                load(file, &mut l.h3);
            }
        }
        l
    }

    /// `true` for a hinted origin or one with an unexpired `h3` advertisement.
    pub(crate) fn knows_h3(&self, origin: &str) -> bool {
        if self.hints.iter().any(|h| **h == *origin) {
            return true;
        }
        if !LEARNS {
            return false;
        }
        let now = Instant::now();
        let mut l = self.learned();
        match l.h3.get(origin) {
            Some(&expiry) if expiry > now => true,
            Some(_) => {
                l.h3.remove(origin);
                l.dirty = true;
                false
            }
            None => false,
        }
    }

    /// Record the `Alt-Svc` fields of a response that `uri`'s origin sent
    /// (the effective URL after redirects). Free without an `Alt-Svc` field.
    pub(crate) fn observe(&self, uri: &Uri, headers: &HeaderMap) {
        if !LEARNS {
            return;
        }
        let mut values = headers.get_all(http::header::ALT_SVC).iter().peekable();
        if values.peek().is_none() || uri.scheme_str() != Some("https") {
            return; // HTTP/3 is for `https` origins only
        }
        let (_, Some(host), port) = policy::origin(uri) else {
            return;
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
        let Some(origin) = (advert != Advert::Invalid)
            .then(|| policy::origin_key(uri))
            .flatten()
        else {
            return;
        };
        let mut l = self.learned();
        match advert {
            Advert::H3(ma) if !ma.is_zero() => {
                let now = Instant::now();
                let expiry = now
                    .checked_add(ma)
                    .or_else(|| now.checked_add(DEFAULT_MAX_AGE))
                    .unwrap_or(now);
                l.withdrawn.remove(&origin);
                insert(&mut l.h3, origin, expiry);
                l.dirty = true;
            }
            _ => {
                if l.h3.remove(&origin).is_some() || self.file.is_some() {
                    if l.withdrawn.len() >= CAPACITY {
                        l.withdrawn.clear();
                    }
                    l.withdrawn.insert(origin);
                    l.dirty = true;
                }
            }
        }
    }
}

impl Drop for AltSvcCache {
    fn drop(&mut self) {
        let Some(file) = &self.file else { return };
        let l = self.learned.get_mut().expect("alt-svc lock poisoned");
        if l.dirty {
            let _ = save(file, l); // best effort: a stale store only costs discovery
        }
    }
}

fn insert(map: &mut HashMap<Box<str>, Instant>, origin: Box<str>, expiry: Instant) {
    if map.len() >= CAPACITY && !map.contains_key(&origin) {
        let oldest = map.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            map.remove(&k);
        }
    }
    map.insert(origin, expiry);
}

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

/// One `origin unix-expiry-secs` per line; bad or expired lines are skipped.
fn load(file: &Path, map: &mut HashMap<Box<str>, Instant>) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let (now, wall) = (Instant::now(), unix_now());
    for line in text.lines() {
        let Some((origin, secs)) = line.split_once(' ') else {
            continue;
        };
        if let Some(expiry) = parse_u64(secs.as_bytes())
            .and_then(|s| s.checked_sub(wall))
            .filter(|&left| left > 0)
            .and_then(|left| now.checked_add(Duration::from_secs(left)))
        {
            insert(map, origin.into(), expiry);
        }
    }
}

/// Merge with what other clients saved meanwhile (entries this client
/// learned or withdrew win), then write-then-rename through a unique
/// temporary file, so a concurrent reader never sees a torn file and two
/// writers never share one. Writers in one process are serialized.
fn save(file: &Path, l: &mut Learned) -> std::io::Result<()> {
    use std::fmt::Write as _;
    static WRITING: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let _writing = WRITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut on_disk = HashMap::new();
    load(file, &mut on_disk);
    for (origin, expiry) in on_disk {
        if !l.withdrawn.contains(&origin) && !l.h3.contains_key(&origin) {
            insert(&mut l.h3, origin, expiry);
        }
    }
    let (now, wall) = (Instant::now(), unix_now());
    let mut text = String::new();
    for (origin, expiry) in &l.h3 {
        let left = expiry.saturating_duration_since(now).as_secs();
        if left > 0 {
            let _ = writeln!(text, "{origin} {}", wall.saturating_add(left));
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
        assert_eq!(p(b"h3=\":443\"; ma=x"), Advert::H3(Duration::ZERO));
        assert_eq!(p(b""), Advert::Invalid);
        assert_eq!(p(b"h3=:443"), Advert::Invalid, "unquoted authority");
        assert_eq!(p(b"h3=\":99999\""), Advert::Invalid);
    }

    fn h3_headers(v: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(http::header::ALT_SVC, http::HeaderValue::from_static(v));
        h
    }

    #[test]
    fn hints_are_known_everywhere() {
        let opts = ClientOptions::new()
            .h3_hint("Example.com")
            .h3_hint("http://b:8080/x")
            .h3_hint("not a uri");
        let cache = AltSvcCache::new(&opts);
        assert_eq!(cache.hints.len(), 2, "bad hint skipped");
        assert!(cache.knows_h3("https://example.com:443"));
        assert!(cache.knows_h3("http://b:8080"));
        assert!(!cache.knows_h3("https://c:443"));
    }

    fn uri(s: &str) -> Uri {
        s.parse().expect("uri")
    }

    #[test]
    fn cache_learns_and_clears() {
        let cache = AltSvcCache::default();
        let (u, o) = (uri("https://a/x"), "https://a:443");
        assert!(!cache.knows_h3(o));
        cache.observe(&u, &h3_headers("h3=\":443\"; ma=3600"));
        assert_eq!(cache.knows_h3(o), LEARNS, "learns only without an OS store");
        cache.observe(&u, &h3_headers("clear"));
        assert!(!cache.knows_h3(o));
        // A valid replacement without usable h3 withdraws it too.
        cache.observe(&u, &h3_headers("h3=\":443\""));
        cache.observe(&u, &h3_headers("h3=\":8443\", h2=\":443\""));
        assert!(!cache.knows_h3(o), "stale entry cleared");
        // Garbage changes nothing; plain http never learns.
        cache.observe(&u, &h3_headers("h3=\":443\""));
        cache.observe(&u, &h3_headers("nonsense"));
        assert_eq!(cache.knows_h3(o), LEARNS);
        cache.observe(&uri("http://b/"), &h3_headers("h3=\":80\""));
        assert!(!cache.knows_h3("http://b:80"));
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

    #[test]
    fn store_round_trips() {
        let dir = std::env::temp_dir().join(format!("net-altsvc-{}", std::process::id()));
        let opts = ClientOptions::new().alt_svc_dir(&dir);
        let (a, b) = ("https://a:443", "https://b:443");
        {
            // Two clients on one store: both advertisements survive.
            let one = AltSvcCache::new(&opts);
            let two = AltSvcCache::new(&opts);
            one.observe(&uri("https://a/"), &h3_headers("h3=\":443\"; ma=3600"));
            two.observe(&uri("https://b/"), &h3_headers("h3=\":443\"; ma=3600"));
        }
        let cache = AltSvcCache::new(&opts);
        assert_eq!(cache.knows_h3(a), LEARNS, "persisted");
        assert_eq!(cache.knows_h3(b), LEARNS, "merged, not overwritten");
        // A withdrawal is not undone by the merge.
        cache.observe(&uri("https://a/"), &h3_headers("clear"));
        drop(cache);
        assert!(!AltSvcCache::new(&opts).knows_h3(a));
        // Absurd expiries in the file are never a panic.
        std::fs::write(dir.join(FILE), "https://c:443 9999999999999999999\n").unwrap();
        let _ = AltSvcCache::new(&opts).knows_h3("https://c:443");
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
