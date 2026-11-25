//! Bounded, private Alt-Svc state for the HTTPS origin.

use std::{
    future::poll_fn,
    sync::{Arc, Mutex, Weak},
    task::Poll,
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;

use super::super::{lock, route::DialJob};
use super::Session;

use crate::{Headers, Url};

const LIMIT: usize = 64;
const BROKEN: Duration = Duration::from_secs(300);
const DEFAULT_MAX_AGE: u64 = 86_400;

#[derive(Debug, Default)]
pub(in super::super) struct Cache(
    Vec<Entry>,
    #[cfg(net_test_tls)] Arc<atomic_waker::AtomicWaker>,
);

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

/// The identity of one in-flight handshake.
#[derive(Clone, Debug)]
pub(in super::super) struct Claim(Arc<Mutex<Progress>>);

#[derive(Debug)]
enum Progress {
    Pending(Vec<Weak<AtomicWaker>>),
    Ready(Option<Weak<Session>>),
}

impl Claim {
    /// Wait for the shared dial, without registering a waker beyond this wait's lifetime.
    pub(in super::super) async fn wait(&self) -> Option<Arc<Session>> {
        let wake = Arc::new(AtomicWaker::new());
        let weak = Arc::downgrade(&wake);
        poll_fn(|cx| {
            wake.register(cx.waker());
            match &mut *lock(&self.0) {
                Progress::Ready(session) => Poll::Ready(
                    session
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .filter(|session| session.is_open()),
                ),
                Progress::Pending(waiters) => {
                    waiters.retain(|waiter| waiter.strong_count() != 0);
                    if !waiters.iter().any(|waiter| waiter.ptr_eq(&weak)) {
                        waiters.push(Weak::clone(&weak));
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }

    fn finish(&self, session: Option<&Arc<Session>>) {
        let waiters = {
            let mut progress = lock(&self.0);
            let Progress::Pending(waiters) = &mut *progress else {
                return;
            };
            let waiters = std::mem::take(waiters);
            *progress = Progress::Ready(session.map(Arc::downgrade));
            waiters
        };
        for waiter in waiters.into_iter().filter_map(|waiter| waiter.upgrade()) {
            waiter.wake();
        }
    }
}

/// A connection to reuse or the sole right to dial its alternative.
#[derive(Debug)]
pub(in super::super) enum Candidate {
    Parked(Arc<Session>),
    Dial(Alternative, Claim),
    Pending(Claim),
}

#[derive(Debug)]
struct Entry {
    host: String,
    origin_port: u16,
    alt: Alternative,
    retry_at: Option<Instant>,
    session: Option<Parked>,
    /// A handshake for the endpoint is under way (in a race, or finishing on its own).
    dialing: Option<Dial>,
}

#[derive(Debug)]
struct Dial {
    claim: Claim,
    job: Option<Arc<DialJob>>,
}

impl Drop for Dial {
    fn drop(&mut self) {
        drop(self.job.take());
        self.claim.finish(None);
    }
}

#[derive(Debug)]
struct Parked(Arc<Session>);

impl Drop for Parked {
    fn drop(&mut self) {
        self.0.retire();
    }
}

impl Entry {
    fn matches(&self, origin: &Url) -> bool {
        self.origin_port == origin.port() && self.host.eq_ignore_ascii_case(origin.host())
    }
}

impl Cache {
    fn expired(&mut self, now: Instant) -> Vec<Entry> {
        self.0
            .extract_if(.., |entry| entry.alt.expires <= now)
            .collect()
    }

    /// Reuse an open session or claim the advertised alternative under the same lock.
    pub(in super::super) fn acquire(
        cache: &Mutex<Self>,
        origin: &Url,
        now: Instant,
    ) -> Option<Candidate> {
        let mut cache = super::super::lock(cache);
        let retired = cache.expired(now);
        let candidate = cache.candidate(origin, now);
        drop(cache);
        drop(retired);
        candidate
    }

    fn candidate(&mut self, origin: &Url, now: Instant) -> Option<Candidate> {
        let entry = self.0.iter_mut().find(|entry| {
            entry.matches(origin)
                && entry.alt.expires > now
                && entry.retry_at.is_none_or(|at| at <= now)
        })?;
        if let Some(session) = entry
            .session
            .as_ref()
            .map(|parked| &parked.0)
            .filter(|session| session.is_open())
        {
            return Some(Candidate::Parked(Arc::clone(session)));
        }
        if let Some(dial) = &entry.dialing {
            return Some(Candidate::Pending(dial.claim.clone()));
        }
        let claim = Claim(Arc::new(Mutex::new(Progress::Pending(Vec::new()))));
        entry.dialing = Some(Dial {
            claim: claim.clone(),
            job: None,
        });
        Some(Candidate::Dial(entry.alt.clone(), claim))
    }

    fn claimed(&mut self, claim: &Claim) -> Option<&mut Entry> {
        self.0.iter_mut().find(|entry| {
            entry
                .dialing
                .as_ref()
                .is_some_and(|dial| Arc::ptr_eq(&dial.claim.0, &claim.0))
        })
    }

    /// Keep the background handshake alive while its entry retains the claim.
    pub(in super::super) fn continue_dial(&mut self, claim: &Claim, job: &Arc<DialJob>) -> bool {
        let Some(dial) = self.claimed(claim).and_then(|entry| entry.dialing.as_mut()) else {
            return false;
        };
        dial.job = Some(Arc::clone(job));
        true
    }

    /// Install the negotiated session if this handshake still owns its claim.
    pub(in super::super) fn park(cache: &Mutex<Self>, claim: &Claim, session: &Arc<Session>) {
        let mut cache = super::super::lock(cache);
        let Some(entry) = cache.claimed(claim) else {
            return;
        };
        entry.retry_at = None;
        let dial = entry.dialing.take();
        let old = entry.session.replace(Parked(Arc::clone(session)));
        #[cfg(net_test_tls)]
        let wake = Arc::clone(&cache.1);
        drop(cache);
        drop(old);
        claim.finish(Some(session));
        drop(dial);
        #[cfg(net_test_tls)]
        wake.wake();
    }

    #[cfg(net_test_tls)]
    pub(in super::super) fn poll_parked(
        &self,
        origin: &Url,
        cx: &std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.1.register(cx.waker());
        if self.0.iter().any(|entry| {
            entry.matches(origin)
                && entry
                    .session
                    .as_ref()
                    .is_some_and(|parked| parked.0.is_open())
        }) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }

    /// Settle an unsuccessful dial, with a cooldown only for a failed alternative.
    pub(in super::super) fn failed(cache: &Mutex<Self>, claim: &Claim, broken_at: Option<Instant>) {
        let dial = lock(cache).claimed(claim).and_then(|entry| {
            entry.retry_at = broken_at.map(|now| now + BROKEN);
            entry.dialing.take()
        });
        drop(dial);
    }

    /// Apply an HTTPS response's Alt-Svc update.
    pub(in super::super) fn observe(
        cache: &Mutex<Self>,
        origin: &Url,
        headers: &Headers,
        now: Instant,
    ) {
        if !origin.scheme_is_https() {
            return;
        }
        let mut cache = super::super::lock(cache);
        let retired = cache.expired(now);
        let old = cache.update(origin, headers, now);
        drop(cache);
        drop(old);
        drop(retired);
    }

    fn update(&mut self, origin: &Url, headers: &Headers, now: Instant) -> Option<Entry> {
        let old = self.0.iter().position(|entry| entry.matches(origin));
        if headers
            .get_all("alt-svc")
            .any(|v| v.trim().eq_ignore_ascii_case("clear"))
        {
            return old.map(|i| self.0.swap_remove(i));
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
                .map(|i| self.0.swap_remove(i));
        }
        let entry = Entry {
            host: origin.host().to_owned(),
            origin_port: origin.port(),
            alt,
            retry_at: None,
            session: None,
            dialing: None,
        };
        if let Some(i) = old {
            let old = &mut self.0[i];
            if old.alt.same_endpoint(&entry.alt) {
                old.alt = entry.alt;
                return None;
            }
            return Some(std::mem::replace(old, entry));
        }
        let evicted = if self.0.len() == LIMIT {
            self.0
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.alt.expires)
                .map(|(i, _)| i)
                .map(|i| self.0.swap_remove(i))
        } else {
            None
        };
        self.0.push(entry);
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
        let Some(Candidate::Dial(alt, claim)) = cache.candidate(origin, now) else {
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
        let cache = Mutex::new(Cache::default());
        let now = Instant::now();
        Cache::observe(&cache, &origin, &headers, now);
        let (alt, active) = claim(&mut lock(&cache), &origin, now);
        assert_eq!(alt.port, 444);
        assert!(Cache::acquire(&cache, &other, now).is_none());
        Cache::failed(&cache, &active, Some(now));
        Cache::observe(&cache, &origin, &headers, now);
        assert!(Cache::acquire(&cache, &origin, now + BROKEN / 2).is_none());
        let (next, _) = claim(&mut lock(&cache), &origin, now + BROKEN);
        assert_eq!(next.host, alt.host);
        assert_eq!(next.port, alt.port);
        assert!(Cache::acquire(&cache, &origin, now + Duration::from_secs(600)).is_none());
    }

    #[test]
    fn obsolete_claims_cannot_settle_reinstated_alternatives() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        let cache = Mutex::new(Cache::default());
        let now = Instant::now();
        headers.append("alt-svc", "h3=\":443\"").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        let (_, stale) = claim(&mut lock(&cache), &origin, now);
        headers.insert("alt-svc", "clear").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        headers.insert("alt-svc", "h3=\":443\"").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        let (_, fresh) = claim(&mut lock(&cache), &origin, now);

        Cache::failed(&cache, &stale, Some(now));
        assert!(matches!(
            Cache::acquire(&cache, &origin, now),
            Some(Candidate::Pending(active)) if Arc::ptr_eq(&fresh.0, &active.0)
        ));
        Cache::failed(&cache, &fresh, None);
        let _ = claim(&mut lock(&cache), &origin, now);
    }

    #[test]
    fn expired_advertisements_lose_their_claim() {
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        headers.append("alt-svc", "h3=\":443\"; ma=1").unwrap();
        let cache = Mutex::new(Cache::default());
        let now = Instant::now();
        Cache::observe(&cache, &origin, &headers, now);
        let Some(Candidate::Dial(_, claim)) = Cache::acquire(&cache, &origin, now) else {
            panic!("expected a dial");
        };
        let expired = now + Duration::from_secs(1);
        assert!(Cache::acquire(&cache, &origin, expired).is_none());
        assert!(super::super::super::lock(&cache).claimed(&claim).is_none());
        Cache::observe(&cache, &origin, &headers, expired);
        assert!(Cache::acquire(&cache, &origin, expired).is_some());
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
        let cache = Mutex::new(Cache::default());
        let now = Instant::now();
        headers.append("alt-svc", "h3=\":443\"").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        let (_, active) = claim(&mut lock(&cache), &origin, now);
        Cache::failed(&cache, &active, Some(now));
        headers.insert("alt-svc", "h3=\":8443\"").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        assert_eq!(claim(&mut lock(&cache), &origin, now).0.port, 8443);
        headers.insert("alt-svc", "clear").unwrap();
        Cache::observe(&cache, &origin, &headers, now);
        assert!(Cache::acquire(&cache, &origin, now).is_none());
    }
}
