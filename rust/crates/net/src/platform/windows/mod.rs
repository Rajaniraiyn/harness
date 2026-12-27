//! Windows: one lazy async `WinHTTP` session per client.
//!
//! `WinHTTP` follows redirects natively (rewriting methods like browsers)
//! and would forward every caller header across origins: the `REDIRECT`
//! callback strips credentials. Pure decisions live in [`logic`]; OS calls in [`ffi`];
//! the request state machine in [`transfer`]; the WebSocket in [`ws`].

mod ffi;
mod logic;
mod transfer;
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Networking::WinHttp as wh;

use self::ffi::{Handle, Hinternet};
use crate::error::NetError;
use crate::exchange::ChunkSender;
use crate::policy;
use crate::transport::{BoxFuture, WsTransport};
use crate::transport::{Prepared, Transport};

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

/// The `WinHTTP` transport: a session opened with the first request.
#[derive(Debug, Default)]
pub(crate) struct WinHttp {
    /// A failure to open is not kept: the next request tries again.
    session: OnceLock<Arc<Session>>,
}

impl WinHttp {
    fn session(&self) -> Result<&Arc<Session>, NetError> {
        if let Some(session) = self.session.get() {
            return Ok(session);
        }
        let session = Arc::new(open_session()?);
        // A racing first request's session, if it won, is the one kept.
        Ok(self.session.get_or_init(|| session))
    }
}

impl Transport for WinHttp {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        transfer::start(self.session()?, req, tx)
    }

    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        let ready = self.session().map(Arc::clone);
        Box::pin(async move {
            let session = ready?;
            let socket = ws::connect(&session, req).await?;
            Ok(Box::new(socket) as Box<dyn WsTransport>)
        })
    }

    fn learns_alt_svc(&self) -> bool {
        true
    }
}

fn open_session() -> Result<Session, NetError> {
    // No agent string: every request carries the core's `User-Agent` header.
    // SAFETY: no strings: the system's proxy, by its own settings.
    let raw = unsafe {
        wh::WinHttpOpen(
            ptr::null(),
            wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            wh::WINHTTP_FLAG_ASYNC,
        )
    };
    let handle = Handle::new(raw, "WinHttpOpen")?;
    let h = handle.raw();
    let h3 = enable_protocols(h);
    if h3 {
        // Session-only option.
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT,
            logic::QUIC_HANDSHAKE_MS,
        );
    }
    tune_transfers(h);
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
fn tune_transfers(h: Hinternet) {
    // Latency knobs, ignored on builds that predate them. No TCP Fast Open:
    // it cost new TLS connections 37% of their rate in measurements.
    ffi::tune(h, wh::WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1u32);
    ffi::tune(h, wh::WINHTTP_OPTION_TLS_FALSE_START, 1u32);
}

/// Session `ENABLE_HTTP_PROTOCOL` ; `true` when the build has
/// HTTP/3 (it rejects a mask naming it otherwise). The session mask keeps
/// HTTP/2 only: HTTP/3 is per request (`Prepared::h3`).
fn enable_protocols(h: Hinternet) -> bool {
    use wh::{WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL as ENABLE, WINHTTP_PROTOCOL_FLAG_HTTP2 as H2};
    let h3 = ffi::set_option(h, ENABLE, &(H2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3)).is_ok();
    ffi::tune(h, ENABLE, H2);
    h3
}

/// Open + configure a request on a fresh connect handle, which must outlive
/// it (`WinHttpConnect` does no I/O; `WinHTTP` pools connections per session,
/// so back-to-back requests to one origin skip TCP + TLS).
fn open_request(session: &Session, req: &Prepared) -> Result<(Handle, Handle), NetError> {
    let origin = policy::Origin::of(&req.url);
    let host = ffi::wide(origin.host);
    // SAFETY: valid session handle; NUL-terminated host.
    let raw = unsafe { wh::WinHttpConnect(session.handle.raw(), host.as_ptr(), origin.port, 0) };
    let connect = Handle::new(raw, "WinHttpConnect")?;
    let method = ffi::wide(req.method.as_str());
    let path = ffi::wide(req.url.path_and_query());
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
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    };
    let request = Handle::new(raw, "WinHttpOpenRequest")?;
    configure(request.raw(), session, req)?;
    Ok((connect, request))
}

/// Per-request policy mapping (before the callback / context exist).
fn configure(h: Hinternet, session: &Session, req: &Prepared) -> Result<(), NetError> {
    use wh::WINHTTP_OPTION_REDIRECT_POLICY as REDIRECT_POLICY;
    if matches!(req.url.scheme(), "ws" | "wss") {
        ffi::set_flag_option(h, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET)?;
        // Keep the upgrade off HTTP/2 (best effort; WinHTTP has no RFC 8441).
        ffi::tune(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 0);
    }
    if req.h3 && session.h3 {
        let h3 = wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
        ffi::require(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, h3)?;
    }
    if req.decompress {
        let all = wh::WINHTTP_DECOMPRESSION_FLAG_GZIP | wh::WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        ffi::require(h, wh::WINHTTP_OPTION_DECOMPRESSION, all)?;
    }
    // Like curl / NSURLSession: https → http hops are followed too.
    ffi::require(
        h,
        REDIRECT_POLICY,
        wh::WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
    )?;
    ffi::require(
        h,
        wh::WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS,
        policy::MAX_REDIRECTS,
    )?;
    ffi::set_timeouts(h, policy::CONNECT_TIMEOUT, req.idle)?;
    ffi::add_request_headers(h, &req.headers)
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<WinHttp>();
    assert_send_sync::<ws::WinHttpWebSocket>();
};
