//! TLS 1.3 for QUIC (RFC 9001) on `SChannel`'s QUIC mode: the record layer
//! is off (`SECBUFFER_FLAGS` = `ISC_REQ_MESSAGES`), so
//! `InitializeSecurityContextW` consumes and produces bare handshake
//! messages, takes our transport parameters as a generic `ClientHello`
//! extension (`SECBUFFER_SEND_GENERIC_TLS_EXTENSION`, type 0x39), returns
//! the server's from `EncryptedExtensions` through a subscription
//! (`SECBUFFER_SUBSCRIBE_GENERIC_TLS_EXTENSION`) and hands out each traffic
//! secret as it is derived (`SECBUFFER_TRAFFIC_SECRETS`). The same calls
//! `MsQuic`'s `SChannel` backend makes (`tls_schannel.c`).
//!
//! Output is split by encryption level with the secrets' message offsets:
//! everything a call produces before our Handshake secret's
//! `MsgSequenceStart` is Initial (`ClientHello`), the rest Handshake (Finished).

use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{
    SEC_E_EXT_BUFFER_TOO_SMALL, SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK, SEC_I_CONTINUE_NEEDED,
    SEC_I_CONTINUE_NEEDED_MESSAGE_OK, SEC_I_GENERIC_EXTENSION_RECEIVED,
};
use windows_sys::Win32::Security::Authentication::Identity as id;
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::core::HRESULT;
use zeroize::{Zeroize as _, Zeroizing};

use super::super::quic::crypto::Suite;
use super::{Trust, query, remote_cert, tls_error, verify_chain, wide};
use crate::{Config, Error, Kind};

/// QUIC transport parameters extension (RFC 9001 §8.2).
const TP_EXTENSION: u16 = 0x39;
/// TLS handshake message types the extension rides in.
const CLIENT_HELLO: u16 = 1;
const ENCRYPTED_EXTENSIONS: u16 = 8;
/// One `SEC_TRAFFIC_SECRETS` with room for a 64-byte secret.
const SECRET_BUF: usize = size_of::<id::SEC_TRAFFIC_SECRETS>() + 64;
/// Where a slot's secret bytes start.
const SECRET_AT: usize = std::mem::offset_of!(id::SEC_TRAFFIC_SECRETS, TrafficSecret);
const _: () = assert!(
    SECRET_BUF.is_multiple_of(align_of::<id::SEC_TRAFFIC_SECRETS>())
        && SECRET_AT + 48 <= SECRET_BUF,
    "every slot aligned for the struct, room for a 48-byte secret"
);
/// Secrets one call may return (handshake + application, both directions).
const SECRETS: usize = 4;

#[repr(align(4))]
struct Alpn([u8; 13]);

// SEC_APPLICATION_PROTOCOLS: list size, ALPN extension ID, list length, "h3".
static ALPN_H3: Alpn = Alpn([9, 0, 0, 0, 2, 0, 0, 0, 3, 0, 2, b'h', b'3']);

/// Encryption level (packet-number space for Initial / Handshake / 1-RTT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Initial = 0,
    Handshake = 1,
    App = 2,
}

/// A traffic secret `SChannel` derived (its `Debug` leaves the bytes out).
pub(crate) struct Secret {
    pub(crate) level: Level,
    /// Ours (client → server) or the server's.
    pub(crate) write: bool,
    pub(crate) suite: Suite,
    pub(crate) bytes: [u8; 48],
    pub(crate) len: usize,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("level", &self.level)
            .field("write", &self.write)
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl Secret {
    pub(crate) fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// What one TLS step produced.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    /// CRYPTO bytes to send, per level.
    pub(crate) out: [Vec<u8>; 3],
    /// New secrets, in derivation order.
    pub(crate) secrets: Vec<Secret>,
}

/// Outbound TLS 1.3-only `SChannel` credential for QUIC (one per client: its
/// session cache resumes across connections). Only the AES-GCM suites, the
/// two implemented by the packet protection layer (ChaCha20-Poly1305's header protection
/// would need a raw `ChaCha20` block, which `BCrypt` lacks).
pub(crate) struct Credential {
    handle: SecHandle,
    trust: Trust,
}

// SAFETY: SSPI credential handles may be used from any thread and by
// concurrent `InitializeSecurityContextW` calls.
unsafe impl Send for Credential {}
// SAFETY: as above.
unsafe impl Sync for Credential {}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("quic::Credential").finish_non_exhaustive()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        // SAFETY: acquired in `new`, freed once.
        unsafe { id::FreeCredentialsHandle(&raw const self.handle) };
    }
}

