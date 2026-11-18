//! Option B: `SChannel` runs the TLS 1.3 handshake, we run the record layer over `BCrypt`.
//!
//! `SChannel` is driven in *message mode* (`ISC_REQ_MESSAGES` in a `SECBUFFER_FLAGS`
//! input, the mode `MsQuic`'s `SChannel` backend uses): it consumes and produces bare
//! handshake messages, never records, and reports every traffic secret it derives in
//! `SECBUFFER_TRAFFIC_SECRETS` output buffers. We frame those messages into TLS records,
//! protect them with keys expanded from the secrets (HKDF-Expand-Label over `BCrypt` HMAC)
//! and run the application-data record layer ourselves with `BCrypt` AEAD
//! (`BCRYPT_AES_GCM_ALG_HANDLE` / `BCRYPT_CHACHA20_POLY1305_ALG_HANDLE`). Post-handshake
//! `NewSessionTicket`s go back to `SChannel` (its session cache resumes from them);
//! `KeyUpdate` is handled here.
//!
//! TLS 1.2 has no supported secret export; a server that negotiates 1.2 fails the
//! message-mode handshake ([`Error::NotTls13`]) and the caller reconnects on the
//! `EncryptMessage` path.
//!
//! No primitive is hand-written: AEAD, HMAC and the tag comparison are `BCrypt`'s. This
//! file owns framing (pure, `#[cfg(kani)]`-proved), nonce construction, padding removal and
//! the HKDF-Expand loop (RFC 5869 §2.3 over HMAC).
//!
//! Layout is sans-IO: [`Client13`] turns received bytes into bytes to send and finally a
//! [`Session13`]; [`Session13`] seals into / opens from caller buffers in place.

use core::ops::Range;
use core::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    SEC_E_BUFFER_TOO_SMALL, SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK, SEC_I_CONTINUE_NEEDED,
    SEC_I_CONTINUE_NEEDED_MESSAGE_OK, STATUS_AUTH_TAG_MISMATCH,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    DeleteSecurityContext, ISC_REQ_CONFIDENTIALITY, ISC_REQ_EXTENDED_ERROR, ISC_REQ_MESSAGES,
    ISC_REQ_REPLAY_DETECT, ISC_REQ_SEQUENCE_DETECT, ISC_REQ_STREAM, InitializeSecurityContextW,
    QueryContextAttributesW, SEC_FLAGS, SEC_TRAFFIC_SECRETS, SECBUFFER_ALERT,
    SECBUFFER_APPLICATION_PROTOCOLS, SECBUFFER_EMPTY, SECBUFFER_EXTRA, SECBUFFER_FLAGS,
    SECBUFFER_TOKEN, SECBUFFER_TRAFFIC_SECRETS, SECBUFFER_VERSION,
    SECPKG_ATTR_APPLICATION_PROTOCOL, SECPKG_ATTR_CONNECTION_INFO, SP_PROT_TLS1_3_CLIENT,
    SecApplicationProtocolNegotiationStatus_Success, SecBuffer, SecBufferDesc,
    SecPkgContext_ApplicationProtocol, SecPkgContext_ConnectionInfo, SecTrafficSecret_Client,
    SecTrafficSecret_None, SecTrafficSecret_Server,
};
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_GCM_ALG_HANDLE, BCRYPT_ALG_HANDLE, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO,
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION, BCRYPT_CHACHA20_POLY1305_ALG_HANDLE,
    BCRYPT_HMAC_SHA256_ALG_HANDLE, BCRYPT_HMAC_SHA384_ALG_HANDLE, BCRYPT_KEY_HANDLE, BCryptDecrypt,
    BCryptDestroyKey, BCryptEncrypt, BCryptGenerateSymmetricKey, BCryptHash,
};

/// TLS record header: type, legacy version, length.
pub(crate) const HEADER_LEN: usize = 5;
/// AEAD tag (all TLS 1.3 suites we accept).
pub(crate) const TAG_LEN: usize = 16;
/// Max plaintext per record (RFC 8446 §5.1).
pub(crate) const MAX_FRAGMENT: usize = 1 << 14;
/// Max `TLSCiphertext.length` (RFC 8446 §5.2).
pub(crate) const MAX_CIPHERTEXT: usize = MAX_FRAGMENT + 256;
/// Largest record on the wire.
pub(crate) const MAX_RECORD: usize = HEADER_LEN + MAX_CIPHERTEXT;
/// Bytes `seal` appends after the plaintext: inner content type + tag (no padding).
pub(crate) const SEAL_TRAILER: usize = 1 + TAG_LEN;
/// AEAD nonce length (RFC 8446 §5.3: `max(8, N_MIN)` = 12 for every suite).
const NONCE_LEN: usize = 12;
/// Largest hash (SHA-384).
const MAX_HASH: usize = 48;
/// A sealed `KeyUpdate(update_not_requested)` record.
pub(crate) const KEY_UPDATE_LEN: usize = HEADER_LEN + 5 + SEAL_TRAILER;
/// Records per key before we rotate our own (RFC 8446 §5.5 AES-GCM limit is 2^24.5).
const REKEY_AFTER: u64 = 1 << 24;

/// Record content types.
pub(crate) mod content {
    /// `change_cipher_spec` (compatibility, handshake only).
    pub(crate) const CCS: u8 = 20;
    /// `alert`.
    pub(crate) const ALERT: u8 = 21;
    /// `handshake`.
    pub(crate) const HANDSHAKE: u8 = 22;
    /// `application_data` (also every protected record's outer type).
    pub(crate) const APP_DATA: u8 = 23;
}

/// Handshake message types this layer looks at.
mod msg {
    pub(super) const NEW_SESSION_TICKET: u8 = 4;
    pub(super) const KEY_UPDATE: u8 = 24;
}

/// Alert descriptions we send.
mod alert {
    pub(super) const CLOSE_NOTIFY: u8 = 0;
    pub(super) const UNEXPECTED_MESSAGE: u8 = 10;
    pub(super) const BAD_RECORD_MAC: u8 = 20;
    pub(super) const RECORD_OVERFLOW: u8 = 22;
    pub(super) const HANDSHAKE_FAILURE: u8 = 40;
    pub(super) const ILLEGAL_PARAMETER: u8 = 47;
    pub(super) const DECODE_ERROR: u8 = 50;
    pub(super) const PROTOCOL_VERSION: u8 = 70;
    pub(super) const INTERNAL_ERROR: u8 = 80;
    pub(super) const USER_CANCELED: u8 = 90;
}

/// Record-layer / handshake failure. Every variant closes the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Error {
    /// A `BCrypt` call failed (`NTSTATUS`).
    Crypto(i32),
    /// AEAD authentication failed.
    BadRecordMac,
    /// Record or plaintext over the RFC 8446 limits.
    RecordOverflow,
    /// Malformed framing.
    Decode,
    /// Content type or message not allowed here.
    UnexpectedMessage,
    /// Bad field value (e.g. `KeyUpdate.request_update`).
    IllegalParameter,
    /// Sequence number space exhausted.
    SequenceExhausted,
    /// `SChannel` negotiated a suite we have no `BCrypt` mapping for.
    UnsupportedSuite,
    /// The server negotiated TLS < 1.3: no traffic secrets; use the `EncryptMessage` path.
    NotTls13,
    /// The peer sent a fatal alert (description).
    PeerAlert(u8),
    /// `InitializeSecurityContextW` failed (`SECURITY_STATUS`).
    Sspi(i32),
}

impl Error {
    /// Alert description to send before closing, if any.
    pub(crate) const fn alert(self) -> Option<u8> {
        Some(match self {
            Self::BadRecordMac => alert::BAD_RECORD_MAC,
            Self::RecordOverflow => alert::RECORD_OVERFLOW,
            Self::Decode => alert::DECODE_ERROR,
            Self::UnexpectedMessage => alert::UNEXPECTED_MESSAGE,
            Self::IllegalParameter => alert::ILLEGAL_PARAMETER,
            Self::NotTls13 => alert::PROTOCOL_VERSION,
            Self::UnsupportedSuite => alert::HANDSHAKE_FAILURE,
            Self::Crypto(_) | Self::SequenceExhausted => alert::INTERNAL_ERROR,
            // The peer already closed / SChannel puts its own alert in the output.
            Self::PeerAlert(_) | Self::Sspi(_) => return None,
        })
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Crypto(s) => write!(f, "BCrypt failed: {s:#x}"),
            Self::Sspi(s) => write!(f, "InitializeSecurityContextW failed: {s:#x}"),
            Self::PeerAlert(d) => write!(f, "peer sent alert {d}"),
            other => write!(f, "TLS record error: {other:?}"),
        }
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------------------
// Pure framing (no FFI): proved under kani, fuzzable.

/// A parsed record header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    /// Outer content type.
    pub(crate) ty: u8,
    /// Body length (`TLSCiphertext.length` / `TLSPlaintext.length`).
    pub(crate) len: usize,
}

/// Parse the header at the front of `buf`; `Ok(None)` = fewer than 5 bytes.
///
/// # Errors
/// Unknown content type, a non-3 major version, or a length over [`MAX_CIPHERTEXT`].
pub(crate) fn parse_header(buf: &[u8]) -> Result<Option<Header>, Error> {
    let [ty, major, _minor, hi, lo, ..] = *buf else {
        return Ok(None);
    };
    if !(content::CCS..=content::APP_DATA).contains(&ty) {
        return Err(Error::UnexpectedMessage);
    }
    // `legacy_record_version` is otherwise ignored (RFC 8446 §5.1); a non-TLS byte
    // stream fails here instead of as a bad MAC.
    if major != 3 {
        return Err(Error::Decode);
    }
    let len = usize::from(u16::from_be_bytes([hi, lo]));
    if len > MAX_CIPHERTEXT {
        return Err(Error::RecordOverflow);
    }
    Ok(Some(Header { ty, len }))
}

/// Length of the complete record at the front of `buf`, `Ok(None)` if it is not all here.
///
/// # Errors
/// As [`parse_header`].
pub(crate) fn record_len(buf: &[u8]) -> Result<Option<usize>, Error> {
    Ok(parse_header(buf)?
        .map(|h| HEADER_LEN + h.len)
        .filter(|&n| n <= buf.len()))
}

