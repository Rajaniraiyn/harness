//! Optional rustls dataplane (`android-dataplane` feature).
//!
//! Control plane: proxy cell + optional `android_setsocknetwork` bind.
//! Data plane: HTTP/1.1 over rustls (system verifier). HTTP/2 via hyper is
//! reserved; HTTP/3 and WebSocket **always** return [`None`] so callers fall
//! back to HttpEngine — features never regress.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use http::{HeaderMap, Method};
use qos::BuilderExt;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;

use crate::buffer::BufferPool;
use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, ProxyOptions};
use crate::reactor::{BodyStream, ChunkSender, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, complete_meta, fail_meta_and_body, request_body,
    status_or_500, try_append_header,
};

static PROXY_CELL: OnceLock<ProxyOptions> = OnceLock::new();

pub(crate) fn note_proxy(proxy: &ProxyOptions) {
    let _ = PROXY_CELL.set(proxy.clone());
}

/// `true` → caller must use HttpEngine / OS path.
pub(crate) fn must_use_os(req: &Request, options: &ClientOptions) -> bool {
    matches!(options.http_version, HttpVersionPref::Http3)
        || req.url.starts_with("ws:")
        || req.url.starts_with("wss:")
}

/// Try the rustls path. `Ok(None)` means fall back to HttpEngine.
pub(crate) async fn try_send(
    req: Request,
    options: &ClientOptions,
    limits: StreamLimits,
    pool: BufferPool,
) -> Result<Option<Response>, NetError> {
    note_proxy(&options.proxy);
    if must_use_os(&req, options) {
        return Ok(None);
    }
    // Custom process proxy is handled by openConnection; skip rust path.
    if matches!(options.proxy, ProxyOptions::Custom { .. }) {
        return Ok(None);
    }

    let (body_tx, body_rx) = BodyStream::pair_with(limits);
    let (meta_tx, meta_rx) = Oneshot::channel();
    let meta_slot = Arc::new(Mutex::new(Some(meta_tx)));

    let url = req.url.clone();
    let method = req.method.clone();
    let headers = req.headers.clone();
    let body = request_body(&req).cloned().unwrap_or_default();
    let insecure = options.insecure_skip_verify;
    let follow = req.options.follow_redirects;
    let qos = options.network_qos;

    std::thread::Builder::new()
        .name("net-android-dataplane".into())
        .qos(qos)
        .spawn({
            let meta_slot = Arc::clone(&meta_slot);
            let body_tx = body_tx.clone();
            move || {
                if let Err(e) = exchange(
                    &url, method, headers, body, insecure, follow, &body_tx, &meta_slot, &pool,
                ) {
                    fail_meta_and_body(&meta_slot, &body_tx, e);
                }
            }
        })
        .map_err(|e| NetError::Io(format!("spawn dataplane: {e}")))?;

    let (status, headers, version) = meta_rx.await?;
    Ok(Some(Response {
        status,
        headers,
        version,
        body: body_rx,
    }))
}

fn exchange(
    url: &str,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    insecure: bool,
    _follow: bool,
    body_tx: &ChunkSender,
    meta_slot: &Mutex<Option<OneshotSender<ResponseMeta>>>,
    pool: &BufferPool,
) -> Result<(), NetError> {
    let https = url.starts_with("https://");
    let (host, port, path) = split_url(url)?;
    let addr = resolve_host(&host, port)?;
    let tcp = TcpStream::connect(addr).map_err(|e| NetError::Io(format!("tcp: {e}")))?;
    tcp.set_nodelay(true)
        .map_err(|e| NetError::Io(format!("nodelay: {e}")))?;

    if https {
        let mut stream = tls_wrap(tcp, &host, insecure)?;
        write_http11(&mut stream, &host, port, &path, &method, &headers, &body)?;
        read_http11(&mut stream, body_tx, meta_slot, pool)?;
    } else {
        let mut tcp = tcp;
        write_http11(&mut tcp, &host, port, &path, &method, &headers, &body)?;
        read_http11(&mut tcp, body_tx, meta_slot, pool)?;
    }
    Ok(())
}

