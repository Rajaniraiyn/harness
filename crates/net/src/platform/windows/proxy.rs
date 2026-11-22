//! System-proxy routes for the Winsock stack, per origin.
//!
//! Each origin is resolved once with
//! `WinHttpGetProxyForUrlEx` (asynchronous, out of process; `ALLOW_STATIC` /
//! `ALLOW_AUTOCONFIG` / `ALLOW_CM` plus the user's WPAD flag and PAC URL, so
//! the static bypass list applies), and the native route dials the chosen
//! hop. Concurrent misses for one origin share one
//! resolution. No threads or timers: entries expire by TTL (WPAD-like; a
//! network change also shows up as connect failures, which fail over and
//! re-resolve once the whole list is exhausted).
//!
//! One exception to per origin: a plain `http` request while PAC or WPAD
//! is in effect resolves its own URL, uncached, because the script sees the
//! whole URL and may route by path (an `https` URL reaches PAC as
//! `scheme://host:port/` only, as in Chromium, so its per-origin answer is
//! exact). A pooled plain-`http` connection keeps the route it was opened
//! with: connections are pooled per origin.
//!
//! At most [`MAX_ORIGINS`] slots, pending resolutions included, and at
//! most that many resolutions in flight, uncached ones included: past that
//! a request queues until one settles (a resolver per request would grow
//! with the request rate while PAC / WPAD is slow). A cancelled request's
//! queued entry holds only its completion sender, and is dropped instead
//! of resolved when its turn comes. Slots carry identities, so a late
//! failure report or resolver completion for an older route never evicts or
//! replaces a newer one. A failed resolution goes direct for [`FAILED_TTL`]
//! (what `WinHTTP`'s own auto-proxy does when no PAC / WPAD answers).
//! Proxies that refused a connection are remembered, at most [`MAX_BAD`].

use super::vecmap::VecMap;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GlobalFree};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Handle, Hinternet};
use super::{Origin, Session};

/// How long a resolved route is reused.
const ROUTE_TTL: Duration = Duration::from_mins(5);
/// Route TTL after a failed resolution (direct meanwhile, as `WinHTTP` does).
const FAILED_TTL: Duration = Duration::from_secs(30);
/// How long a proxy that refused a connection is skipped.
const BAD_PROXY_FOR: Duration = Duration::from_mins(5);
/// Cached origins.
const MAX_ORIGINS: usize = 64;
/// Proxies remembered as refusing; the one whose penalty ends first goes.
const MAX_BAD: usize = 16;

/// One way to reach an origin.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hop {
    Direct,
    /// NUL-terminated `WINHTTP_PROXY_INFO` server string (`http://host:port`).
    Proxy(Box<[u16]>),
}

/// Ordered hops for one origin (never empty).
#[derive(Debug)]
pub(super) struct Route(Box<[Hop]>);

impl Route {
    pub(super) fn hop(&self, i: usize) -> &Hop {
        &self.0[i]
    }

    #[cfg(test)]
    pub(super) fn new(hops: Vec<Hop>) -> Self {
        Self(hops.into_boxed_slice())
    }
}

/// A request waiting for its origin's first resolution: its route goes
/// here, and a closed sender says the request went away.
pub(super) type Waiter = rt::sync::oneshot::Sender<Arc<Route>>;

enum Slot {
    Ready {
        route: Arc<Route>,
        until: Instant,
    },
    /// `id` names the resolution that will fill it.
    Pending {
        id: u64,
        waiters: Vec<Waiter>,
    },
}

/// What one resolution is for.
enum Job {
    /// Cache slot `id` (if it is still that resolution's).
    Slot(u64),
    /// One request's path and query, uncached: plain `http` while PAC or
    /// WPAD is in effect, where the script sees the whole URL and may route
    /// by path (`https` URLs reach PAC as `scheme://host:port/` only, as in
    /// Chromium, so their per-origin answer is exact).
    Url(Box<str>, Mutex<Option<Waiter>>),
}

#[derive(Default)]
struct State {
    routes: VecMap<Origin, Slot>,
    /// Requests waiting for a free resolver, in order (`Some` path: an
    /// uncached [`Job::Url`]).
    queued: VecDeque<(Origin, Option<Box<str>>, Waiter)>,
    /// [`Job::Url`] resolutions in flight; they share the bound with the
    /// pending slots.
    once: usize,
    /// Proxies that refused a connection, skipped until the instant.
    bad: Vec<(Box<[u16]>, Instant)>,
    /// Last resolution id handed out.
    id: u64,
}