/// ASCII `s` as NUL-terminated UTF-16 (`N` = `s.len() + 1`).
const fn utf16z<const N: usize>(s: &str) -> [u16; N] {
    let b = s.as_bytes();
    assert!(b.len() + 1 == N, "length");
    let mut w = [0u16; N];
    let mut i = 0;
    while i < b.len() {
        w[i] = b[i] as u16;
        i += 1;
    }
    w
}

fn ustr(w: &'static [u16]) -> id::LSA_UNICODE_STRING {
    // Byte lengths without the NUL.
    let bytes = ((w.len() - 1) * 2) as u16;
    id::LSA_UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: w.as_ptr().cast_mut(),
    }
}

fn configured_trust(config: &Config) -> Trust {
    #[cfg(any(test, net_test_tls))]
    if config.insecure_tls {
        return Trust::Any;
    }
    let _ = config;
    Trust::Os
}

impl Credential {
    pub(crate) fn new(config: &Config) -> Result<Self, Error> {
        static CHACHA: [u16; 18] = utf16z("CHACHA20_POLY1305");
        static AES: [u16; 4] = utf16z("AES");
        static CCM: [u16; 16] = utf16z("ChainingModeCCM");
        let mut ccm = [ustr(&CCM)];
        let mut disabled = [
            id::CRYPTO_SETTINGS {
                eAlgorithmUsage: id::TlsParametersCngAlgUsageCipher,
                strCngAlgId: ustr(&CHACHA),
                ..Default::default()
            },
            id::CRYPTO_SETTINGS {
                eAlgorithmUsage: id::TlsParametersCngAlgUsageCipher,
                strCngAlgId: ustr(&AES),
                cChainingModes: 1,
                rgstrChainingModes: ccm.as_mut_ptr(),
                ..Default::default()
            },
        ];
        let mut tls = id::TLS_PARAMETERS {
            grbitDisabledProtocols: !id::SP_PROT_TLS1_3_CLIENT,
            cDisabledCrypto: disabled.len() as u32,
            pDisabledCrypto: disabled.as_mut_ptr(),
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
        // SAFETY: `sch` and everything it points at live across the call.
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
            return Err(tls_error("AcquireCredentialsHandleW(QUIC)", s));
        }
        Ok(Self {
            handle,
            trust: configured_trust(config),
        })
    }
}

/// Client TLS state of one QUIC connection.
pub(crate) struct Tls {
    cred: Arc<Credential>,
    ctx: SecHandle,
    target: Box<[u16]>,
    /// `SEND_GENERIC_TLS_EXTENSION` header + our transport parameters
    /// (`u32` storage: the struct has a `u32` field); dropped once sent.
    tp: Option<Vec<u32>>,
    tp_len: usize,
    /// The server's transport parameters, once seen.
    peer_tp: Option<Vec<u8>>,
    /// The level our output currently goes to.
    write: Level,
    /// The level the next server secret installs.
    read: Level,
    complete: bool,
    /// Handshake bytes `SChannel` consumed so far: it may hold a complete
    /// `EncryptedExtensions` back and hand the extension out on a later
    /// call with less input, so that call's input does not bound it.
    fed: usize,
    /// The TLS alert `SChannel` raised, which the connection close carries
    /// (`CRYPTO_ERROR` 0x100 + alert, RFC 9001 §4.8).
    alert: Option<u8>,
}

