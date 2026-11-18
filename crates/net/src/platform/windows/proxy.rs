//! Opt-in per-origin system-proxy cache ([`ProxyResolution::PerOrigin`]).
//!
//! The session is opened without a proxy; each origin is resolved once with
//! `WinHttpGetProxyForUrlEx` (asynchronous, out of process; `ALLOW_STATIC` /
//! `ALLOW_AUTOCONFIG` / `ALLOW_CM` plus the user's WPAD flag and PAC URL, so
//! the static bypass list applies), and requests apply the chosen hop with
//! `WINHTTP_OPTION_PROXY` (`WinHTTP` still sends loopback targets direct). Concurrent misses for one origin share one
//! resolution. No threads or timers: entries expire by TTL (WPAD-like; a
//! network change also shows up as connect failures, which fail over and
//! re-resolve once the whole list is exhausted).
//!
//! [`ProxyResolution::PerOrigin`]: crate::ProxyResolution::PerOrigin

use std::collections::HashMap;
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
    Ready { route: Arc<Route>, until: Instant },
    Pending(Vec<Waiter>),
}

#[derive(Default)]
struct State {
    routes: HashMap<Origin, Slot>,
    /// Proxies that refused a connection, skipped until the instant.
    bad: Vec<(Box<[u16]>, Instant)>,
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
        self.0.lock().expect("proxy cache lock poisoned")
    }

    /// Run `then` with `origin`'s route: inline on a hit, else once the
    /// (possibly shared) resolution completes.
    pub(super) fn route(
        &self,
        session: &Arc<Session>,
        origin: &Origin,
        then: impl FnOnce(Arc<Route>) + Send + 'static,
    ) {
        let mut s = self.lock();
        match s.routes.get_mut(origin) {
            Some(Slot::Ready { route, until }) if *until > Instant::now() => {
                let route = Arc::clone(route);
                drop(s);
                return then(route);
            }
            Some(Slot::Pending(waiters)) => return waiters.push(Box::new(then)),
            _ => {}
        }
        if s.routes.len() >= MAX_ORIGINS {
            let now = Instant::now();
            s.routes
                .retain(|_, slot| !matches!(slot, Slot::Ready { until, .. } if *until <= now));
            let stale = s
                .routes
                .iter()
                .find_map(|(o, slot)| matches!(slot, Slot::Ready { .. }).then(|| o.clone()));
            if let Some(o) = stale.filter(|_| s.routes.len() >= MAX_ORIGINS) {
                s.routes.remove(&o);
            }
        }
        s.routes
            .insert(origin.clone(), Slot::Pending(vec![Box::new(then)]));
        drop(s);
        if Resolve::start(session, origin).is_none() {
            self.complete(origin, failed());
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

    /// `hop` could not connect: penalise it if it is a proxy; when it was
    /// the last hop, drop the route so the next request re-resolves.
    pub(super) fn failed(&self, origin: &Origin, route: &Route, hop: usize) {
        let mut s = self.lock();
        if let Hop::Proxy(p) = route.hop(hop) {
            let now = Instant::now();
            s.bad.retain(|(b, until)| *until > now && b != p);
            s.bad.push((p.clone(), now + BAD_PROXY_FOR));
        }
        if hop + 1 == route.0.len() {
            s.routes.remove(origin);
        }
    }

    /// Store a finished resolution and run its waiters.
    fn complete(&self, origin: &Origin, (route, ttl): (Route, Duration)) {
        let route = Arc::new(route);
        let ready = Slot::Ready {
            route: Arc::clone(&route),
            until: Instant::now() + ttl,
        };
        let waiters = match self.lock().routes.insert(origin.clone(), ready) {
            Some(Slot::Pending(w)) => w,
            _ => Vec::new(),
        };
        for w in waiters {
            w(Arc::clone(&route));
        }
    }

    #[cfg(test)]
    pub(super) fn seed(&self, origin: &Origin, route: Route) {
        self.complete(origin, (route, ROUTE_TTL));
    }

    #[cfg(test)]
    pub(super) fn is_bad(&self, proxy: &[u16]) -> bool {
        self.lock().bad.iter().any(|(b, _)| &**b == proxy)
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
    resolver: Handle,
    /// Kept alive for the asynchronous call.
    url: Vec<u16>,
    _pac: Option<Vec<u16>>,
}

impl Resolve {
    fn start(session: &Arc<Session>, origin: &Origin) -> Option<()> {
        let mut raw = ptr::null_mut();
        // SAFETY: async session handle; `raw` receives the resolver.
        let rc = unsafe { wh::WinHttpCreateProxyResolver(session.handle.raw(), &raw mut raw) };
        if rc != 0 {
            return None;
        }
        let resolver = Handle::new(raw, "WinHttpCreateProxyResolver").ok()?;
        let flags = wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
            | wh::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
        ffi::set_callback(resolver.raw(), callback, flags).ok()?;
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
            return None;
        }
        Some(())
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
    let result = if status == wh::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE {
        ctx.route()
    } else {
        failed()
    };
    if let Some(cache) = &ctx.session.proxies {
        cache.complete(&ctx.origin, result);
    }
}
