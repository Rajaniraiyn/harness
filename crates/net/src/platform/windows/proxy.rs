//! System-proxy answer per origin for the `winsock-transport` stack, which
//! serves an origin itself only when the system configuration sends it
//! `DIRECT`; everything else goes to `WinHTTP`, whose automatic-proxy
//! session applies the same configuration (per URL, with its own failover).
//!
//! Each origin is resolved once with `WinHttpGetProxyForUrlEx`
//! (asynchronous, out of process; `ALLOW_STATIC` / `ALLOW_AUTOCONFIG` /
//! `ALLOW_CM` plus the user's WPAD flag and PAC URL, so the static bypass
//! list applies). Concurrent misses for one origin share one resolution. No
//! threads or timers: answers expire by TTL (WPAD-like). A failed resolution
//! counts as direct for [`FAILED_TTL`] (what `WinHTTP`'s own auto-proxy does
//! when no PAC / WPAD answers). Slots carry identities, so a late completion
//! for an older resolution never replaces a newer answer.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use rt::sync::oneshot;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GlobalFree};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Handle, Hinternet};
use super::{Origin, Session};
use crate::error::NetError;

/// How long a resolved answer is reused.
const ROUTE_TTL: Duration = Duration::from_mins(5);
/// Answer TTL after a failed resolution (direct meanwhile, as `WinHTTP` does).
const FAILED_TTL: Duration = Duration::from_secs(30);
/// Cached answers; pending resolutions are bounded by the requests awaiting them.
const MAX_ORIGINS: usize = 64;

enum Slot {
    Ready {
        direct: bool,
        until: Instant,
    },
    /// `id` names the resolution that will fill it.
    Pending {
        id: u64,
        waiters: Vec<oneshot::Sender<bool>>,
    },
}

#[derive(Default)]
struct State {
    routes: HashMap<Origin, Slot>,
    /// Last resolution id handed out.
    id: u64,
}

/// Per-session answer cache.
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

    /// Whether the system configuration reaches `origin` without a proxy.
    pub(super) async fn direct(
        &self,
        session: &Arc<Session>,
        origin: &Origin,
    ) -> Result<bool, NetError> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut s = self.lock();
            match s.routes.get_mut(origin) {
                Some(Slot::Ready { direct, until }) if *until > Instant::now() => {
                    return Ok(*direct);
                }
                Some(Slot::Pending { waiters, .. }) => {
                    waiters.push(tx);
                    None
                }
                _ => {
                    s.evict();
                    s.id += 1;
                    let id = s.id;
                    let waiters = vec![tx];
                    s.routes
                        .insert(origin.clone(), Slot::Pending { id, waiters });
                    Some(id)
                }
            }
        };
        if let Some(id) = id
            && !Resolve::start(session, origin, id)
        {
            self.complete(origin, id, (true, FAILED_TTL));
        }
        rx.await.map_err(|_| NetError::Cancelled)
    }

    /// Deliver a finished resolution to its slot (and that slot's waiters)
    /// unless a newer resolution owns the origin by now.
    fn complete(&self, origin: &Origin, id: u64, (direct, ttl): (bool, Duration)) {
        let waiters = {
            let mut s = self.lock();
            let Some(slot) = s
                .routes
                .get_mut(origin)
                .filter(|slot| matches!(slot, Slot::Pending { id: mine, .. } if *mine == id))
            else {
                return;
            };
            let ready = Slot::Ready {
                direct,
                until: Instant::now() + ttl,
            };
            match std::mem::replace(slot, ready) {
                Slot::Pending { waiters, .. } => waiters,
                Slot::Ready { .. } => Vec::new(),
            }
        };
        for w in waiters {
            let _ = w.complete(direct);
        }
    }

    #[cfg(test)]
    fn cached(&self, origin: &Origin) -> Option<bool> {
        match self.lock().routes.get(origin) {
            Some(Slot::Ready { direct, .. }) => Some(*direct),
            _ => None,
        }
    }
}

impl State {
    /// Make room for one more slot: expired answers go first, then any
    /// answer (a pending slot has requests waiting on it and stays).
    fn evict(&mut self) {
        if self.routes.len() < MAX_ORIGINS {
            return;
        }
        let now = Instant::now();
        self.routes
            .retain(|_, slot| !matches!(slot, Slot::Ready { until, .. } if *until <= now));
        if self.routes.len() >= MAX_ORIGINS
            && let Some(o) = self
                .routes
                .iter()
                .find_map(|(o, slot)| matches!(slot, Slot::Ready { .. }).then(|| o.clone()))
        {
            self.routes.remove(&o);
        }
    }
}

