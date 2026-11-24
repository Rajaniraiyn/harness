//! Bounded, private Alt-Svc state for the HTTPS origin.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::Session;

use crate::{Headers, Url};

const LIMIT: usize = 64;
const BROKEN: Duration = Duration::from_secs(300);
const DEFAULT_MAX_AGE: u64 = 86_400;

#[derive(Debug, Default)]
pub(in super::super) struct Cache(Vec<Entry>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in super::super) struct Alternative {
    pub(in super::super) host: Arc<str>,
    pub(in super::super) port: u16,
    expires: Instant,
}

impl Alternative {
    fn same_endpoint(&self, other: &Self) -> bool {
        self.port == other.port && self.host == other.host
    }
}

#[derive(Clone, Debug)]
pub(in super::super) struct Claim(Arc<()>);

#[derive(Debug)]
pub(in super::super) enum Candidate {
    Parked(Arc<Session>),
    Dial(Alternative, Claim),
}

#[derive(Debug)]
struct Entry {
    host: String,
    origin_port: u16,
    alt: Alternative,
    retry_at: Option<Instant>,
    session: Option<Arc<Session>>,
    /// A handshake for the endpoint is under way (in a race, or finishing on its own).
    dialing: Option<Claim>,
}

impl Entry {
    fn matches(&self, origin: &Url) -> bool {
        self.origin_port == origin.port() && self.host.eq_ignore_ascii_case(origin.host())
    }
}

impl Cache {
    pub(in super::super) fn acquire(&mut self, origin: &Url, now: Instant) -> Option<Candidate> {
        let entry = self.0.iter_mut().find(|entry| {
            entry.matches(origin)
                && entry.alt.expires > now
                && entry.retry_at.is_none_or(|at| at <= now)
        })?;
        if let Some(session) = entry.session.as_ref().filter(|session| session.is_open()) {
            return Some(Candidate::Parked(Arc::clone(session)));
        }
        if entry.dialing.is_some() {
            return None;
        }
        let claim = Claim(Arc::new(()));
        entry.dialing = Some(claim.clone());
        Some(Candidate::Dial(entry.alt.clone(), claim))
    }

    fn claimed(&mut self, claim: &Claim) -> Option<&mut Entry> {
        self.0.iter_mut().find(|entry| {
            entry
                .dialing
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.0, &claim.0))
        })
    }

    // Return the old connection so its timer can be released outside the caller's cache lock.
    pub(in super::super) fn park(
        &mut self,
        claim: &Claim,
        session: &Arc<Session>,
    ) -> Option<Arc<Session>> {
        let entry = self.claimed(claim)?;
        entry.retry_at = None;
        entry.dialing = None;
        entry.session.replace(Arc::clone(session))
    }

    pub(in super::super) fn broken(&mut self, claim: &Claim, now: Instant) {
        if let Some(entry) = self.claimed(claim) {
            entry.retry_at = Some(now + BROKEN);
            entry.dialing = None;
        }
    }

    pub(in super::super) fn release(&mut self, claim: &Claim) {
        if let Some(entry) = self.claimed(claim) {
            entry.dialing = None;
        }
    }

    pub(in super::super) fn observe(
        &mut self,
        origin: &Url,
        headers: &Headers,
        now: Instant,
    ) -> Option<Arc<Session>> {
        if !origin.scheme_is_https() {
            return None;
        }
        let old = self.0.iter().position(|entry| entry.matches(origin));
        if headers
            .get_all("alt-svc")
            .any(|v| v.trim().eq_ignore_ascii_case("clear"))
        {
            return old.and_then(|i| self.0.swap_remove(i).session);
        }
        let (host, port, age) = headers
            .get_all("alt-svc")
            .flat_map(alternatives)
            .find_map(|item| parse(item, origin))?;
        let expires = now + Duration::from_secs(age.min(DEFAULT_MAX_AGE * 365));
        let alt = Alternative {
            host,
            port,
            expires,
        };
        if age == 0 {
            return old
                .filter(|&i| self.0[i].alt.same_endpoint(&alt))
                .and_then(|i| self.0.swap_remove(i).session);
        }
        if let Some(i) = old {
            let entry = &mut self.0[i];
            let replaced = if entry.alt.same_endpoint(&alt) {
                None
            } else {
                entry.retry_at = None;
                entry.dialing = None;
                entry.session.take()
            };
            entry.alt = alt;
            return replaced;
        }
        let evicted = if self.0.len() == LIMIT {
            self.0
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.alt.expires)
                .map(|(i, _)| i)
                .and_then(|i| self.0.swap_remove(i).session)
        } else {
            None
        };
        self.0.push(Entry {
            host: origin.host().to_owned(),
            origin_port: origin.port(),
            alt,
            retry_at: None,
            session: None,
            dialing: None,
        });
        evicted
    }
}

