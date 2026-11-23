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
    done: Signal<Vec<Option<Url>>>,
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
                resolving = start(Arc::clone(&session), url, autologon, cx.waker())?;
            }
            if let Some((context, _registration)) = &resolving {
                context.done.poll(cx).map(Ok)
            } else {
                Poll::Ready(Ok(vec![None]))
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
) -> Result<Option<(Arc<Resolve>, Registration)>, Error> {
    let mut raw = null_mut();
    // SAFETY: live asynchronous session and writable output handle.
    let status = unsafe { wh::WinHttpCreateProxyResolver(session.0, &raw mut raw) };
    if status != 0 {
        return Err(Error::new(Kind::Connect, "WinHttpCreateProxyResolver")
            .with_code(crate::Code::Os(status.cast_signed())));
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
    Ok((status == ERROR_IO_PENDING).then_some((context, registration)))
}

unsafe extern "system" fn completed(
    handle: *mut c_void,
    id: usize,
    status: u32,
    _info: *mut c_void,
    _size: u32,
) {
    let context = lock(registry()).get(&id).and_then(Weak::upgrade);
    let Some(context) = context else { return };
    let hops = match status {
        wh::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE => proxy_result(handle),
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => vec![None],
        _ => return,
    };
    context.done.finish(hops);
}

fn proxy_result(handle: *mut c_void) -> Vec<Option<Url>> {
    let mut result = wh::WINHTTP_PROXY_RESULT::default();
    // SAFETY: completion has delivered a result; handle is live throughout the callback.
    if unsafe { wh::WinHttpGetProxyResult(handle, &raw mut result) } != 0 {
        return vec![None];
    }
    let mut hops = Vec::new();
    if !result.pEntries.is_null() {
        // SAFETY: the returned result owns cEntries initialized entries.
        let entries = unsafe { slice::from_raw_parts(result.pEntries, result.cEntries as usize) };
        for entry in entries {
            if entry.fProxy == 0 {
                hops.push(None);
            } else if let Some(url) = proxy_url(entry) {
                hops.push(Some(url));
            }
        }
    }
    // SAFETY: result is owned by this call and nothing still borrows its entries.
    unsafe { wh::WinHttpFreeProxyResult(&raw mut result) };
    if hops.is_empty() { vec![None] } else { hops }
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