// SAFETY: an SSPI context may move between threads; one owner uses it at a time.
unsafe impl Send for Tls {}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("quic::Tls")
            .field("complete", &self.complete)
            .field("write", &self.write)
            .field("complete", &self.complete)
            .finish_non_exhaustive()
    }
}

impl Drop for Tls {
    fn drop(&mut self) {
        if self.ctx.dwLower != 0 || self.ctx.dwUpper != 0 {
            // SAFETY: created by the first step, deleted once.
            unsafe { id::DeleteSecurityContext(&raw const self.ctx) };
        }
    }
}

/// Header size of `SEND_GENERIC_TLS_EXTENSION` before its buffer.
const SEND_EXT_HEADER: usize = std::mem::offset_of!(id::SEND_GENERIC_TLS_EXTENSION, Buffer);

fn suite_of(s: &id::SEC_TRAFFIC_SECRETS) -> Result<Suite, Error> {
    let alg = String::from_utf16_lossy(&s.SymmetricAlgId);
    let mode = String::from_utf16_lossy(&s.ChainingMode);
    let alg = alg.trim_end_matches('\0');
    let mode = mode.trim_end_matches('\0');
    match (alg, mode, s.KeySize) {
        ("AES", "ChainingModeGCM", 16) => Ok(Suite::Aes128),
        ("AES", "ChainingModeGCM", 32) => Ok(Suite::Aes256),
        _ => Err(Error::new(Kind::Tls, "QUIC unsupported TLS cipher")),
    }
}

impl Tls {
    /// `transport_params` = our encoded transport parameters.
    pub(crate) fn new(cred: Arc<Credential>, host: &str, transport_params: &[u8]) -> Self {
        let tp_len = SEND_EXT_HEADER + transport_params.len();
        let mut tp = vec![0u32; tp_len.div_ceil(4)];
        {
            // SAFETY: `tp` is `tp_len.div_ceil(4) * 4` bytes, u32-aligned.
            let b = unsafe { std::slice::from_raw_parts_mut(tp.as_mut_ptr().cast::<u8>(), tp_len) };
            b[0..2].copy_from_slice(&TP_EXTENSION.to_ne_bytes());
            b[2..4].copy_from_slice(&CLIENT_HELLO.to_ne_bytes());
            b[4..8].copy_from_slice(&0u32.to_ne_bytes());
            b[8..10].copy_from_slice(&(transport_params.len() as u16).to_ne_bytes());
            b[SEND_EXT_HEADER..].copy_from_slice(transport_params);
        }
        Self {
            cred,
            ctx: SecHandle::default(),
            target: wide(host),
            tp: Some(tp),
            tp_len,
            peer_tp: None,
            write: Level::Initial,
            read: Level::Handshake,
            complete: false,
            fed: 0,
            alert: None,
        }
    }

    /// The server's transport parameters (after `EncryptedExtensions`).
    pub(crate) fn peer_transport_params(&self) -> Option<&[u8]> {
        self.peer_tp.as_deref()
    }

    /// The alert of the failure [`Self::feed`] returned, if TLS raised one.
    pub(crate) fn alert(&self) -> Option<u8> {
        self.alert
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete
    }

    /// The `ClientHello`.
    pub(crate) fn start(&mut self) -> Result<Progress, Error> {
        let mut p = Progress::default();
        let (s, _) = self.step(None, &mut p)?;
        if s != SEC_I_CONTINUE_NEEDED {
            return Err(tls_error("InitializeSecurityContextW(QUIC ClientHello)", s));
        }
        Ok(p)
    }

    /// Encryption level of the next incoming TLS handshake message.
    pub(crate) fn read_level(&self) -> Level {
        if self.complete {
            Level::App
        } else if self.read == Level::App {
            Level::Handshake
        } else {
            Level::Initial
        }
    }