/// `Ok(Ok(len))` = a whole record of `len` bytes at the front of `buf`; `Ok(Err(need))` =
/// at least `need` (≥ 1) more bytes first.
fn whole(buf: &[u8]) -> Result<Result<usize, usize>, Error> {
    Ok(match parse_header(buf)? {
        None => Err(HEADER_LEN - buf.len()),
        Some(h) if buf.len() < HEADER_LEN + h.len => Err(HEADER_LEN + h.len - buf.len()),
        Some(h) => Ok(HEADER_LEN + h.len),
    })
}

/// Per-record nonce: the 64-bit sequence number, big-endian, left-padded to the IV length
/// and combined by xor with the static IV (RFC 8446 §5.3).
pub(crate) fn nonce(iv: &[u8; NONCE_LEN], seq: u64) -> [u8; NONCE_LEN] {
    let mut n = *iv;
    for (b, s) in n[NONCE_LEN - 8..].iter_mut().zip(seq.to_be_bytes()) {
        *b ^= s;
    }
    n
}

/// The trailing tag of a ciphertext body.
fn tag_of(tag: &[u8]) -> [u8; TAG_LEN] {
    let mut t = [0u8; TAG_LEN];
    t.copy_from_slice(tag);
    t
}

/// Header of a protected record whose ciphertext (inner plaintext + tag) is `len` bytes.
fn protected_header(len: usize) -> [u8; HEADER_LEN] {
    debug_assert!(len <= MAX_CIPHERTEXT, "caller bounds the fragment");
    let [hi, lo] = (len as u16).to_be_bytes();
    [content::APP_DATA, 3, 3, hi, lo]
}

/// Split `TLSInnerPlaintext` into (content type, content length): strip the zero padding,
/// the last non-zero byte is the type (RFC 8446 §5.4).
///
/// # Errors
/// All-zero plaintext or an unknown type → `unexpected_message`; content over 2^14 →
/// `record_overflow`.
pub(crate) fn unpad(inner: &[u8]) -> Result<(u8, usize), Error> {
    let Some(at) = inner.iter().rposition(|&b| b != 0) else {
        return Err(Error::UnexpectedMessage);
    };
    if at > MAX_FRAGMENT {
        return Err(Error::RecordOverflow);
    }
    match inner[at] {
        content::ALERT | content::HANDSHAKE | content::APP_DATA => Ok((inner[at], at)),
        _ => Err(Error::UnexpectedMessage),
    }
}

/// `HkdfLabel` (RFC 8446 §7.1) for `length`, `"tls13 " + label`, `context` into `out`;
/// returns its length. `None` if a field overflows its length prefix or `out`.
fn hkdf_label(length: u16, label: &[u8], context: &[u8], out: &mut [u8]) -> Option<usize> {
    const PREFIX: &[u8] = b"tls13 ";
    let label_len = u8::try_from(PREFIX.len() + label.len()).ok()?;
    let context_len = u8::try_from(context.len()).ok()?;
    let total = 2 + 1 + usize::from(label_len) + 1 + context.len();
    let out = out.get_mut(..total)?;
    let (len, rest) = out.split_at_mut(2);
    len.copy_from_slice(&length.to_be_bytes());
    let (ll, rest) = rest.split_at_mut(1);
    ll[0] = label_len;
    let (p, rest) = rest.split_at_mut(PREFIX.len());
    p.copy_from_slice(PREFIX);
    let (l, rest) = rest.split_at_mut(label.len());
    l.copy_from_slice(label);
    rest[0] = context_len;
    rest[1..].copy_from_slice(context);
    Some(total)
}

// ---------------------------------------------------------------------------------------
// BCrypt primitives.

/// `NTSTATUS` → `Result`.
fn nt(status: i32) -> Result<(), Error> {
    if status >= 0 {
        Ok(())
    } else {
        Err(Error::Crypto(status))
    }
}

/// A negotiated TLS 1.3 cipher suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Suite {
    /// `TLS_AES_128_GCM_SHA256`.
    Aes128GcmSha256,
    /// `TLS_AES_256_GCM_SHA384`.
    Aes256GcmSha384,
    /// `TLS_CHACHA20_POLY1305_SHA256`.
    Chacha20Poly1305Sha256,
}

impl Suite {
    /// AEAD key length.
    pub(crate) const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 => 16,
            Self::Aes256GcmSha384 | Self::Chacha20Poly1305Sha256 => 32,
        }
    }

    /// Hash (and traffic secret) length.
    pub(crate) const fn hash_len(self) -> usize {
        match self {
            Self::Aes256GcmSha384 => 48,
            Self::Aes128GcmSha256 | Self::Chacha20Poly1305Sha256 => 32,
        }
    }

    fn hmac(self) -> BCRYPT_ALG_HANDLE {
        match self {
            Self::Aes256GcmSha384 => BCRYPT_HMAC_SHA384_ALG_HANDLE,
            Self::Aes128GcmSha256 | Self::Chacha20Poly1305Sha256 => BCRYPT_HMAC_SHA256_ALG_HANDLE,
        }
    }

    fn aead(self) -> BCRYPT_ALG_HANDLE {
        match self {
            Self::Chacha20Poly1305Sha256 => BCRYPT_CHACHA20_POLY1305_ALG_HANDLE,
            Self::Aes128GcmSha256 | Self::Aes256GcmSha384 => BCRYPT_AES_GCM_ALG_HANDLE,
        }
    }

    /// Map `SEC_TRAFFIC_SECRETS`' `BCrypt` algorithm names (NUL-terminated UTF-16).
    pub(crate) fn from_schannel(
        symmetric: &[u16],
        chaining: &[u16],
        hash: &[u16],
        key_size: u16,
    ) -> Option<Self> {
        let suite = if wide_eq(symmetric, "AES") && wide_eq(chaining, "ChainingModeGCM") {
            match (wide_eq(hash, "SHA256"), wide_eq(hash, "SHA384")) {
                (true, _) => Self::Aes128GcmSha256,
                (_, true) => Self::Aes256GcmSha384,
                _ => return None,
            }
        } else if wide_eq(symmetric, "CHACHA20_POLY1305") && wide_eq(hash, "SHA256") {
            Self::Chacha20Poly1305Sha256
        } else {
            return None;
        };
        (usize::from(key_size) == suite.key_len()).then_some(suite)
    }
}

/// `w` (NUL-terminated or full-length UTF-16) == ASCII `s`.
fn wide_eq(w: &[u16], s: &str) -> bool {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    w[..end].iter().copied().eq(s.bytes().map(u16::from))
}

/// HMAC(`key`, `data`) into `out` (hash length) via the pseudo-handle, one shot.
fn hmac(suite: Suite, key: &[u8], data: &[u8], out: &mut [u8]) -> Result<(), Error> {
    debug_assert_eq!(out.len(), suite.hash_len(), "HMAC output is one hash");
    // SAFETY: pseudo-handle; every pointer/length pair describes a live slice.
    nt(unsafe {
        BCryptHash(
            suite.hmac(),
            key.as_ptr(),
            key.len() as u32,
            data.as_ptr(),
            data.len() as u32,
            out.as_mut_ptr(),
            out.len() as u32,
        )
    })
}

/// HKDF-Expand-Label(`secret`, `label`, `context`, `out.len()`) (RFC 8446 §7.1), with
/// HKDF-Expand (RFC 5869 §2.3) over `BCrypt` HMAC.
///
/// # Errors
/// `BCrypt` failure; [`Error::Decode`] for out-of-range label/context/length.
pub(crate) fn hkdf_expand_label(
    suite: Suite,
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    out: &mut [u8],
) -> Result<(), Error> {
    let hash = suite.hash_len();
    let length = u16::try_from(out.len()).map_err(|_| Error::Decode)?;
    if out.len() > 255 * hash {
        return Err(Error::Decode);
    }
    // T(i) = HMAC(PRK, T(i-1) || info || i); buf = [T(i-1)][info][i].
    let mut buf = [0u8; MAX_HASH + 2 + 1 + 255 + 1 + 255 + 1];
    let info = hkdf_label(length, label, context, &mut buf[hash..]).ok_or(Error::Decode)?;
    let mut t = [0u8; MAX_HASH];
    let mut prev = 0;
    for (i, chunk) in out.chunks_mut(hash).enumerate() {
        buf[hash - prev..hash].copy_from_slice(&t[..prev]);
        buf[hash + info] = i as u8 + 1;
        hmac(
            suite,
            secret,
            &buf[hash - prev..=hash + info],
            &mut t[..hash],
        )?;
        chunk.copy_from_slice(&t[..chunk.len()]);
        prev = hash;
    }
    wipe(&mut t);
    wipe(&mut buf);
    Ok(())
}

/// Zero key material; volatile so it is not elided.
fn wipe<const N: usize>(b: &mut [u8; N]) {
    // SAFETY: `b` is a valid, exclusive reference.
    unsafe { core::ptr::write_volatile(b, [0; N]) };
}

/// A `BCrypt` symmetric key (object memory owned by `BCrypt`: pseudo-handles allow a null
/// key-object buffer). One per traffic secret; reused for every record.
struct Key(BCRYPT_KEY_HANDLE);

// SAFETY: a BCrypt key handle is not tied to its creating thread; `&mut` use only.
unsafe impl Send for Key {}

impl Key {
    fn new(suite: Suite, bytes: &[u8]) -> Result<Self, Error> {
        let mut h: BCRYPT_KEY_HANDLE = null_mut();
        // SAFETY: pseudo-handle; null/0 key object = BCrypt allocates; `bytes` is live.
        nt(unsafe {
            BCryptGenerateSymmetricKey(
                suite.aead(),
                &raw mut h,
                null_mut(),
                0,
                bytes.as_ptr(),
                bytes.len() as u32,
                0,
            )
        })?;
        Ok(Self(h))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: created by `BCryptGenerateSymmetricKey`, destroyed once.
        unsafe { BCryptDestroyKey(self.0) };
    }
}

/// Auth info for one AEAD call (nonce, header as AAD, tag).
fn auth_info(
    nonce: &mut [u8; NONCE_LEN],
    aad: &mut [u8; HEADER_LEN],
    tag: *mut u8,
) -> BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
        cbSize: size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
        dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
        pbNonce: nonce.as_mut_ptr(),
        cbNonce: NONCE_LEN as u32,
        pbAuthData: aad.as_mut_ptr(),
        cbAuthData: HEADER_LEN as u32,
        pbTag: tag,
        cbTag: TAG_LEN as u32,
        pbMacContext: null_mut(),
        cbMacContext: 0,
        cbAAD: 0,
        cbData: 0,
        dwFlags: 0,
    }
}

