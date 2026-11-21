//! TLS 1.2 / 1.3 client over `SChannel` (SSPI):
//!
//! - **Handshake** — [`handshake`] drives `InitializeSecurityContextW` over a
//!   [`Socket`] (SNI = host, ALPN via `SECBUFFER_APPLICATION_PROTOCOLS`,
//!   TLS 1.2+ via `SCH_CREDENTIALS`, the OS policy picks ciphers), then
//!   validates the server certificate like `WinHTTP` does
//!   (`CertGetCertificateChain` + `CertVerifyCertificateChainPolicy(SSL)`
//!   with the server name, no revocation check unless the OS policy forces
//!   one; on `rt`'s blocking lane, as chain building may fetch) unless the
//!   client opted into `accept_invalid_certs`. It yields an
//!   established [`Session`] (the `SChannel` context, ALPN, record sizes)
//!   plus any bytes that arrived after the handshake.
//! - **Record layer** — [`Sspi`] seals / opens records *in place* over
//!   caller buffers with `EncryptMessage` / `DecryptMessage` and handles
//!   post-handshake messages (TLS 1.3 `NewSessionTicket` / `KeyUpdate`,
//!   `SEC_I_RENEGOTIATE`; a TLS 1.2 renegotiation is refused) and
//!   `close_notify` (`SEC_I_CONTEXT_EXPIRED`).
//!
//! One [`Credential`] per client, so `SChannel`'s session cache (which
//! hangs off the credential handle) resumes sessions across connections.

use std::mem::size_of;
use std::ops::Range;
use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{
    CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_UNTRUSTEDROOT, SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK,
    SEC_I_CONTEXT_EXPIRED, SEC_I_CONTINUE_NEEDED, SEC_I_INCOMPLETE_CREDENTIALS, SEC_I_RENEGOTIATE,
};
use windows_sys::Win32::Security::Authentication::Identity as id;
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::Win32::Security::Cryptography as cr;
use windows_sys::core::HRESULT;

use super::super::ffi::wide;
use super::tcp::Socket;
use crate::error::NetError;

/// Record framing overheads of an established session
/// (`SECPKG_ATTR_STREAM_SIZES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sizes {
    /// Bytes reserved before the plaintext of a sealed record.
    pub header: usize,
    /// Bytes reserved after it (tag / MAC / padding; may shrink on seal).
    pub trailer: usize,
    /// Largest plaintext per record.
    pub max_plaintext: usize,
}

/// Outcome of [`Sspi::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Open {
    /// `buf` does not hold a whole record yet: read more and call again with
    /// the same bytes (plus the new ones) at the front.
    Incomplete,
    /// The first `used` bytes of `buf` were consumed; `plain` (inside them)
    /// is decrypted plaintext, possibly empty (a post-handshake message).
    Data { used: usize, plain: Range<usize> },
    /// The peer sent `close_notify`: no more data.
    Closed,
}

// ——————————————————————————————— credentials ———————————————————————————————

/// Outbound `SChannel` credential (one per client; owns the session cache).
pub(crate) struct Credential {
    handle: SecHandle,
    verify: Verify,
}

/// Server certificate validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verify {
    /// The OS chain + SSL policy (`WinHTTP`'s behaviour).
    Os,
    /// `accept_invalid_certs`: none.
    Skip,
}

// SAFETY: SSPI credential handles may be used from any thread and by
// concurrent `InitializeSecurityContextW` calls.
unsafe impl Send for Credential {}
// SAFETY: as above.
unsafe impl Sync for Credential {}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("verify", &self.verify)
            .finish_non_exhaustive()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        // SAFETY: acquired in `new`, freed once.
        unsafe { id::FreeCredentialsHandle(&raw const self.handle) };
    }
}