fn alternatives(field: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    field.split(move |ch| {
        if escaped {
            escaped = false;
            return false;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return true,
            _ => {}
        }
        false
    })
}

fn parse(item: &str, origin: &Url) -> Option<(Arc<str>, u16, u64)> {
    let (proto, rest) = item.trim().split_once('=')?;
    if proto.trim_end() != "h3" {
        return None;
    }
    let (authority, params) = rest.trim_start().strip_prefix('"')?.split_once('"')?;
    let (host, port) = authority.rsplit_once(':')?;
    let port = port.parse().ok().filter(|&p| p != 0)?;
    let target;
    let host = if host.is_empty() {
        origin.host()
    } else {
        target = Url::try_from(format!("https://{authority}/").as_str()).ok()?;
        if target.path_and_query() != "/" || target.port() != port {
            return None;
        }
        target.host()
    };
    let host = Arc::from(host.to_ascii_lowercase());
    let mut age = DEFAULT_MAX_AGE;
    for param in params.split(';') {
        let Some((key, value)) = param.trim().split_once('=') else {
            continue;
        };
        if key.trim_end().eq_ignore_ascii_case("ma") {
            age = value.trim().trim_matches('"').parse().ok()?;
        }
    }
    Some((host, port, age))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(cache: &mut Cache, origin: &Url, now: Instant) -> (Alternative, Claim) {
        let Some(Candidate::Dial(alt, claim)) = cache.acquire(origin, now) else {
            panic!("expected a dial claim");
        };
        (alt, claim)
    }

    #[test]
    fn broken_entry_survives_repeated_advertisements() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let other = Url::try_from("https://example.test:444/").unwrap();
        let mut headers = Headers::new();
        headers
            .append("alt-svc", "h2=\":443\", h3=\":444\"; ma=600")
            .unwrap();
        let mut cache = Cache::default();
        let now = Instant::now();
        let _ = cache.observe(&origin, &headers, now);
        let (alt, active) = claim(&mut cache, &origin, now);
        assert_eq!(alt.port, 444);
        assert!(cache.acquire(&other, now).is_none());
        cache.broken(&active, now);
        let _ = cache.observe(&origin, &headers, now);
        assert!(cache.acquire(&origin, now + BROKEN / 2).is_none());
        let (next, _) = claim(&mut cache, &origin, now + BROKEN);
        assert_eq!(next.host, alt.host);
        assert_eq!(next.port, alt.port);
        assert!(
            cache
                .acquire(&origin, now + Duration::from_secs(600))
                .is_none()
        );
    }

    #[test]
    fn obsolete_claims_cannot_settle_reinstated_alternatives() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        let mut cache = Cache::default();
        let now = Instant::now();
        headers.append("alt-svc", "h3=\":443\"").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        let (_, stale) = claim(&mut cache, &origin, now);
        headers.insert("alt-svc", "clear").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        headers.insert("alt-svc", "h3=\":443\"").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        let (_, fresh) = claim(&mut cache, &origin, now);

        cache.broken(&stale, now);
        cache.release(&stale);
        assert!(cache.acquire(&origin, now).is_none(), "one dial in flight");
        cache.release(&fresh);
        let _ = claim(&mut cache, &origin, now);
    }

    #[test]
    fn alternative_hosts_are_used_only_for_dialing() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let (host, port, _) = parse("h3=\"edge.example.test:444\"", &origin).unwrap();
        assert_eq!((&*host, port), ("edge.example.test", 444));
        assert!(parse("h3=\"user@example.test:444\"", &origin).is_none());
    }

    #[test]
    fn clear_and_replacement() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        let mut cache = Cache::default();
        let now = Instant::now();
        headers.append("alt-svc", "h3=\":443\"").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        let (_, active) = claim(&mut cache, &origin, now);
        cache.broken(&active, now);
        headers.insert("alt-svc", "h3=\":8443\"").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        assert_eq!(claim(&mut cache, &origin, now).0.port, 8443);
        headers.insert("alt-svc", "clear").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        assert!(cache.acquire(&origin, now).is_none());
    }
}