/// One direction's record protection: key, static IV, sequence number, and the traffic
/// secret (kept for `KeyUpdate`).
pub(crate) struct Protect {
    suite: Suite,
    key: Key,
    iv: [u8; NONCE_LEN],
    seq: u64,
    secret: [u8; MAX_HASH],
}

impl core::fmt::Debug for Protect {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Protect")
            .field("suite", &self.suite)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl Drop for Protect {
    fn drop(&mut self) {
        wipe(&mut self.secret);
        wipe(&mut self.iv);
    }
}

impl Protect {
    /// Keys for traffic secret `secret` (`[sender]_write_key` / `_iv`, RFC 8446 §7.3).
    ///
    /// # Errors
    /// Wrong secret length or `BCrypt` failure.
    pub(crate) fn new(suite: Suite, secret: &[u8]) -> Result<Self, Error> {
        if secret.len() != suite.hash_len() {
            return Err(Error::UnsupportedSuite);
        }
        let mut key = [0u8; 32];
        let key = &mut key[..suite.key_len()];
        let mut iv = [0u8; NONCE_LEN];
        hkdf_expand_label(suite, secret, b"key", &[], key)?;
        hkdf_expand_label(suite, secret, b"iv", &[], &mut iv)?;
        let handle = Key::new(suite, key);
        key.fill(0);
        let mut s = [0u8; MAX_HASH];
        s[..secret.len()].copy_from_slice(secret);
        Ok(Self {
            suite,
            key: handle?,
            iv,
            seq: 0,
            secret: s,
        })
    }

    /// Next generation: `application_traffic_secret_N+1` (RFC 8446 §7.2), seq back to 0.
    ///
    /// # Errors
    /// `BCrypt` failure (the old key stays in place).
    pub(crate) fn update(&mut self) -> Result<(), Error> {
        let n = self.suite.hash_len();
        let mut next = [0u8; MAX_HASH];
        hkdf_expand_label(
            self.suite,
            &self.secret[..n],
            b"traffic upd",
            &[],
            &mut next[..n],
        )?;
        let fresh = Self::new(self.suite, &next[..n]);
        wipe(&mut next);
        *self = fresh?;
        Ok(())
    }

    /// Records protected so far under this key.
    pub(crate) const fn seq(&self) -> u64 {
        self.seq
    }

    /// Negotiated suite.
    pub(crate) const fn suite(&self) -> Suite {
        self.suite
    }

    /// Claim the next sequence number (never wraps: `u64::MAX` is refused).
    fn next_seq(&mut self) -> Result<u64, Error> {
        let seq = self.seq;
        self.seq = seq.checked_add(1).ok_or(Error::SequenceExhausted)?;
        Ok(seq)
    }

    /// Seal in place: `rec[5..5 + len]` holds the plaintext; writes the header, the inner
    /// content type and the tag. `rec` needs `HEADER_LEN + len + SEAL_TRAILER` bytes.
    /// Returns the record length.
    ///
    /// # Errors
    /// `len` > 2^14, short `rec`, seq exhausted, `BCrypt` failure.
    pub(crate) fn seal_in_place(
        &mut self,
        rec: &mut [u8],
        len: usize,
        ty: u8,
    ) -> Result<usize, Error> {
        if len > MAX_FRAGMENT {
            return Err(Error::RecordOverflow);
        }
        let total = HEADER_LEN + len + SEAL_TRAILER;
        let rec = rec.get_mut(..total).ok_or(Error::RecordOverflow)?;
        let mut aad = protected_header(len + SEAL_TRAILER);
        rec[..HEADER_LEN].copy_from_slice(&aad);
        rec[HEADER_LEN + len] = ty;
        let seq = self.next_seq()?;
        let mut nonce = nonce(&self.iv, seq);
        let body = &mut rec[HEADER_LEN..];
        let (inner, tag) = body.split_at_mut(len + 1);
        let info = auth_info(&mut nonce, &mut aad, tag.as_mut_ptr());
        let mut done = 0u32;
        let p = inner.as_mut_ptr();
        // SAFETY: in-place AEAD over `inner` (input = output, same length); `info` points
        // at live nonce/AAD/tag buffers; the key handle is live.
        nt(unsafe {
            BCryptEncrypt(
                self.key.0,
                p,
                inner.len() as u32,
                (&raw const info).cast(),
                null_mut(),
                0,
                p,
                inner.len() as u32,
                &raw mut done,
                0,
            )
        })?;
        Ok(total)
    }

    /// Decrypt `clen` ciphertext bytes at `input` into `out` (may be the same memory: in
    /// place). Returns (inner content type, content length) with the content at `out`.
    ///
    /// Callers guarantee `input[..clen]` readable and `out[..clen]` writable.
    fn open_raw(
        &mut self,
        mut aad: [u8; HEADER_LEN],
        input: *const u8,
        clen: usize,
        out: *mut u8,
        mut tag: [u8; TAG_LEN],
    ) -> Result<(u8, usize), Error> {
        let seq = self.next_seq()?;
        let mut nonce = nonce(&self.iv, seq);
        let info = auth_info(&mut nonce, &mut aad, tag.as_mut_ptr());
        let mut done = 0u32;
        // SAFETY: `body[..clen]` readable, `out[..clen]` writable (caller), possibly the
        // same memory (in place); `info` points at live nonce/AAD/tag.
        let status = unsafe {
            BCryptDecrypt(
                self.key.0,
                input,
                clen as u32,
                (&raw const info).cast(),
                null_mut(),
                0,
                out,
                clen as u32,
                &raw mut done,
                0,
            )
        };
        if status == STATUS_AUTH_TAG_MISMATCH {
            return Err(Error::BadRecordMac);
        }
        nt(status)?;
        // SAFETY: BCrypt wrote `clen` plaintext bytes at `out`.
        let inner = unsafe { core::slice::from_raw_parts(out, clen) };
        unpad(inner)
    }

    /// Open one whole protected record `rec` in place. Returns (inner content type,
    /// content range within `rec`).
    ///
    /// # Errors
    /// Framing ([`parse_header`], outer type ≠ 23, length mismatch), MAC, padding.
    pub(crate) fn open_in_place(&mut self, rec: &mut [u8]) -> Result<(u8, Range<usize>), Error> {
        let aad = Self::check(rec)?;
        let clen = rec.len() - HEADER_LEN - TAG_LEN;
        let (ct, tag) = rec[HEADER_LEN..].split_at_mut(clen);
        let p = ct.as_mut_ptr();
        let (ty, n) = self.open_raw(aad, p, clen, p, tag_of(tag))?;
        Ok((ty, HEADER_LEN..HEADER_LEN + n))
    }

    /// Open one whole protected record `rec` straight into `out` (one copy fewer than
    /// open-then-copy): `out` needs `rec.len() - HEADER_LEN - TAG_LEN` bytes (content +
    /// type byte + padding). Returns (inner content type, content length at `out[..n]`).
    ///
    /// # Errors
    /// As [`Protect::open_in_place`]; short `out` → [`Error::RecordOverflow`].
    pub(crate) fn open_into(&mut self, rec: &[u8], out: &mut [u8]) -> Result<(u8, usize), Error> {
        let aad = Self::check(rec)?;
        let clen = rec.len() - HEADER_LEN - TAG_LEN;
        if out.len() < clen {
            return Err(Error::RecordOverflow);
        }
        let (ct, tag) = rec[HEADER_LEN..].split_at(clen);
        self.open_raw(aad, ct.as_ptr(), clen, out.as_mut_ptr(), tag_of(tag))
    }

    /// Validate `rec` as one protected record; returns its header (the AAD).
    fn check(rec: &[u8]) -> Result<[u8; HEADER_LEN], Error> {
        let h = parse_header(rec)?.ok_or(Error::Decode)?;
        if h.ty != content::APP_DATA {
            return Err(Error::UnexpectedMessage);
        }
        // At least the inner content type and the tag.
        if rec.len() != HEADER_LEN + h.len || h.len <= TAG_LEN {
            return Err(Error::Decode);
        }
        let mut aad = [0u8; HEADER_LEN];
        aad.copy_from_slice(&rec[..HEADER_LEN]);
        Ok(aad)
    }
}

// ---------------------------------------------------------------------------------------
// Established session.

/// What [`Session13::open`] found at the front of the receive buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Read {
    /// No whole record yet; at least `need` more bytes (the header may be incomplete).
    Incomplete {
        /// Bytes still missing (≥ 1).
        need: usize,
    },
    /// Application data at `data` (within the buffer); drop `consumed` bytes after use.
    Data {
        /// Record length.
        consumed: usize,
        /// Plaintext range in the buffer passed to `open`.
        data: Range<usize>,
    },
    /// A control record (ticket, key update, ignorable alert) was handled.
    Control {
        /// Record length.
        consumed: usize,
    },
    /// The peer sent `close_notify`: no more data.
    Closed {
        /// Record length.
        consumed: usize,
    },
}

/// Feeds post-handshake handshake messages (tickets) back to the TLS stack.
pub(crate) trait TicketSink {
    /// One or more whole `NewSessionTicket` messages.
    ///
    /// # Errors
    /// Stack rejects them; the session is closed.
    fn tickets(&mut self, msgs: &[u8]) -> Result<(), Error>;
}

/// An established TLS 1.3 connection's record layer.
#[derive(Debug)]
pub(crate) struct Session13<T> {
    tx: Protect,
    rx: Protect,
    /// Reassembly of post-handshake messages spanning records.
    hs: Vec<u8>,
    /// We owe the peer a `KeyUpdate` before our next record.
    reply_update: bool,
    sink: T,
}

impl<T: TicketSink> Session13<T> {
    /// A session over application traffic keys; `sink` receives tickets.
    pub(crate) const fn new(tx: Protect, rx: Protect, sink: T) -> Self {
        Self {
            tx,
            rx,
            hs: Vec::new(),
            reply_update: false,
            sink,
        }
    }

    /// Send-side protection (for zero-copy [`Protect::seal_in_place`] into the caller's
    /// buffer; call [`Session13::pre_seal`] first).
    pub(crate) fn tx(&mut self) -> &mut Protect {
        &mut self.tx
    }

    /// Records owed before the next application record (a `KeyUpdate` reply or a
    /// limit-driven rekey) are appended to `out`.
    ///
    /// # Errors
    /// `BCrypt` failure / sequence exhaustion.
    pub(crate) fn pre_seal(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        if self.reply_update || self.tx.seq() >= REKEY_AFTER {
            // KeyUpdate(update_not_requested) under the old key, then rotate.
            self.reply_update = false;
            self.seal_record(&[msg::KEY_UPDATE, 0, 0, 1, 0], content::HANDSHAKE, out)?;
            self.tx.update()?;
        }
        Ok(())
    }

