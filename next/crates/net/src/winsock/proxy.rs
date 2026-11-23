//! WinHTTP is used only for the operating system's asynchronous proxy resolver.

use std::{
    collections::HashMap,
    ffi::c_void,
    future::poll_fn,
    ptr::{null, null_mut},
    slice,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, GlobalFree},
    Networking::WinHttp as wh,
};

use super::{Signal, lock, os_error};
use crate::{Autologon, Error, Kind, Url};

#[derive(Debug)]
struct Handle(*mut c_void);

// SAFETY: WinHTTP session and resolver handles may be used and closed from
// different threads; the wrapper closes its owned handle once.
unsafe impl Send for Handle {}
// SAFETY: WinHTTP permits concurrent use of the resolver; closing requires the last Arc.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns an open WinHTTP handle.
        unsafe { wh::WinHttpCloseHandle(self.0) };
    }
}

struct Resolve {
    resolver: Handle,
    _session: Arc<Handle>,
    done: Signal<Result<Vec<Option<Url>>, Error>>,
    url: Vec<u16>,
    pac: Option<Vec<u16>>,
}

fn registry() -> &'static Mutex<HashMap<usize, Weak<Resolve>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Weak<Resolve>>>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

struct Registration(usize);

impl Registration {
    fn new(context: &Arc<Resolve>) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let mut registry = lock(registry());
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            if id != 0
                && let std::collections::hash_map::Entry::Vacant(entry) = registry.entry(id)
            {
                entry.insert(Arc::downgrade(context));
                return Self(id);
            }
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(registry()).remove(&self.0);
    }
}

fn session() -> Result<Handle, Error> {
    // SAFETY: an asynchronous session with no explicit proxy or user agent.
    let session = unsafe {
        wh::WinHttpOpen(
            null(),
            wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
            null(),
            null(),
            wh::WINHTTP_FLAG_ASYNC,
        )
    };
    if session.is_null() {
        return Err(os_error(
            Kind::Connect,
            "WinHttpOpen for proxy",
            &std::io::Error::last_os_error(),
        ));
    }
    let session = Handle(session);
    let flags =
        wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR | wh::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
    // SAFETY: the session is live and the correctly typed callback is inherited by resolvers.
    let previous = unsafe { wh::WinHttpSetStatusCallback(session.0, Some(completed), flags, 0) };
    if previous.map(|f| f as usize) == Some(usize::MAX) {
        return Err(os_error(
            Kind::Connect,
            "proxy callback",
            &std::io::Error::last_os_error(),
        ));
    }
    Ok(session)
}

#[derive(Default)]
pub(super) struct System(Mutex<Option<Arc<Handle>>>);

impl System {
    pub(super) async fn resolve(
        &self,
        url: &Url,
        autologon: Autologon,
    ) -> Result<Vec<Option<Url>>, Error> {
        let existing = lock(&self.0).clone();
        let session = if let Some(session) = existing {
            session
        } else {
            let created = Arc::new(session()?);
            Arc::clone(lock(&self.0).get_or_insert(created))
        };
        let mut resolving = None;
        poll_fn(|cx| {
            if resolving.is_none() {
                resolving = Some(start(Arc::clone(&session), url, autologon, cx.waker())?);
            }
            match &resolving {
                Some((context, _registration)) => context.done.poll(cx),
                None => Poll::Pending,
            }
        })
        .await
    }
}

