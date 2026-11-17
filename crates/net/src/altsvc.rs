//! Per-client Alt-Svc cache (RFC 7838): which origins advertised HTTP/3.
//!
//! `HttpVersionPref::Auto` only tries QUIC for origins in this cache, so a
//! network that drops UDP never costs a QUIC handshake timeout on first
//! contact. Backends read the answer as `Prepared::h3`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use http::HeaderMap;

/// Default `ma` (RFC 7838 §3.1).
const DEFAULT_MAX_AGE: Duration = Duration::from_hours(24);
/// Bounded: the oldest entry is evicted beyond this.
const CAPACITY: usize = 64;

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

/// Origins (`scheme://host:port`) known to speak HTTP/3, with expiry.
#[derive(Debug, Default)]
pub(crate) struct AltSvcCache {
    h3: Mutex<HashMap<Box<str>, Instant>>,
}

impl AltSvcCache {
    /// `true` while `origin` has an unexpired `h3` advertisement.
    pub(crate) fn knows_h3(&self, origin: &str) -> bool {
        let now = Instant::now();
        let mut map = self.h3.lock().expect("alt-svc lock poisoned");
        match map.get(origin) {
            Some(&expiry) if expiry > now => true,
            Some(_) => {
                map.remove(origin);
                false
            }
            None => false,
        }
    }

    /// Record the `Alt-Svc` headers of a response from `origin`.
    pub(crate) fn observe(&self, origin: &str, headers: &HeaderMap) {
        let mut adverts = headers
            .get_all(http::header::ALT_SVC)
            .iter()
            .map(|v| parse(v.as_bytes()));
        let Some(advert) = adverts.find(|a| *a != Advert::None) else {
            return;
        };
        let mut map = self.h3.lock().expect("alt-svc lock poisoned");
        match advert {
            Advert::H3(ma) if !ma.is_zero() => {
                if map.len() >= CAPACITY && !map.contains_key(origin) {
                    let oldest = map.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        map.remove(&k);
                    }
                }
                let expiry = Instant::now()
                    .checked_add(ma)
                    .unwrap_or_else(|| Instant::now() + DEFAULT_MAX_AGE);
                map.insert(origin.into(), expiry);
            }
            _ => {
                map.remove(origin);
            }
        }
    }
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

    #[test]
    fn cache_learns_and_clears() {
        let cache = AltSvcCache::default();
        let o = "https://a:443";
        assert!(!cache.knows_h3(o));
        let mut h = HeaderMap::new();
        h.insert(
            http::header::ALT_SVC,
            "h3=\":443\"; ma=3600".parse().unwrap(),
        );
        cache.observe(o, &h);
        assert!(cache.knows_h3(o));
        h.insert(http::header::ALT_SVC, "clear".parse().unwrap());
        cache.observe(o, &h);
        assert!(!cache.knows_h3(o));
    }

    #[test]
    fn cache_is_bounded() {
        let cache = AltSvcCache::default();
        let mut h = HeaderMap::new();
        h.insert(http::header::ALT_SVC, "h3=\":443\"".parse().unwrap());
        for i in 0..CAPACITY * 2 {
            cache.observe(&format!("https://h{i}:443"), &h);
        }
        assert_eq!(cache.h3.lock().unwrap().len(), CAPACITY);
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