    /// Seal `data` as application records (≤ 2^14 each) appended to `out`.
    ///
    /// # Errors
    /// `BCrypt` failure / sequence exhaustion.
    pub(crate) fn seal(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        self.pre_seal(out)?;
        let records = data.len().div_ceil(MAX_FRAGMENT).max(1);
        out.reserve(data.len() + records * (HEADER_LEN + SEAL_TRAILER));
        for chunk in data.chunks(MAX_FRAGMENT) {
            self.seal_record(chunk, content::APP_DATA, out)?;
        }
        Ok(())
    }

    fn seal_record(&mut self, data: &[u8], ty: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        let at = out.len();
        out.resize(at + HEADER_LEN + data.len() + SEAL_TRAILER, 0);
        out[at + HEADER_LEN..at + HEADER_LEN + data.len()].copy_from_slice(data);
        self.tx.seal_in_place(&mut out[at..], data.len(), ty)?;
        Ok(())
    }

    /// `close_notify` appended to `out`.
    ///
    /// # Errors
    /// As [`Session13::seal`].
    pub(crate) fn close(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.seal_record(&[1, alert::CLOSE_NOTIFY], content::ALERT, out)
    }

    /// The fatal alert for `err` (if it has one) appended to `out`; best effort.
    pub(crate) fn fail(&mut self, err: Error, out: &mut Vec<u8>) {
        if let Some(desc) = err.alert() {
            let _ = self.seal_record(&[2, desc], content::ALERT, out);
        }
    }

    /// Open the record at the front of `buf` in place.
    ///
    /// # Errors
    /// Framing, MAC, unexpected content, peer alert. The caller sends
    /// [`Session13::fail`] and closes.
    pub(crate) fn open(&mut self, buf: &mut [u8]) -> Result<Read, Error> {
        let consumed = match whole(buf)? {
            Ok(n) => n,
            Err(need) => return Ok(Read::Incomplete { need }),
        };
        let (ty, data) = self.rx.open_in_place(&mut buf[..consumed])?;
        self.dispatch(ty, &buf[data.clone()], consumed, data)
    }

    /// Open the record at the front of `buf` straight into `out` (no copy out of the
    /// receive buffer); `Data.data` then indexes `out`. `Ok(None)`: `out` is shorter than
    /// this record's plaintext; use [`Session13::open`].
    ///
    /// # Errors
    /// As [`Session13::open`].
    pub(crate) fn open_into(&mut self, buf: &[u8], out: &mut [u8]) -> Result<Option<Read>, Error> {
        let consumed = match whole(buf)? {
            Ok(n) => n,
            Err(need) => return Ok(Some(Read::Incomplete { need })),
        };
        if out.len() + HEADER_LEN + TAG_LEN < consumed {
            return Ok(None);
        }
        let (ty, n) = self.rx.open_into(&buf[..consumed], out)?;
        self.dispatch(ty, &out[..n], consumed, 0..n).map(Some)
    }

    /// The ticket sink (for `Session13<Context>`: the `SChannel` context, to query).
    pub(crate) const fn sink(&self) -> &T {
        &self.sink
    }

    /// Seal one application record in place, like [`Protect::seal_in_place`], but if a
    /// `KeyUpdate` is owed (peer request, [`Session13::rekey`], or the AES-GCM record
    /// limit) it goes first, in the same buffer: `rec` then needs [`KEY_UPDATE_LEN`] more
    /// bytes, and the result is `[KeyUpdate record][data record]`. Returns the length.
    ///
    /// # Errors
    /// As [`Protect::seal_in_place`].
    pub(crate) fn seal_one(&mut self, rec: &mut [u8], len: usize) -> Result<usize, Error> {
        if !self.reply_update && self.tx.seq() < REKEY_AFTER {
            return self.tx.seal_in_place(rec, len, content::APP_DATA);
        }
        if len > MAX_FRAGMENT || rec.len() < KEY_UPDATE_LEN + HEADER_LEN + len + SEAL_TRAILER {
            return Err(Error::RecordOverflow);
        }
        rec.copy_within(HEADER_LEN..HEADER_LEN + len, KEY_UPDATE_LEN + HEADER_LEN);
        rec[HEADER_LEN..HEADER_LEN + 5].copy_from_slice(&[msg::KEY_UPDATE, 0, 0, 1, 0]);
        self.tx
            .seal_in_place(&mut rec[..KEY_UPDATE_LEN], 5, content::HANDSHAKE)?;
        self.tx.update()?;
        self.reply_update = false;
        let n = self
            .tx
            .seal_in_place(&mut rec[KEY_UPDATE_LEN..], len, content::APP_DATA)?;
        Ok(KEY_UPDATE_LEN + n)
    }

    /// Ask for a fresh sending key: a `KeyUpdate` precedes our next record.
    pub(crate) fn rekey(&mut self) {
        self.reply_update = true;
    }

    fn dispatch(
        &mut self,
        ty: u8,
        content: &[u8],
        consumed: usize,
        data: Range<usize>,
    ) -> Result<Read, Error> {
        if ty != content::HANDSHAKE && !self.hs.is_empty() {
            // A handshake message may not be interleaved with other types (RFC 8446 §5.1).
            return Err(Error::UnexpectedMessage);
        }
        match ty {
            content::APP_DATA => Ok(Read::Data { consumed, data }),
            content::ALERT => match *content {
                [_, alert::CLOSE_NOTIFY] => Ok(Read::Closed { consumed }),
                [_, alert::USER_CANCELED] => Ok(Read::Control { consumed }),
                [_, desc] => Err(Error::PeerAlert(desc)),
                _ => Err(Error::Decode),
            },
            _ => {
                if content.is_empty() {
                    return Err(Error::UnexpectedMessage);
                }
                self.handshake(content)?;
                Ok(Read::Control { consumed })
            }
        }
    }

    /// Post-handshake messages: tickets go to the sink, `KeyUpdate` is applied (a key
    /// change must end its record, RFC 8446 §5.1).
    fn handshake(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.hs.extend_from_slice(bytes);
        let mut at = 0;
        let mut tickets = Range { start: 0, end: 0 };
        let mut rekeyed = false;
        while let Some(&[ty, a, b, c]) = self.hs.get(at..at + 4).and_then(|s| s.first_chunk()) {
            let len = usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c);
            if len > MAX_FRAGMENT * 4 {
                return Err(Error::Decode);
            }
            let Some(body) = self.hs.get(at + 4..at + 4 + len) else {
                break;
            };
            if rekeyed {
                return Err(Error::UnexpectedMessage);
            }
            match ty {
                msg::NEW_SESSION_TICKET => {
                    if tickets.end != at {
                        tickets.start = at;
                    }
                    tickets.end = at + 4 + len;
                }
                msg::KEY_UPDATE => {
                    match *body {
                        [0] => {}
                        [1] => self.reply_update = true,
                        [_] => return Err(Error::IllegalParameter),
                        _ => return Err(Error::Decode),
                    }
                    self.rx.update()?;
                    rekeyed = true;
                }
                // Post-handshake auth was not offered; nothing else is legal here.
                _ => return Err(Error::UnexpectedMessage),
            }
            at += 4 + len;
        }
        if !tickets.is_empty() {
            self.sink.tickets(&self.hs[tickets])?;
        }
        if rekeyed && at != self.hs.len() {
            return Err(Error::UnexpectedMessage);
        }
        self.hs.drain(..at);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// SChannel message-mode handshake.

/// Room for one `SEC_TRAFFIC_SECRETS` + a 64-byte secret, `u32`-aligned.
const SECRET_WORDS: usize = (size_of::<SEC_TRAFFIC_SECRETS>() + 64).div_ceil(4);
/// Secrets `SChannel` may report per call (`MsQuic` uses 4).
const SECRET_SLOTS: usize = 4;

fn sec_buf(ty: u32, p: *mut u8, len: usize) -> SecBuffer {
    SecBuffer {
        cbBuffer: len as u32,
        BufferType: ty,
        pvBuffer: p.cast(),
    }
}

/// `SChannel` security context (message mode); deleted on drop.
pub(crate) struct Context {
    cred: SecHandle,
    ctx: SecHandle,
    flags: u32,
    live: bool,
    target: Vec<u16>,
    /// `SEC_APPLICATION_PROTOCOLS` for the first call (`u32`-aligned), byte length.
    alpn: Vec<u32>,
    alpn_len: usize,
    /// ALPN result read at `SEC_E_OK`: a later (ticket) `InitializeSecurityContextW` call
    /// resets what `SECPKG_ATTR_APPLICATION_PROTOCOL` reports (observed, Windows 11).
    negotiated: Option<Vec<u8>>,
    token: Vec<u8>,
    alert: [u8; 16],
    secrets: [[u32; SECRET_WORDS]; SECRET_SLOTS],
}

// SAFETY: SSPI contexts are not thread-affine; used through `&mut` only.
unsafe impl Send for Context {}

impl core::fmt::Debug for Context {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Context")
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

/// A traffic secret reported by one `InitializeSecurityContextW` call.
#[derive(Debug)]
struct Secret {
    server: bool,
    suite: Suite,
    bytes: [u8; MAX_HASH],
    len: usize,
    /// Offset in this call's output token where its protection starts.
    start: usize,
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.bytes);
    }
}

/// Result of one `InitializeSecurityContextW` call.
#[derive(Debug)]
struct Isc {
    status: i32,
    /// Input bytes consumed.
    consumed: usize,
    /// Output token length (in `Context::token`).
    out: usize,
    /// Alert `SChannel` wants sent (level, description).
    alert: Option<[u8; 2]>,
    secrets: Vec<Secret>,
}

impl Context {
    /// A context to be created by the first [`Context::isc`] call. `cred` must outlive it.
    fn new(cred: SecHandle, target: &str, flags: u32, alpn: &[u8]) -> Self {
        let mut words = vec![0u32; alpn.len().div_ceil(4)];
        for (w, c) in words.iter_mut().zip(alpn.chunks(4)) {
            let mut b = [0u8; 4];
            b[..c.len()].copy_from_slice(c);
            *w = u32::from_ne_bytes(b);
        }
        Self {
            cred,
            ctx: SecHandle {
                dwLower: 0,
                dwUpper: 0,
            },
            flags,
            live: false,
            target: target.encode_utf16().chain([0]).collect(),
            alpn: words,
            alpn_len: alpn.len(),
            negotiated: None,
            token: Vec::new(),
            alert: [0; 16],
            secrets: [[0; SECRET_WORDS]; SECRET_SLOTS],
        }
    }