impl State {
    /// [`MAX_ORIGINS`] resolutions are in flight (pending slots plus
    /// uncached ones): a new one waits. Otherwise a slot can always be had
    /// (an expired or other ready route is evicted for one).
    fn busy(&self) -> bool {
        let pending = self
            .routes
            .iter()
            .filter(|(_, s)| matches!(s, Slot::Pending { .. }))
            .count();
        pending + self.once >= MAX_ORIGINS
    }
}

/// Per-session route cache.
#[derive(Default)]
pub(super) struct ProxyCache(Mutex<State>);

impl std::fmt::Debug for ProxyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyCache").finish_non_exhaustive()
    }
}

impl ProxyCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        crate::util::lock(&self.0)
    }

    /// Send `then` the route of `uri` (whose origin is `origin`): at once
    /// on a hit, else once the (possibly shared) resolution completes.
    pub(super) fn route(&self, session: &Arc<Session>, origin: &Origin, uri: &http::Uri, then: Waiter) {
        let s = self.lock();
        if let Some(Slot::Ready { route, until }) = s.routes.get(origin)
            && *until > Instant::now()
        {
            let route = Arc::clone(route);
            drop(s);
            let _ = then.complete(route);
            return;
        }
        drop(s);
        // A plain-http miss under PAC / WPAD resolves its own URL (a hit is
        // a route resolved while neither was in effect, kept for its TTL).
        let (auto_detect, pac) = if origin.secure {
            (false, None)
        } else {
            ie_config()
        };
        let path = (auto_detect || pac.is_some()).then(|| {
            uri.path_and_query()
                .map_or("/", http::uri::PathAndQuery::as_str)
                .into()
        });
        if let Some(job) = self.admit(origin, path, then) {
            self.start(session, origin, job);
        }
    }

    /// Start `job`; a synchronous resolver failure settles it here and lets
    /// queued requests go.
    fn start(&self, session: &Arc<Session>, origin: &Origin, job: Job) {
        if let Err(job) = Resolve::start(session, origin, job) {
            self.settle(origin, &job, failed());
            self.drain(session);
        }
    }

    /// Place `then`: with its origin's pending resolution, in the queue
    /// when [`State::busy`], else as a new resolution the caller starts:
    /// a pending slot, or (`path`) an uncached [`Job::Url`].
    fn admit(&self, origin: &Origin, path: Option<Box<str>>, then: Waiter) -> Option<Job> {
        let mut s = self.lock();
        if path.is_some() {
            if s.busy() {
                s.queued.push_back((origin.clone(), path, then));
                return None;
            }
            s.once += 1;
            return path.map(|p| Job::Url(p, Mutex::new(Some(then))));
        }
        match s.routes.get_mut(origin) {
            Some(Slot::Pending { waiters, .. }) => {
                waiters.push(then);
                return None;
            }
            // Expired (a hit returned already): its slot is reused below.
            Some(Slot::Ready { .. }) => {
                s.routes.remove(origin);
            }
            None => {}
        }
        if s.routes.len() >= MAX_ORIGINS {
            let now = Instant::now();
            s.routes
                .retain(|_, slot| !matches!(slot, Slot::Ready { until, .. } if *until <= now));
            // The route expiring soonest (not the first in table order:
            // removal reorders the table).
            let stale = s
                .routes
                .iter()
                .filter_map(|(o, slot)| match slot {
                    Slot::Ready { until, .. } => Some((until, o)),
                    Slot::Pending { .. } => None,
                })
                .min_by_key(|&(until, _)| *until)
                .map(|(_, o)| o.clone());
            if let Some(o) = stale.filter(|_| s.routes.len() >= MAX_ORIGINS) {
                s.routes.remove(&o);
            }
        }
        if s.busy() {
            s.queued.push_back((origin.clone(), None, then));
            return None;
        }
        s.id += 1;
        let id = s.id;
        s.routes.insert(
            origin.clone(),
            Slot::Pending {
                id,
                waiters: vec![then],
            },
        );
        Some(Job::Slot(id))
    }

    /// The next queued request, once a resolver is free for it. Requests
    /// that went away while queued are dropped, not resolved.
    fn next_queued(&self) -> Option<(Origin, Option<Box<str>>, Waiter)> {
        let mut s = self.lock();
        if s.busy() {
            return None;
        }
        while let Some(q) = s.queued.pop_front() {
            if !q.2.is_closed() {
                return Some(q);
            }
        }
        None
    }

    /// A resolution settled: queued requests go while resolvers are free
    /// (a loop, so a run of synchronous resolver failures never recurses).
    fn drain(&self, session: &Arc<Session>) {
        while let Some((origin, path, then)) = self.next_queued() {
            if let Some(job) = self.admit(&origin, path, then)
                && let Err(job) = Resolve::start(session, &origin, job)
            {
                self.settle(&origin, &job, failed());
            }
        }
    }

    /// Deliver `job`'s result: into its slot, or to its one request.
    fn settle(&self, origin: &Origin, job: &Job, result: (Route, Duration)) {
        match job {
            Job::Slot(id) => self.complete(origin, *id, result),
            Job::Url(_, waiter) => {
                self.lock().once -= 1;
                let waiter = crate::util::lock(waiter).take();
                if let Some(waiter) = waiter {
                    let _ = waiter.complete(Arc::new(result.0));
                }
            }
        }
    }

    /// First usable hop at or after `from` (a proxy marked bad is skipped
    /// while a later hop exists).
    pub(super) fn pick(&self, route: &Route, from: usize) -> Option<usize> {
        let hops = route.0.get(from..)?;
        let s = self.lock();
        let now = Instant::now();
        let bad = |h: &Hop| match h {
            Hop::Proxy(p) => s.bad.iter().any(|(b, until)| b == p && *until > now),
            Hop::Direct => false,
        };
        let good = hops.iter().position(|h| !bad(h)).unwrap_or(0);
        (good < hops.len()).then_some(from + good)
    }

    /// `hop` of `route` could not connect: penalise it if it is a proxy;
    /// when it was the last hop, drop that route (only if it is still the
    /// cached one) so the next request re-resolves.
    pub(super) fn failed(&self, origin: &Origin, route: &Arc<Route>, hop: usize) {
        let mut s = self.lock();
        if let Hop::Proxy(p) = route.hop(hop) {
            let now = Instant::now();
            s.bad.retain(|(b, until)| *until > now && b != p);
            if s.bad.len() >= MAX_BAD
                && let Some(i) = (0..s.bad.len()).min_by_key(|&i| s.bad[i].1)
            {
                s.bad.swap_remove(i);
            }
            s.bad.push((p.clone(), now + BAD_PROXY_FOR));
        }
        if hop + 1 == route.0.len()
            && matches!(s.routes.get(origin), Some(Slot::Ready { route: r, .. }) if Arc::ptr_eq(r, route))
        {
            s.routes.remove(origin);
        }
    }

    /// Deliver resolution `id`'s result into its slot (unless a newer one
    /// owns the origin) and to that slot's waiters.
    fn complete(&self, origin: &Origin, id: u64, (route, ttl): (Route, Duration)) {
        let route = Arc::new(route);
        let waiters = {
            let mut s = self.lock();
            let mine = s
                .routes
                .get_mut(origin)
                .filter(|slot| matches!(slot, Slot::Pending { id: g, .. } if *g == id));
            // Otherwise superseded: a newer slot owns the origin.
            mine.map_or_else(Vec::new, |slot| {
                let ready = Slot::Ready {
                    route: Arc::clone(&route),
                    until: Instant::now() + ttl,
                };
                match std::mem::replace(slot, ready) {
                    Slot::Pending { waiters, .. } => waiters,
                    Slot::Ready { .. } => Vec::new(),
                }
            })
        };
        for w in waiters {
            let _ = w.complete(Arc::clone(&route));
        }
    }

    #[cfg(test)]
    pub(super) fn seed(&self, origin: &Origin, route: Route) {
        let id = {
            let mut s = self.lock();
            s.id += 1;
            let id = s.id;
            s.routes.insert(
                origin.clone(),
                Slot::Pending {
                    id,
                    waiters: Vec::new(),
                },
            );
            id
        };
        self.complete(origin, id, (route, ROUTE_TTL));
    }

    #[cfg(test)]
    pub(super) fn cached(&self, origin: &Origin) -> Option<Arc<Route>> {
        match self.lock().routes.get(origin) {
            Some(Slot::Ready { route, .. }) => Some(Arc::clone(route)),
            _ => None,
        }
    }
}

