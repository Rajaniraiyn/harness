//! TLS 1.2 / 1.3 client over SChannel (SSPI), sans-I/O.
//!
//! The link layer owns the socket; this module only turns bytes into bytes:
//!
//! - [`Tls::connect`] starts a handshake (SNI = host, ALPN, `SCH_CREDENTIALS` with everything
//!   below TLS 1.2 off, the OS policy picks the suites) and appends the first flight to `out`.
//! - [`Tls::read`] consumes received ciphertext from the front of the caller's buffer, leaves a
//!   partial record in it, appends handshake replies to `out` and decrypted bytes to `plain`.
//!   TLS 1.3 post-handshake messages (`NewSessionTicket`, `KeyUpdate`) go back through the
//!   handshake engine; a TLS 1.2 renegotiation is refused. `close_notify` ends in
//!   [`Progress::Closed`].
//! - [`Tls::write`] seals plaintext into records, [`Tls::close`] appends `close_notify`.
//! - [`Tls::verifier`] hands out the certificate check as a closure for `rt::work`: building the
//!   chain may fetch intermediates or revocation data, so it must never run on a socket callback.
//!
//! One [`Credential`] per client: SChannel's session cache hangs off the credential handle, so
//! sessions resume across connections.

#[path = "quic/tls.rs"]
pub(super) mod quic;

use std::{
    ffi::c_void,
    mem::size_of,
    ops::Range,
    ptr::{null, null_mut},
    sync::Arc,
};

use bytes::{Buf, BytesMut};
use windows_sys::{
    Win32::{
        Foundation::{
            CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_UNTRUSTEDROOT, SEC_E_INCOMPLETE_MESSAGE,
            SEC_E_OK, SEC_I_CONTEXT_EXPIRED, SEC_I_CONTINUE_NEEDED, SEC_I_INCOMPLETE_CREDENTIALS,
            SEC_I_RENEGOTIATE,
        },
        Security::{Authentication::Identity as id, Credentials::SecHandle, Cryptography as cr},
    },
    core::HRESULT,
};

use crate::{Code, Config, Error, Kind};

/// Where the handshake stands after [`Tls::read`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    /// More handshake bytes are needed.
    Handshaking,
    /// Application data flows (also while a post-handshake message is in progress).
    Established,
    /// The peer sent `close_notify`: no more data.
    Closed,
}

/// One client's SChannel credential: shared by every connection, owns the session cache.
pub(crate) struct Credential {
    handle: SecHandle,
    trust: Trust,
}

/// Who decides that the server's certificate is acceptable.
#[derive(Clone)]
enum Trust {
    /// The OS chain engine and SSL policy (what WinHTTP does).
    Os,
    /// `Config::insecure_tls`: nobody. Compiled into test builds only.
    #[cfg(any(test, net_test_tls))]
    Any,
    /// Only these roots (a test's self-signed server), the name is still checked.
    #[cfg(test)]
    Roots(Arc<Roots>),
}

// SAFETY: SSPI credential handles may be used from any thread, by concurrent calls.
unsafe impl Send for Credential {}
// SAFETY: as above.
unsafe impl Sync for Credential {}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential").finish_non_exhaustive()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        // SAFETY: acquired in `new`, freed once.
        unsafe { id::FreeCredentialsHandle(&raw const self.handle) };
    }
}

impl Credential {
    /// The outbound TLS 1.2+ credential for `config`.
    ///
    /// # Errors
    /// [`Kind::Tls`] with the `SECURITY_STATUS` when SChannel refuses the credential.
    pub(crate) fn new(config: &Config) -> Result<Self, Error> {
        #[cfg(any(test, net_test_tls))]
        if config.insecure_tls {
            return Self::acquire(Trust::Any);
        }
        let _ = config;
        Self::acquire(Trust::Os)
    }

    fn acquire(trust: Trust) -> Result<Self, Error> {
        let mut tls = id::TLS_PARAMETERS {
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
        // SAFETY: `sch`, `tls` and `handle` are valid for the call.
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
        if s == SEC_E_OK {
            Ok(Self { handle, trust })
        } else {
            Err(tls_error("AcquireCredentialsHandle", s))
        }
    }
}

/// Record framing of an established session (`SECPKG_ATTR_STREAM_SIZES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sizes {
    header: usize,
    trailer: usize,
    max_plain: usize,
}

/// The security context, deleted on drop.
struct Ctx(SecHandle);

impl Drop for Ctx {
    fn drop(&mut self) {
        if self.0.dwLower != 0 || self.0.dwUpper != 0 {
            // SAFETY: created by the first `isc`, deleted once.
            unsafe { id::DeleteSecurityContext(&raw const self.0) };
        }
    }
}

/// What the connection is doing with the bytes it receives.
#[derive(Clone, Copy, Debug)]
enum Phase {
    /// The initial handshake.
    Handshake,
    /// Application records.
    Record(Sizes),
    /// A TLS 1.3 post-handshake message is being processed; records resume after it.
    Post(Sizes),
    /// `close_notify` received.
    Closed,
}

/// One client TLS connection.
pub(crate) struct Tls {
    cred: Arc<Credential>,
    ctx: Ctx,
    /// NUL-terminated server name (the `InitializeSecurityContext` target).
    target: Box<[u16]>,
    flags: u32,
    phase: Phase,
    /// `SP_PROT_*` of the session, set when established.
    protocol: u32,
    alpn: Option<Box<[u8]>>,
}

// SAFETY: an SSPI context may move between threads; one owner uses it at a time (`&mut self`).
unsafe impl Send for Tls {}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

const ISC_FLAGS: u32 = id::ISC_REQ_SEQUENCE_DETECT
    | id::ISC_REQ_REPLAY_DETECT
    | id::ISC_REQ_CONFIDENTIALITY
    | id::ISC_REQ_ALLOCATE_MEMORY
    | id::ISC_REQ_STREAM
    | id::ISC_REQ_EXTENDED_ERROR
    | id::ISC_REQ_MANUAL_CRED_VALIDATION;