impl Credential {
    /// TLS 1.2+ client credential ([`Verify::Skip`] only for
    /// `accept_invalid_certs`; validation is always manual: [`verify_peer`]).
    pub(crate) fn new(verify: Verify) -> Result<Self, NetError> {
        let mut tls = id::TLS_PARAMETERS {
            // Everything below TLS 1.2 (and DTLS) is off; the OS decides the rest.
            grbitDisabledProtocols: id::SP_PROT_SSL2_CLIENT
                | id::SP_PROT_SSL3_CLIENT
                | id::SP_PROT_TLS1_0_CLIENT
                | id::SP_PROT_TLS1_1_CLIENT,
            ..Default::default()
        };
        let sch = id::SCH_CREDENTIALS {
            dwVersion: id::SCH_CREDENTIALS_VERSION,
            dwFlags: id::SCH_CRED_MANUAL_CRED_VALIDATION
                | id::SCH_CRED_NO_DEFAULT_CREDS
                | id::SCH_USE_STRONG_CRYPTO,
            cTlsParameters: 1,
            pTlsParameters: &raw mut tls,
            ..Default::default()
        };
        let mut handle = SecHandle::default();
        // SAFETY: `sch` / `tls` / `handle` are valid for the call.
        let s = unsafe {
            id::AcquireCredentialsHandleW(
                null(),
                id::UNISP_NAME_W,
                id::SECPKG_CRED_OUTBOUND,
                null(),
                (&raw const sch).cast(),
                None,
                null(),
                &raw mut handle,
                null_mut(),
            )
        };
        if s != SEC_E_OK {
            return Err(tls_error("AcquireCredentialsHandleW", s));
        }
        Ok(Self { handle, verify })
    }
}

// ————————————————————————————————— session —————————————————————————————————

/// Negotiated application protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alpn {
    Http1,
    H2,
}

/// An established `SChannel` context (deleted on drop).
pub(crate) struct Session {
    cred: Arc<Credential>,
    ctx: SecHandle,
    /// NUL-terminated server name (`InitializeSecurityContextW` target).
    target: Box<[u16]>,
    sizes: Sizes,
    /// `InitializeSecurityContextW` request flags (as the handshake ended).
    flags: u32,
    /// The negotiated protocol (`SP_PROT_*`, 0 if unknown).
    protocol: u32,
    /// A post-handshake message is unfinished: it resumes before decryption.
    in_handshake: bool,
}

// SAFETY: an SSPI context may move between threads; it is used by one owner
// at a time (`&mut self`).
unsafe impl Send for Session {}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("sizes", &self.sizes)
            .finish_non_exhaustive()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: created by the handshake, deleted once.
        unsafe { id::DeleteSecurityContext(&raw const self.ctx) };
    }
}

/// What a post-handshake `InitializeSecurityContextW` status means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Post {
    /// The message is processed: back to application data.
    Done,
    /// TLS 1.3: further handshake messages follow.
    More,
    /// The message is not complete yet.
    Incomplete,
}

/// Classify a post-handshake status. Before TLS 1.3, `CONTINUE_NEEDED`
/// is a renegotiation, which is refused rather than re-verified: the
/// server could present another certificate mid-connection (and HTTP/2
/// forbids it, RFC 9113 §9.2.1), while we have no client certificate to
/// offer, renegotiation's usual purpose. TLS 1.3 has no renegotiation.
fn post_status(s: HRESULT, protocol: u32) -> Result<Post, NetError> {
    let tls13 = protocol & id::SP_PROT_TLS1_3_CLIENT != 0;
    match s {
        SEC_E_OK => Ok(Post::Done),
        SEC_E_INCOMPLETE_MESSAGE => Ok(Post::Incomplete),
        SEC_I_CONTINUE_NEEDED if tls13 => Ok(Post::More),
        SEC_I_CONTINUE_NEEDED => Err(NetError::Tls("TLS renegotiation refused".into())),
        other => Err(tls_error(
            "InitializeSecurityContextW (post-handshake)",
            other,
        )),
    }
}

impl Session {
    /// Feed post-handshake bytes (`SEC_I_RENEGOTIATE`'s remainder) back to
    /// `InitializeSecurityContextW`; `in_handshake` stays set until
    /// the message is processed. Returns `None` when more bytes are
    /// needed, else how many of `input` were consumed.
    fn post_handshake(
        &mut self,
        input: &mut [u8],
        reply: &mut Vec<u8>,
    ) -> Result<Option<usize>, NetError> {
        let at = reply.len();
        let (s, extra) = isc(
            &self.cred,
            &mut self.ctx,
            &self.target,
            self.flags,
            Input::Token(input),
            reply,
        );
        let step = post_status(s, self.protocol).inspect_err(|_| reply.truncate(at))?;
        self.in_handshake = step != Post::Done;
        Ok((step != Post::Incomplete).then(|| input.len() - extra))
    }
}