/// Resolution failed (no PAC, script error, …): go direct for a short while.
fn failed() -> (Route, Duration) {
    (Route(Box::new([Hop::Direct])), FAILED_TTL)
}

/// One in-flight `WinHttpGetProxyForUrlEx`; its context until completion.
struct Resolve {
    session: Arc<Session>,
    origin: Origin,
    job: Job,
    resolver: Handle,
    /// Kept alive for the asynchronous call.
    url: Vec<u16>,
    _pac: Option<Vec<u16>>,
}

impl Resolve {
    /// Start `job` for `origin`; `Err` (the job back) = it failed
    /// synchronously.
    fn start(session: &Arc<Session>, origin: &Origin, job: Job) -> Result<(), Job> {
        let mut raw = ptr::null_mut();
        // SAFETY: async session handle; `raw` receives the resolver.
        let rc = unsafe { wh::WinHttpCreateProxyResolver(session.handle.raw(), &raw mut raw) };
        if rc != 0 {
            return Err(job);
        }
        let Ok(resolver) = Handle::new(raw, "WinHttpCreateProxyResolver") else {
            return Err(job);
        };
        let flags = wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
            | wh::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
        if ffi::set_callback(resolver.raw(), callback, flags).is_err() {
            return Err(job);
        }
        let (auto_detect, pac) = ie_config();
        let (scheme, host) = (if origin.secure { "https" } else { "http" }, &origin.host);
        let path = match &job {
            Job::Url(path, _) => path,
            Job::Slot(_) => "/",
        };
        let url = if host.contains(':') {
            ffi::wide(&format!("{scheme}://[{host}]:{}{path}", origin.port))
        } else {
            ffi::wide(&format!("{scheme}://{host}:{}{path}", origin.port))
        };
        let mut opts = wh::WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: wh::WINHTTP_AUTOPROXY_ALLOW_STATIC
                | wh::WINHTTP_AUTOPROXY_ALLOW_AUTOCONFIG
                | wh::WINHTTP_AUTOPROXY_ALLOW_CM,
            fAutoLogonIfChallenged: 1,
            ..Default::default()
        };
        if auto_detect {
            opts.dwFlags |= wh::WINHTTP_AUTOPROXY_AUTO_DETECT;
            opts.dwAutoDetectFlags =
                wh::WINHTTP_AUTO_DETECT_TYPE_DHCP | wh::WINHTTP_AUTO_DETECT_TYPE_DNS_A;
        }
        if let Some(pac) = &pac {
            opts.dwFlags |= wh::WINHTTP_AUTOPROXY_CONFIG_URL;
            opts.lpszAutoConfigUrl = pac.as_ptr();
        }
        let ctx = Arc::new(Self {
            session: Arc::clone(session),
            origin: origin.clone(),
            job,
            resolver,
            url,
            _pac: pac,
        });
        let lent = ffi::lend(&ctx);
        // SAFETY: valid resolver; `url` / `pac` live in the lent context
        // until the completion callback; `opts` is read during the call.
        let rc = unsafe {
            wh::WinHttpGetProxyForUrlEx(ctx.resolver.raw(), ctx.url.as_ptr(), &raw const opts, lent)
        };
        if rc != ERROR_IO_PENDING {
            // SAFETY: no callback follows a synchronous failure.
            drop(unsafe { ffi::reclaim::<Self>(lent) });
            let ctx = Arc::into_inner(ctx).expect("sole owner after a synchronous failure");
            return Err(ctx.job);
        }
        Ok(())
    }

    /// `GETPROXYFORURL_COMPLETE`: copy the result list.
    fn route(&self) -> (Route, Duration) {
        let mut result = wh::WINHTTP_PROXY_RESULT::default();
        // SAFETY: the resolver just completed; `result` receives OS memory.
        let rc = unsafe { wh::WinHttpGetProxyResult(self.resolver.raw(), &raw mut result) };
        if rc != 0 {
            return failed();
        }
        let entries = if result.pEntries.is_null() {
            &[][..]
        } else {
            // SAFETY: `cEntries` entries at `pEntries`, valid until freed below.
            unsafe { slice::from_raw_parts(result.pEntries, result.cEntries as usize) }
        };
        let hops: Box<[Hop]> = entries.iter().filter_map(hop).collect();
        // SAFETY: filled by WinHttpGetProxyResult; nothing borrows it any more.
        unsafe { wh::WinHttpFreeProxyResult(&raw mut result) };
        if hops.is_empty() {
            return failed();
        }
        (Route(hops), ROUTE_TTL)
    }
}