    /// Feed contiguous CRYPTO bytes of the current read level. Returns how
    /// many were consumed (the rest is an incomplete message: feed it again
    /// with more bytes appended).
    pub(crate) fn feed(
        &mut self,
        level: Level,
        data: &[u8],
        p: &mut Progress,
    ) -> Result<usize, Error> {
        let mut used = 0;
        // SChannel may stop after each message (EXTRA) or ask to be called
        // again on the same bytes (extension received): loop until it
        // consumes nothing more.
        while used < data.len() && self.read_level() == level {
            let mut input = data[used..].to_vec();
            let (s, extra) = self.step(Some(&mut input), p)?;
            match s {
                SEC_E_INCOMPLETE_MESSAGE => break,
                // Re-run on the same bytes, now without the subscription.
                SEC_I_GENERIC_EXTENSION_RECEIVED if self.peer_tp.is_some() => {}
                SEC_I_GENERIC_EXTENSION_RECEIVED => {
                    return Err(Error::new(
                        Kind::Tls,
                        "QUIC unreadable transport parameters",
                    ));
                }
                SEC_E_OK | SEC_I_CONTINUE_NEEDED | SEC_I_CONTINUE_NEEDED_MESSAGE_OK => {
                    let n = input.len().saturating_sub(extra);
                    if n == 0 {
                        break; // nothing taken: the same call again would loop
                    }
                    used += n;
                    self.fed += n;
                }
                other => return Err(tls_error("InitializeSecurityContextW(QUIC)", other)),
            }
        }
        Ok(used)
    }

