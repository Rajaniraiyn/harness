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
//! At most [`MAX_ORIGINS`] slots, pending resolutions included, so at most
//! that many resolvers run: when every slot is pending, a request for a new
//! origin queues until one settles (resolving it uncached instead would
//! open one resolver per request). Slots carry identities, so a late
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

/// A request waiting for its origin's first resolution.
type Waiter = Box<dyn FnOnce(Arc<Route>) + Send>;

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

#[derive(Default)]
struct State {
    routes: VecMap<Origin, Slot>,
    /// Requests for new origins while every slot was pending, in order.
    queued: VecDeque<(Origin, Waiter)>,
    /// Proxies that refused a connection, skipped until the instant.
    bad: Vec<(Box<[u16]>, Instant)>,
    /// Last resolution id handed out.
    id: u64,
}

impl State {
    /// No slot can take a new origin: all of them are pending resolutions
    /// (an expired or other ready route is evicted for one).
    fn full_of_pending(&self) -> bool {
        self.routes.len() >= MAX_ORIGINS
            && self
                .routes
                .iter()
                .all(|(_, s)| matches!(s, Slot::Pending { .. }))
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

    /// Run `then` with `origin`'s route: inline on a hit, else once the
    /// (possibly shared) resolution completes.
    pub(super) fn route(
        &self,
        session: &Arc<Session>,
        origin: &Origin,
        then: impl FnOnce(Arc<Route>) + Send + 'static,
    ) {
        let s = self.lock();
        if let Some(Slot::Ready { route, until }) = s.routes.get(origin)
            && *until > Instant::now()
        {
            let route = Arc::clone(route);
            drop(s);
            return then(route);
        }
        drop(s);
        self.miss(session, origin, Box::new(then));
    }

    /// [`Self::route`] past a cache hit; a synchronous resolver failure
    /// settles the slot here and lets queued requests go.
    fn miss(&self, session: &Arc<Session>, origin: &Origin, then: Waiter) {
        if let Some(id) = self.admit(origin, then)
            && Resolve::start(session, origin, id).is_err()
        {
            self.complete(origin, id, failed());
            self.drain(session);
        }
    }

    /// Place `then`: with its origin's pending resolution, in the queue
    /// when no slot is free, else in a new pending slot whose resolution
    /// the caller starts (`Some(id)`).
    fn admit(&self, origin: &Origin, then: Waiter) -> Option<u64> {
        let mut s = self.lock();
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
        if s.full_of_pending() {
            s.queued.push_back((origin.clone(), then));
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
        Some(id)
    }

    /// The next queued request, once a slot can take it.
    fn next_queued(&self) -> Option<(Origin, Waiter)> {
        let mut s = self.lock();
        if s.full_of_pending() {
            return None;
        }
        s.queued.pop_front()
    }

    /// A slot settled: queued requests go while slots are free (a loop, so
    /// a run of synchronous resolver failures never recurses).
    fn drain(&self, session: &Arc<Session>) {
        while let Some((origin, then)) = self.next_queued() {
            if let Some(id) = self.admit(&origin, then)
                && Resolve::start(session, &origin, id).is_err()
            {
                self.complete(&origin, id, failed());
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
            w(Arc::clone(&route));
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
    /// The slot's resolution.
    id: u64,
    resolver: Handle,
    /// Kept alive for the asynchronous call.
    url: Vec<u16>,
    _pac: Option<Vec<u16>>,
}

impl Resolve {
    /// Start resolution `id` of `origin`; `Err` = it failed synchronously.
    fn start(session: &Arc<Session>, origin: &Origin, id: u64) -> Result<(), ()> {
        let mut raw = ptr::null_mut();
        // SAFETY: async session handle; `raw` receives the resolver.
        let rc = unsafe { wh::WinHttpCreateProxyResolver(session.handle.raw(), &raw mut raw) };
        if rc != 0 {
            return Err(());
        }
        let resolver = Handle::new(raw, "WinHttpCreateProxyResolver").map_err(drop)?;
        let flags = wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
            | wh::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
        ffi::set_callback(resolver.raw(), callback, flags).map_err(drop)?;
        let (auto_detect, pac) = ie_config();
        let (scheme, host) = (if origin.secure { "https" } else { "http" }, &origin.host);
        let url = if host.contains(':') {
            ffi::wide(&format!("{scheme}://[{host}]:{}/", origin.port))
        } else {
            ffi::wide(&format!("{scheme}://{host}:{}/", origin.port))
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
            id,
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
            return Err(());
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
        proxies.complete(&ctx.origin, ctx.id, result);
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
        let none = || -> Waiter { Box::new(|_| {}) };
        let ids: Vec<u64> = (0..MAX_ORIGINS)
            .map(|i| {
                cache
                    .admit(&origin(&format!("h{i}")), none())
                    .expect("a slot")
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let late = origin("late");
        let waiter: Waiter = Box::new(move |r: Arc<Route>| {
            let _ = tx.send(r.0.len());
        });
        assert_eq!(cache.admit(&late, waiter), None, "queued, no resolver");
        assert!(cache.next_queued().is_none(), "still no free slot");
        cache.complete(&origin("h0"), ids[0], failed());
        let (o, then) = cache.next_queued().expect("a slot settled");
        let id = cache.admit(&o, then).expect("its own slot");
        cache.complete(&late, id, failed());
        assert_eq!(rx.try_recv(), Ok(1));
        assert!(cache.cached(&late).is_some());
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
