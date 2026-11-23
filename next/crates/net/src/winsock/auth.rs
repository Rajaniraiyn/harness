//! HTTP `Negotiate` and `NTLM` (RFC 4559) as the logged-on user, through SSPI, for servers
//! (`401`) and proxies (`407`): [`challenge`] reads what a response offers, a [`Handshake`]
//! answers it leg by leg. Every leg of one handshake goes over one connection (NTLM
//! authenticates the connection). A leg whose token cannot authenticate the request (an NTLM
//! `NEGOTIATE` message, raw or inside SPNEGO) is marked so, and the caller sends it without
//! the request body, which then travels with the leg that can succeed.
//!
//! No `Basic`: nothing supplies a username and password (a [`Proxy`](crate::Proxy) URL carries
//! no userinfo), so a `Basic` challenge is unanswerable here and surfaces as the `401` / `407`.

use std::ptr::{null, null_mut};

use windows_sys::Win32::{
    Foundation::{
        SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED,
    },
    Security::{
        Authentication::Identity::{
            AcquireCredentialsHandleW, CompleteAuthToken, DeleteSecurityContext, FreeContextBuffer,
            FreeCredentialsHandle, ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_CONNECTION,
            InitializeSecurityContextW, NEGOSSP_NAME_W, NTLMSP_NAME, SECBUFFER_TOKEN,
            SECBUFFER_VERSION, SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP, SecBuffer,
            SecBufferDesc,
        },
        Credentials::SecHandle,
    },
};

use super::h1::tokens;
use crate::{Code, Error, Headers, Kind};

/// Legs before a handshake is given up (Kerberos takes one or two, NTLM two).
const MAX_LEGS: u8 = 4;

/// An NTLM `NEGOTIATE` message (signature and type 1): it never authenticates.
const NTLM_NEGOTIATE: &[u8] = b"NTLMSSP\0\x01\0\0\0";

/// An SSPI security package a handshake can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    /// SPNEGO: Kerberos, falling back to NTLM.
    Negotiate,
    /// NTLM.
    Ntlm,
}

impl Scheme {
    /// The scheme as it leads an `Authorization` value.
    const fn name(self) -> &'static str {
        match self {
            Self::Negotiate => "Negotiate",
            Self::Ntlm => "NTLM",
        }
    }

    const fn package(self) -> *const u16 {
        match self {
            Self::Negotiate => NEGOSSP_NAME_W,
            Self::Ntlm => NTLMSP_NAME,
        }
    }
}

/// The scheme offered by the `name` (`www-authenticate` or `proxy-authenticate`) challenges,
/// `Negotiate` preferred, and the token that came with it. A malformed token disqualifies only
/// its own challenge.
pub(crate) fn challenge(headers: &Headers, name: &str) -> Option<(Scheme, Vec<u8>)> {
    let mut found: Option<(Scheme, Vec<u8>)> = None;
    for part in tokens(headers, name) {
        let (scheme, token) = part
            .split_once(' ')
            .map_or((part, ""), |(s, t)| (s, t.trim()));
        let scheme = if scheme.eq_ignore_ascii_case("negotiate") {
            Scheme::Negotiate
        } else if scheme.eq_ignore_ascii_case("ntlm") {
            Scheme::Ntlm
        } else {
            continue;
        };
        if found.as_ref().is_none_or(|(s, _)| *s == Scheme::Ntlm)
            && let Some(token) = unbase64(token.as_bytes())
        {
            found = Some((scheme, token));
        }
    }
    found
}

/// What to send for one leg.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    /// The `Authorization` or `Proxy-Authorization` value: the scheme and its token.
    pub(crate) value: String,
    /// The request may carry its body with this leg.
    pub(crate) authenticates: bool,
}

/// One client handshake: a credentials handle and the security context it builds.
pub(crate) struct Handshake {
    scheme: Scheme,
    cred: SecHandle,
    /// All-zero until the first leg creates it.
    ctx: SecHandle,
    /// `HTTP/<host>` (the service principal name), NUL-terminated UTF-16.
    target: Box<[u16]>,
    /// Legs spent, across schemes: the budget. Whether a context exists is `ctx`, not this.
    legs: u8,
    /// Our last token completed the context: a further challenge is a refusal.
    complete: bool,
}

impl std::fmt::Debug for Handshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (f.debug_struct("Handshake"))
            .field("scheme", &self.scheme)
            .field("legs", &self.legs)
            .finish_non_exhaustive()
    }
}

// SAFETY: SSPI handles may move between threads; one owner uses them at a time (`&mut self`).
unsafe impl Send for Handshake {}

impl Drop for Handshake {
    fn drop(&mut self) {
        if self.has_context() {
            // SAFETY: created by the first leg, deleted once.
            unsafe { DeleteSecurityContext(&raw const self.ctx) };
        }
        // SAFETY: acquired in `new`, freed once.
        unsafe { FreeCredentialsHandle(&raw const self.cred) };
    }
}

fn sspi(status: i32, ctx: &'static str) -> Error {
    Error {
        code: Code::Os(status),
        ..Error::new(Kind::Io, ctx)
    }
}

