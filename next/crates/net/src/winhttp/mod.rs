//! WinHTTP's asynchronous HTTP and WebSocket lanes.

mod dial;
mod ffi;
mod transfer;
mod websocket;

use std::{
    ptr,
    sync::{Arc, OnceLock},
};

use windows_sys::Win32::Networking::WinHttp as wh;

use crate::{
    Autologon, BoxFuture, Config, Error, Headers, Kind, Proxy, Request, Response, Status,
    Transport, Url, Version, exchange::Head, ws,
};
use ffi::{Handle, Raw};

/// The lazily opened default Windows transport.
#[derive(Debug)]
pub(crate) struct WinHttp {
    config: Config,
    session: OnceLock<Result<Arc<Session>, Error>>,
}

/// Builds the transport without opening a session.
///
/// # Errors
/// The user agent contains a NUL character.
pub(crate) fn transport(config: &Config) -> Result<WinHttp, Error> {
    if config.user_agent.contains('\0') {
        return Err(Error::new(Kind::Invalid, "user agent contains NUL"));
    }
    Ok(WinHttp {
        config: config.clone(),
        session: OnceLock::new(),
    })
}

impl WinHttp {
    fn session(&self) -> Result<Arc<Session>, Error> {
        self.session
            .get_or_init(|| Session::open(&self.config).map(Arc::new))
            .clone()
    }
}

impl Transport for WinHttp {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let session = self.session();
        Box::pin(async move {
            let session = session?;
            let dial = match &session.dials {
                Some(dials) => dials.admit(&request.url, request.body.len()).await?,
                None => dial::Permit::default(),
            };
            transfer::send(session, request, dial).await
        })
    }

    fn websocket(&self, request: Request) -> BoxFuture<'static, Result<ws::WebSocket, Error>> {
        let session = self.session();
        Box::pin(async move { transfer::upgrade(session?, request).await })
    }
}

#[derive(Debug)]
struct Session {
    handle: Handle,
    /// Test builds accept any server certificate, per request.
    #[cfg(any(test, net_test_tls))]
    insecure_tls: bool,
    dials: Option<dial::Dials>,
    /// The `WINHTTP_OPTION_AUTOLOGON_POLICY` level, a request-handle option.
    autologon: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Http,
    Http3,
    WebSocket,
}

const ENABLE_HTTP: u32 = wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL;
const H2: u32 = wh::WINHTTP_PROTOCOL_FLAG_HTTP2;
const H3: u32 = wh::WINHTTP_PROTOCOL_FLAG_HTTP3;

impl Session {
    fn open(config: &Config) -> Result<Self, Error> {
        let agent = wide(&config.user_agent);
        let mut proxy = Vec::new();
        let access = match &config.proxy {
            Proxy::System => wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            Proxy::None => wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
            Proxy::Url(url) => {
                let end = url.as_str().len() - url.path_and_query().len();
                proxy = wide(&url.as_str()[..end]);
                wh::WINHTTP_ACCESS_TYPE_NAMED_PROXY
            }
        };
        let proxy = if proxy.is_empty() {
            ptr::null()
        } else {
            proxy.as_ptr()
        };
        // SAFETY: both string pointers are NUL-terminated or null and valid through the call.
        let raw = unsafe {
            wh::WinHttpOpen(
                agent.as_ptr(),
                access,
                proxy,
                ptr::null(),
                wh::WINHTTP_FLAG_ASYNC,
            )
        };
        let handle = Handle::new(raw, "WinHttpOpen")?;
        let h = handle.raw();
        let h3 = ffi::set(h, ENABLE_HTTP, H2 | H3).is_ok();
        let h2 = ffi::set(h, ENABLE_HTTP, H2);
        if h3 {
            h2?;
            // A stalled QUIC negotiation falls back to TCP. Client still owns cancellation.
            let _ = ffi::set(h, wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT, 2_000);
        }
        let _ = ffi::set(h, wh::WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1);
        let _ = ffi::set(h, wh::WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1);
        let _ = ffi::set(h, wh::WINHTTP_OPTION_TLS_FALSE_START, 1);
        // Unverified TLS skips the server chain build too: the first build in a process
        // loads the chain engine (a process's first request 23 -> 12 ms on old main).
        #[cfg(any(test, net_test_tls))]
        if config.insecure_tls {
            let _ = ffi::set(h, wh::WINHTTP_OPTION_DISABLE_CERT_CHAIN_BUILDING, 1);
        }
        if config.qos == rt::Qos::Background {
            // SocketPriorityHintVeryLow (LEDBAT-style background traffic).
            let _ = ffi::set(h, wh::WINHTTP_OPTION_TCP_PRIORITY_HINT, 0);
        }
        // SAFETY: this is a live session. Zero means infinite for all four phases.
        let ok = unsafe { wh::WinHttpSetTimeouts(h, 0, 0, 0, 0) };
        ffi::check(ok, "WinHttpSetTimeouts")?;
        let _ = ffi::set(h, wh::WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, 0);
        // On multiplexed streams, let the exchange validate the advertised length
        // against the actual end-of-stream boundary.
        let _ = ffi::set(h, wh::WINHTTP_OPTION_REQUIRE_STREAM_END, 1);
        Ok(Self {
            handle,
            #[cfg(any(test, net_test_tls))]
            insecure_tls: config.insecure_tls,
            dials: h3.then(dial::Dials::default),
            autologon: match config.autologon {
                Autologon::Never => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
                Autologon::Intranet => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
                Autologon::Always => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
            },
        })
    }