    /// One message-mode `InitializeSecurityContextW` over handshake bytes `input`.
    fn isc(&mut self, input: &mut [u8]) -> Result<Isc, Error> {
        if self.token.is_empty() {
            self.token.resize(16 * 1024, 0);
        }
        loop {
            let first = !self.live;
            let mut sec_flags = SEC_FLAGS {
                Flags: ISC_REQ_MESSAGES,
            };
            let mut inputs = [
                // The client's first call carries the ALPN list instead (as MsQuic).
                if first && self.alpn_len > 0 {
                    sec_buf(
                        SECBUFFER_APPLICATION_PROTOCOLS,
                        self.alpn.as_mut_ptr().cast(),
                        self.alpn_len,
                    )
                } else {
                    sec_buf(SECBUFFER_TOKEN, input.as_mut_ptr(), input.len())
                },
                sec_buf(SECBUFFER_EMPTY, null_mut(), 0),
                sec_buf(SECBUFFER_EMPTY, null_mut(), 0),
                sec_buf(
                    SECBUFFER_FLAGS,
                    (&raw mut sec_flags).cast(),
                    size_of::<SEC_FLAGS>(),
                ),
            ];
            let (tp, tl) = (self.token.as_mut_ptr(), self.token.len());
            let mut outputs = [
                sec_buf(SECBUFFER_TOKEN, tp, tl),
                sec_buf(SECBUFFER_ALERT, self.alert.as_mut_ptr(), self.alert.len()),
                sec_buf(0, null_mut(), 0),
                sec_buf(0, null_mut(), 0),
                sec_buf(0, null_mut(), 0),
                sec_buf(0, null_mut(), 0),
            ];
            for (o, s) in outputs[2..].iter_mut().zip(&mut self.secrets) {
                s.fill(0);
                *o = sec_buf(
                    SECBUFFER_TRAFFIC_SECRETS,
                    s.as_mut_ptr().cast(),
                    size_of_val(s),
                );
            }
            let in_desc = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: inputs.len() as u32,
                pBuffers: inputs.as_mut_ptr(),
            };
            let mut out_desc = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: outputs.len() as u32,
                pBuffers: outputs.as_mut_ptr(),
            };
            let mut attrs = 0;
            // SAFETY: credential handle live (caller contract), context created by the
            // first call and updated in place after; every SecBuffer describes live
            // memory owned by `self`, `input` or this frame.
            let status = unsafe {
                InitializeSecurityContextW(
                    &raw const self.cred,
                    if first { null() } else { &raw const self.ctx },
                    if first { self.target.as_ptr() } else { null() },
                    self.flags,
                    0,
                    0,
                    &raw const in_desc,
                    0,
                    &raw mut self.ctx,
                    &raw mut out_desc,
                    &raw mut attrs,
                    null_mut(),
                )
            };
            if first && (status >= 0 || status == SEC_E_INCOMPLETE_MESSAGE) {
                self.live = true;
            }
            if status == SEC_E_BUFFER_TOO_SMALL && self.token.len() < (1 << 20) {
                self.token.resize(self.token.len() * 2, 0);
                continue;
            }
            return self.collect(status, input.len(), &inputs, &outputs);
        }
    }

    /// Read one call's results out of its buffer descriptors.
    fn collect(
        &self,
        status: i32,
        input_len: usize,
        inputs: &[SecBuffer],
        outputs: &[SecBuffer],
    ) -> Result<Isc, Error> {
        let extra = inputs
            .iter()
            .find(|b| b.BufferType == SECBUFFER_EXTRA)
            .map_or(0, |b| b.cbBuffer as usize);
        let alert = (outputs[1].cbBuffer >= 2).then(|| [self.alert[0], self.alert[1]]);
        let token = outputs[0];
        let out = if token.BufferType == SECBUFFER_TOKEN
            && token.pvBuffer.cast::<u8>().cast_const() == self.token.as_ptr()
        {
            (token.cbBuffer as usize).min(self.token.len())
        } else {
            0
        };
        let mut secrets = Vec::new();
        for o in &outputs[2..] {
            if o.BufferType == SECBUFFER_TRAFFIC_SECRETS {
                secrets.extend(parse_secret(o)?);
            }
        }
        Ok(Isc {
            status,
            consumed: if status == SEC_E_INCOMPLETE_MESSAGE {
                0
            } else {
                input_len.saturating_sub(extra)
            },
            out,
            alert,
            secrets,
        })
    }

    /// The raw context (for `QueryContextAttributesW`: peer certificate, ALPN, session
    /// info). Valid while `self` lives.
    pub(crate) const fn handle(&self) -> &SecHandle {
        &self.ctx
    }

    /// Negotiated ALPN protocol id, as of handshake completion.
    pub(crate) fn alpn(&self) -> Option<&[u8]> {
        self.negotiated.as_deref()
    }

    fn query_alpn(&self) -> Option<Vec<u8>> {
        // SAFETY: plain-data out-struct; all-zero is valid.
        let mut a: SecPkgContext_ApplicationProtocol = unsafe { core::mem::zeroed() };
        // SAFETY: live context; `a` is the out-struct of this attribute.
        let s = unsafe {
            QueryContextAttributesW(
                &raw const self.ctx,
                SECPKG_ATTR_APPLICATION_PROTOCOL,
                (&raw mut a).cast(),
            )
        };
        (s == SEC_E_OK && a.ProtoNegoStatus == SecApplicationProtocolNegotiationStatus_Success)
            .then(|| a.ProtocolId[..usize::from(a.ProtocolIdSize)].to_vec())
    }

    /// Negotiated protocol (`SP_PROT_*`).
    fn protocol(&self) -> Result<u32, Error> {
        let mut info = SecPkgContext_ConnectionInfo {
            dwProtocol: 0,
            aiCipher: 0,
            dwCipherStrength: 0,
            aiHash: 0,
            dwHashStrength: 0,
            aiExch: 0,
            dwExchStrength: 0,
        };
        // SAFETY: live context; `info` is the out-struct of this attribute.
        let s = unsafe {
            QueryContextAttributesW(
                &raw const self.ctx,
                SECPKG_ATTR_CONNECTION_INFO,
                (&raw mut info).cast(),
            )
        };
        if s == SEC_E_OK {
            Ok(info.dwProtocol)
        } else {
            Err(Error::Sspi(s))
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.live {
            // SAFETY: created by `InitializeSecurityContextW`, deleted once.
            unsafe { DeleteSecurityContext(&raw const self.ctx) };
        }
    }
}

impl TicketSink for Context {
    fn tickets(&mut self, msgs: &[u8]) -> Result<(), Error> {
        let mut copy = msgs.to_vec();
        let r = self.isc(&mut copy)?;
        if r.status == SEC_E_OK || r.status == SEC_I_CONTINUE_NEEDED_MESSAGE_OK {
            Ok(())
        } else {
            Err(Error::Sspi(r.status))
        }
    }
}

/// Copy out one filled `SECBUFFER_TRAFFIC_SECRETS` (`None` = slot unused).
fn parse_secret(b: &SecBuffer) -> Result<Option<Secret>, Error> {
    if b.pvBuffer.is_null() || (b.cbBuffer as usize) < size_of::<SEC_TRAFFIC_SECRETS>() {
        return Ok(None);
    }
    // SAFETY: the slot is a `u32`-aligned buffer we own of at least the header size;
    // SChannel filled it (or it is still zeroed = `SecTrafficSecret_None`).
    let s = unsafe { &*b.pvBuffer.cast::<SEC_TRAFFIC_SECRETS>() };
    let server = match s.TrafficSecretType {
        t if t == SecTrafficSecret_None => return Ok(None),
        t if t == SecTrafficSecret_Server => true,
        t if t == SecTrafficSecret_Client => false,
        _ => return Err(Error::UnsupportedSuite),
    };
    let suite = Suite::from_schannel(&s.SymmetricAlgId, &s.ChainingMode, &s.HashAlgId, s.KeySize)
        .ok_or(Error::UnsupportedSuite)?;
    let len = usize::from(s.TrafficSecretSize);
    let offset = core::mem::offset_of!(SEC_TRAFFIC_SECRETS, TrafficSecret);
    if len != suite.hash_len()
        || offset + len > b.cbBuffer as usize
        || usize::from(s.IvSize) != NONCE_LEN
    {
        return Err(Error::UnsupportedSuite);
    }
    let mut bytes = [0u8; MAX_HASH];
    // SAFETY: `offset + len` bytes of the slot are in bounds (checked above).
    let at = unsafe { b.pvBuffer.cast::<u8>().add(offset) };
    // SAFETY: as above; the slot outlives this copy.
    let src = unsafe { core::slice::from_raw_parts(at, len) };
    bytes[..len].copy_from_slice(src);
    Ok(Some(Secret {
        server,
        suite,
        bytes,
        len,
        start: usize::from(s.MsgSequenceStart),
    }))
}

/// Context flags: `MsQuic`'s client set plus replay detection; manual certificate
/// validation is the caller's credential choice (`SCH_CRED_*`) or `extra`.
const HANDSHAKE_FLAGS: u32 = ISC_REQ_SEQUENCE_DETECT
    | ISC_REQ_REPLAY_DETECT
    | ISC_REQ_CONFIDENTIALITY
    | ISC_REQ_EXTENDED_ERROR
    | ISC_REQ_STREAM;

/// Handshake progress.
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum Step {
    /// Need more bytes; `consumed` bytes of the input were used (drop them).
    More {
        /// Bytes used from the front of the input.
        consumed: usize,
    },
    /// Handshake complete; records after `consumed` belong to the session.
    Done {
        /// Bytes used from the front of the input.
        consumed: usize,
        /// The established session.
        session: Box<Session13<Context>>,
    },
}

/// TLS 1.3 client handshake: `SChannel` in message mode, records framed and protected here.
#[derive(Debug)]
pub(crate) struct Client13 {
    ctx: Context,
    /// Handshake messages not yet accepted by `SChannel`.
    msgs: Vec<u8>,
    /// Handshake-epoch keys (`None` = plaintext epoch).
    tx: Option<Protect>,
    rx: Option<Protect>,
    /// Application keys, as `SChannel` reports them.
    app_tx: Option<Protect>,
    app_rx: Option<Protect>,
    started: bool,
}