const ISC_FLAGS: u32 = id::ISC_REQ_SEQUENCE_DETECT
    | id::ISC_REQ_REPLAY_DETECT
    | id::ISC_REQ_CONFIDENTIALITY
    | id::ISC_REQ_ALLOCATE_MEMORY
    | id::ISC_REQ_STREAM
    | id::ISC_REQ_EXTENDED_ERROR
    | id::ISC_REQ_MANUAL_CRED_VALIDATION;

pub(super) fn buf(ty: u32, p: *mut u8, len: usize) -> id::SecBuffer {
    id::SecBuffer {
        cbBuffer: len as u32,
        BufferType: ty,
        pvBuffer: p.cast(),
    }
}

pub(super) fn desc(b: &mut [id::SecBuffer]) -> id::SecBufferDesc {
    id::SecBufferDesc {
        ulVersion: id::SECBUFFER_VERSION,
        cBuffers: b.len() as u32,
        pBuffers: b.as_mut_ptr(),
    }
}

/// `SEC_APPLICATION_PROTOCOLS` with one ALPN list, 4-byte aligned:
/// `u32 lists_size | i32 ext (ALPN) | u16 list_size | list`.
#[repr(C, align(4))]
pub(super) struct AlpnBuffer<const N: usize>(pub(super) [u8; N]);

impl<const N: usize> AsRef<[u8]> for AlpnBuffer<N> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub(super) const fn alpn_buffer<const N: usize>(list: &[u8]) -> AlpnBuffer<N> {
    let mut b = [0u8; N];
    let lists = (N - 4) as u32;
    let ext = id::SecApplicationProtocolNegotiationExt_ALPN as u32;
    let len = list.len() as u16;
    let mut i = 0;
    while i < 4 {
        b[i] = lists.to_le_bytes()[i];
        b[4 + i] = ext.to_le_bytes()[i];
        i += 1;
    }
    b[8] = len.to_le_bytes()[0];
    b[9] = len.to_le_bytes()[1];
    let mut j = 0;
    while j < list.len() {
        b[10 + j] = list[j];
        j += 1;
    }
    AlpnBuffer(b)
}

const H2_LIST: &[u8] = b"\x02h2\x08http/1.1";
const H1_LIST: &[u8] = b"\x08http/1.1";
static ALPN_H2: AlpnBuffer<{ 10 + H2_LIST.len() }> = alpn_buffer(H2_LIST);
static ALPN_H1: AlpnBuffer<{ 10 + H1_LIST.len() }> = alpn_buffer(H1_LIST);

/// The `SEC_APPLICATION_PROTOCOLS` blob offering `best` (and HTTP/1.1).
fn alpn_offer(best: Alpn) -> &'static [u8] {
    match best {
        Alpn::H2 => ALPN_H2.as_ref(),
        Alpn::Http1 => ALPN_H1.as_ref(),
    }
}