    fn request(
        &self,
        method: crate::Method,
        url: &Url,
        lane: Lane,
    ) -> Result<(Handle, Handle), Error> {
        // WinHttpConnect takes an IPv6 literal in its bracketed URL form.
        let host = if url.host().contains(':') {
            wide(&format!("[{}]", url.host()))
        } else {
            wide(url.host())
        };
        let path = wide(url.path_and_query());
        let method = wide(method.as_str());
        let secure = if url.scheme_is_https() {
            wh::WINHTTP_FLAG_SECURE
        } else {
            0
        };
        // SAFETY: the session is live and host is NUL-terminated.
        let raw = unsafe { wh::WinHttpConnect(self.handle.raw(), host.as_ptr(), url.port(), 0) };
        let connect = Handle::new(raw, "WinHttpConnect")?;
        // SAFETY: the parent is live and both strings are NUL-terminated.
        let raw = unsafe {
            wh::WinHttpOpenRequest(
                connect.raw(),
                method.as_ptr(),
                path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                secure,
            )
        };
        let request = Handle::new(raw, "WinHttpOpenRequest")?;
        let h = request.raw();
        ffi::set(
            h,
            wh::WINHTTP_OPTION_REDIRECT_POLICY,
            wh::WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        )?;
        ffi::set(
            h,
            wh::WINHTTP_OPTION_DISABLE_FEATURE,
            wh::WINHTTP_DISABLE_COOKIES,
        )?;
        ffi::set(h, wh::WINHTTP_OPTION_AUTOLOGON_POLICY, self.autologon)?;
        if lane == Lane::Http3 {
            ffi::set(h, ENABLE_HTTP, H2 | H3)?;
        }
        if lane == Lane::WebSocket {
            // SAFETY: the upgrade option takes no buffer.
            let ok = unsafe {
                wh::WinHttpSetOption(h, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, ptr::null(), 0)
            };
            ffi::check(ok, "WinHTTP websocket upgrade")?;
        } else {
            ffi::set(
                h,
                wh::WINHTTP_OPTION_DECOMPRESSION,
                wh::WINHTTP_DECOMPRESSION_FLAG_GZIP | wh::WINHTTP_DECOMPRESSION_FLAG_DEFLATE,
            )?;
        }
        #[cfg(any(test, net_test_tls))]
        if self.insecure_tls && secure != 0 {
            ffi::set(
                h,
                wh::WINHTTP_OPTION_SECURITY_FLAGS,
                wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
                    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE,
            )?;
        }
        Ok((request, connect))
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[derive(Clone, Copy)]
enum Framing {
    Automatic,
    Declared(u64),
    Chunked,
}

fn add_headers(h: Raw, headers: &Headers, framing: Framing) -> Result<(), Error> {
    use std::fmt::Write as _;

    let mut lines = String::new();
    for (name, value) in headers {
        if matches!(name, "content-length" | "transfer-encoding") {
            continue;
        }
        let _ = write!(lines, "{name}: {value}\r\n");
    }
    match framing {
        Framing::Declared(len) => {
            let _ = write!(lines, "Content-Length: {len}\r\n");
        }
        Framing::Chunked => lines.push_str("Transfer-Encoding: chunked\r\n"),
        Framing::Automatic => {}
    }
    if lines.is_empty() {
        return Ok(());
    }
    let lines = wide(&lines);
    // SAFETY: the headers are a NUL-terminated string.
    let ok = unsafe {
        wh::WinHttpAddRequestHeaders(h, lines.as_ptr(), u32::MAX, wh::WINHTTP_ADDREQ_FLAG_ADD)
    };
    ffi::check(ok, "WinHttpAddRequestHeaders")
}

fn head(h: Raw, url: Url) -> Result<Head, Error> {
    const BAD: Error = Error::new(Kind::Protocol, "WinHTTP response headers");
    let mut code = 0u32;
    let mut size = 4;
    // SAFETY: the out pointers live through the call and a numeric query writes a DWORD.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            h,
            wh::WINHTTP_QUERY_STATUS_CODE | wh::WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&raw mut code).cast(),
            &raw mut size,
            ptr::null_mut(),
        )
    };
    ffi::check(ok, "WinHttpQueryHeaders")?;
    let status = u16::try_from(code)
        .ok()
        .and_then(|code| Status::try_from(code).ok())
        .ok_or(BAD)?;
    let mut headers = Headers::new();
    let mut append = |name: &[u8], value: &[u8]| {
        let (name, value) = (
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(value),
        );
        headers
            .append(&name, value.trim_matches([' ', '\t']))
            .map_err(|_| BAD)
    };
    ffi::headers_ex(h, &mut append).unwrap_or_else(|| raw_headers(h, &mut append))?;
    let version = match ffi::query(h, wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED).unwrap_or(0) {
        bits if bits & H3 != 0 => Version::Http3,
        bits if bits & H2 != 0 => Version::Http2,
        _ => Version::Http1,
    };
    Ok(Head {
        status,
        version,
        url,
        headers,
    })
}