fn token_buffer(ptr: *mut u8, len: usize) -> SecBuffer {
    SecBuffer {
        cbBuffer: len as u32,
        BufferType: SECBUFFER_TOKEN,
        pvBuffer: ptr.cast(),
    }
}

fn descriptor(buffers: &mut [SecBuffer]) -> SecBufferDesc {
    SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: buffers.len() as u32,
        pBuffers: buffers.as_mut_ptr(),
    }
}

impl Handshake {
    /// A handshake in `scheme` with `host` as the logged-on user.
    ///
    /// # Errors
    /// [`Kind::Io`] when the package is unavailable or has no default credentials.
    pub(crate) fn new(scheme: Scheme, host: &str) -> Result<Self, Error> {
        let mut cred = SecHandle::default();
        // SAFETY: a null identity is the caller's default credentials; `cred` receives the
        // handle; the package name is a static NUL-terminated string.
        let status = unsafe {
            AcquireCredentialsHandleW(
                null(),
                scheme.package(),
                SECPKG_CRED_OUTBOUND,
                null(),
                null(),
                None,
                null(),
                &raw mut cred,
                null_mut(),
            )
        };
        if status != SEC_E_OK {
            return Err(sspi(status, "sspi credentials"));
        }
        Ok(Self {
            scheme,
            cred,
            ctx: SecHandle::default(),
            target: (format!("HTTP/{host}").encode_utf16())
                .chain(Some(0))
                .collect(),
            legs: 0,
            complete: false,
        })
    }

    /// Whether this scheme's first leg created its security context.
    const fn has_context(&self) -> bool {
        self.ctx.dwLower != 0 || self.ctx.dwUpper != 0
    }

    /// The scheme this handshake runs.
    pub(crate) const fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// A handshake in `scheme` that takes over this one's legs: a peer that switches schemes
    /// does not get a fresh leg budget.
    ///
    /// # Errors
    /// As [`new`](Self::new).
    pub(crate) fn switch(&self, scheme: Scheme, host: &str) -> Result<Self, Error> {
        let mut next = Self::new(scheme, host)?;
        next.legs = self.legs;
        Ok(next)
    }

    /// The next leg, answering the peer's `token` (empty: the first leg, or a bare
    /// challenge). `None` once the handshake is over: the peer refused our final token, the
    /// leg budget is spent, or SSPI cannot continue.
    pub(crate) fn step(&mut self, token: &[u8]) -> Option<Answer> {
        // A bare challenge answers only a scheme's first leg: after that it is a refusal.
        let first = !self.has_context();
        if self.complete || self.legs >= MAX_LEGS || (!first && token.is_empty()) {
            return None;
        }
        self.legs += 1;
        let mut input = token.to_vec();
        let mut ins = [token_buffer(input.as_mut_ptr(), input.len())];
        let in_desc = descriptor(&mut ins);
        let mut outs = [token_buffer(null_mut(), 0)];
        let mut out_desc = descriptor(&mut outs);
        let mut attrs = 0;
        // SAFETY: a valid credential; the first leg creates the context into `ctx`, later ones
        // update it in place; the descriptors and their buffers outlive the call.
        let status = unsafe {
            InitializeSecurityContextW(
                &raw const self.cred,
                if first { null() } else { &raw const self.ctx },
                self.target.as_ptr(),
                ISC_REQ_ALLOCATE_MEMORY | ISC_REQ_CONNECTION,
                0,
                SECURITY_NATIVE_DREP,
                if input.is_empty() {
                    null()
                } else {
                    &raw const in_desc
                },
                0,
                &raw mut self.ctx,
                &raw mut out_desc,
                &raw mut attrs,
                null_mut(),
            )
        };
        let needs_completion =
            matches!(status, SEC_I_COMPLETE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE);
        // SAFETY: the context just produced `out_desc`.
        let completed = !needs_completion
            || unsafe { CompleteAuthToken(&raw const self.ctx, &raw const out_desc) } == SEC_E_OK;
        // SAFETY: SSPI allocated the output through `ISC_REQ_ALLOCATE_MEMORY`.
        let out = unsafe { take_token(&outs[0]) };
        self.complete = matches!(status, SEC_E_OK | SEC_I_COMPLETE_NEEDED);
        // A token whose completion failed is not one to send.
        let ok = completed
            && (self.complete
                || matches!(status, SEC_I_CONTINUE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE));
        if !ok || out.is_empty() {
            return None;
        }
        Some(Answer {
            value: format!("{} {}", self.scheme.name(), base64(&out)),
            authenticates: memchr::memmem::find(&out, NTLM_NEGOTIATE).is_none(),
        })
    }
}

