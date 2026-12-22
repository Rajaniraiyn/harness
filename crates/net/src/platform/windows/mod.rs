//! Windows: one lazy async `WinHTTP` session per client.
//!
//! `WinHTTP` follows redirects natively (rewriting methods like browsers)
//! and would forward every caller header across origins: the `REDIRECT`
//! callback strips credentials ([`Strip`]). Pure decisions live in
//! [`logic`] (compiled and tested on every target); OS calls in [`ffi`];
//! the request state machine in [`transfer`]; the WebSocket in [`ws`].

mod ffi;
mod logic;
mod transfer;
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use self::ffi::{Handle, Hinternet};
use crate::error::NetError;
use crate::exchange::ChunkSender;
use crate::options::windows::Autologon;
use crate::options::{ClientOptions, HttpVersionPref};
use crate::policy::{self, ProxyOptions};
use crate::transport::{BoxFuture, Prepared, Transport, WsTransport};

/// Advance [`crate::network`] when the default network may have changed:
/// joining or leaving a network (Wi-Fi, dock, VPN, tether) adds or removes a
/// unicast address, and a resume from sleep may wake on another network or
/// find the old flows dropped. One registration per process, made by the
/// first state that depends on the network (an HTTP/3 penalty); both
/// callbacks fire only on events.
pub(crate) fn watch_network() {
    unsafe extern "system" fn address(
        _context: *const std::ffi::c_void,
        _row: *const std::ffi::c_void,
        kind: i32,
    ) {
        if kind == ffi::MIB_ADD_INSTANCE || kind == ffi::MIB_DELETE_INSTANCE {
            crate::network::changed();
        }
    }
    unsafe extern "system" fn power(
        _context: *const std::ffi::c_void,
        event: u32,
        _setting: *const std::ffi::c_void,
    ) -> u32 {
        if event == ffi::PBT_APMRESUMEAUTOMATIC {
            crate::network::changed();
        }
        0
    }
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        ffi::notify_address_change(address);
        ffi::notify_power_event(power);
    });
}

/// The `WinHTTP` session handle. Each transfer holds an `Arc`, so the
/// session outlives every request even if the client is dropped mid-transfer.
#[derive(Debug)]
struct Session {
    handle: Handle,
    /// This `winhttp.dll` speaks HTTP/3 (probed once at open).
    h3: bool,
    /// One QUIC dial per origin at a time.
    dials: logic::Dials<transfer::Transfer>,
}

/// The `WinHTTP` transport: options plus the lazily opened session.
#[derive(Debug)]
pub(crate) struct WinHttp {
    /// `WinHttpOpen` deferred until the first `start` / `connect_ws`. A
    /// failure is not kept: the next request tries again.
    session: OnceLock<Arc<Session>>,
    /// Its proxy configuration, validated when the client is created.
    access: Access,
    options: Arc<ClientOptions>,
}

/// `WinHttpOpen`'s access type, named proxy list and bypass list.
#[derive(Debug)]
struct Access {
    kind: u32,
    proxy: Option<Vec<u16>>,
    bypass: Option<Vec<u16>>,
}

impl WinHttp {
    /// Cheap: the OS session opens on first use; options that cannot work
    /// fail here.
    ///
    /// # Errors
    /// An `https://` proxy (`WinHTTP` speaks plaintext to a named proxy).
    pub(crate) fn open(options: &Arc<ClientOptions>) -> Result<Self, NetError> {
        Ok(Self {
            session: OnceLock::new(),
            access: access(options)?,
            options: Arc::clone(options),
        })
    }

    fn session(&self) -> Result<&Arc<Session>, NetError> {
        if let Some(session) = self.session.get() {
            return Ok(session);
        }
        let session = Arc::new(open_session(&self.options, &self.access)?);
        // A racing first request's session, if it won, is the one kept.
        Ok(self.session.get_or_init(|| session))
    }
}

impl Transport for WinHttp {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        check_network(&self.options)?;
        transfer::start(self.session()?, &self.options, req, tx)
    }

    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        let ready = check_network(&self.options).and_then(|()| self.session().map(Arc::clone));
        let options = Arc::clone(&self.options);
        Box::pin(async move {
            let session = ready?;
            let socket = ws::connect(&session, &options, req).await?;
            Ok(Box::new(socket) as Box<dyn WsTransport>)
        })
    }

    fn learns_alt_svc(&self) -> bool {
        true
    }
}