/// A result entry as a hop (`None` for SOCKS, which `WinHTTP` cannot use).
fn hop(e: &wh::WINHTTP_PROXY_RESULT_ENTRY) -> Option<Hop> {
    if e.fProxy == 0 {
        return Some(Hop::Direct);
    }
    let scheme = match e.ProxyScheme {
        wh::WINHTTP_INTERNET_SCHEME_HTTP => "http",
        wh::WINHTTP_INTERNET_SCHEME_HTTPS => "https",
        _ => return None,
    };
    // SAFETY: a proxy entry carries a NUL-terminated host name.
    let host = String::from_utf16_lossy(unsafe { wide_str(e.pwszProxy) }?);
    let server = if host.contains(':') {
        format!("{scheme}://[{host}]:{}", e.ProxyPort)
    } else {
        format!("{scheme}://{host}:{}", e.ProxyPort)
    };
    Some(Hop::Proxy(ffi::wide(&server).into_boxed_slice()))
}

/// # Safety
/// `p` is null or NUL-terminated UTF-16.
unsafe fn wide_str<'a>(p: *const u16) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    // SAFETY: caller contract — every unit up to the terminator is readable.
    while unsafe { p.wrapping_add(n).read() } != 0 {
        n += 1;
    }
    // SAFETY: `n` initialised units precede the terminator.
    Some(unsafe { slice::from_raw_parts(p, n) })
}