impl Client13 {
    /// A client for `target` (SNI / name check) over credential `cred` (must outlive the
    /// handshake and the session). `extra_flags` adds `ISC_REQ_*` (e.g.
    /// `ISC_REQ_MANUAL_CRED_VALIDATION`); `alpn` is a `SEC_APPLICATION_PROTOCOLS` blob
    /// (empty = no ALPN).
    pub(crate) fn new(cred: SecHandle, target: &str, extra_flags: u32, alpn: &[u8]) -> Self {
        Self {
            ctx: Context::new(cred, target, HANDSHAKE_FLAGS | extra_flags, alpn),
            msgs: Vec::new(),
            tx: None,
            rx: None,
            app_tx: None,
            app_rx: None,
            started: false,
        }
    }

    /// The `ClientHello` record, appended to `out`.
    ///
    /// # Errors
    /// `SChannel` failure.
    pub(crate) fn start(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        debug_assert!(!self.started, "start once");
        self.started = true;
        let r = self.ctx.isc(&mut [])?;
        if r.status != SEC_I_CONTINUE_NEEDED {
            return Err(Error::Sspi(r.status));
        }
        self.emit(&r, out)
    }

    /// Consume whole records from the front of `rx`, appending replies to `out`.
    ///
    /// # Errors
    /// Protocol, MAC, `SChannel` failures, a TLS 1.2 server ([`Error::NotTls13`]). Bytes
    /// already in `out` (an alert) should still be sent.
    pub(crate) fn read(&mut self, rx: &mut [u8], out: &mut Vec<u8>) -> Result<Step, Error> {
        let mut at = 0;
        while let Some(n) = record_len(&rx[at..])? {
            let rec = &mut rx[at..at + n];
            at += n;
            let ty = rec[0];
            match (ty, self.rx.is_some()) {
                (content::HANDSHAKE, false) => {
                    if n - HEADER_LEN > MAX_FRAGMENT || n == HEADER_LEN {
                        return Err(Error::RecordOverflow);
                    }
                    self.msgs.extend_from_slice(&rec[HEADER_LEN..]);
                }
                // Compatibility CCS (RFC 8446 §5): `0x01`, before the server's Finished.
                (content::CCS, _) if rec[HEADER_LEN..] == [1] => continue,
                (content::ALERT, false) => {
                    return Err(match rec[HEADER_LEN..] {
                        [_, desc] => Error::PeerAlert(desc),
                        _ => Error::Decode,
                    });
                }
                (content::APP_DATA, true) => {
                    let keys = self.rx.as_mut().ok_or(Error::UnexpectedMessage)?;
                    let (inner, data) = keys.open_in_place(rec)?;
                    match inner {
                        content::HANDSHAKE if !data.is_empty() => {
                            self.msgs.extend_from_slice(&rec[data]);
                        }
                        content::ALERT => {
                            return Err(match rec[data] {
                                [_, desc] => Error::PeerAlert(desc),
                                _ => Error::Decode,
                            });
                        }
                        _ => return Err(Error::UnexpectedMessage),
                    }
                }
                _ => return Err(Error::UnexpectedMessage),
            }
            if let Some(session) = self.drive(out)? {
                if !self.msgs.is_empty() {
                    return Err(Error::UnexpectedMessage);
                }
                return Ok(Step::Done {
                    consumed: at,
                    session,
                });
            }
        }
        Ok(Step::More { consumed: at })
    }

    /// Hand buffered messages to `SChannel` until it wants more.
    fn drive(&mut self, out: &mut Vec<u8>) -> Result<Option<Box<Session13<Context>>>, Error> {
        while !self.msgs.is_empty() {
            let mut msgs = core::mem::take(&mut self.msgs);
            let r = self.ctx.isc(&mut msgs);
            msgs.drain(..r.as_ref().map_or(0, |r| r.consumed));
            self.msgs = msgs;
            let r = r?;
            self.emit(&r, out)?;
            match r.status {
                SEC_E_INCOMPLETE_MESSAGE => return Ok(None),
                SEC_I_CONTINUE_NEEDED | SEC_I_CONTINUE_NEEDED_MESSAGE_OK => {
                    if r.consumed == 0 {
                        return Ok(None);
                    }
                }
                SEC_E_OK => {
                    if self.ctx.protocol()? & SP_PROT_TLS1_3_CLIENT == 0 {
                        return Err(Error::NotTls13);
                    }
                    self.ctx.negotiated = self.ctx.query_alpn();
                    let (Some(tx), Some(rx)) = (self.app_tx.take(), self.app_rx.take()) else {
                        return Err(Error::NotTls13);
                    };
                    let spent = Context::new(self.ctx.cred, "", 0, &[]);
                    let ctx = core::mem::replace(&mut self.ctx, spent);
                    return Ok(Some(Box::new(Session13::new(tx, rx, ctx))));
                }
                s => return Err(Error::Sspi(s)),
            }
        }
        Ok(None)
    }

    /// Install reported secrets and frame this call's output token into `out`.
    fn emit(&mut self, r: &Isc, out: &mut Vec<u8>) -> Result<(), Error> {
        // Output before our handshake key is plaintext (ClientHello), after it protected.
        let mut split = if self.tx.is_some() { 0 } else { r.out };
        for s in &r.secrets {
            let keys = Protect::new(s.suite, &s.bytes[..s.len])?;
            match (s.server, self.rx.is_some(), self.tx.is_some()) {
                (true, false, _) => self.rx = Some(keys),
                (true, true, _) => self.app_rx = Some(keys),
                (false, _, false) => {
                    split = s.start.min(r.out);
                    self.tx = Some(keys);
                }
                (false, _, true) => self.app_tx = Some(keys),
            }
        }
        let (plain, protected) = self.ctx.token[..r.out].split_at(split);
        for chunk in plain.chunks(MAX_FRAGMENT) {
            let version = if self.rx.is_none() { 1 } else { 3 };
            let [hi, lo] = (chunk.len() as u16).to_be_bytes();
            out.extend_from_slice(&[content::HANDSHAKE, 3, version, hi, lo]);
            out.extend_from_slice(chunk);
        }
        if !protected.is_empty() {
            let tx = self.tx.as_mut().ok_or(Error::UnexpectedMessage)?;
            for chunk in protected.chunks(MAX_FRAGMENT) {
                let at = out.len();
                out.resize(at + HEADER_LEN + chunk.len() + SEAL_TRAILER, 0);
                out[at + HEADER_LEN..at + HEADER_LEN + chunk.len()].copy_from_slice(chunk);
                tx.seal_in_place(&mut out[at..], chunk.len(), content::HANDSHAKE)?;
            }
        }
        if let Some([_, desc]) = r.alert {
            let rec = [2, desc];
            if let Some(tx) = self.tx.as_mut() {
                let at = out.len();
                out.resize(at + HEADER_LEN + 2 + SEAL_TRAILER, 0);
                out[at + HEADER_LEN..at + HEADER_LEN + 2].copy_from_slice(&rec);
                tx.seal_in_place(&mut out[at..], 2, content::ALERT)?;
            } else {
                out.extend_from_slice(&[content::ALERT, 3, 3, 0, 2, 2, desc]);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Option A's record seam (`native/tls.rs`).

/// `Session13` behind `tls::Record`. A due `KeyUpdate` rides in the trailer room of the
/// next sealed record, so it is ordered exactly before that record on the wire (no reply
/// that could overtake records the caller sealed but has not written yet).
impl<T: TicketSink + Send> super::tls::Record for Session13<T> {
    fn sizes(&self) -> super::tls::Sizes {
        super::tls::Sizes {
            header: HEADER_LEN,
            trailer: SEAL_TRAILER + KEY_UPDATE_LEN,
            max_plaintext: MAX_FRAGMENT,
        }
    }

    fn seal(&mut self, record: &mut [u8], len: usize) -> Result<usize, crate::error::NetError> {
        self.seal_one(record, len).map_err(net_error)
    }

    fn open(
        &mut self,
        buf: &mut [u8],
        reply: &mut Vec<u8>,
    ) -> Result<super::tls::Open, crate::error::NetError> {
        use super::tls::Open;
        match Session13::open(self, buf) {
            Ok(Read::Incomplete { .. }) => Ok(Open::Incomplete),
            Ok(Read::Data { consumed, data }) => Ok(Open::Data {
                used: consumed,
                plain: data,
            }),
            Ok(Read::Control { consumed }) => Ok(Open::Data {
                used: consumed,
                plain: 0..0,
            }),
            Ok(Read::Closed { .. }) => Ok(Open::Closed),
            Err(e) => {
                // The fatal alert goes out with whatever the caller sends next.
                self.fail(e, reply);
                Err(net_error(e))
            }
        }
    }

    fn close_notify(&mut self, out: &mut Vec<u8>) {
        let _ = self.close(out);
    }
}

fn net_error(e: Error) -> crate::error::NetError {
    crate::error::NetError::Tls(e.to_string())
}

// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{
        Error, HEADER_LEN, Header, KEY_UPDATE_LEN, MAX_CIPHERTEXT, MAX_FRAGMENT, Protect, Read,
        SEAL_TRAILER, Session13, Suite, TAG_LEN, TicketSink, content, hkdf_expand_label, nonce,
        parse_header, record_len, unpad,
    };

    fn hex(s: &str) -> Vec<u8> {
        let s: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        s.chunks(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).expect("ascii"), 16).expect("hex"))
            .collect()
    }

    // RFC 8448 §3 (Simple 1-RTT Handshake), TLS_AES_128_GCM_SHA256.
    const S_HS: &str = "b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38";
    const C_HS: &str = "b3eddb126e067f35a780b3abf45e2d8f3b1a950738f52e9600746a0e27a55a21";
    const S_AP: &str = "a11af9f05531f856ad47116b45a9503282 04b4f44bfb6b3a4b4f1f3fcb631643";
    const C_AP: &str = "9e40646ce79a7f9dc05af8889bce6552875afa0b06df0087f792ebb7c17504a5";
    const PAYLOAD: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
                           202122232425262728292a2b2c2d2e2f3031";

    fn keys(secret: &str) -> (Vec<u8>, Vec<u8>) {
        let s = hex(secret);
        let (mut k, mut iv) = (vec![0; 16], vec![0; 12]);
        hkdf_expand_label(Suite::Aes128GcmSha256, &s, b"key", &[], &mut k).expect("key");
        hkdf_expand_label(Suite::Aes128GcmSha256, &s, b"iv", &[], &mut iv).expect("iv");
        (k, iv)
    }