/// Data-cost policy ([`crate::options::NetworkAccess::deny`]): free while
/// nothing is denied; otherwise one connectivity-hint query (no polling, no
/// notification registration).
fn check_network(options: &ClientOptions) -> Result<(), NetError> {
    let access = options.network_access();
    if access.all() {
        return Ok(());
    }
    logic::denied(access, ffi::connectivity_hint())
        .map_or(Ok(()), |why| Err(NetError::Connect(why.into())))
}

/// The session's proxy configuration for `options`.
fn access(options: &ClientOptions) -> Result<Access, NetError> {
    let ProxyOptions::Custom(c) = &options.proxy else {
        let kind = if matches!(options.proxy, ProxyOptions::None) {
            wh::WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };
        return Ok(Access {
            kind,
            proxy: None,
            bypass: None,
        });
    };
    // WinHTTP speaks plaintext HTTP to a named proxy.
    if options.proxy.wants_tls_proxy() {
        return Err(NetError::Unsupported("https:// proxies on WinHTTP"));
    }
    let list = logic::proxy_list(c)
        .ok_or_else(|| NetError::Invalid("custom proxy needs http or https".into()))?;
    Ok(Access {
        kind: wh::WINHTTP_ACCESS_TYPE_NAMED_PROXY,
        proxy: Some(ffi::wide(&list)),
        bypass: (!c.bypass.is_empty()).then(|| ffi::wide(&c.bypass.join(";"))),
    })
}

fn open_session(options: &ClientOptions, access: &Access) -> Result<Session, NetError> {
    let ptr_of = |w: &Option<Vec<u16>>| w.as_ref().map_or(ptr::null(), Vec::as_ptr);
    // No agent string: every request carries the core's `User-Agent` header.
    // SAFETY: NUL-terminated strings (or null) that outlive the call.
    let raw = unsafe {
        wh::WinHttpOpen(
            ptr::null(),
            access.kind,
            ptr_of(&access.proxy),
            ptr_of(&access.bypass),
            wh::WINHTTP_FLAG_ASYNC,
        )
    };
    let handle = Handle::new(raw, "WinHttpOpen")?;
    let h = handle.raw();
    let h3 = enable_protocols(h, options.http_version);
    if h3 {
        // Session-only option.
        let connect = options.timeouts.connect.unwrap_or(policy::DEFAULT_CONNECT);
        let budget = logic::quic_handshake_budget(connect);
        let ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT, ms.max(1));
    }
    let autologon = match options.autologon {
        Autologon::Never => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        Autologon::Always => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
        _ => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
    };
    ffi::tune(h, wh::WINHTTP_OPTION_AUTOLOGON_POLICY, autologon);
    tune_transfers(h, options);
    // Our callbacks only flip atomics, take uncontended locks, issue async
    // WinHTTP calls and wake wakers: let WinHTTP run them inline on its I/O
    // threads (an assumption about the executor: its wakers do not block).
    ffi::tune(h, wh::WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1u32);
    Ok(Session {
        handle,
        h3,
        dials: logic::Dials::default(),
    })
}

/// Session options for `WinHTTP`'s connections. They go on before the
/// session's first `WinHttpConnect`: several fail after it.
fn tune_transfers(h: Hinternet, options: &ClientOptions) {
    if let Some(n) = options.max_connections_per_host {
        let n = u32::try_from(n.get()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_SERVER, n);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_1_0_SERVER, n);
    }
    // Latency knobs, ignored on builds that predate them. No TCP Fast Open:
    // it cost new TLS connections 37% of their rate in measurements.
    ffi::tune(h, wh::WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1u32);
    ffi::tune(h, wh::WINHTTP_OPTION_TLS_FALSE_START, 1u32);
    // Unverified TLS (test servers) skips the server chain build too: a
    // process's first request measured 23 → 12 ms.
    if options.accept_invalid_certs {
        ffi::tune(h, wh::WINHTTP_OPTION_DISABLE_CERT_CHAIN_BUILDING, 1u32);
    }
    // Deferrable traffic yields to everything else on the link (the socket
    // `VeryLow` priority hint: LEDBAT-style background transport).
    if options.network_qos == qos::Qos::Background {
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_TCP_PRIORITY_HINT,
            SOCKET_PRIORITY_HINT_VERY_LOW,
        );
    }
}