    /// The server-certificate check to run once [`Self::is_complete`]
    /// (`None`: `accept_invalid_certs`). Chain building may fetch, so the
    /// caller runs it on `rt`'s blocking lane.
    pub(crate) fn verify_job(
        &self,
    ) -> Result<Option<impl FnOnce() -> Result<(), Error> + Send + 'static>, Error> {
        #[cfg(any(test, net_test_tls))]
        if matches!(self.cred.trust, Trust::Any) {
            return Ok(None);
        }
        let cert = remote_cert(&self.ctx)?;
        let target = self.target.clone();
        let trust = self.cred.trust.clone();
        Ok(Some(move || verify_chain(&cert, &trust, &target)))
    }

    /// One `InitializeSecurityContextW` call. Returns the status and the
    /// unconsumed trailing input (`SECBUFFER_EXTRA`).
    #[expect(clippy::too_many_lines, reason = "one SSPI call with its buffer set")]
    fn step(
        &mut self,
        input: Option<&mut Vec<u8>>,
        p: &mut Progress,
    ) -> Result<(HRESULT, usize), Error> {
        use super::buf;
        let mut flags = id::SEC_FLAGS {
            Flags: id::ISC_REQ_MESSAGES,
        };
        let mut ins: Vec<id::SecBuffer> = Vec::with_capacity(6);
        let first = input.is_none();
        let in_len = input.as_ref().map_or(0, |i| i.len());
        match input {
            None => ins.push(buf(
                id::SECBUFFER_APPLICATION_PROTOCOLS,
                ALPN_H3.0.as_ptr().cast_mut(),
                ALPN_H3.0.len(),
            )),
            Some(i) => ins.push(buf(id::SECBUFFER_TOKEN, i.as_mut_ptr(), i.len())),
        }
        // EXTRA / MISSING land here; they must follow the token directly.
        ins.push(buf(id::SECBUFFER_EMPTY, null_mut(), 0));
        ins.push(buf(id::SECBUFFER_EMPTY, null_mut(), 0));
        ins.push(buf(
            id::SECBUFFER_FLAGS,
            (&raw mut flags).cast(),
            size_of::<id::SEC_FLAGS>(),
        ));
        if let Some(tp) = self.tp.as_mut() {
            ins.push(buf(
                id::SECBUFFER_SEND_GENERIC_TLS_EXTENSION,
                tp.as_mut_ptr().cast(),
                self.tp_len,
            ));
        }
        let mut sub = id::SUBSCRIBE_GENERIC_TLS_EXTENSION {
            Flags: 0,
            SubscriptionsCount: 1,
            Subscriptions: [id::TLS_EXTENSION_SUBSCRIPTION {
                ExtensionType: TP_EXTENSION,
                HandshakeType: ENCRYPTED_EXTENSIONS,
            }],
        };
        let subscribe = !first && self.peer_tp.is_none();
        // The extension comes back as `SUBSCRIBE_..._EXTENSION` header (4)
        // + the extension body: never larger than all handshake input so far.
        let mut ext = vec![
            0u8;
            if subscribe {
                (self.fed + in_len).max(64)
            } else {
                0
            }
        ];
        if subscribe {
            ins.push(buf(
                id::SECBUFFER_SUBSCRIBE_GENERIC_TLS_EXTENSION,
                (&raw mut sub).cast(),
                size_of::<id::SUBSCRIBE_GENERIC_TLS_EXTENSION>(),
            ));
        }
        let mut token = vec![0u8; 8192];
        let mut alert = [0u8; 2];
        let mut secrets = Zeroizing::new([0u64; SECRETS * SECRET_BUF / 8 + 1]);
        let mut outs: Vec<id::SecBuffer> = Vec::with_capacity(7);
        outs.push(buf(id::SECBUFFER_TOKEN, token.as_mut_ptr(), token.len()));
        outs.push(buf(id::SECBUFFER_ALERT, alert.as_mut_ptr(), 2));
        if subscribe {
            outs.push(buf(
                id::SECBUFFER_SUBSCRIBE_GENERIC_TLS_EXTENSION,
                ext.as_mut_ptr(),
                ext.len(),
            ));
        }
        let sec_base = secrets.as_mut_ptr().cast::<u8>();
        for i in 0..SECRETS {
            // SAFETY: inside `secrets` (SECRETS * SECRET_BUF bytes, 8-aligned
            // base; SECRET_BUF keeps each slot aligned as the struct needs).
            let at = unsafe { sec_base.add(i * SECRET_BUF) };
            outs.push(buf(id::SECBUFFER_TRAFFIC_SECRETS, at, SECRET_BUF));
        }
        let in_desc = super::desc(&mut ins);
        let mut out_desc = super::desc(&mut outs);
        let req = id::ISC_REQ_SEQUENCE_DETECT
            | id::ISC_REQ_CONFIDENTIALITY
            | id::ISC_REQ_EXTENDED_ERROR
            | id::ISC_REQ_STREAM
            | id::ISC_REQ_MANUAL_CRED_VALIDATION;
        let mut attrs = 0u32;
        let ctx: *mut SecHandle = &raw mut self.ctx;
        // SAFETY: credential, context and buffer descriptors are valid for
        // the call; the first call creates the context into `ctx`.
        let s = unsafe {
            id::InitializeSecurityContextW(
                &raw const self.cred.handle,
                if first { null() } else { ctx },
                if first { self.target.as_ptr() } else { null() },
                req,
                0,
                0,
                &raw const in_desc,
                0,
                ctx,
                &raw mut out_desc,
                &raw mut attrs,
                null_mut(),
            )
        };
        if outs[1].cbBuffer >= 2 && outs[1].BufferType == id::SECBUFFER_ALERT {
            self.alert = Some(alert[1]);
            return Err(Error::new(Kind::Tls, "QUIC TLS alert"));
        }
        match s {
            SEC_E_OK | SEC_I_CONTINUE_NEEDED | SEC_I_CONTINUE_NEEDED_MESSAGE_OK => {}
            SEC_I_GENERIC_EXTENSION_RECEIVED => {
                if let Some(o) = outs
                    .iter()
                    .find(|o| o.BufferType == id::SECBUFFER_SUBSCRIBE_GENERIC_TLS_EXTENSION)
                {
                    let n = o.cbBuffer as usize;
                    // `TLS_EXTENSION_SUBSCRIPTION`-sized header, then the body.
                    if n >= 4 {
                        self.peer_tp = Some(ext[4..n].to_vec());
                    }
                }
                return Ok((s, 0));
            }
            SEC_E_INCOMPLETE_MESSAGE => return Ok((s, 0)),
            SEC_E_EXT_BUFFER_TOO_SMALL => {
                return Err(tls_error("QUIC transport parameters too large", s));
            }
            other => return Ok((other, 0)),
        }
        if s == SEC_E_OK {
            if self.peer_tp.is_none() {
                return Err(Error::new(Kind::Tls, "QUIC missing transport parameters"));
            }
            if !self.complete {
                let protocol: id::SecPkgContext_ApplicationProtocol =
                    query(&self.ctx, id::SECPKG_ATTR_APPLICATION_PROTOCOL, "QUIC ALPN")
                        .inspect_err(|_| self.alert = Some(120))?;
                if protocol.ProtoNegoStatus != id::SecApplicationProtocolNegotiationStatus_Success
                    || protocol.ProtocolIdSize != 2
                    || &protocol.ProtocolId[..2] != b"h3"
                {
                    self.alert = Some(120); // no_application_protocol
                    return Err(Error::new(Kind::Tls, "QUIC ALPN did not negotiate h3"));
                }
            }
            self.complete = true;
            self.tp = None;
        } else if !first {
            // Sent with the ClientHello; SChannel wants it only once.
            self.tp = None;
        }
        let produced = outs[0].cbBuffer as usize;
        // Output goes to the level we wrote at when the call began, up to
        // where our Handshake secret's messages start (ClientHello stays
        // Initial, Finished goes to Handshake).
        let start_level = self.write;
        let mut split = produced;
        for o in &outs {
            if o.BufferType != id::SECBUFFER_TRAFFIC_SECRETS {
                continue;
            }
            // SAFETY: SChannel wrote a SEC_TRAFFIC_SECRETS into this aligned slot.
            let t = unsafe { &*o.pvBuffer.cast::<id::SEC_TRAFFIC_SECRETS>() };
            if t.TrafficSecretType == id::SecTrafficSecret_None {
                continue;
            }
            let suite = suite_of(t)?;
            let len = usize::from(t.TrafficSecretSize);
            if len > 48 {
                return Err(Error::new(Kind::Tls, "QUIC traffic secret length"));
            }
            let at = o.pvBuffer.cast::<u8>().cast_const().wrapping_add(SECRET_AT);
            // SAFETY: the secret's bytes follow the struct's head inside the
            // slot (its declared one-byte array is their first), read through
            // the slot's pointer, not that array's: `SECRET_AT + 48 <=
            // SECRET_BUF`.
            let src = unsafe { std::slice::from_raw_parts(at, len) };
            let write = t.TrafficSecretType == id::SecTrafficSecret_Client;
            let level = if write {
                let l = if self.write == Level::Initial {
                    split = split.min(usize::from(t.MsgSequenceStart));
                    Level::Handshake
                } else {
                    Level::App
                };
                self.write = self.write.max(l);
                l
            } else {
                let l = self.read;
                self.read = Level::App;
                l
            };
            let mut secret = Secret {
                level,
                write,
                suite,
                bytes: [0; 48],
                len: src.len(),
            };
            secret.bytes[..len].copy_from_slice(src);
            p.secrets.push(secret);
        }
        let split = split.min(produced);
        p.out[start_level as usize].extend_from_slice(&token[..split]);
        if split < produced {
            p.out[Level::Handshake as usize].extend_from_slice(&token[split..produced]);
        }
        let extra = ins
            .iter()
            .skip(1)
            .find(|b| b.BufferType == id::SECBUFFER_EXTRA)
            .map_or(0, |b| b.cbBuffer as usize);
        Ok((s, extra))
    }
}