impl Tls {
    /// Starts a client handshake for `host` (SNI) offering `alpn`; appends the first flight to
    /// `out`.
    ///
    /// # Errors
    /// [`Kind::Invalid`] for an ALPN name longer than 255 bytes, [`Kind::Tls`] when SChannel
    /// cannot start the handshake.
    pub(crate) fn connect(
        cred: &Arc<Credential>,
        host: &str,
        alpn: &[&[u8]],
        out: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let offer = alpn_offer(alpn)?;
        let mut tls = Self {
            cred: Arc::clone(cred),
            ctx: Ctx(SecHandle::default()),
            target: wide(host),
            flags: ISC_FLAGS,
            phase: Phase::Handshake,
            protocol: 0,
            alpn: None,
        };
        let (s, _) = tls.step(Input::Alpn(&offer.words, offer.len), out);
        if s == SEC_I_CONTINUE_NEEDED {
            Ok(tls)
        } else {
            Err(tls_error("InitializeSecurityContext", s))
        }
    }

    /// One `InitializeSecurityContext` call on this connection.
    fn step(&mut self, input: Input<'_>, out: &mut Vec<u8>) -> (HRESULT, usize) {
        isc(
            &self.cred,
            &mut self.ctx.0,
            &self.target,
            self.flags,
            input,
            out,
        )
    }

    /// Consumes received ciphertext from the front of `input`; a partial record stays in it.
    /// Handshake replies go to `out`, decrypted bytes to `plain` (a server may send data in the
    /// flight that completes the handshake: it is decrypted here, but the link layer must run
    /// the [`verifier`](Self::verifier) before it acts on any of it).
    ///
    /// # Errors
    /// [`Kind::Tls`] for a failed handshake (an alert may be in `out`: send it), a corrupt
    /// record, or a refused renegotiation.
    pub(crate) fn read(
        &mut self,
        input: &mut BytesMut,
        plain: &mut BytesMut,
        out: &mut Vec<u8>,
    ) -> Result<Progress, Error> {
        while !input.is_empty() {
            let phase = std::mem::discriminant(&self.phase);
            let used = match self.phase {
                Phase::Closed => break,
                Phase::Record(_) => self.open(input, plain)?,
                Phase::Handshake | Phase::Post(_) => self.handshake(input, out)?,
            };
            // `open` consumes nothing when it hands the front record to the handshake engine.
            if used == 0 && phase == std::mem::discriminant(&self.phase) {
                break;
            }
            input.advance(used);
        }
        Ok(match self.phase {
            Phase::Handshake => Progress::Handshaking,
            Phase::Closed => Progress::Closed,
            Phase::Record(_) | Phase::Post(_) => Progress::Established,
        })
    }

    /// Feeds handshake bytes (the initial handshake, or a post-handshake message) to SChannel;
    /// returns how many it consumed (0: more bytes needed).
    fn handshake(&mut self, input: &mut [u8], out: &mut Vec<u8>) -> Result<usize, Error> {
        let at = out.len();
        let input = if let Phase::Post(_) = self.phase {
            // A post-handshake message is one record: SChannel does not always report the
            // application data behind it as unconsumed, so it gets the record and nothing more.
            let [_, _, _, hi, lo, ..] = *input else {
                return Ok(0);
            };
            let len = 5 + usize::from(u16::from_be_bytes([hi, lo]));
            let Some(record) = input.get_mut(..len) else {
                return Ok(0);
            };
            record
        } else {
            input
        };
        let (mut s, mut extra) = self.step(Input::Token(input), out);
        if s == SEC_I_INCOMPLETE_CREDENTIALS && self.flags & id::ISC_REQ_USE_SUPPLIED_CREDS == 0 {
            // The server asks for a client certificate, maybe optionally: go on without one over
            // the same input, as WinHTTP and curl do. A server that insists fails the handshake.
            self.flags |= id::ISC_REQ_USE_SUPPLIED_CREDS;
            (s, extra) = self.step(Input::Token(input), out);
        }
        let used = input.len() - extra;
        match (self.phase, s) {
            (_, SEC_E_INCOMPLETE_MESSAGE) => Ok(0),
            (Phase::Handshake, SEC_I_CONTINUE_NEEDED) => Ok(used),
            (Phase::Handshake, SEC_E_OK) => {
                self.establish()?;
                Ok(used)
            }
            (Phase::Post(sizes), SEC_E_OK) => {
                self.phase = Phase::Record(sizes);
                Ok(used)
            }
            (Phase::Post(sizes), SEC_I_CONTINUE_NEEDED)
                if self.protocol & id::SP_PROT_TLS1_3_CLIENT != 0 =>
            {
                // TLS 1.3 post-handshake messages (a KeyUpdate) are one-shot: records follow.
                self.phase = Phase::Record(sizes);
                Ok(used)
            }
            (Phase::Post(_), SEC_I_CONTINUE_NEEDED) => {
                out.truncate(at);
                Err(Error::new(Kind::Tls, "TLS renegotiation refused").with_code(Code::Os(s)))
            }
            (_, SEC_I_INCOMPLETE_CREDENTIALS) => Err(Error::new(
                Kind::Tls,
                "server requires a client certificate",
            )
            .with_code(Code::Os(s))),
            (_, other) => Err(tls_error("InitializeSecurityContext", other)),
        }
    }

    /// The handshake finished: learn the session's record sizes, protocol and ALPN.
    fn establish(&mut self) -> Result<(), Error> {
        let sizes: id::SecPkgContext_StreamSizes =
            query(&self.ctx.0, id::SECPKG_ATTR_STREAM_SIZES, "StreamSizes")?;
        let info: id::SecPkgContext_ConnectionInfo = query(
            &self.ctx.0,
            id::SECPKG_ATTR_CONNECTION_INFO,
            "ConnectionInfo",
        )?;
        let proto: id::SecPkgContext_ApplicationProtocol = query(
            &self.ctx.0,
            id::SECPKG_ATTR_APPLICATION_PROTOCOL,
            "ApplicationProtocol",
        )?;
        let len = usize::from(proto.ProtocolIdSize).min(proto.ProtocolId.len());
        self.alpn = (proto.ProtoNegoStatus == id::SecApplicationProtocolNegotiationStatus_Success)
            .then(|| proto.ProtocolId[..len].into());
        self.protocol = info.dwProtocol;
        self.phase = Phase::Record(Sizes {
            header: sizes.cbHeader as usize,
            trailer: sizes.cbTrailer as usize,
            max_plain: sizes.cbMaximumMessage as usize,
        });
        Ok(())
    }