/// `SocketPriorityHintVeryLow` (ws2def.h), passed on to `SIO_PRIORITY_HINT`.
const SOCKET_PRIORITY_HINT_VERY_LOW: u32 = 0;

/// Session `ENABLE_HTTP_PROTOCOL` for `pref`; `true` when the build has
/// HTTP/3 (it rejects a mask naming it otherwise). The session mask keeps
/// HTTP/2 only: HTTP/3 is per request (`Prepared::h3`), so a penalized
/// origin stays on TCP under `Http3` too.
fn enable_protocols(h: Hinternet, pref: HttpVersionPref) -> bool {
    use wh::{WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL as ENABLE, WINHTTP_PROTOCOL_FLAG_HTTP2 as H2};
    if pref == HttpVersionPref::Http1 {
        return false;
    }
    let h3 = ffi::set_option(h, ENABLE, &(H2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3)).is_ok();
    ffi::tune(h, ENABLE, H2);
    h3
}

/// Security flags for `accept_invalid_certs`.
const INSECURE_FLAGS: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;

/// An opened, fully configured request (callback and context not yet set).
struct Opened {
    /// Declared first, so dropped first: a child handle closes before its
    /// parent.
    request: Handle,
    /// Connect handle: must outlive `request`.
    connect: Handle,
    /// The credentials a redirect off the origin removes (`None`: none).
    strip: Option<Strip>,
}

impl Opened {
    /// Status callback flags: `base`, plus `REDIRECT` when credentials may
    /// need stripping.
    fn callback_flags(&self, base: u32) -> u32 {
        if self.strip.is_some() {
            base | wh::WINHTTP_CALLBACK_FLAG_REDIRECT
        } else {
            base
        }
    }
}

/// Open + configure a request on a fresh connect handle (`WinHttpConnect`
/// does no I/O; `WinHTTP` pools connections per session, so back-to-back
/// requests to one origin skip TCP + TLS).
fn open_request(
    session: &Session,
    req: &Prepared,
    options: &ClientOptions,
) -> Result<Opened, NetError> {
    let origin = Origin::require(req)?;
    let path = req
        .uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    // Host + NUL + path + NUL in one buffer.
    let mut target: Vec<u16> = Vec::with_capacity(origin.host.len() + path.len() + 2);
    target.extend(origin.host.encode_utf16());
    target.push(0);
    let path_at = target.len();
    target.extend(path.encode_utf16());
    target.push(0);

    // SAFETY: valid session handle; NUL-terminated host.
    let raw = unsafe { wh::WinHttpConnect(session.handle.raw(), target.as_ptr(), origin.port, 0) };
    let connect = Handle::new(raw, "WinHttpConnect")?;
    let method = ffi::method_wide(&req.method);
    let flags = if origin.secure {
        wh::WINHTTP_FLAG_SECURE
    } else {
        0
    };
    // SAFETY: valid connect handle; NUL-terminated strings that outlive the call.
    let raw = unsafe {
        wh::WinHttpOpenRequest(
            connect.raw(),
            method.as_ptr(),
            target[path_at..].as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    };
    let request = Handle::new(raw, "WinHttpOpenRequest")?;
    configure(request.raw(), session, req, options)?;
    Ok(Opened {
        request,
        connect,
        strip: Strip::of(req, origin),
    })
}

/// Per-request policy mapping (before the callback / context exist).
fn configure(
    h: Hinternet,
    session: &Session,
    req: &Prepared,
    options: &ClientOptions,
) -> Result<(), NetError> {
    use wh::WINHTTP_OPTION_REDIRECT_POLICY as REDIRECT_POLICY;
    if req.h3 && session.h3 {
        let h3 = wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
        ffi::require(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, h3)?;
    }
    if req.decompress {
        let all = wh::WINHTTP_DECOMPRESSION_FLAG_GZIP | wh::WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        ffi::require(h, wh::WINHTTP_OPTION_DECOMPRESSION, all)?;
    }
    if req.redirects.follows() {
        // Like curl / NSURLSession: https → http hops are followed too.
        ffi::require(
            h,
            REDIRECT_POLICY,
            wh::WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
        )?;
        let max = u32::from(req.redirects.max);
        ffi::require(h, wh::WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS, max)?;
    } else {
        // `max = 0` would fail with REDIRECT_FAILED; NEVER returns the 3xx.
        ffi::require(h, REDIRECT_POLICY, wh::WINHTTP_OPTION_REDIRECT_POLICY_NEVER)?;
    }
    if !req.use_cookies {
        ffi::require(
            h,
            wh::WINHTTP_OPTION_DISABLE_FEATURE,
            wh::WINHTTP_DISABLE_COOKIES,
        )?;
    }
    if options.accept_invalid_certs {
        ffi::require(h, wh::WINHTTP_OPTION_SECURITY_FLAGS, INSECURE_FLAGS)?;
    }
    ffi::set_timeouts(h, req.timeouts.connect, req.timeouts.idle)?;
    ffi::add_request_headers(h, &req.headers)
}

/// [`policy::Origin`] owned, with the host lowercased.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    secure: bool,
    host: String,
    port: u16,
}

