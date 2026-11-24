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

#[derive(Debug)]
struct Entry {
    host: String,
    origin_port: u16,
    alt: Alternative,
    retry_at: Option<Instant>,
    session: Option<Arc<Session>>,
    /// A handshake for the endpoint is under way (in a race, or finishing on its own).
    dialing: bool,
}

impl Entry {
    fn matches(&self, origin: &Url) -> bool {
        self.origin_port == origin.port() && self.host.eq_ignore_ascii_case(origin.host())
    }
}

impl Cache {
    pub(in super::super) fn get(&self, origin: &Url, now: Instant) -> Option<Alternative> {
        self.0
            .iter()
            .find(|entry| {
                entry.matches(origin)
                    && entry.alt.expires > now
                    && entry.retry_at.is_none_or(|at| at <= now)
            })
            .map(|entry| entry.alt.clone())
    }

    pub(in super::super) fn session(
        &self,
        origin: &Url,
        alt: &Alternative,
    ) -> Option<Arc<Session>> {
        self.0
            .iter()
            .find(|entry| entry.matches(origin) && entry.alt.same_endpoint(alt))
            .and_then(|entry| entry.session.as_ref().filter(|session| session.is_open()))
            .map(Arc::clone)
    }

    // Return the old connection so its timer can be released outside the caller's cache lock.
    pub(in super::super) fn park(
        &mut self,
        origin: &Url,
        alt: &Alternative,
        session: &Arc<Session>,
    ) -> Option<Arc<Session>> {
        let entry = self
            .0
            .iter_mut()
            .find(|entry| entry.matches(origin) && entry.alt.same_endpoint(alt))?;
        entry.retry_at = None;
        entry.dialing = false;
        entry.session.replace(Arc::clone(session))
    }

    pub(in super::super) fn broken(&mut self, origin: &Url, alt: &Alternative, now: Instant) {
        if let Some(entry) = self
            .0
            .iter_mut()
            .find(|entry| entry.matches(origin) && entry.alt.same_endpoint(alt))
        {
            entry.retry_at = Some(now + BROKEN);
            entry.dialing = false;
        }
    }

    /// Takes the right to dial `alt`: `false` when a handshake for it is already pending (its
    /// outcome decides, [`park`](Self::park) or [`broken`](Self::broken)).
    pub(in super::super) fn claim(&mut self, origin: &Url, alt: &Alternative) -> bool {
        let Some(entry) = self
            .0
            .iter_mut()
            .find(|entry| entry.matches(origin) && entry.alt.same_endpoint(alt))
        else {
            return false;
        };
        !std::mem::replace(&mut entry.dialing, true)
    }

    /// Gives up a claim whose dial ended with no outcome (the request was dropped).
    pub(in super::super) fn release(&mut self, origin: &Url, alt: &Alternative) {
        if let Some(entry) = self
            .0
            .iter_mut()
            .find(|entry| entry.matches(origin) && entry.alt.same_endpoint(alt))
        {
            entry.dialing = false;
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
                entry.dialing = false;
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
            dialing: false,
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
        let alt = cache.get(&origin, now).expect("advertised");
        assert_eq!(alt.port, 444);
        assert_eq!(cache.get(&other, now), None);
        cache.broken(&origin, &alt, now);
        let _ = cache.observe(&origin, &headers, now);
        assert_eq!(cache.get(&origin, now + BROKEN / 2), None);
        assert_eq!(cache.get(&origin, now + BROKEN), Some(alt));
        assert_eq!(cache.get(&origin, now + Duration::from_secs(600)), None);
    }

    #[test]
    fn one_handshake_at_a_time_per_endpoint() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        headers.append("alt-svc", "h3=\":443\"; ma=600").unwrap();
        let mut cache = Cache::default();
        let now = Instant::now();
        let _ = cache.observe(&origin, &headers, now);
        let alt = cache.get(&origin, now).expect("advertised");
        assert!(cache.claim(&origin, &alt));
        assert!(!cache.claim(&origin, &alt), "pending: no second dial");
        cache.broken(&origin, &alt, now);
        assert!(cache.claim(&origin, &alt), "an outcome frees the claim");
        cache.release(&origin, &alt);
        assert!(cache.claim(&origin, &alt), "so does giving it up");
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
        let alt = cache.get(&origin, now).unwrap();
        cache.broken(&origin, &alt, now);
        headers.insert("alt-svc", "h3=\":8443\"").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        assert_eq!(cache.get(&origin, now).unwrap().port, 8443);
        headers.insert("alt-svc", "clear").unwrap();
        let _ = cache.observe(&origin, &headers, now);
        assert_eq!(cache.get(&origin, now), None);
    }
}