enum Input<'a> {
    /// First call: ALPN offer only.
    Alpn(&'a [u8]),
    /// Later calls: received handshake bytes (consumed in place).
    Token(&'a mut [u8]),
}

/// One `InitializeSecurityContextW` step on `ctx` (all-zero: create it).
/// Output tokens are appended to `out`. Returns the status and how many
/// trailing input bytes were not consumed (`SECBUFFER_EXTRA`).
fn isc(
    cred: &Credential,
    ctx: &mut SecHandle,
    target: &[u16],
    flags: u32,
    input: Input<'_>,
    out: &mut Vec<u8>,
) -> (HRESULT, usize) {
    let mut ins = match input {
        Input::Alpn(a) => [
            buf(
                id::SECBUFFER_APPLICATION_PROTOCOLS,
                a.as_ptr().cast_mut(),
                a.len(),
            ),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        ],
        Input::Token(t) => [
            buf(id::SECBUFFER_TOKEN, t.as_mut_ptr(), t.len()),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        ],
    };
    let mut outs = [
        buf(id::SECBUFFER_TOKEN, null_mut(), 0),
        buf(id::SECBUFFER_ALERT, null_mut(), 0),
    ];
    let in_desc = desc(&mut ins);
    let mut out_desc = desc(&mut outs);
    let mut attrs = 0u32;
    // An all-zero handle: the first call, which creates the context.
    let first = ctx.dwLower == 0 && ctx.dwUpper == 0;
    let (old, new): (*const SecHandle, *mut SecHandle) = if first {
        (null(), &raw mut *ctx)
    } else {
        (&raw const *ctx, null_mut())
    };
    // SAFETY: handles and buffer descriptors are valid for the call; the
    // first call creates the context into `new`, later ones update `old`.
    let s = unsafe {
        id::InitializeSecurityContextW(
            &raw const cred.handle,
            old,
            target.as_ptr(),
            flags,
            0,
            0,
            &raw const in_desc,
            0,
            new,
            &raw mut out_desc,
            &raw mut attrs,
            null_mut(),
        )
    };
    for o in &outs {
        if o.cbBuffer > 0 && !o.pvBuffer.is_null() {
            if o.BufferType == id::SECBUFFER_TOKEN {
                // SAFETY: SSPI allocated `cbBuffer` bytes (ALLOCATE_MEMORY).
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(o.pvBuffer.cast::<u8>(), o.cbBuffer as usize)
                });
            }
            // SAFETY: SSPI-allocated, freed once.
            unsafe { id::FreeContextBuffer(o.pvBuffer) };
        }
    }
    let extra = ins
        .iter()
        .find(|b| b.BufferType == id::SECBUFFER_EXTRA)
        .map_or(0, |b| b.cbBuffer as usize);
    (s, extra)
}

/// Owns the context while the handshake is still running.
struct Pending(SecHandle);

impl Pending {
    #[inline]
    fn as_raw(&self) -> &SecHandle {
        &self.0
    }

    #[inline]
    fn as_raw_mut(&mut self) -> &mut SecHandle {
        &mut self.0
    }

    fn live(&self) -> bool {
        let h = self.as_raw();
        h.dwLower != 0 || h.dwUpper != 0
    }

    fn take(&mut self) -> SecHandle {
        std::mem::take(self.as_raw_mut())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.live() {
            // SAFETY: created by the first `isc`, deleted once.
            unsafe { id::DeleteSecurityContext(self.as_raw()) };
        }
    }
}

/// Return the TLS session, negotiated protocol and any application records
/// received after the handshake's last message.
pub(crate) async fn handshake(
    sock: &Socket,
    cred: &Arc<Credential>,
    host: &str,
    offer: Alpn,
) -> Result<(Session, Alpn, Vec<u8>), NetError> {
    let target: Box<[u16]> = wide(host).into();
    let mut out = Vec::new();
    let alpn: &[u8] = alpn_offer(offer);
    let mut ctx = Pending(SecHandle::default());
    let mut flags = ISC_FLAGS;
    let (mut s, _) = isc(
        cred,
        ctx.as_raw_mut(),
        &target,
        flags,
        Input::Alpn(alpn),
        &mut out,
    );
    let mut rx: Vec<u8> = Vec::with_capacity(16 * 1024);
    loop {
        if !out.is_empty() {
            sock.send_all(&out).await.map_err(|e| connect_io(&e))?;
            out.clear();
        }
        match s {
            SEC_E_OK => break,
            SEC_I_CONTINUE_NEEDED | SEC_E_INCOMPLETE_MESSAGE => {
                if rx.is_empty() || s == SEC_E_INCOMPLETE_MESSAGE {
                    read_more(sock, &mut rx).await?;
                }
            }
            // The server asks for a client certificate, maybe optionally:
            // go on without one over the same input (as WinHTTP and curl do);
            // a server that insists then fails the handshake.
            SEC_I_INCOMPLETE_CREDENTIALS if flags & id::ISC_REQ_USE_SUPPLIED_CREDS == 0 => {
                flags |= id::ISC_REQ_USE_SUPPLIED_CREDS;
            }
            SEC_I_INCOMPLETE_CREDENTIALS => {
                return Err(NetError::Tls("server requires a client certificate".into()));
            }
            other => return Err(tls_error("InitializeSecurityContextW", other)),
        }
        let (next, extra) = isc(
            cred,
            ctx.as_raw_mut(),
            &target,
            flags,
            Input::Token(&mut rx),
            &mut out,
        );
        s = next;
        if s != SEC_E_INCOMPLETE_MESSAGE && s != SEC_I_INCOMPLETE_CREDENTIALS {
            let used = rx.len() - extra;
            rx.drain(..used);
        }
    }
    let handle = ctx.take();
    let mut session = Session {
        cred: Arc::clone(cred),
        ctx: handle,
        target,
        sizes: Sizes {
            header: 0,
            trailer: 0,
            max_plaintext: 0,
        },
        flags,
        protocol: 0,
        in_handshake: false,
    };
    session.protocol = protocol(&session.ctx);
    if cred.verify == Verify::Os {
        verify_peer(&session.ctx, host).await?;
    }
    session.sizes = stream_sizes(&session.ctx)?;
    let alpn = negotiated(&session.ctx);
    Ok((session, alpn, rx))
}