impl Origin {
    fn of(uri: &Uri) -> Option<Self> {
        let policy::Origin { secure, host, port } = policy::Origin::of(uri)?;
        Some(Self {
            secure,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    /// [`Self::of`] the request URL, or [`NetError::Invalid`].
    fn require(req: &Prepared) -> Result<Self, NetError> {
        Self::of(&req.uri).ok_or_else(|| NetError::Invalid("URL has no host".into()))
    }
}

/// The credential headers of a request `WinHTTP` follows redirects for (it
/// carries every caller header across hops), and the origin they belong to.
#[derive(Debug)]
struct Strip {
    origin: Origin,
    /// Bit `i`: [`policy::CREDENTIAL_HEADERS`]`[i]` is present.
    listed: u8,
    /// Other names with a value marked sensitive (rare: no allocation
    /// otherwise).
    marked: Vec<http::HeaderName>,
}

impl Strip {
    fn of(req: &Prepared, origin: Origin) -> Option<Self> {
        if !req.redirects.follows() {
            return None;
        }
        let listed = (policy::CREDENTIAL_HEADERS.iter().enumerate())
            .filter(|(_, n)| req.headers.contains_key(*n))
            .fold(0u8, |bits, (i, _)| bits | 1 << i);
        let mut marked = Vec::new();
        for (name, value) in &req.headers {
            if value.is_sensitive()
                && !policy::CREDENTIAL_HEADERS.contains(name)
                && !marked.contains(name)
            {
                marked.push(name.clone());
            }
        }
        (listed != 0 || !marked.is_empty()).then_some(Self {
            origin,
            listed,
            marked,
        })
    }

    /// `REDIRECT` callback: remove the credentials when the next hop
    /// (`next`; unparsable = foreign) leaves the origin. Once stripped they
    /// stay stripped, as in fetch.
    ///
    /// # Errors
    /// A header could not be removed: the redirect must not proceed.
    fn on_redirect(&self, gate: &ffi::Gate, next: Option<&Uri>) -> Result<(), NetError> {
        let this = policy::Origin {
            secure: self.origin.secure,
            host: &self.origin.host,
            port: self.origin.port,
        };
        if next.and_then(policy::Origin::of) == Some(this) {
            return Ok(());
        }
        let listed = (policy::CREDENTIAL_HEADERS.iter().enumerate())
            .filter(|(i, _)| self.listed & 1 << i != 0)
            .map(|(_, n)| n);
        let names = listed.chain(&self.marked);
        // A closed request sends nothing more.
        gate.call(|h| ffi::remove_headers(h, names))
            .unwrap_or(Ok(()))
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<WinHttp>();
    assert_send_sync::<ws::WinHttpWebSocket>();
};