    /// Decrypts the record at the front of `input` into `plain`; returns how many bytes it
    /// consumed (0: the record is incomplete).
    fn open(&mut self, input: &mut [u8], plain: &mut BytesMut) -> Result<usize, Error> {
        let Phase::Record(sizes) = self.phase else {
            return Ok(0);
        };
        let (s, data, extra) = decrypt(&self.ctx.0, input);
        let used = input.len() - extra;
        match s {
            SEC_E_INCOMPLETE_MESSAGE => return Ok(0),
            SEC_I_CONTEXT_EXPIRED => {
                self.phase = Phase::Closed;
                return Ok(used);
            }
            SEC_E_OK => {}
            // TLS 1.3 NewSessionTicket / KeyUpdate (or a 1.2 renegotiation): the unconsumed
            // remainder is a handshake message for SChannel's handshake engine.
            SEC_I_RENEGOTIATE => self.phase = Phase::Post(sizes),
            other => return Err(tls_error("DecryptMessage", other)),
        }
        plain.extend_from_slice(&input[data]);
        Ok(used)
    }

    /// Seals `plain` into records appended to `out`, split at the maximum record size.
    ///
    /// # Errors
    /// [`Kind::Tls`] before the handshake finished or when SChannel cannot encrypt.
    pub(crate) fn write(&mut self, plain: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        match self.phase {
            Phase::Record(sizes) | Phase::Post(sizes) => seal(&self.ctx.0, sizes, plain, out),
            Phase::Handshake | Phase::Closed => Err(Error::new(Kind::Tls, "TLS session not open")),
        }
    }

    /// Appends `close_notify` to `out` (best effort: the connection is going away).
    pub(crate) fn close(&mut self, out: &mut Vec<u8>) {
        let mut token = id::SCHANNEL_SHUTDOWN;
        let mut b = [buf(
            id::SECBUFFER_TOKEN,
            (&raw mut token).cast(),
            size_of::<u32>(),
        )];
        let d = desc(&mut b);
        // SAFETY: a live context; `d` describes the shutdown token.
        if unsafe { id::ApplyControlToken(&raw const self.ctx.0, &raw const d) } == SEC_E_OK {
            self.step(Input::Token(&mut []), out);
        }
    }

    /// The negotiated application protocol, if the server picked one.
    pub(crate) fn alpn(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    /// The server certificate check (chain to a trusted root for server authentication, then
    /// the SSL policy with the host name). Run the closure on `rt::work`, as building the chain
    /// may fetch intermediates or revocation data; start no request before it returns `Ok`.
    ///
    /// # Errors
    /// [`Kind::Tls`] when the session has no server certificate to check; the closure fails with
    /// [`Kind::Tls`] and the `CERT_E_*` code when the certificate is rejected.
    pub(crate) fn verifier(
        &self,
        host: &str,
    ) -> Result<impl FnOnce() -> Result<(), Error> + Send + 'static, Error> {
        #[cfg(any(test, net_test_tls))]
        let any = matches!(self.cred.trust, Trust::Any);
        #[cfg(not(any(test, net_test_tls)))]
        let any = false;
        let cert = if any {
            None
        } else {
            Some(remote_cert(&self.ctx.0)?)
        };
        let trust = self.cred.trust.clone();
        let host = wide(host);
        Ok(move || cert.map_or(Ok(()), |cert| verify_chain(&cert, &trust, &host)))
    }
}