/// Append at least one received byte to `v`; EOF mid-handshake is an error.
async fn read_more(sock: &Socket, v: &mut Vec<u8>) -> Result<(), NetError> {
    v.reserve(16 * 1024);
    let n = std::future::poll_fn(|cx| sock.poll_recv(cx, v.spare_capacity_mut()))
        .await
        .map_err(|e| connect_io(&e))?;
    if n == 0 {
        return Err(NetError::Tls(
            "connection closed during the TLS handshake".into(),
        ));
    }
    // SAFETY: `recv` initialized `n` bytes of the spare capacity.
    unsafe { v.set_len(v.len() + n) };
    Ok(())
}

fn connect_io(e: &std::io::Error) -> NetError {
    NetError::Connect(format!("TLS handshake: {e}"))
}

fn stream_sizes(ctx: &SecHandle) -> Result<Sizes, NetError> {
    let mut sizes = id::SecPkgContext_StreamSizes::default();
    // SAFETY: established context; `sizes` is this attribute's out-struct.
    let s = unsafe {
        id::QueryContextAttributesW(ctx, id::SECPKG_ATTR_STREAM_SIZES, (&raw mut sizes).cast())
    };
    if s != SEC_E_OK {
        return Err(tls_error("SECPKG_ATTR_STREAM_SIZES", s));
    }
    Ok(Sizes {
        header: sizes.cbHeader as usize,
        trailer: sizes.cbTrailer as usize,
        max_plaintext: sizes.cbMaximumMessage as usize,
    })
}

fn protocol(ctx: &SecHandle) -> u32 {
    let mut info = id::SecPkgContext_ConnectionInfo::default();
    // SAFETY: established context; `info` is this attribute's out-struct.
    let s = unsafe {
        id::QueryContextAttributesW(ctx, id::SECPKG_ATTR_CONNECTION_INFO, (&raw mut info).cast())
    };
    if s == SEC_E_OK { info.dwProtocol } else { 0 }
}

fn negotiated(ctx: &SecHandle) -> Alpn {
    let mut p = id::SecPkgContext_ApplicationProtocol::default();
    // SAFETY: established context; `p` is this attribute's out-struct.
    let s = unsafe {
        id::QueryContextAttributesW(
            ctx,
            id::SECPKG_ATTR_APPLICATION_PROTOCOL,
            (&raw mut p).cast(),
        )
    };
    let len = usize::from(p.ProtocolIdSize).min(p.ProtocolId.len());
    if s == SEC_E_OK
        && p.ProtoNegoStatus == id::SecApplicationProtocolNegotiationStatus_Success
        && &p.ProtocolId[..len] == b"h2"
    {
        Alpn::H2
    } else {
        Alpn::Http1
    }
}