/// The header lines of a `WINHTTP_QUERY_RAW_HEADERS_CRLF` text: the status line and the
/// empty lines are skipped.
fn header_lines(raw: &str) -> impl Iterator<Item = &str> {
    raw.trim_end_matches('\0')
        .split_terminator("\r\n")
        .skip(1)
        .filter(|line| !line.is_empty())
}

/// The header lines of the classic query, for a winhttp.dll without `WinHttpQueryHeadersEx`.
fn raw_headers(
    h: Raw,
    field: &mut impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    const BAD: Error = Error::new(Kind::Protocol, "WinHTTP response headers");
    let mut size = 0;
    // SAFETY: asking for the required size with a null buffer.
    unsafe {
        wh::WinHttpQueryHeaders(
            h,
            wh::WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            ptr::null_mut(),
            &raw mut size,
            ptr::null_mut(),
        )
    };
    if size == 0 || size > 1 << 20 {
        return Err(BAD);
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: the buffer holds the requested number of bytes and the size is writable.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            h,
            wh::WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            buffer.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
        )
    };
    ffi::check(ok, "WinHttpQueryHeaders")?;
    let raw = String::from_utf16_lossy(&buffer[..size as usize / 2]);
    for line in header_lines(&raw) {
        let (name, value) = line.split_once(':').ok_or(BAD)?;
        field(name.as_bytes(), value.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod header_tests {
    use super::header_lines;

    #[test]
    fn crlf_head_yields_every_header_line_without_the_status_line() {
        let raw =
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n\0";
        assert_eq!(
            header_lines(raw).collect::<Vec<_>>(),
            ["Content-Length: 2", "Set-Cookie: a=1", "Set-Cookie: b=2"]
        );
        assert_eq!(header_lines("HTTP/1.1 204 No Content\r\n\r\n").count(), 0);
    }
}