/// The user's auto-detect flag and PAC URL (static settings reach the
/// resolver through `ALLOW_STATIC`).
fn ie_config() -> (bool, Option<Vec<u16>>) {
    let mut c = wh::WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: `c` receives GlobalAlloc'd strings (or nulls), freed below.
    if unsafe { wh::WinHttpGetIEProxyConfigForCurrentUser(&raw mut c) } == 0 {
        return (false, None);
    }
    // SAFETY: NUL-terminated (or null) as returned.
    let pac = unsafe { wide_str(c.lpszAutoConfigUrl) }.map(|s| [s, &[0]].concat());
    for p in [c.lpszAutoConfigUrl, c.lpszProxy, c.lpszProxyBypass] {
        if !p.is_null() {
            // SAFETY: GlobalAlloc'd by WinHTTP, freed once.
            unsafe { GlobalFree(p.cast()) };
        }
    }
    (c.fAutoDetect != 0, pac)
}

unsafe extern "system" fn callback(
    _h: Hinternet,
    context: usize,
    status: u32,
    _info: *mut c_void,
    _info_len: u32,
) {
    if context == 0 {
        return;
    }
    // SAFETY: the context lent in `Resolve::start`; exactly one of
    // COMPLETE / REQUEST_ERROR ends the call.
    let ctx = unsafe { ffi::reclaim::<Resolve>(context) };
    // Waiters start their requests inline: contain a panic there.
    rt::os_callback(move || {
        let result = if status == wh::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE {
            ctx.route()
        } else {
            failed()
        };
        let proxies = &ctx.session.proxies;
        proxies.settle(&ctx.origin, &ctx.job, result);
        proxies.drain(&ctx.session);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(host: &str) -> Origin {
        Origin {
            secure: true,
            host: host.into(),
            port: 443,
        }
    }

    #[test]
    fn stale_failure_and_completion_never_touch_newer_slots() {
        let cache = ProxyCache::default();
        let o = origin("a");
        cache.seed(&o, Route::new(vec![Hop::Direct]));
        let old = cache.cached(&o).expect("seeded");
        cache.seed(&o, Route::new(vec![Hop::Direct]));
        let new = cache.cached(&o).expect("reseeded");
        // The old route's last hop failing must not evict the new route.
        cache.failed(&o, &old, 0);
        assert!(cache.cached(&o).is_some_and(|r| Arc::ptr_eq(&r, &new)));
        // A completion for an older resolution is ignored.
        cache.complete(&o, 0, failed());
        assert!(cache.cached(&o).is_some_and(|r| Arc::ptr_eq(&r, &new)));
        // The current route failing does evict it.
        cache.failed(&o, &new, 0);
        assert!(cache.cached(&o).is_none());
    }

    /// With every slot pending, a new origin waits for one to settle
    /// instead of starting a resolver of its own; once one settles it gets
    /// a slot (the settled route makes room) and its waiter runs on it.
    #[test]
    fn a_full_cache_queues_instead_of_resolving_uncached() {
        let cache = ProxyCache::default();
        let none = || -> Waiter { rt::sync::oneshot::channel().0 };
        let slot = |job: Option<Job>| match job {
            Some(Job::Slot(id)) => id,
            _ => panic!("expected a new slot"),
        };
        let ids: Vec<u64> = (0..MAX_ORIGINS)
            .map(|i| slot(cache.admit(&origin(&format!("h{i}")), None, none())))
            .collect();
        let (waiter, rx) = rt::sync::oneshot::channel();
        let late = origin("late");
        assert!(
            cache.admit(&late, None, waiter).is_none(),
            "queued, no resolver"
        );
        assert!(cache.next_queued().is_none(), "still no free slot");
        cache.complete(&origin("h0"), ids[0], failed());
        let (o, path, then) = cache.next_queued().expect("a slot settled");
        let id = slot(cache.admit(&o, path, then));
        cache.complete(&late, id, failed());
        assert_eq!(rt::run(rx).map(|r| r.0.len()), Ok(1));
        assert!(cache.cached(&late).is_some());
    }

    /// A queued request that went away before its turn is dropped, not
    /// resolved: the free resolver goes to the next live one.
    #[test]
    fn a_cancelled_queued_request_is_not_resolved() {
        let cache = ProxyCache::default();
        let ids: Vec<u64> = (0..MAX_ORIGINS)
            .map(|i| match cache.admit(&origin(&format!("h{i}")), None, rt::sync::oneshot::channel().0) {
                Some(Job::Slot(id)) => id,
                _ => panic!("expected a new slot"),
            })
            .collect();
        let (gone, rx) = rt::sync::oneshot::channel();
        assert!(cache.admit(&origin("gone"), None, gone).is_none(), "queued");
        drop(rx); // its request was cancelled
        let (live, _rx) = rt::sync::oneshot::channel();
        assert!(cache.admit(&origin("live"), None, live).is_none(), "queued");
        cache.complete(&origin("h0"), ids[0], failed());
        let (o, ..) = cache.next_queued().expect("a slot settled");
        assert_eq!(o, origin("live"), "the cancelled one was skipped");
        assert!(cache.next_queued().is_none(), "nothing else queued");
    }

    /// A per-URL (uncached) resolution counts against the resolver bound
    /// like a pending slot, is never cached, and its one request gets the
    /// route.
    #[test]
    fn per_url_resolutions_share_the_bound_and_stay_uncached() {
        let cache = ProxyCache::default();
        let none = || -> Waiter { rt::sync::oneshot::channel().0 };
        let plain = |host: &str| Origin {
            secure: false,
            host: host.into(),
            port: 80,
        };
        for i in 0..MAX_ORIGINS - 1 {
            assert!(
                cache
                    .admit(&origin(&format!("h{i}")), None, none())
                    .is_some()
            );
        }
        let (waiter, rx) = rt::sync::oneshot::channel();
        let job = cache
            .admit(&plain("p"), Some("/a?b".into()), waiter)
            .expect("the last free resolver");
        assert!(matches!(&job, Job::Url(path, _) if &**path == "/a?b"));
        let (queued, _waiting) = rt::sync::oneshot::channel();
        assert!(
            cache.admit(&plain("q"), Some("/".into()), queued).is_none(),
            "bound reached: queued"
        );
        cache.settle(&plain("p"), &job, failed());
        assert_eq!(rt::run(rx).map(|r| r.0.len()), Ok(1));
        assert!(cache.cached(&plain("p")).is_none(), "never cached");
        assert!(cache.next_queued().is_some(), "its resolver is free again");
    }

    /// Refusing proxies are remembered within a bound.
    #[test]
    fn bad_proxies_are_bounded() {
        let cache = ProxyCache::default();
        let o = origin("a");
        for i in 0..MAX_BAD * 2 {
            let p = ffi::wide(&format!("http://p{i}:8080")).into_boxed_slice();
            let route = Arc::new(Route::new(vec![Hop::Proxy(p), Hop::Direct]));
            cache.failed(&o, &route, 0);
        }
        assert_eq!(cache.lock().bad.len(), MAX_BAD);
    }
}