/// The server's certificate context (freed on drop).
pub(super) struct Cert(*const cr::CERT_CONTEXT);

// SAFETY: a certificate context is reference counted and immutable; it may
// be used and freed on any thread.
unsafe impl Send for Cert {}

impl Cert {
    #[inline]
    fn as_ptr(&self) -> *const cr::CERT_CONTEXT {
        self.0
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        // SAFETY: returned by SECPKG_ATTR_REMOTE_CERT_CONTEXT, freed once.
        unsafe { cr::CertFreeCertificateContext(self.as_ptr()) };
    }
}

/// `WinHTTP`-equivalent server certificate validation: chain to a trusted
/// root for server auth, then the SSL policy with the server name. Chain
/// building may fetch missing intermediates (AIA) or revocation data the
/// OS policy asks for, so it runs on `rt`'s blocking lane (the OS thread
/// pool), never on an async worker.
pub(super) async fn verify_peer(ctx: &SecHandle, host: &str) -> Result<(), NetError> {
    let cert = remote_cert(ctx)?;
    let host = host.to_owned();
    rt::spawn_blocking(move || verify_chain(&cert, &host)).await
}

pub(super) fn remote_cert(ctx: &SecHandle) -> Result<Cert, NetError> {
    let mut cert: *mut cr::CERT_CONTEXT = null_mut();
    // SAFETY: established context; out-pointer to a certificate context.
    let s = unsafe {
        id::QueryContextAttributesW(
            ctx,
            id::SECPKG_ATTR_REMOTE_CERT_CONTEXT,
            (&raw mut cert).cast(),
        )
    };
    if s != SEC_E_OK || cert.is_null() {
        return Err(tls_error("SECPKG_ATTR_REMOTE_CERT_CONTEXT", s));
    }
    Ok(Cert(cert))
}

/// Build `cert`'s chain and apply the SSL policy for `host` (blocking).
pub(super) fn verify_chain(cert: &Cert, host: &str) -> Result<(), NetError> {
    struct Chain(*const cr::CERT_CHAIN_CONTEXT);
    impl Drop for Chain {
        fn drop(&mut self) {
            // SAFETY: built by CertGetCertificateChain, freed once.
            unsafe { cr::CertFreeCertificateChain(self.0) };
        }
    }
    // SAFETY: a valid certificate context; its store holds the server's
    // intermediates.
    let store = unsafe { (*cert.as_ptr()).hCertStore };
    let mut usage = [cr::szOID_PKIX_KP_SERVER_AUTH.cast_mut()];
    let para = cr::CERT_CHAIN_PARA {
        cbSize: size_of::<cr::CERT_CHAIN_PARA>() as u32,
        RequestedUsage: cr::CERT_USAGE_MATCH {
            dwType: cr::USAGE_MATCH_TYPE_OR,
            Usage: cr::CTL_USAGE {
                cUsageIdentifier: 1,
                rgpszUsageIdentifier: usage.as_mut_ptr(),
            },
        },
        ..Default::default()
    };
    let mut chain: *mut cr::CERT_CHAIN_CONTEXT = null_mut();
    // SAFETY: valid certificate; its own store carries the server's
    // intermediates; `para` outlives the call.
    let ok = unsafe {
        cr::CertGetCertificateChain(
            null_mut(),
            cert.as_ptr(),
            null(),
            store,
            &raw const para,
            0,
            null(),
            &raw mut chain,
        )
    };
    if ok == 0 || chain.is_null() {
        return Err(NetError::Tls(format!(
            "CertGetCertificateChain: {}",
            std::io::Error::last_os_error()
        )));
    }
    let chain = Chain(chain);
    let mut name = wide(host);
    let mut extra = cr::HTTPSPolicyCallbackData {
        dwAuthType: cr::AUTHTYPE_SERVER,
        pwszServerName: name.as_mut_ptr(),
        ..Default::default()
    };
    extra.Anonymous.cbStruct = size_of::<cr::HTTPSPolicyCallbackData>() as u32;
    let policy = cr::CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<cr::CERT_CHAIN_POLICY_PARA>() as u32,
        dwFlags: 0,
        pvExtraPolicyPara: (&raw mut extra).cast(),
    };
    let mut status = cr::CERT_CHAIN_POLICY_STATUS {
        cbSize: size_of::<cr::CERT_CHAIN_POLICY_STATUS>() as u32,
        ..Default::default()
    };
    // SAFETY: valid chain; `policy` / `extra` / `name` outlive the call.
    let ok = unsafe {
        cr::CertVerifyCertificateChainPolicy(
            cr::CERT_CHAIN_POLICY_SSL,
            chain.0,
            &raw const policy,
            &raw mut status,
        )
    };
    if ok == 0 {
        return Err(NetError::Tls(
            "CertVerifyCertificateChainPolicy failed".into(),
        ));
    }
    match status.dwError as HRESULT {
        0 => Ok(()),
        CERT_E_UNTRUSTEDROOT => Err(NetError::Tls("untrusted certificate authority".into())),
        CERT_E_CN_NO_MATCH => Err(NetError::Tls(format!(
            "certificate name does not match {host}"
        ))),
        CERT_E_EXPIRED => Err(NetError::Tls("certificate expired or not yet valid".into())),
        e => Err(tls_error("certificate validation", e)),
    }
}