    #[test]
    fn rfc8448_traffic_keys() {
        assert_eq!(
            keys(S_HS),
            (
                hex("3fce516009c21727d0f2e4e86ee403bc"),
                hex("5d313eb2671276ee13000b30")
            ),
            "server handshake"
        );
        assert_eq!(
            keys(C_HS),
            (
                hex("dbfaa693d1762c5b666af5d950258d01"),
                hex("5bd3c71b836e0b76bb73265f")
            ),
            "client handshake"
        );
        assert_eq!(
            keys(S_AP),
            (
                hex("9f02283b6c9c07efc26bb9f2ac92e356"),
                hex("cf782b88dd83549aadf1e984")
            ),
            "server application"
        );
        assert_eq!(
            keys(C_AP),
            (
                hex("17422dda596ed5d9acd890e3c63f5051"),
                hex("5b78923dee08579033e523d9")
            ),
            "client application"
        );
    }

    #[test]
    fn rfc8448_expand_label_with_context() {
        // "tls13 derived" over the empty-string hash, from the early secret.
        let mut out = [0u8; 32];
        hkdf_expand_label(
            Suite::Aes128GcmSha256,
            &hex("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a"),
            b"derived",
            &hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            &mut out,
        )
        .expect("expand");
        assert_eq!(
            out.to_vec(),
            hex("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba"),
            "derived secret"
        );
    }

    fn protect(secret: &str) -> Protect {
        Protect::new(Suite::Aes128GcmSha256, &hex(secret)).expect("keys")
    }

    fn seal(p: &mut Protect, plain: &[u8], ty: u8) -> Vec<u8> {
        let mut rec = vec![0; HEADER_LEN + plain.len() + SEAL_TRAILER];
        rec[HEADER_LEN..HEADER_LEN + plain.len()].copy_from_slice(plain);
        let n = p.seal_in_place(&mut rec, plain.len(), ty).expect("seal");
        assert_eq!(n, rec.len(), "record length");
        rec
    }

    /// Client Finished (seq 0, client handshake key).
    const C_FIN: &str = "17030300 3575ec4dc238cce60b298044a71e219c56cc77b0517fe9b93c7a4bfc44d87f38f80338ac98fc46deb384bd1caeacab6867d726c40546";
    const C_FIN_PLAIN: &str =
        "14000020a8ec436d677634ae525ac1fcebe11a039ec17694fac6e98527b642f2edd5ce61";
    /// Client application data (seq 0) and alert (seq 1), client application key.
    const C_DATA: &str = "1703030043a23f7054b62c94d0affafe8228ba55cbefacea42f914aa66bcab3f2b9819a8a5b46b395bd54a9a20441e2b62974e1f5a6292a2977014bd1e3deae63aeebb21694915e4";
    const C_ALERT: &str = "1703030013c987276065566 6b74d7ff1153efd6db6d0b0e3";
    /// Server application data (seq 1, after the ticket) and alert (seq 2).
    const S_DATA: &str = "17030300432e937e11ef4ac740e538ad36005fc4a46932fc3225d05f82aa1b36e30efaf97d90e6dffc602dcb501a59a8fcc49c4bf2e5f0a21c0047c2abf332540dd032e167c2955d";
    const S_ALERT: &str = "1703030013b58fd671 66ebf599d24720cfbe7efa7a8864a9";
    /// Server `NewSessionTicket` record (seq 0, server application key).
    const S_NST: &str = "17030300de3a6b8f90414a97d6959c3487680de5134a2b240e6cffac116e95d41d6af8f6b580dcf3d11d63c758db289a015940252f55713e061dc13e078891a38efbcf5753ad8ef170ad3c7353d16d9da773b9ca7f2b9fa1b6c0d4a3d03f75e09c30ba1e62972ac46f75f7b981be63439b2999ce13064615139891d5e4c5b406f16e3fc181a77ca475840025db2f0a77f81b5ab05b94c01346755f69232c86519d86cbeeac87aac347d143f9605d64f650db4d023e70e952ca49fe5137121c74bc2697687e248746d6df353005f3bce18696129c8153556b3b6c6779b37bf15985684f";

    #[test]
    fn rfc8448_seal_matches() {
        let mut c_hs = protect(C_HS);
        assert_eq!(
            seal(&mut c_hs, &hex(C_FIN_PLAIN), content::HANDSHAKE),
            hex(C_FIN),
            "finished"
        );
        let mut c_ap = protect(C_AP);
        assert_eq!(
            seal(&mut c_ap, &hex(PAYLOAD), content::APP_DATA),
            hex(C_DATA),
            "data"
        );
        assert_eq!(
            seal(&mut c_ap, &[1, 0], content::ALERT),
            hex(C_ALERT),
            "alert"
        );
        assert_eq!(c_ap.seq(), 2, "two records");
    }

    #[test]
    fn rfc8448_open_in_place_and_into() {
        let mut s_ap = protect(S_AP);
        let mut nst = hex(S_NST);
        let (ty, r) = s_ap.open_in_place(&mut nst).expect("ticket");
        assert_eq!(
            (ty, r.len(), nst[r.start]),
            (content::HANDSHAKE, 205, 4),
            "ticket"
        );
        let rec = hex(S_DATA);
        let mut out = vec![0u8; rec.len() - HEADER_LEN - TAG_LEN];
        let (ty, n) = s_ap.open_into(&rec, &mut out).expect("data");
        assert_eq!(
            (ty, &out[..n]),
            (content::APP_DATA, &hex(PAYLOAD)[..]),
            "data"
        );
        let mut alert = hex(S_ALERT);
        let (ty, r) = s_ap.open_in_place(&mut alert).expect("alert");
        assert_eq!((ty, &alert[r]), (content::ALERT, &[1u8, 0][..]), "alert");
    }

    #[test]
    fn tamper_and_replay_fail_closed() {
        let rec = hex(S_DATA);
        let cases = [
            (0, Error::UnexpectedMessage), // outer type 22
            (2, Error::BadRecordMac),      // legacy version is in the AAD
            (4, Error::Decode),            // length no longer matches
            (HEADER_LEN, Error::BadRecordMac),
            (rec.len() - 1, Error::BadRecordMac), // tag
        ];
        for (i, want) in cases {
            let mut p = protect(S_AP);
            p.seq = 1;
            let mut bad = rec.clone();
            bad[i] ^= 1;
            assert_eq!(p.open_in_place(&mut bad), Err(want), "byte {i}");
        }
        // Wrong sequence number (replay / reorder) is a MAC failure.
        let mut p = protect(S_AP);
        let mut rec = rec;
        assert_eq!(p.open_in_place(&mut rec), Err(Error::BadRecordMac), "seq 0");
        assert_eq!(
            Error::BadRecordMac.alert(),
            Some(20),
            "bad_record_mac alert"
        );
    }

    #[test]
    fn seq_never_wraps() {
        let mut p = protect(C_AP);
        p.seq = u64::MAX;
        let mut rec = vec![0; HEADER_LEN + 1 + SEAL_TRAILER];
        assert_eq!(
            p.seal_in_place(&mut rec, 1, content::APP_DATA),
            Err(Error::SequenceExhausted),
            "exhausted"
        );
    }

    #[test]
    fn roundtrip_all_suites_and_sizes() {
        for suite in [
            Suite::Aes128GcmSha256,
            Suite::Aes256GcmSha384,
            Suite::Chacha20Poly1305Sha256,
        ] {
            let secret = vec![7u8; suite.hash_len()];
            let mut tx = Protect::new(suite, &secret).expect("tx");
            let mut rx = Protect::new(suite, &secret).expect("rx");
            for len in [0, 1, 100, MAX_FRAGMENT] {
                let plain: Vec<u8> = (0..len).map(|i| i as u8).collect();
                let mut rec = seal(&mut tx, &plain, content::APP_DATA);
                let (ty, r) = rx.open_in_place(&mut rec).expect("open");
                assert_eq!(
                    (ty, &rec[r]),
                    (content::APP_DATA, &plain[..]),
                    "{suite:?} {len}"
                );
            }
            tx.update().expect("update");
            rx.update().expect("update");
            let mut rec = seal(&mut tx, b"after update", content::APP_DATA);
            assert!(rx.open_in_place(&mut rec).is_ok(), "{suite:?} key update");
        }
        let mut tx = protect(C_AP);
        let mut big = vec![0; HEADER_LEN + MAX_FRAGMENT + 1 + SEAL_TRAILER];
        assert_eq!(
            tx.seal_in_place(&mut big, MAX_FRAGMENT + 1, content::APP_DATA),
            Err(Error::RecordOverflow),
            "fragment > 2^14"
        );
    }

    #[test]
    fn header_parse_limits() {
        assert_eq!(parse_header(&[23, 3, 3, 0]), Ok(None), "short");
        assert_eq!(
            parse_header(&[23, 3, 3, 0x41, 0x00]),
            Ok(Some(Header {
                ty: 23,
                len: MAX_CIPHERTEXT
            })),
            "2^14+256 ok"
        );
        assert_eq!(
            parse_header(&[23, 3, 3, 0x41, 0x01]),
            Err(Error::RecordOverflow),
            "too big"
        );
        assert_eq!(
            parse_header(&[24, 3, 3, 0, 1]),
            Err(Error::UnexpectedMessage),
            "type 24"
        );
        assert_eq!(
            parse_header(&[19, 3, 3, 0, 1]),
            Err(Error::UnexpectedMessage),
            "type 19"
        );
        assert_eq!(
            parse_header(b"HTTP/"),
            Err(Error::UnexpectedMessage),
            "plaintext http"
        );
        assert_eq!(
            parse_header(&[23, 4, 3, 0, 1]),
            Err(Error::Decode),
            "major 4"
        );
        assert_eq!(record_len(&[23, 3, 3, 0, 2, 0]), Ok(None), "partial body");
        assert_eq!(
            record_len(&[23, 3, 3, 0, 2, 0, 0, 9]),
            Ok(Some(7)),
            "whole + extra"
        );
    }

    #[test]
    fn unpad_rules() {
        assert_eq!(unpad(&[b'x', 23, 0, 0]), Ok((23, 1)), "padded");
        assert_eq!(unpad(&[22]), Ok((22, 0)), "empty content");
        assert_eq!(
            unpad(&[0, 0, 0]),
            Err(Error::UnexpectedMessage),
            "all padding"
        );
        assert_eq!(unpad(&[]), Err(Error::UnexpectedMessage), "nothing");
        assert_eq!(
            unpad(&[b'x', 20]),
            Err(Error::UnexpectedMessage),
            "ccs inside"
        );
        assert_eq!(unpad(&[b'x', 24]), Err(Error::UnexpectedMessage), "unknown");
        let mut big = vec![0u8; MAX_FRAGMENT + 1];
        big.push(23);
        assert_eq!(unpad(&big), Err(Error::RecordOverflow), "content > 2^14");
    }

