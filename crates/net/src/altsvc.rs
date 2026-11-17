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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

/// What one `Alt-Svc` header says about HTTP/3 for its origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advert {
    /// `clear`: forget all alternatives.
    Clear,
    /// `h3` offered for this long.
    H3(Duration),
    /// Nothing usable (no `h3`, or an `h3` on another host).
    None,
}

/// Parse one `Alt-Svc` field value. Only same-host `h3` alternatives count
/// (`h3=":443"`); draft versions (`h3-29`) are ignored.
pub(crate) fn parse(value: &[u8]) -> Advert {
    let value = value.trim_ascii();
    if value.eq_ignore_ascii_case(b"clear") {
        return Advert::Clear;
    }
    for alt in value.split(|&b| b == b',') {
        let mut params = alt.split(|&b| b == b';').map(<[u8]>::trim_ascii);
        let Some((proto, authority)) = params.next().and_then(|p| split_eq(p)) else {
            continue;
        };
        // Same-host alternative only: `":port"`.
        if proto != b"h3" || !authority.starts_with(b"\":") {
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
    Advert::None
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

    /// Record the `Alt-Svc` headers of a response from `origin`.
    pub(crate) fn observe(&self, origin: &str, headers: &HeaderMap) {
        if !LEARNS {
            return;
        }
        let mut adverts = headers
            .get_all(http::header::ALT_SVC)
            .iter()
            .map(|v| parse(v.as_bytes()));
        let Some(advert) = adverts.find(|a| *a != Advert::None) else {
            return;
        };
        let mut l = self.learned();
        l.dirty = true;
        match advert {
            Advert::H3(ma) if !ma.is_zero() => {
                let now = Instant::now();
                insert(
                    &mut l.h3,
                    origin.into(),
                    now.checked_add(ma).unwrap_or(now + DEFAULT_MAX_AGE),
                );
            }
            _ => {
                l.h3.remove(origin);
            }
        }
    }
}

impl Drop for AltSvcCache {
    fn drop(&mut self) {
        let Some(file) = &self.file else { return };
        let l = self.learned.get_mut().expect("alt-svc lock poisoned");
        if l.dirty {
            let _ = save(file, &l.h3); // best effort: a stale store only costs discovery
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
        if let Some(left) = parse_u64(secs.as_bytes()).and_then(|s| s.checked_sub(wall))
            && left > 0
        {
            insert(map, origin.into(), now + Duration::from_secs(left));
        }
    }
}

/// Write-then-rename, so a concurrent reader never sees a torn file.
fn save(file: &Path, map: &HashMap<Box<str>, Instant>) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let (now, wall) = (Instant::now(), unix_now());
    let mut text = String::new();
    for (origin, expiry) in map {
        let left = expiry.saturating_duration_since(now).as_secs();
        if left > 0 {
            let _ = writeln!(text, "{origin} {}", wall + left);
        }
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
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
        assert_eq!(parse(b"clear"), Advert::Clear);
        assert_eq!(
            parse(b"h3=\":443\"; ma=60"),
            Advert::H3(Duration::from_secs(60))
        );
        assert_eq!(
            parse(b"h3-29=\":443\", h3=\":443\""),
            Advert::H3(DEFAULT_MAX_AGE)
        );
        assert_eq!(parse(b"h2=\":443\"; ma=60"), Advert::None);
        assert_eq!(parse(b"h3=\"alt.example:443\""), Advert::None);
        assert_eq!(parse(b"h3=\":443\"; ma=x"), Advert::H3(Duration::ZERO));
        assert_eq!(parse(b""), Advert::None);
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

    #[test]
    fn cache_learns_and_clears() {
        let cache = AltSvcCache::default();
        let o = "https://a:443";
        assert!(!cache.knows_h3(o));
        cache.observe(o, &h3_headers("h3=\":443\"; ma=3600"));
        assert_eq!(cache.knows_h3(o), LEARNS, "learns only without an OS store");
        cache.observe(o, &h3_headers("clear"));
        assert!(!cache.knows_h3(o));
    }

    #[test]
    fn cache_is_bounded() {
        let cache = AltSvcCache::default();
        let h = h3_headers("h3=\":443\"");
        for i in 0..CAPACITY * 2 {
            cache.observe(&format!("https://h{i}:443"), &h);
        }
        let want = if LEARNS { CAPACITY } else { 0 };
        assert_eq!(cache.learned().h3.len(), want, "bounded");
    }

    #[test]
    fn store_round_trips() {
        let dir = std::env::temp_dir().join(format!("net-altsvc-{}", std::process::id()));
        let opts = ClientOptions::new().alt_svc_dir(&dir);
        let o = "https://a:443";
        {
            let cache = AltSvcCache::new(&opts);
            cache.observe(o, &h3_headers("h3=\":443\"; ma=3600"));
        }
        assert_eq!(AltSvcCache::new(&opts).knows_h3(o), LEARNS, "persisted");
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
        let _ = super::parse(&v);
    }
}