pub(super) fn tls_error(api: &str, s: HRESULT) -> NetError {
    NetError::Tls(format!("{api}: {}", std::io::Error::from_raw_os_error(s)))
}

// ————————————————————————————— SChannel records —————————————————————————————

impl Session {
    /// Framing overheads (constant for the session).
    pub(crate) fn sizes(&self) -> Sizes {
        self.sizes
    }

    /// Encrypt one record in place. On entry `record` is
    /// `[header | plaintext (len) | trailer]` with `header` / `trailer` from
    /// [`Self::sizes`] and `len ≤ max_plaintext`; on return the first
    /// `n` bytes (the result) are the record to send.
    ///
    /// # Errors
    /// [`NetError::Tls`] when the session cannot encrypt.
    pub(crate) fn seal(&mut self, record: &mut [u8], len: usize) -> Result<usize, NetError> {
        let Sizes {
            header, trailer, ..
        } = self.sizes;
        let Some(rest) = record.get_mut(..header + len + trailer) else {
            return Err(NetError::Tls("record buffer too small".into()));
        };
        let (head, rest) = rest.split_at_mut(header);
        let (data, tail) = rest.split_at_mut(len);
        let mut b = [
            buf(id::SECBUFFER_STREAM_HEADER, head.as_mut_ptr(), header),
            buf(id::SECBUFFER_DATA, data.as_mut_ptr(), len),
            buf(id::SECBUFFER_STREAM_TRAILER, tail.as_mut_ptr(), trailer),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        ];
        let d = desc(&mut b);
        // SAFETY: established context; `b` describes disjoint ranges of `record`.
        let s = unsafe { id::EncryptMessage(&raw const self.ctx, 0, &raw const d, 0) };
        if s != SEC_E_OK {
            return Err(tls_error("EncryptMessage", s));
        }
        Ok(b[..3].iter().map(|x| x.cbBuffer as usize).sum())
    }