fn tls_wrap(
    tcp: TcpStream,
    host: &str,
    insecure: bool,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, NetError> {
    let provider = rustls::crypto::ring::default_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Tls(e.to_string()))?;
    let builder = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
    } else {
        builder
            .with_platform_verifier()
            .map_err(|e| NetError::Tls(e.to_string()))?
    };
    let config = Arc::new(builder.with_no_client_auth());
    let server =
        ServerName::try_from(host.to_string()).map_err(|_| NetError::Invalid("bad SNI".into()))?;
    let conn =
        rustls::ClientConnection::new(config, server).map_err(|e| NetError::Tls(e.to_string()))?;
    Ok(rustls::StreamOwned::new(conn, tcp))
}

fn split_url(url: &str) -> Result<(String, u16, String), NetError> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| NetError::Invalid("dataplane: only http(s)".into()))?;
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/".into()),
    };
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let port: u16 = p
            .parse()
            .map_err(|_| NetError::Invalid("bad port".into()))?;
        (h.to_string(), port)
    } else {
        let port = if url.starts_with("https://") { 443 } else { 80 };
        (authority.to_string(), port)
    };
    Ok((host, port, path))
}

fn resolve_host(host: &str, port: u16) -> Result<SocketAddr, NetError> {
    (host, port)
        .to_socket_addrs()
        .map_err(|e| NetError::Dns(e.to_string()))?
        .next()
        .ok_or_else(|| NetError::Dns(format!("no addresses for {host}")))
}

fn write_http11<W: Write>(
    w: &mut W,
    host: &str,
    port: u16,
    path: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(), NetError> {
    let host_header = if port == 80 || port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    write!(w, "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n").map_err(io_err)?;
    write!(w, "Content-Length: {}\r\nConnection: close\r\n", body.len()).map_err(io_err)?;
    for (name, value) in headers.iter() {
        if name == http::header::HOST || name == http::header::CONTENT_LENGTH {
            continue;
        }
        if let Ok(v) = value.to_str() {
            write!(w, "{name}: {v}\r\n").map_err(io_err)?;
        }
    }
    write!(w, "\r\n").map_err(io_err)?;
    if !body.is_empty() {
        w.write_all(body).map_err(io_err)?;
    }
    w.flush().map_err(io_err)
}

fn read_http11<R: Read>(
    r: &mut R,
    body_tx: &ChunkSender,
    meta_slot: &Mutex<Option<OneshotSender<ResponseMeta>>>,
    pool: &BufferPool,
) -> Result<(), NetError> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut tmp = [0u8; 16 * 1024];
    loop {
        let n = r.read(&mut tmp).map_err(io_err)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            while let Ok(n) = r.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            break;
        }
    }
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| NetError::Protocol("no http headers".into()))?;
    let (head, body) = (&buf[..split], &buf[split + 4..]);
    let (status, headers) = parse_status_headers(head)?;
    complete_meta(
        meta_slot,
        Ok((status_or_500(status), headers, HttpVersion::Http11)),
    );
    if !body.is_empty() {
        body_tx.push(pool.copy_from(body));
    }
    body_tx.close();
    Ok(())
}

fn parse_status_headers(head: &[u8]) -> Result<(u16, HeaderMap), NetError> {
    let text = std::str::from_utf8(head).map_err(|e| NetError::Protocol(e.to_string()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| NetError::Protocol("empty status".into()))?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| NetError::Protocol("bad status line".into()))?
        .parse()
        .map_err(|_| NetError::Protocol("bad status code".into()))?;
    let mut headers = HeaderMap::new();
    for line in lines {
        if let Some((n, v)) = line.split_once(':') {
            try_append_header(&mut headers, n.trim(), v.trim());
        }
    }
    Ok((code, headers))
}

fn io_err(e: std::io::Error) -> NetError {
    NetError::Io(e.to_string())
}

#[derive(Debug)]
struct NoVerifier;

impl rustls::client::danger::ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