fn start(
    session: Arc<Handle>,
    url: &Url,
    autologon: Autologon,
    wake: &Waker,
) -> Result<(Arc<Resolve>, Registration), Error> {
    let mut raw = null_mut();
    // SAFETY: live asynchronous session and writable output handle.
    let status = unsafe { wh::WinHttpCreateProxyResolver(session.0, &raw mut raw) };
    if status != 0 {
        return Err(resolver_error("WinHttpCreateProxyResolver", status));
    }
    let (detect, pac) = user_config();
    let context = Arc::new(Resolve {
        resolver: Handle(raw),
        _session: session,
        done: Signal::default(),
        url: url.as_ref().encode_utf16().chain([0]).collect(),
        pac,
    });
    let mut options = wh::WINHTTP_AUTOPROXY_OPTIONS {
        dwFlags: wh::WINHTTP_AUTOPROXY_ALLOW_STATIC
            | wh::WINHTTP_AUTOPROXY_ALLOW_AUTOCONFIG
            | wh::WINHTTP_AUTOPROXY_ALLOW_CM,
        fAutoLogonIfChallenged: i32::from(!matches!(autologon, Autologon::Never)),
        ..Default::default()
    };
    if detect {
        options.dwFlags |= wh::WINHTTP_AUTOPROXY_AUTO_DETECT;
        options.dwAutoDetectFlags =
            wh::WINHTTP_AUTO_DETECT_TYPE_DHCP | wh::WINHTTP_AUTO_DETECT_TYPE_DNS_A;
    }
    if let Some(pac) = &context.pac {
        options.dwFlags |= wh::WINHTTP_AUTOPROXY_CONFIG_URL;
        options.lpszAutoConfigUrl = pac.as_ptr();
    }
    context.done.watch(wake);
    let registration = Registration::new(&context);
    // SAFETY: the owning context or the callback retains the inputs and handles.
    // The callback context is a registry id, so a late notification can be ignored.
    let status = unsafe {
        wh::WinHttpGetProxyForUrlEx(
            context.resolver.0,
            context.url.as_ptr(),
            &raw const options,
            registration.0,
        )
    };
    // The resolver always answers through the callback: anything else is a failure, and a
    // failure to learn the policy is never a licence to go direct.
    if status == ERROR_IO_PENDING {
        Ok((context, registration))
    } else {
        Err(resolver_error("WinHttpGetProxyForUrlEx", status))
    }
}

fn resolver_error(context: &'static str, status: u32) -> Error {
    Error::new(Kind::Connect, context).with_code(crate::Code::Os(status.cast_signed()))
}

unsafe extern "system" fn completed(
    handle: *mut c_void,
    id: usize,
    status: u32,
    info: *mut c_void,
    size: u32,
) {
    let context = lock(registry()).get(&id).and_then(Weak::upgrade);
    let Some(context) = context else { return };
    let hops = match status {
        wh::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE => proxy_result(handle),
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            let code = if info.is_null() || (size as usize) < size_of::<wh::WINHTTP_ASYNC_RESULT>()
            {
                0
            } else {
                // SAFETY: REQUEST_ERROR supplies a WINHTTP_ASYNC_RESULT.
                unsafe { info.cast::<wh::WINHTTP_ASYNC_RESULT>().read_unaligned() }.dwError
            };
            Err(resolver_error("WinHttpGetProxyForUrlEx", code))
        }
        _ => return,
    };
    context.done.finish(hops);
}

fn proxy_result(handle: *mut c_void) -> Result<Vec<Option<Url>>, Error> {
    let mut result = wh::WINHTTP_PROXY_RESULT::default();
    // SAFETY: completion has delivered a result; handle is live throughout the callback.
    let status = unsafe { wh::WinHttpGetProxyResult(handle, &raw mut result) };
    if status != 0 {
        return Err(resolver_error("WinHttpGetProxyResult", status));
    }
    let hops = if result.pEntries.is_null() {
        route(&[])
    } else {
        // SAFETY: the returned result owns cEntries initialized entries.
        route(unsafe { slice::from_raw_parts(result.pEntries, result.cEntries as usize) })
    };
    // SAFETY: result is owned by this call and nothing still borrows its entries.
    unsafe { wh::WinHttpFreeProxyResult(&raw mut result) };
    hops
}

/// The hops the resolver's policy names, in its order: a direct entry is a direct hop, a proxy
/// entry we can speak to a proxy hop. A result with no usable hop is an error, not a direct
/// connection the policy never allowed.
fn route(entries: &[wh::WINHTTP_PROXY_RESULT_ENTRY]) -> Result<Vec<Option<Url>>, Error> {
    let hops: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            if entry.fProxy == 0 {
                Some(None)
            } else {
                proxy_url(entry).map(Some)
            }
        })
        .collect();
    if hops.is_empty() {
        Err(Error::new(Kind::Connect, "no usable proxy route"))
    } else {
        Ok(hops)
    }
}