    #[test]
    fn nonce_xor() {
        let iv = [0xffu8; 12];
        let n = nonce(&iv, 0x0102_0304_0506_0708);
        assert_eq!(n[..4], [0xff; 4], "untouched prefix");
        assert_eq!(
            n[4..],
            [0xfe, 0xfd, 0xfc, 0xfb, 0xfa, 0xf9, 0xf8, 0xf7],
            "xor"
        );
    }

    #[derive(Debug, Default)]
    struct Sink(Vec<Vec<u8>>);
    impl TicketSink for Sink {
        fn tickets(&mut self, msgs: &[u8]) -> Result<(), Error> {
            self.0.push(msgs.to_vec());
            Ok(())
        }
    }

    /// Server-side view: seals what a peer would send.
    fn pair() -> (Session13<Sink>, Protect, Protect) {
        let session = Session13::new(protect(C_AP), protect(S_AP), Sink::default());
        (session, protect(S_AP), protect(C_AP))
    }

    /// Feed `wire` to `session` in pieces of `step` bytes, as a socket would.
    fn drain(session: &mut Session13<Sink>, wire: &[u8], step: usize) -> (Vec<u8>, bool) {
        let (mut buf, mut data, mut closed) = (Vec::new(), Vec::new(), false);
        for piece in wire.chunks(step.max(1)) {
            buf.extend_from_slice(piece);
            loop {
                match session.open(&mut buf).expect("open") {
                    Read::Incomplete { need } => {
                        assert!(need >= 1, "need");
                        break;
                    }
                    Read::Data { consumed, data: r } => {
                        data.extend_from_slice(&buf[r]);
                        buf.drain(..consumed);
                    }
                    Read::Control { consumed } => {
                        buf.drain(..consumed);
                    }
                    Read::Closed { consumed } => {
                        buf.drain(..consumed);
                        closed = true;
                    }
                }
            }
        }
        assert!(buf.is_empty(), "leftover");
        (data, closed)
    }

    #[test]
    fn byte_split_records_ticket_keyupdate_close() {
        for step in [1, 2, 4, 5, 6, 7, 17, 100, 4096] {
            let (mut session, mut peer, _) = pair();
            let mut wire = Vec::new();
            let mut push = |p: &mut Protect, plain: &[u8], ty: u8| {
                wire.extend_from_slice(&seal(p, plain, ty));
            };
            // Ticket split across two records.
            let ticket = [4u8, 0, 0, 3, 9, 9, 9];
            push(&mut peer, &ticket[..2], content::HANDSHAKE);
            push(&mut peer, &ticket[2..], content::HANDSHAKE);
            push(&mut peer, b"hello ", content::APP_DATA);
            push(&mut peer, &[], content::APP_DATA);
            // KeyUpdate(update_requested), then data under the next key.
            push(&mut peer, &[24, 0, 0, 1, 1], content::HANDSHAKE);
            peer.update().expect("update");
            push(&mut peer, b"world", content::APP_DATA);
            push(&mut peer, &[1, 0], content::ALERT);
            let (data, closed) = drain(&mut session, &wire, step);
            assert_eq!(
                (&data[..], closed),
                (&b"hello world"[..], true),
                "step {step}"
            );
            assert_eq!(session.sink.0, [ticket.to_vec()], "ticket reassembled");
            // We owe a KeyUpdate: it precedes our next data record, then the key rotates.
            let mut out = Vec::new();
            session.seal(b"ping", &mut out).expect("seal");
            let mut me = protect(C_AP);
            let n = record_len(&out).expect("frame").expect("whole");
            let (ty, r) = me.open_in_place(&mut out[..n]).expect("key update");
            assert_eq!(
                (ty, &out[r]),
                (content::HANDSHAKE, &[24u8, 0, 0, 1, 0][..]),
                "reply"
            );
            me.update().expect("update");
            let (ty, r) = me.open_in_place(&mut out[n..]).expect("data");
            assert_eq!(
                (ty, &out[n..][r]),
                (content::APP_DATA, &b"ping"[..]),
                "new key"
            );
        }
    }

    #[test]
    fn seal_one_embeds_key_update() {
        let (mut session, _, _) = pair();
        let mut plain_rec = vec![0; HEADER_LEN + 1 + SEAL_TRAILER];
        assert_eq!(
            session.seal_one(&mut plain_rec, 1),
            Ok(plain_rec.len()),
            "no update due"
        );
        session.rekey();
        let mut rec = vec![0; KEY_UPDATE_LEN + HEADER_LEN + 4 + SEAL_TRAILER];
        rec[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(b"ping");
        assert_eq!(
            session.seal_one(&mut rec, 4),
            Ok(rec.len()),
            "update + data"
        );
        let mut me = protect(C_AP);
        me.open_in_place(&mut plain_rec).expect("first");
        let (ty, r) = me
            .open_in_place(&mut rec[..KEY_UPDATE_LEN])
            .expect("key update");
        assert_eq!(
            (ty, &rec[r]),
            (content::HANDSHAKE, &[24u8, 0, 0, 1, 0][..]),
            "ku"
        );
        me.update().expect("update");
        let data = &mut rec[KEY_UPDATE_LEN..];
        let (ty, r) = me.open_in_place(data).expect("data");
        assert_eq!((ty, &data[r]), (content::APP_DATA, &b"ping"[..]), "new key");
        let mut short = vec![0; HEADER_LEN + 4 + SEAL_TRAILER];
        session.rekey();
        assert_eq!(
            session.seal_one(&mut short, 4),
            Err(Error::RecordOverflow),
            "no room"
        );
    }

    #[test]
    fn session_open_into_caller_buffer() {
        let (mut session, mut peer, _) = pair();
        let mut wire = seal(&mut peer, &[4, 0, 0, 1, 7], content::HANDSHAKE);
        wire.extend_from_slice(&seal(&mut peer, b"abcdef", content::APP_DATA));
        let mut small = [0u8; 2];
        let mut out = vec![0u8; MAX_FRAGMENT + 256];
        let n = record_len(&wire).expect("frame").expect("whole");
        assert_eq!(session.open_into(&wire, &mut small), Ok(None), "too small");
        assert_eq!(
            session.open_into(&wire, &mut out),
            Ok(Some(Read::Control { consumed: n })),
            "ticket"
        );
        assert_eq!(session.sink.0, [vec![4, 0, 0, 1, 7]], "ticket to sink");
        let Ok(Some(Read::Data { consumed, data })) = session.open_into(&wire[n..], &mut out)
        else {
            panic!("data");
        };
        assert_eq!(
            (consumed, &out[data]),
            (wire.len() - n, &b"abcdef"[..]),
            "into out"
        );
    }

    #[test]
    fn session_rejects() {
        let cases: [(&[u8], u8, Error); 5] = [
            (
                &[24, 0, 0, 1, 2],
                content::HANDSHAKE,
                Error::IllegalParameter,
            ),
            (&[13, 0, 0, 0], content::HANDSHAKE, Error::UnexpectedMessage),
            (&[], content::HANDSHAKE, Error::UnexpectedMessage),
            (&[2, 40], content::ALERT, Error::PeerAlert(40)),
            // KeyUpdate not at the end of its record.
            (
                &[24, 0, 0, 1, 0, 4],
                content::HANDSHAKE,
                Error::UnexpectedMessage,
            ),
        ];
        for (plain, ty, want) in cases {
            let (mut session, mut peer, _) = pair();
            let mut rec = seal(&mut peer, plain, ty);
            assert_eq!(session.open(&mut rec), Err(want), "{plain:?}");
        }
        // A plaintext record after the handshake.
        let (mut session, _, _) = pair();
        assert_eq!(
            session.open(&mut [content::HANDSHAKE, 3, 3, 0, 1, 1]),
            Err(Error::UnexpectedMessage),
            "plaintext"
        );
        // Oversized length is rejected from the header alone.
        assert_eq!(
            session.open(&mut [23, 3, 3, 0xff, 0xff]),
            Err(Error::RecordOverflow),
            "oversized"
        );
    }
}

#[cfg(kani)]
mod verify {
    use super::{HEADER_LEN, MAX_CIPHERTEXT, MAX_FRAGMENT, nonce, parse_header, record_len, unpad};

    /// Any 5..8 bytes: a parsed header never exceeds the limit, and `record_len` agrees.
    #[kani::proof]
    fn header_bounds() {
        let buf: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= buf.len());
        if let Ok(Some(h)) = parse_header(&buf[..n]) {
            assert!(h.len <= MAX_CIPHERTEXT);
            assert!((20..=23).contains(&h.ty));
            match record_len(&buf[..n]) {
                Ok(Some(total)) => assert!(total == HEADER_LEN + h.len && total <= n),
                Ok(None) => assert!(HEADER_LEN + h.len > n),
                Err(_) => unreachable!(),
            }
        } else if n < HEADER_LEN {
            assert!(matches!(parse_header(&buf[..n]), Ok(None)));
        }
    }

    /// The nonce is an involution in the IV and only touches the last 8 bytes.
    #[kani::proof]
    fn nonce_xor() {
        let iv: [u8; 12] = kani::any();
        let seq: u64 = kani::any();
        let n = nonce(&iv, seq);
        assert!(n[..4] == iv[..4]);
        assert!(nonce(&n, seq) == iv);
        assert!(seq != 0 || n == iv);
    }

    /// Distinct sequence numbers give distinct nonces (no reuse under one key).
    #[kani::proof]
    fn nonce_injective() {
        let iv: [u8; 12] = kani::any();
        let (a, b): (u64, u64) = (kani::any(), kani::any());
        kani::assume(a != b);
        assert!(nonce(&iv, a) != nonce(&iv, b));
    }

    /// `unpad` returns an in-bounds content length followed by a valid nonzero type.
    #[kani::proof]
    #[kani::unwind(10)]
    fn unpad_sound() {
        let inner: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= inner.len());
        if let Ok((ty, len)) = unpad(&inner[..n]) {
            assert!(len < n && len <= MAX_FRAGMENT);
            assert!(inner[len] == ty && matches!(ty, 21..=23));
            assert!(inner[len + 1..n].iter().all(|&b| b == 0));
        }
    }
}