/// Copies and frees an SSPI-allocated output token.
///
/// # Safety
/// A non-null buffer must point to `cbBuffer` initialized bytes allocated by SSPI, whose
/// ownership passes to this call.
unsafe fn take_token(buffer: &SecBuffer) -> Vec<u8> {
    if buffer.pvBuffer.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller guarantees the allocation and its length.
    let token = unsafe {
        std::slice::from_raw_parts(buffer.pvBuffer.cast::<u8>(), buffer.cbBuffer as usize)
    }
    .to_vec();
    // SAFETY: SSPI-allocated, freed once.
    unsafe { FreeContextBuffer(buffer.pvBuffer) };
    token
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub(super) fn base64(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= chunk.len() {
                B64[(n >> (18 - 6 * i) & 0x3f) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

/// Standard base64 (padding optional); `None` for anything else, non-canonical encodings
/// included.
fn unbase64(s: &[u8]) -> Option<Vec<u8>> {
    let body = s
        .strip_suffix(b"==")
        .or_else(|| s.strip_suffix(b"="))
        .unwrap_or(s);
    // RFC 4648 §3.5: a last quantum of 2 or 3 symbols holds 1 or 2 bytes (never 1 symbol), and
    // padding, when present, completes it to 4.
    let (tail, pad) = (body.len() % 4, s.len() - body.len());
    if tail == 1 || (pad > 0 && tail + pad != 4) {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in body {
        acc = (acc << 6) | B64.iter().position(|&x| x == c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // The last symbol's unused low bits are zero (canonical encoding).
    (acc & ((1 << bits) - 1) == 0).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips() {
        for n in 0..40u8 {
            let v: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(unbase64(base64(&v).as_bytes()), Some(v), "{n}");
        }
        // RFC 4648 §10.
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
            assert_eq!(unbase64(coded.as_bytes()), Some(plain.as_bytes().to_vec()));
        }
        assert_eq!(unbase64(b"aGVsbG8"), Some(b"hello".to_vec()), "unpadded");
        for bad in [
            &b"a*"[..],
            b"a",
            b"aGVsbG8==",
            b"aGVs=",
            b"aGVsbG9=",
            b"aGVsbA=",
            b"aGV sbG8=",
            b"aGVsbG8==",
        ] {
            assert_eq!(unbase64(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    fn offered(lines: &[&str]) -> Option<(Scheme, Vec<u8>)> {
        let mut headers = Headers::new();
        for line in lines {
            headers.append("WWW-Authenticate", line).expect("valid");
        }
        challenge(&headers, "www-authenticate")
    }

    #[test]
    fn picks_negotiate_then_ntlm() {
        assert_eq!(offered(&[]), None);
        assert_eq!(
            offered(&["Basic realm=\"a, b\""]),
            None,
            "Basic is not answered"
        );
        assert_eq!(
            offered(&["Basic realm=x", "NTLM"]),
            Some((Scheme::Ntlm, vec![]))
        );
        assert_eq!(
            offered(&["NTLM", "Negotiate a*"]),
            Some((Scheme::Ntlm, vec![])),
            "a malformed token skips only its challenge"
        );
        assert_eq!(
            offered(&["NTLM", "Negotiate aGk="]),
            Some((Scheme::Negotiate, b"hi".to_vec()))
        );
        assert_eq!(
            offered(&["Negotiate aGk=", "NTLM"]),
            Some((Scheme::Negotiate, b"hi".to_vec())),
            "Negotiate stays preferred"
        );
        assert_eq!(
            offered(&["negotiate, Basic realm=x"]),
            Some((Scheme::Negotiate, vec![])),
            "one line, several challenges"
        );
        assert_eq!(
            offered(&["NTLM TlRMTVNTUAAC"]).map(|(s, t)| (s, t.len())),
            Some((Scheme::Ntlm, 9))
        );
    }

    /// A peer that switches schemes mid-handshake does not get a fresh leg budget.
    #[test]
    fn switching_schemes_keeps_the_leg_budget() {
        let mut spent = Handshake::new(Scheme::Ntlm, "localhost").expect("credentials");
        spent.legs = MAX_LEGS;
        assert!(spent.step(b"x").is_none(), "spent");
        let mut next = spent
            .switch(Scheme::Negotiate, "localhost")
            .expect("credentials");
        assert_eq!(next.scheme(), Scheme::Negotiate);
        assert!(next.step(&[]).is_none(), "still spent");
    }

    /// A scheme the peer switches to starts its own context, whatever the legs already spent.
    #[test]
    fn a_switched_scheme_starts_with_its_own_first_leg() {
        let mut first = Handshake::new(Scheme::Negotiate, "localhost").expect("credentials");
        first.legs = 1;
        let mut next = first
            .switch(Scheme::Ntlm, "localhost")
            .expect("credentials");
        let answer = next
            .step(&[])
            .expect("a bare NTLM challenge is a first leg");
        assert!(answer.value.starts_with("NTLM "), "{answer:?}");
        assert_eq!(next.legs, 2, "the budget carries over");
    }

    /// The first leg needs no peer: SSPI yields a token for the logged-on user.
    #[test]
    fn first_leg_without_body_for_ntlm() {
        let mut handshake = Handshake::new(Scheme::Ntlm, "localhost").expect("credentials");
        let answer = handshake.step(&[]).expect("NEGOTIATE message");
        assert!(answer.value.starts_with("NTLM TlRMTVNTUAAB"), "{answer:?}");
        assert!(!answer.authenticates, "type 1 carries no body");
        assert!(
            handshake.step(&[]).is_none(),
            "a bare challenge after the first leg ends it"
        );
    }
}