/// One `InitializeSecurityContext` input.
enum Input<'a> {
    /// The first call: the ALPN offer (`words` hold `len` bytes).
    Alpn(&'a [u32], usize),
    /// Later calls: received handshake bytes.
    Token(&'a mut [u8]),
}

/// One `InitializeSecurityContext` step on `ctx` (all zero: create it). Output tokens and
/// alerts are appended to `out`. Returns the status and how many trailing input bytes SChannel
/// did not consume (`SECBUFFER_EXTRA`).
fn isc(
    cred: &Credential,
    ctx: &mut SecHandle,
    target: &[u16],
    flags: u32,
    input: Input<'_>,
    out: &mut Vec<u8>,
) -> (HRESULT, usize) {
    let mut ins = match input {
        Input::Alpn(words, len) => [
            buf(
                id::SECBUFFER_APPLICATION_PROTOCOLS,
                words.as_ptr().cast_mut().cast(),
                len,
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
    let (old, new): (*const SecHandle, *mut SecHandle) = if ctx.dwLower == 0 && ctx.dwUpper == 0 {
        (null(), &raw mut *ctx)
    } else {
        (&raw const *ctx, null_mut())
    };
    // SAFETY: the handles and buffer descriptors are valid for the call; the first call creates
    // the context into `new`, later ones update `old`.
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
            // A failed step may leave an alert for the peer: it goes out like a token, so the
            // server learns why instead of seeing a bare close.
            // SAFETY: SSPI allocated `cbBuffer` bytes (`ALLOCATE_MEMORY`).
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(o.pvBuffer.cast::<u8>(), o.cbBuffer as usize)
            });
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

/// `DecryptMessage` in place on `data` (one record at its front): the status, where the
/// plaintext sits inside `data`, and how many trailing bytes belong to the next message.
fn decrypt(ctx: &SecHandle, data: &mut [u8]) -> (HRESULT, Range<usize>, usize) {
    let base = data.as_ptr() as usize;
    let mut b = [
        buf(id::SECBUFFER_DATA, data.as_mut_ptr(), data.len()),
        buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        buf(id::SECBUFFER_EMPTY, null_mut(), 0),
    ];
    let d = desc(&mut b);
    // SAFETY: a live context; `b` describes `data`, decrypted in place.
    let s = unsafe { id::DecryptMessage(ctx, &raw const d, 0, null_mut()) };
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
    (s, plain, extra)
}

/// `EncryptMessage` over `plain`, one record per `max_plain` bytes, appended to `out`.
fn seal(ctx: &SecHandle, sizes: Sizes, plain: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    let Sizes {
        header,
        trailer,
        max_plain,
    } = sizes;
    for chunk in plain.chunks(max_plain) {
        let at = out.len();
        out.resize(at + header + chunk.len() + trailer, 0);
        let (head, rest) = out[at..].split_at_mut(header);
        let (data, tail) = rest.split_at_mut(chunk.len());
        data.copy_from_slice(chunk);
        let mut b = [
            buf(id::SECBUFFER_STREAM_HEADER, head.as_mut_ptr(), header),
            buf(id::SECBUFFER_DATA, data.as_mut_ptr(), chunk.len()),
            buf(id::SECBUFFER_STREAM_TRAILER, tail.as_mut_ptr(), trailer),
            buf(id::SECBUFFER_EMPTY, null_mut(), 0),
        ];
        let d = desc(&mut b);
        // SAFETY: a live context; `b` describes disjoint ranges of `out`.
        let s = unsafe { id::EncryptMessage(ctx, 0, &raw const d, 0) };
        if s != SEC_E_OK {
            out.truncate(at);
            return Err(tls_error("EncryptMessage", s));
        }
        // The trailer may shrink: the record is what the three buffers now hold.
        out.truncate(at + b[..3].iter().map(|x| x.cbBuffer as usize).sum::<usize>());
    }
    Ok(())
}

/// A `SEC_APPLICATION_PROTOCOLS` blob (`u32 lists_size | i32 ALPN | u16 list_size | list`) in
/// 4-byte aligned storage.
struct Offer {
    words: Vec<u32>,
    len: usize,
}

fn alpn_offer(protos: &[&[u8]]) -> Result<Offer, Error> {
    let mut list = Vec::new();
    for p in protos {
        let len =
            u8::try_from(p.len()).map_err(|_| Error::new(Kind::Invalid, "ALPN protocol name"))?;
        list.push(len);
        list.extend_from_slice(p);
    }
    let list_len = u16::try_from(list.len()).map_err(|_| Error::new(Kind::Invalid, "ALPN list"))?;
    let mut bytes = Vec::with_capacity(10 + list.len());
    bytes.extend_from_slice(&(u32::from(list_len) + 6).to_le_bytes());
    bytes.extend_from_slice(&(id::SecApplicationProtocolNegotiationExt_ALPN as u32).to_le_bytes());
    bytes.extend_from_slice(&list_len.to_le_bytes());
    bytes.extend_from_slice(&list);
    let words = bytes
        .chunks(4)
        .map(|c| {
            let mut w = [0; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(w)
        })
        .collect();
    Ok(Offer {
        words,
        len: bytes.len(),
    })
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "SSPI buffers are far below 4 GiB"
)]
fn buf(ty: u32, p: *mut u8, len: usize) -> id::SecBuffer {
    id::SecBuffer {
        cbBuffer: len as u32,
        BufferType: ty,
        pvBuffer: p.cast(),
    }
}

#[expect(clippy::cast_possible_truncation, reason = "a handful of buffers")]
fn desc(b: &mut [id::SecBuffer]) -> id::SecBufferDesc {
    id::SecBufferDesc {
        ulVersion: id::SECBUFFER_VERSION,
        cBuffers: b.len() as u32,
        pBuffers: b.as_mut_ptr(),
    }
}

fn wide(s: &str) -> Box<[u16]> {
    s.encode_utf16().chain([0]).collect()
}

/// `QueryContextAttributesW` into an attribute's out-struct.
fn query<T: Default>(ctx: &SecHandle, attr: u32, ctx_label: &'static str) -> Result<T, Error> {
    let mut v = T::default();
    // SAFETY: a live context; `v` is the out-struct of `attr`.
    let s = unsafe { id::QueryContextAttributesW(ctx, attr, (&raw mut v).cast::<c_void>()) };
    if s == SEC_E_OK {
        Ok(v)
    } else {
        Err(tls_error(ctx_label, s))
    }
}

fn tls_error(api: &'static str, s: HRESULT) -> Error {
    Error::new(Kind::Tls, api).with_code(Code::Os(s))
}

// ———————————————————————— certificate verification ————————————————————————

/// The server's certificate context (freed on drop).
struct Cert(*const cr::CERT_CONTEXT);

// SAFETY: a certificate context is reference counted and immutable: any thread may use and free it.
unsafe impl Send for Cert {}

impl Drop for Cert {
    fn drop(&mut self) {
        // SAFETY: returned by `SECPKG_ATTR_REMOTE_CERT_CONTEXT`, freed once.
        unsafe { cr::CertFreeCertificateContext(self.0) };
    }
}

fn remote_cert(ctx: &SecHandle) -> Result<Cert, Error> {
    let cert: *const cr::CERT_CONTEXT = query::<Ptr>(
        ctx,
        id::SECPKG_ATTR_REMOTE_CERT_CONTEXT,
        "RemoteCertContext",
    )?
    .0;
    if cert.is_null() {
        Err(Error::new(Kind::Tls, "no server certificate"))
    } else {
        Ok(Cert(cert))
    }
}

/// An out-pointer attribute.
struct Ptr(*const cr::CERT_CONTEXT);

impl Default for Ptr {
    fn default() -> Self {
        Self(null())
    }
}

struct Chain(*const cr::CERT_CHAIN_CONTEXT);

impl Drop for Chain {
    fn drop(&mut self) {
        // SAFETY: built by `CertGetCertificateChain`, freed once.
        unsafe { cr::CertFreeCertificateChain(self.0) };
    }
}

#[expect(clippy::cast_possible_truncation, reason = "struct sizes are tiny")]
const fn size<T>() -> u32 {
    size_of::<T>() as u32
}

/// Builds `cert`'s chain and applies the SSL policy for `host` (NUL-terminated). Blocking.
fn verify_chain(cert: &Cert, trust: &Trust, host: &[u16]) -> Result<(), Error> {
    let mut usage = [cr::szOID_PKIX_KP_SERVER_AUTH.cast_mut()];
    let para = cr::CERT_CHAIN_PARA {
        cbSize: size::<cr::CERT_CHAIN_PARA>(),
        RequestedUsage: cr::CERT_USAGE_MATCH {
            dwType: cr::USAGE_MATCH_TYPE_OR,
            Usage: cr::CTL_USAGE {
                cUsageIdentifier: 1,
                rgpszUsageIdentifier: usage.as_mut_ptr(),
            },
        },
        ..Default::default()
    };
    let engine = match trust {
        #[cfg(test)]
        Trust::Roots(roots) => roots.engine,
        _ => null_mut(),
    };
    let mut chain = null_mut();
    // SAFETY: a valid certificate context.
    let store = unsafe { (*cert.0).hCertStore };
    // SAFETY: the certificate's own store carries the server's intermediates; `para` outlives
    // the call; a null engine is the default one.
    let ok = unsafe {
        cr::CertGetCertificateChain(
            engine,
            cert.0,
            null(),
            store,
            &raw const para,
            0,
            null(),
            &raw mut chain,
        )
    };
    if ok == 0 || chain.is_null() {
        return Err(Error::new(Kind::Tls, "CertGetCertificateChain").with_code(last_os()));
    }
    let chain = Chain(chain);
    let mut extra = cr::HTTPSPolicyCallbackData {
        dwAuthType: cr::AUTHTYPE_SERVER,
        pwszServerName: host.as_ptr().cast_mut(),
        ..Default::default()
    };
    extra.Anonymous.cbStruct = size::<cr::HTTPSPolicyCallbackData>();
    let policy = cr::CERT_CHAIN_POLICY_PARA {
        cbSize: size::<cr::CERT_CHAIN_POLICY_PARA>(),
        dwFlags: 0,
        pvExtraPolicyPara: (&raw mut extra).cast(),
    };
    let mut status = cr::CERT_CHAIN_POLICY_STATUS {
        cbSize: size::<cr::CERT_CHAIN_POLICY_STATUS>(),
        ..Default::default()
    };
    // SAFETY: a valid chain; `policy`, `extra` and `host` outlive the call.
    let ok = unsafe {
        cr::CertVerifyCertificateChainPolicy(
            cr::CERT_CHAIN_POLICY_SSL,
            chain.0,
            &raw const policy,
            &raw mut status,
        )
    };
    if ok == 0 {
        return Err(Error::new(Kind::Tls, "CertVerifyCertificateChainPolicy").with_code(last_os()));
    }
    let e = i32::from_ne_bytes(status.dwError.to_ne_bytes());
    let ctx = match e {
        0 => return Ok(()),
        CERT_E_UNTRUSTEDROOT => "untrusted certificate authority",
        CERT_E_CN_NO_MATCH => "certificate name mismatch",
        CERT_E_EXPIRED => "certificate expired or not yet valid",
        _ => "certificate validation",
    };
    Err(Error::new(Kind::Tls, ctx).with_code(Code::Os(e)))
}

fn last_os() -> Code {
    Code::Os(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

/// A chain engine whose only trusted roots are those in `store` (tests).
#[cfg(test)]
struct Roots {
    engine: cr::HCERTCHAINENGINE,
    store: cr::HCERTSTORE,
}

// SAFETY: chain engines and stores are thread safe handles.
#[cfg(test)]
unsafe impl Send for Roots {}
// SAFETY: as above.
#[cfg(test)]
unsafe impl Sync for Roots {}

#[cfg(test)]
impl Drop for Roots {
    fn drop(&mut self) {
        // SAFETY: created in `trusting`, freed once.
        unsafe { cr::CertFreeCertificateChainEngine(self.engine) };
        // SAFETY: as above.
        unsafe { cr::CertCloseStore(self.store, 0) };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::*;

    const HOST: &str = "localhost";
    const HTTP1: &[&[u8]] = &[b"http/1.1"];

    // A server: a self-signed certificate and SChannel's accept side.

    /// A self-signed `CN=localhost` RSA certificate whose CNG key lives in the certificate.
    struct TestCert(*const cr::CERT_CONTEXT);

    // SAFETY: certificate contexts are reference counted and immutable.
    unsafe impl Send for TestCert {}
    // SAFETY: as above.
    unsafe impl Sync for TestCert {}

    fn cert() -> &'static TestCert {
        static CERT: OnceLock<TestCert> = OnceLock::new();
        CERT.get_or_init(|| {
            const KEY_NAME: windows_sys::core::PCWSTR =
                windows_sys::core::w!("harness-net-tls-test");
            let (mut prov, mut key) = (0, 0);
            // SAFETY: the out-handle is valid for the call.
            let s = unsafe {
                cr::NCryptOpenStorageProvider(&raw mut prov, cr::MS_KEY_STORAGE_PROVIDER, 0)
            };
            assert_eq!(s, 0, "NCryptOpenStorageProvider");
            // SChannel's server side only uses a key it can open by name, so the test key is a
            // named one: created once, reused by later runs.
            // SAFETY: valid provider and out-handle.
            let s = unsafe { cr::NCryptOpenKey(prov, &raw mut key, KEY_NAME, 0, 0) };
            if s != 0 {
                // SAFETY: valid provider and out-handle.
                let s = unsafe {
                    cr::NCryptCreatePersistedKey(
                        prov,
                        &raw mut key,
                        cr::BCRYPT_RSA_ALGORITHM,
                        KEY_NAME,
                        0,
                        0,
                    )
                };
                assert_eq!(s, 0, "NCryptCreatePersistedKey");
                let bits = 2048u32.to_le_bytes();
                // SAFETY: `bits` is the 4-byte `Length` value.
                let s = unsafe {
                    cr::NCryptSetProperty(key, cr::NCRYPT_LENGTH_PROPERTY, bits.as_ptr(), 4, 0)
                };
                assert_eq!(s, 0, "NCryptSetProperty");
                // SAFETY: a valid key handle.
                let s = unsafe { cr::NCryptFinalizeKey(key, 0) };
                assert_eq!(s, 0, "NCryptFinalizeKey");
            }
            let subject = wide("CN=localhost");
            let mut len = 0;
            // SAFETY: a NUL-terminated name; a null output asks for the size.
            let ok = unsafe {
                cr::CertStrToNameW(
                    cr::X509_ASN_ENCODING,
                    subject.as_ptr(),
                    cr::CERT_X500_NAME_STR,
                    null(),
                    null_mut(),
                    &raw mut len,
                    null_mut(),
                )
            };
            assert_ne!(ok, 0, "CertStrToNameW size");
            let mut name = vec![0u8; len as usize];
            // SAFETY: `name` holds `len` bytes.
            let ok = unsafe {
                cr::CertStrToNameW(
                    cr::X509_ASN_ENCODING,
                    subject.as_ptr(),
                    cr::CERT_X500_NAME_STR,
                    null(),
                    name.as_mut_ptr(),
                    &raw mut len,
                    null_mut(),
                )
            };
            assert_ne!(ok, 0, "CertStrToNameW");
            let blob = cr::CRYPT_INTEGER_BLOB {
                cbData: len,
                pbData: name.as_mut_ptr(),
            };
            let alg = cr::CRYPT_ALGORITHM_IDENTIFIER {
                pszObjId: cr::szOID_RSA_SHA256RSA.cast_mut(),
                ..Default::default()
            };
            let info = cr::CRYPT_KEY_PROV_INFO {
                pwszContainerName: KEY_NAME.cast_mut(),
                pwszProvName: cr::MS_KEY_STORAGE_PROVIDER.cast_mut(),
                ..Default::default()
            };
            // SAFETY: valid key, subject, provider info and algorithm; the default validity is a
            // year from now.
            let cert = unsafe {
                cr::CertCreateSelfSignCertificate(
                    key,
                    &raw const blob,
                    0,
                    &raw const info,
                    &raw const alg,
                    null(),
                    null(),
                    null(),
                )
            };
            assert!(!cert.is_null(), "CertCreateSelfSignCertificate");
            TestCert(cert)
        })
    }

    /// The accept side of an SChannel connection, driven by byte slices like [`Tls`].
    struct Server {
        cred: SecHandle,
        ctx: Ctx,
        rx: Vec<u8>,
        sizes: Option<Sizes>,
        plain: Vec<u8>,
        closed: bool,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            // SAFETY: acquired in `new`, freed once.
            unsafe { id::FreeCredentialsHandle(&raw const self.cred) };
        }
    }

    impl Server {
        fn new() -> Self {
            let mut cert = cert().0.cast_mut();
            let sch = id::SCH_CREDENTIALS {
                dwVersion: id::SCH_CREDENTIALS_VERSION,
                cCreds: 1,
                paCred: &raw mut cert,
                dwFlags: id::SCH_USE_STRONG_CRYPTO,
                ..Default::default()
            };
            let mut cred = SecHandle::default();
            // SAFETY: `sch` and `cert` are valid for the call.
            let s = unsafe {
                id::AcquireCredentialsHandleW(
                    null(),
                    id::UNISP_NAME_W,
                    id::SECPKG_CRED_INBOUND,
                    null(),
                    (&raw const sch).cast(),
                    None,
                    null(),
                    &raw mut cred,
                    null_mut(),
                )
            };
            assert_eq!(s, SEC_E_OK, "server AcquireCredentialsHandle");
            Self {
                cred,
                ctx: Ctx(SecHandle::default()),
                rx: Vec::new(),
                sizes: None,
                plain: Vec::new(),
                closed: false,
            }
        }

        /// One `AcceptSecurityContext` over `input`: the status and the unconsumed tail.
        fn accept(&mut self, input: &mut [u8], out: &mut Vec<u8>) -> (HRESULT, usize) {
            let first = self.ctx.0.dwLower == 0 && self.ctx.0.dwUpper == 0;
            let mut offer = alpn_offer(HTTP1).expect("offer");
            let mut ins = [
                buf(id::SECBUFFER_TOKEN, input.as_mut_ptr(), input.len()),
                if first {
                    buf(
                        id::SECBUFFER_APPLICATION_PROTOCOLS,
                        offer.words.as_mut_ptr().cast(),
                        offer.len,
                    )
                } else {
                    buf(id::SECBUFFER_EMPTY, null_mut(), 0)
                },
                buf(id::SECBUFFER_EMPTY, null_mut(), 0),
            ];
            let mut outs = [
                buf(id::SECBUFFER_TOKEN, null_mut(), 0),
                buf(id::SECBUFFER_ALERT, null_mut(), 0),
            ];
            let in_desc = desc(&mut ins);
            let mut out_desc = desc(&mut outs);
            let mut attrs = 0;
            let (old, new): (*const SecHandle, *mut SecHandle) = if first {
                (null(), &raw mut self.ctx.0)
            } else {
                (&raw const self.ctx.0, null_mut())
            };
            let flags = id::ASC_REQ_SEQUENCE_DETECT
                | id::ASC_REQ_REPLAY_DETECT
                | id::ASC_REQ_CONFIDENTIALITY
                | id::ASC_REQ_ALLOCATE_MEMORY
                | id::ASC_REQ_STREAM
                | id::ASC_REQ_EXTENDED_ERROR;
            // SAFETY: valid handles and descriptors; the first call creates the context.
            let s = unsafe {
                id::AcceptSecurityContext(
                    &raw const self.cred,
                    old,
                    &raw const in_desc,
                    flags,
                    0,
                    new,
                    &raw mut out_desc,
                    &raw mut attrs,
                    null_mut(),
                )
            };
            for o in outs
                .iter()
                .filter(|o| o.cbBuffer > 0 && !o.pvBuffer.is_null())
            {
                // SAFETY: SSPI allocated `cbBuffer` bytes.
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(o.pvBuffer.cast::<u8>(), o.cbBuffer as usize)
                });
                // SAFETY: SSPI-allocated, freed once.
                unsafe { id::FreeContextBuffer(o.pvBuffer) };
            }
            let extra = ins
                .iter()
                .find(|b| b.BufferType == id::SECBUFFER_EXTRA)
                .map_or(0, |b| b.cbBuffer as usize);
            (s, extra)
        }

        /// Receives client bytes; replies go to `out`, decrypted data to `self.plain`.
        fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
            self.rx.extend_from_slice(bytes);
            while !self.rx.is_empty() {
                let mut rx = std::mem::take(&mut self.rx);
                let (s, plain, extra) = if self.sizes.is_none() {
                    let (s, extra) = self.accept(&mut rx, out);
                    (s, 0..0, extra)
                } else {
                    decrypt(&self.ctx.0, &mut rx)
                };
                let used = rx.len() - extra;
                match (s, self.sizes) {
                    (SEC_E_INCOMPLETE_MESSAGE, _) => {
                        self.rx = rx;
                        return;
                    }
                    (SEC_I_CONTINUE_NEEDED, None) => {}
                    (SEC_E_OK, None) => {
                        let sizes: id::SecPkgContext_StreamSizes =
                            query(&self.ctx.0, id::SECPKG_ATTR_STREAM_SIZES, "StreamSizes")
                                .expect("sizes");
                        self.sizes = Some(Sizes {
                            header: sizes.cbHeader as usize,
                            trailer: sizes.cbTrailer as usize,
                            max_plain: sizes.cbMaximumMessage as usize,
                        });
                    }
                    (SEC_E_OK, Some(_)) => self.plain.extend_from_slice(&rx[plain]),
                    (SEC_I_CONTEXT_EXPIRED, Some(_)) => self.closed = true,
                    (other, _) => panic!("server: unexpected status {other:#x}"),
                }
                rx.drain(..used);
                self.rx = rx;
            }
        }

        fn write(&mut self, plain: &[u8], out: &mut Vec<u8>) {
            seal(&self.ctx.0, self.sizes.expect("established"), plain, out).expect("server seal");
        }

        fn close(&mut self, out: &mut Vec<u8>) {
            let mut token = id::SCHANNEL_SHUTDOWN;
            let mut b = [buf(
                id::SECBUFFER_TOKEN,
                (&raw mut token).cast(),
                size_of::<u32>(),
            )];
            let d = desc(&mut b);
            // SAFETY: a live context; `d` describes the shutdown token.
            let s = unsafe { id::ApplyControlToken(&raw const self.ctx.0, &raw const d) };
            assert_eq!(s, SEC_E_OK, "server ApplyControlToken");
            self.accept(&mut [], out);
        }
    }

    // A client with its receive buffers.

    struct Client {
        tls: Tls,
        rx: BytesMut,
        plain: BytesMut,
        progress: Progress,
    }

    impl Client {
        fn recv(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<Progress, Error> {
            self.rx.extend_from_slice(bytes);
            self.progress = self.tls.read(&mut self.rx, &mut self.plain, out)?;
            Ok(self.progress)
        }
    }

    /// A credential that trusts exactly the test certificate.
    fn trusting() -> Arc<Credential> {
        // SAFETY: an in-memory store: no provider parameters.
        let store = unsafe { cr::CertOpenStore(cr::CERT_STORE_PROV_MEMORY, 0, 0, 0, null()) };
        assert!(!store.is_null(), "CertOpenStore");
        // SAFETY: a valid store and certificate; the store copies the certificate.
        let ok = unsafe {
            cr::CertAddCertificateContextToStore(
                store,
                cert().0,
                cr::CERT_STORE_ADD_ALWAYS,
                null_mut(),
            )
        };
        assert_ne!(ok, 0, "CertAddCertificateContextToStore");
        let config = cr::CERT_CHAIN_ENGINE_CONFIG {
            cbSize: size::<cr::CERT_CHAIN_ENGINE_CONFIG>(),
            hExclusiveRoot: store,
            ..Default::default()
        };
        let mut engine = null_mut();
        // SAFETY: a valid configuration whose store outlives the call.
        let ok =
            unsafe { cr::CertCreateCertificateChainEngine(&raw const config, &raw mut engine) };
        assert_ne!(ok, 0, "CertCreateCertificateChainEngine");
        Arc::new(
            Credential::acquire(Trust::Roots(Arc::new(Roots { engine, store })))
                .expect("credential"),
        )
    }

    /// Runs a handshake; the server's first flight reaches the client cut at `cut` bytes.
    /// Returns the connection and that flight's length.
    fn establish(cred: &Arc<Credential>, cut: Option<usize>) -> (Client, Server, usize) {
        let mut to_server = Vec::new();
        let tls = Tls::connect(cred, HOST, HTTP1, &mut to_server).expect("connect");
        let mut client = Client {
            tls,
            rx: BytesMut::new(),
            plain: BytesMut::new(),
            progress: Progress::Handshaking,
        };
        let mut server = Server::new();
        let (mut cut, mut flight) = (cut, 0);
        loop {
            let mut to_client = Vec::new();
            server.feed(&to_server, &mut to_client);
            to_server.clear();
            if to_client.is_empty() {
                break;
            }
            flight = flight.max(to_client.len());
            let at = cut
                .take()
                .map_or(to_client.len(), |c| c.min(to_client.len()));
            let (a, b) = to_client.split_at(at);
            client.recv(a, &mut to_server).expect("first part");
            client.recv(b, &mut to_server).expect("second part");
            if to_server.is_empty() {
                break;
            }
        }
        (client, server, flight)
    }

    /// Delivers `bytes` to the client in `piece`-byte parts.
    fn deliver(client: &mut Client, bytes: &[u8], piece: usize) -> Progress {
        let mut out = Vec::new();
        for p in bytes.chunks(piece) {
            client.recv(p, &mut out).expect("deliver");
        }
        assert!(out.is_empty(), "no reply to application data");
        client.progress
    }

    // The tests.

    #[test]
    fn credentials_acquire() {
        Credential::new(&Config::default()).expect("verifying credential");
        let insecure = Config {
            insecure_tls: true,
            ..Config::default()
        };
        Credential::new(&insecure).expect("insecure credential");
    }

    #[test]
    fn alpn_offer_layout() {
        let o = alpn_offer(&[b"h2", b"http/1.1"]).expect("offer");
        let bytes: Vec<u8> = o.words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let list = b"\x02h2\x08http/1.1";
        assert_eq!(o.len, 10 + list.len(), "length");
        assert_eq!(
            u32::from_le_bytes(bytes[..4].try_into().expect("4")) as usize,
            o.len - 4,
            "lists size"
        );
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().expect("4")),
            2,
            "ALPN extension"
        );
        assert_eq!(
            usize::from(u16::from_le_bytes([bytes[8], bytes[9]])),
            list.len(),
            "list size"
        );
        assert_eq!(&bytes[10..o.len], list, "protocols");
        assert_eq!(
            alpn_offer(&[&[0; 256]]).err().map(|e| e.kind),
            Some(Kind::Invalid),
            "long name"
        );
    }

    #[test]
    fn handshake_negotiates_alpn_and_verifies() {
        let cred = trusting();
        let (client, server, flight) = establish(&cred, None);
        assert_eq!(client.progress, Progress::Established, "progress");
        assert!(server.sizes.is_some(), "server established");
        assert_eq!(client.tls.alpn(), Some(&b"http/1.1"[..]), "alpn");
        assert!(flight > 500, "a real certificate flight: {flight}");
        client.tls.verifier(HOST).expect("verifier")().expect("localhost is trusted and matches");
    }

    /// SChannel's input may arrive in any pieces: split the server's flight at many boundaries.
    #[test]
    fn handshake_split_at_every_byte() {
        let cred = trusting();
        let (_, _, flight) = establish(&cred, None);
        // Every byte near both ends (record headers, the Finished message), every 16th between.
        for cut in (0..=flight).filter(|c| c % 16 == 0 || *c < 64 || flight - c < 64) {
            let (client, _, _) = establish(&cred, Some(cut));
            assert_eq!(client.progress, Progress::Established, "cut at {cut}");
        }
    }

    #[test]
    fn echo_one_mebibyte() {
        let cred = trusting();
        let (mut client, mut server, _) = establish(&cred, None);
        let data: Vec<u8> = (0..1u32 << 20)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let mut wire = Vec::new();
        client.tls.write(&data, &mut wire).expect("write");
        assert!(wire.len() > data.len(), "records add framing");
        let mut back = Vec::new();
        for piece in wire.chunks(1000) {
            server.feed(piece, &mut back);
        }
        assert!(data == server.plain, "server received the data");
        assert!(back.is_empty(), "no reply to application data");
        server.write(&data, &mut back);
        assert_eq!(
            deliver(&mut client, &back, 777),
            Progress::Established,
            "progress"
        );
        assert!(client.plain[..] == data[..], "client received the echo");
        assert!(client.rx.is_empty(), "every record was consumed");
    }

    #[test]
    fn close_notify_from_the_client() {
        let cred = trusting();
        let (mut client, mut server, _) = establish(&cred, None);
        let mut wire = Vec::new();
        client.tls.close(&mut wire);
        assert!(!wire.is_empty(), "a close_notify record");
        server.feed(&wire, &mut Vec::new());
        assert!(server.closed, "server saw close_notify");
    }

    #[test]
    fn close_notify_from_the_server() {
        let cred = trusting();
        let (mut client, mut server, _) = establish(&cred, None);
        let mut wire = Vec::new();
        server.write(b"bye", &mut wire);
        server.close(&mut wire);
        assert_eq!(
            deliver(&mut client, &wire, wire.len()),
            Progress::Closed,
            "progress"
        );
        assert_eq!(&client.plain[..], b"bye", "data before the close_notify");
        assert_eq!(
            client.recv(b"ignored", &mut Vec::new()),
            Ok(Progress::Closed),
            "closed stays closed"
        );
    }

    #[test]
    fn a_truncated_record_stays_in_the_input() {
        let cred = trusting();
        let (mut client, mut server, _) = establish(&cred, None);
        let mut wire = Vec::new();
        server.write(b"hello", &mut wire);
        let (head, last) = wire.split_at(wire.len() - 1);
        assert_eq!(
            deliver(&mut client, head, head.len()),
            Progress::Established,
            "progress"
        );
        assert!(client.plain.is_empty(), "nothing decrypted yet");
        assert_eq!(
            client.rx.len(),
            head.len(),
            "the partial record waits in the input"
        );
        deliver(&mut client, last, 1);
        assert_eq!(&client.plain[..], b"hello", "the record completes");
        assert!(client.rx.is_empty(), "consumed");
    }

    #[test]
    fn a_corrupt_record_fails() {
        let cred = trusting();
        let (mut client, mut server, _) = establish(&cred, None);
        let mut wire = Vec::new();
        server.write(b"hello", &mut wire);
        let last = wire.len() - 1;
        wire[last] ^= 0x55;
        let err = client.recv(&wire, &mut Vec::new()).expect_err("bad MAC");
        assert_eq!(err.kind, Kind::Tls, "kind");
    }

    #[test]
    fn garbage_fails_the_handshake() {
        let mut first = Vec::new();
        let mut tls = Tls::connect(&trusting(), HOST, HTTP1, &mut first).expect("connect");
        let mut rx = BytesMut::from(&b"HTTP/1.1 400 Bad Request\r\n\r\n"[..]);
        let err = tls
            .read(&mut rx, &mut BytesMut::new(), &mut Vec::new())
            .expect_err("not TLS");
        assert_eq!(err.kind, Kind::Tls, "kind");
    }

    #[test]
    fn writing_before_the_handshake_is_refused() {
        let mut first = Vec::new();
        let mut tls = Tls::connect(&trusting(), HOST, HTTP1, &mut first).expect("connect");
        assert_eq!(
            tls.write(b"x", &mut Vec::new()).err().map(|e| e.kind),
            Some(Kind::Tls),
            "refused"
        );
    }

    #[test]
    fn the_verifier_checks_the_name() {
        let (client, _, _) = establish(&trusting(), None);
        let err = client.tls.verifier("example.com").expect("verifier")().expect_err("wrong host");
        assert_eq!(
            (err.kind, err.code),
            (Kind::Tls, Code::Os(CERT_E_CN_NO_MATCH)),
            "name mismatch"
        );
    }

    #[test]
    fn the_verifier_rejects_an_unknown_root() {
        let os = Arc::new(Credential::new(&Config::default()).expect("credential"));
        let (client, _, _) = establish(&os, None);
        let err = client.tls.verifier(HOST).expect("verifier")().expect_err("self-signed");
        assert_eq!(
            (err.kind, err.code),
            (Kind::Tls, Code::Os(CERT_E_UNTRUSTEDROOT)),
            "untrusted root"
        );
    }

    #[test]
    fn the_test_credential_accepts_any_certificate() {
        let insecure = Config {
            insecure_tls: true,
            ..Config::default()
        };
        let cred = Arc::new(Credential::new(&insecure).expect("credential"));
        let (client, _, _) = establish(&cred, None);
        client.tls.verifier("example.com").expect("verifier")()
            .expect("insecure_tls skips the check");
    }
}