    /// Decrypt the record at the front of `data` in place. Bytes to send
    /// back (post-handshake replies such as a `KeyUpdate`, or renegotiation
    /// tokens) are appended to `reply`, already framed.
    ///
    /// # Errors
    /// [`NetError::Tls`] for a corrupt record or a failed post-handshake step.
    pub(crate) fn open(&mut self, data: &mut [u8], reply: &mut Vec<u8>) -> Result<Open, NetError> {
        if self.in_handshake {
            let Some(used) = self.post_handshake(data, reply)? else {
                return Ok(Open::Incomplete);
            };
            // Finished without consuming: the bytes are records, decrypted
            // now (no new bytes need arrive to get them opened).
            if used > 0 || self.in_handshake {
                return Ok(Open::Data { used, plain: 0..0 });
            }
        }
        if data.is_empty() {
            return Ok(Open::Incomplete);
        }
        let base = data.as_ptr() as usize;
        let mut b = [
            buf(id::SECBUFFER_DATA, data.as_mut_ptr(), data.len()),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        ];
        let d = desc(&mut b);
        // SAFETY: established context; `b` describes `data`, decrypted in place.
        let s = unsafe { id::DecryptMessage(&raw const self.ctx, &raw const d, 0, null_mut()) };
        match s {
            SEC_E_INCOMPLETE_MESSAGE => return Ok(Open::Incomplete),
            SEC_I_CONTEXT_EXPIRED => return Ok(Open::Closed),
            SEC_E_OK | SEC_I_RENEGOTIATE => {}
            other => return Err(tls_error("DecryptMessage", other)),
        }
        let plain = b
            .iter()
            .find(|x| x.BufferType == id::SECBUFFER_DATA && !x.pvBuffer.is_null())
            .map_or(0..0, |x| {
                let at = x.pvBuffer as usize - base;
                at..at + x.cbBuffer as usize
            });
        let extra = b
            .iter()
            .find(|x| x.BufferType == id::SECBUFFER_EXTRA)
            .map_or(0, |x| x.cbBuffer as usize);
        let mut used = data.len() - extra;
        if s == SEC_I_RENEGOTIATE {
            // TLS 1.3 NewSessionTicket / KeyUpdate (or a 1.2 renegotiation):
            // the remainder goes back through the handshake engine.
            if let Some(n) = self.post_handshake(&mut data[used..], reply)? {
                used += n;
            }
        }
        Ok(Open::Data { used, plain })
    }

    /// Append a sealed `close_notify` alert to `out` (best effort).
    pub(crate) fn close_notify(&mut self, out: &mut Vec<u8>) {
        let mut token = id::SCHANNEL_SHUTDOWN;
        let mut b = [buf(
            id::SECBUFFER_TOKEN,
            (&raw mut token).cast(),
            size_of::<u32>(),
        )];
        let d = desc(&mut b);
        // SAFETY: established context; `d` describes the shutdown token.
        if unsafe { id::ApplyControlToken(&raw const self.ctx, &raw const d) } == SEC_E_OK {
            let _ = isc(
                &self.cred,
                &mut self.ctx,
                &self.target,
                self.flags,
                Input::Token(&mut []),
                out,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpn_buffer_layout() {
        let b = ALPN_H2.as_ref();
        assert_eq!(
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize,
            b.len() - 4
        );
        assert_eq!(u32::from_le_bytes([b[4], b[5], b[6], b[7]]), 2, "ALPN ext");
        assert_eq!(usize::from(u16::from_le_bytes([b[8], b[9]])), H2_LIST.len());
        assert_eq!(&b[10..], H2_LIST);
        assert_eq!(&ALPN_H1.as_ref()[10..], H1_LIST);
        assert_eq!(std::ptr::from_ref(&ALPN_H2).align_offset(4), 0, "aligned");
    }

    /// A post-handshake message stays in progress until `SEC_E_OK`; a
    /// TLS 1.2 renegotiation (`CONTINUE_NEEDED`) is refused, TLS 1.3
    /// messages (tickets, key updates) go on.
    #[test]
    fn post_handshake_statuses() {
        let (tls12, tls13) = (id::SP_PROT_TLS1_2_CLIENT, id::SP_PROT_TLS1_3_CLIENT);
        assert_eq!(post_status(SEC_E_OK, tls12).ok(), Some(Post::Done));
        assert_eq!(
            post_status(SEC_E_INCOMPLETE_MESSAGE, tls13).ok(),
            Some(Post::Incomplete)
        );
        assert_eq!(
            post_status(SEC_I_CONTINUE_NEEDED, tls13).ok(),
            Some(Post::More)
        );
        assert!(
            post_status(SEC_I_CONTINUE_NEEDED, tls12).is_err(),
            "renegotiation"
        );
        assert!(post_status(SEC_I_INCOMPLETE_CREDENTIALS, tls13).is_err());
    }

    #[test]
    fn credentials_acquire() {
        Credential::new(Verify::Os).expect("verifying credential");
        Credential::new(Verify::Skip).expect("insecure credential");
    }
}