/// One in-flight `WinHttpGetProxyForUrlEx`; its context until completion.
struct Resolve {
    session: Arc<Session>,
    origin: Origin,
    id: u64,
    resolver: Handle,
    /// Kept alive for the asynchronous call.
    url: Vec<u16>,
    _pac: Option<Vec<u16>>,
}

impl Resolve {
    /// Start resolving `origin` for slot `id`; `false` = failed synchronously.
    fn start(session: &Arc<Session>, origin: &Origin, id: u64) -> bool {
        let mut raw = ptr::null_mut();
        // SAFETY: async session handle; `raw` receives the resolver.
        let rc = unsafe { wh::WinHttpCreateProxyResolver(session.handle.raw(), &raw mut raw) };
        let Ok(resolver) = Handle::new(raw, "WinHttpCreateProxyResolver") else {
            return false;
        };
        let flags = wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
            | wh::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
        if rc != 0 || ffi::set_callback(resolver.raw(), callback, flags).is_err() {
            return false;
        }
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
            return false;
        }
        true
    }

    /// `GETPROXYFORURL_COMPLETE`: the first entry `WinHTTP` can use decides.
    fn answer(&self) -> (bool, Duration) {
        let mut result = wh::WINHTTP_PROXY_RESULT::default();
        // SAFETY: the resolver just completed; `result` receives OS memory.
        if unsafe { wh::WinHttpGetProxyResult(self.resolver.raw(), &raw mut result) } != 0 {
            return (true, FAILED_TTL);
        }
        let entries = if result.pEntries.is_null() {
            &[][..]
        } else {
            // SAFETY: `cEntries` entries at `pEntries`, valid until freed below.
            unsafe { slice::from_raw_parts(result.pEntries, result.cEntries as usize) }
        };
        // SOCKS entries are skipped: `WinHTTP` cannot use them either.
        let first = entries.iter().find(|e| {
            e.fProxy == 0
                || matches!(
                    e.ProxyScheme,
                    wh::WINHTTP_INTERNET_SCHEME_HTTP | wh::WINHTTP_INTERNET_SCHEME_HTTPS
                )
        });
        let answer = first.map_or((true, FAILED_TTL), |e| (e.fProxy == 0, ROUTE_TTL));
        // SAFETY: filled by WinHttpGetProxyResult; nothing borrows it any more.
        unsafe { wh::WinHttpFreeProxyResult(&raw mut result) };
        answer
    }
}

/// The user's auto-detect flag and PAC URL (static settings reach the
/// resolver through `ALLOW_STATIC`).
fn ie_config() -> (bool, Option<Vec<u16>>) {
    let mut c = wh::WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: `c` receives GlobalAlloc'd strings (or nulls), freed below.
    if unsafe { wh::WinHttpGetIEProxyConfigForCurrentUser(&raw mut c) } == 0 {
        return (false, None);
    }
    let pac = (!c.lpszAutoConfigUrl.is_null()).then(|| {
        let mut n = 0;
        // SAFETY: NUL-terminated as returned; read up to and including the NUL.
        while unsafe { c.lpszAutoConfigUrl.wrapping_add(n).read() } != 0 {
            n += 1;
        }
        // SAFETY: `n + 1` initialised units, terminator included.
        unsafe { slice::from_raw_parts(c.lpszAutoConfigUrl, n + 1) }.to_vec()
    });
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
    // Completing wakes the waiting requests: contain a panicking waker.
    rt::os_callback(move || {
        let answer = if status == wh::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE {
            ctx.answer()
        } else {
            (true, FAILED_TTL)
        };
        if let Some(cache) = &ctx.session.proxies {
            cache.complete(&ctx.origin, ctx.id, answer);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_completion_never_replaces_a_newer_answer() {
        let cache = ProxyCache::default();
        let o = Origin {
            secure: true,
            host: "a".into(),
            port: 443,
        };
        let pending = |id| Slot::Pending {
            id,
            waiters: Vec::new(),
        };
        crate::util::lock(&cache.0)
            .routes
            .insert(o.clone(), pending(2));
        cache.complete(&o, 1, (false, ROUTE_TTL));
        assert_eq!(cache.cached(&o), None, "older resolution ignored");
        cache.complete(&o, 2, (false, ROUTE_TTL));
        assert_eq!(cache.cached(&o), Some(false));
    }

    #[test]
    fn resolves_and_caches_the_system_answer() {
        let options = crate::ClientOptions::default();
        let session = Arc::new(super::super::open_session(&options).expect("session"));
        let cache = session.proxies.as_ref().expect("system proxy cache");
        let o = Origin {
            secure: false,
            host: "net-test.invalid".into(),
            port: 80,
        };
        let direct = rt::Runtime::new()
            .block_on(cache.direct(&session, &o))
            .expect("answer");
        eprintln!("system proxy for {o:?}: direct = {direct}");
        assert_eq!(cache.cached(&o), Some(direct));
    }
}