fn proxy_url(entry: &wh::WINHTTP_PROXY_RESULT_ENTRY) -> Option<Url> {
    let scheme = match entry.ProxyScheme {
        wh::WINHTTP_INTERNET_SCHEME_HTTP => "http",
        wh::WINHTTP_INTERNET_SCHEME_HTTPS => "https",
        _ => return None,
    };
    // SAFETY: WinHTTP supplies a NUL-terminated host or null.
    let host = String::from_utf16_lossy(unsafe { wide_str(entry.pwszProxy) }?);
    let port = entry.ProxyPort;
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}").parse().ok()
    } else {
        format!("{scheme}://{host}:{port}").parse().ok()
    }
}

/// # Safety
/// ptr is null or points to a readable NUL-terminated UTF-16 string.
unsafe fn wide_str<'a>(ptr: *const u16) -> Option<&'a [u16]> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0;
    // SAFETY: caller supplies a readable string through its terminator.
    while unsafe { ptr.wrapping_add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: these initialized units precede the terminator.
    Some(unsafe { slice::from_raw_parts(ptr, len) })
}

fn user_config() -> (bool, Option<Vec<u16>>) {
    let mut config = wh::WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: config is a valid out parameter for this API.
    if unsafe { wh::WinHttpGetIEProxyConfigForCurrentUser(&raw mut config) } == 0 {
        return (false, None);
    }
    // SAFETY: WinHTTP returns this string in NUL-terminated form, or null.
    let pac = unsafe { wide_str(config.lpszAutoConfigUrl) }.map(|s| [s, &[0]].concat());
    for ptr in [
        config.lpszAutoConfigUrl,
        config.lpszProxy,
        config.lpszProxyBypass,
    ] {
        if !ptr.is_null() {
            // SAFETY: WinHTTP passes these GlobalAlloc allocations to the caller.
            unsafe { GlobalFree(ptr.cast()) };
        }
    }
    (config.fAutoDetect != 0, pac)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(scheme: u32, host: &[u16]) -> wh::WINHTTP_PROXY_RESULT_ENTRY {
        wh::WINHTTP_PROXY_RESULT_ENTRY {
            fProxy: 1,
            ProxyScheme: scheme as _,
            pwszProxy: host.as_ptr().cast_mut(),
            ProxyPort: 8080,
            ..Default::default()
        }
    }

    /// The resolver naming only routes we cannot use, or none, never becomes a direct
    /// connection: the policy did not allow one.
    #[test]
    fn a_result_without_a_usable_hop_is_an_error() {
        let host: Vec<u16> = "proxy.example\0".encode_utf16().collect();
        assert!(route(&[]).is_err());
        let socks = proxy(wh::WINHTTP_INTERNET_SCHEME_SOCKS as u32, &host);
        assert!(route(&[socks]).is_err());
    }

    #[test]
    fn direct_and_http_proxy_entries_are_hops_in_the_policys_order() {
        let host: Vec<u16> = "proxy.example\0".encode_utf16().collect();
        let http = proxy(wh::WINHTTP_INTERNET_SCHEME_HTTP as u32, &host);
        let direct = wh::WINHTTP_PROXY_RESULT_ENTRY::default();
        let hops = route(&[http, direct]).expect("hops");
        assert_eq!(hops.len(), 2);
        assert_eq!(
            hops[0].as_ref().map(Url::as_str),
            Some("http://proxy.example:8080/")
        );
        assert!(hops[1].is_none());
    }

    /// Whatever the machine's policy is, the resolver answers with hops or fails: it never
    /// hangs and never invents a direct route.
    #[test]
    fn the_system_resolver_answers_for_a_remote_origin() {
        let url: Url = "http://origin.invalid/".parse().expect("url");
        let hops = rt::block_on(System::default().resolve(&url, Autologon::Never));
        if let Ok(hops) = hops {
            assert_ne!(hops, []);
        }
    }
}
