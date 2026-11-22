//! HTTP `Negotiate` / `NTLM` (RFC 4559) with the logged-on user's
//! credentials through SSPI (the plumbing [`super::tls`] uses for
//! `SChannel`), answering servers (`401`) and proxies (`407`). Every leg of
//! one handshake goes over one connection (NTLM authenticates the
//! connection). A leg whose token cannot authenticate the request (an
//! NTLM `NEGOTIATE` message, raw or inside SPNEGO) is sent without the
//! request body, so the body travels with the leg that can succeed. On
//! first contact with a server the policy would answer, a body larger than
//! the head's first write asks for `100 Continue` (waiting at most
//! `EXPECT_WAIT`), so a challenge comes before the body; smaller ones (and
//! a proxy's first `407`) are simply sent again.

use std::ptr::{null, null_mut};

use http::{HeaderMap, HeaderName, HeaderValue};
use windows_sys::Win32::Foundation::{
    SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED,
};
use windows_sys::Win32::Security::Authentication::Identity as id;
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::core::PCWSTR;

use super::super::ffi::wide;
use super::tls::{buf, desc};
use crate::error::NetError;

/// Legs before a handshake is given up (Kerberos takes one or two, NTLM two).
const MAX_LEGS: u8 = 4;

/// An NTLM `NEGOTIATE` message (signature + type 1): it never authenticates.
const NTLM_NEGOTIATE: &[u8] = b"NTLMSSP\0\x01\0\0\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    Negotiate,
    Ntlm,
}

impl Scheme {
    fn name(self) -> &'static str {
        match self {
            Self::Negotiate => "Negotiate",
            Self::Ntlm => "NTLM",
        }
    }

    fn package(self) -> PCWSTR {
        match self {
            Self::Negotiate => id::NEGOSSP_NAME_W,
            Self::Ntlm => id::NTLMSP_NAME,
        }
    }
}

/// The scheme offered in `name` challenges (`Negotiate` preferred) and
/// the token that came with it.
pub(crate) fn challenge(headers: &HeaderMap, name: &HeaderName) -> Option<(Scheme, Vec<u8>)> {
    let mut found: Option<(Scheme, Vec<u8>)> = None;
    for part in crate::util::list(headers, name) {
        let (scheme, token) = part
            .iter()
            .position(|&b| b == b' ')
            .map_or((part, &[][..]), |i| {
                (&part[..i], part[i + 1..].trim_ascii())
            });
        let scheme = if scheme.eq_ignore_ascii_case(b"negotiate") {
            Scheme::Negotiate
        } else if scheme.eq_ignore_ascii_case(b"ntlm") {
            Scheme::Ntlm
        } else {
            continue;
        };
        // A malformed token disqualifies only its own challenge.
        if found.as_ref().is_none_or(|f| f.0 == Scheme::Ntlm)
            && let Some(token) = unbase64(token)
        {
            found = Some((scheme, token));
        }
    }
    found
}

/// Credentials for one leg.
pub(crate) struct Answer {
    pub(crate) value: HeaderValue,
    /// The request may carry its body with this leg.
    pub(crate) authenticates: bool,
}

/// One client handshake (credentials handle + security context).
pub(crate) struct Handshake {
    scheme: Scheme,
    cred: SecHandle,
    /// All-zero until the first leg creates it.
    ctx: SecHandle,
    /// `HTTP/<host>` (the service principal name), NUL-terminated.
    target: Box<[u16]>,
    legs: u8,
    /// Our last token completed the context: a further challenge is a refusal.
    complete: bool,
}

// SAFETY: SSPI handles may move between threads; one owner uses them at a
// time (`&mut self`).
unsafe impl Send for Handshake {}

impl Drop for Handshake {
    fn drop(&mut self) {
        if self.ctx.dwLower != 0 || self.ctx.dwUpper != 0 {
            // SAFETY: created by the first leg, deleted once.
            unsafe { id::DeleteSecurityContext(&raw const self.ctx) };
        }
        // SAFETY: acquired in `new`, freed once.
        unsafe { id::FreeCredentialsHandle(&raw const self.cred) };
    }
}

impl Handshake {
    /// A handshake with `host` as the logged-on user.
    ///
    /// # Errors
    /// The package is unavailable or has no default credentials.
    pub(crate) fn new(scheme: Scheme, host: &str) -> Result<Self, NetError> {
        let mut cred = SecHandle::default();
        // SAFETY: null identity = the caller's default credentials; `cred`
        // receives the handle.
        let s = unsafe {
            id::AcquireCredentialsHandleW(
                null(),
                scheme.package(),
                id::SECPKG_CRED_OUTBOUND,
                null(),
                null(),
                None,
                null(),
                &raw mut cred,
                null_mut(),
            )
        };
        if s != SEC_E_OK {
            return Err(NetError::backend(
                "SSPI",
                i64::from(s),
                "AcquireCredentialsHandleW",
            ));
        }
        Ok(Self {
            scheme,
            cred,
            ctx: SecHandle::default(),
            target: wide(&format!("HTTP/{host}")).into(),
            legs: 0,
            complete: false,
        })
    }

    pub(crate) fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// A handshake in `scheme` that takes over `self`'s legs: the peer
    /// switching schemes does not get a fresh leg budget.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub(crate) fn switch(&self, scheme: Scheme, host: &str) -> Result<Self, NetError> {
        let mut next = Self::new(scheme, host)?;
        next.legs = self.legs;
        Ok(next)
    }

    /// The next leg, answering the peer's `input` token (empty: the first
    /// leg, or a bare challenge). `None` once the handshake is over: the
    /// peer refused our final token, or SSPI cannot continue.
    pub(crate) fn step(&mut self, mut input: Vec<u8>) -> Option<Answer> {
        if self.complete || self.legs >= MAX_LEGS || (self.legs > 0 && input.is_empty()) {
            return None;
        }
        self.legs += 1;
        let mut ins = [buf(id::SECBUFFER_TOKEN, input.as_mut_ptr(), input.len())];
        let in_desc = desc(&mut ins);
        let mut outs = [buf(id::SECBUFFER_TOKEN, null_mut(), 0)];
        let mut out_desc = desc(&mut outs);
        let first = self.legs == 1;
        let mut attrs = 0u32;
        // SAFETY: valid credential; the first leg creates the context into
        // `ctx`, later ones update it in place; descriptors outlive the call.
        let s = unsafe {
            id::InitializeSecurityContextW(
                &raw const self.cred,
                if first { null() } else { &raw const self.ctx },
                self.target.as_ptr(),
                id::ISC_REQ_ALLOCATE_MEMORY | id::ISC_REQ_CONNECTION,
                0,
                id::SECURITY_NATIVE_DREP,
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
        // SAFETY: the context just produced `out_desc`.
        let completed = !matches!(s, SEC_I_COMPLETE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE)
            || unsafe { id::CompleteAuthToken(&raw const self.ctx, &raw const out_desc) } == SEC_E_OK;
        // SAFETY: SSPI allocated the output via `ISC_REQ_ALLOCATE_MEMORY`.
        let token = unsafe { take_token(&outs[0]) };
        self.complete = matches!(s, SEC_E_OK | SEC_I_COMPLETE_NEEDED);
        // A token whose completion failed is not one to send.
        let ok = completed
            && (self.complete || matches!(s, SEC_I_CONTINUE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE));
        if !ok || token.is_empty() {
            return None;
        }
        let value = format!("{} {}", self.scheme.name(), base64(&token));
        Some(Answer {
            value: HeaderValue::from_str(&value).ok()?,
            authenticates: memchr::memmem::find(&token, NTLM_NEGOTIATE).is_none(),
        })
    }
}

/// Copy and free an SSPI-allocated output token.
///
/// # Safety
/// A non-null buffer must point to `cbBuffer` initialized bytes allocated
/// by SSPI. The caller transfers its responsibility to free that buffer.
pub(super) unsafe fn take_token(b: &id::SecBuffer) -> Vec<u8> {
    if b.pvBuffer.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller guarantees the allocation and its length.
    let token = unsafe { std::slice::from_raw_parts(b.pvBuffer.cast::<u8>(), b.cbBuffer as usize) }
        .to_vec();
    // SAFETY: SSPI-allocated, freed once.
    unsafe { id::FreeContextBuffer(b.pvBuffer) };
    token
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub(crate) fn base64(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(B64[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// Standard base64 (padding optional); `None` for anything else.
pub(crate) fn unbase64(s: &[u8]) -> Option<Vec<u8>> {
    let body = s
        .strip_suffix(b"==")
        .or_else(|| s.strip_suffix(b"="))
        .unwrap_or(s);
    // RFC 4648 §3.5: a last quantum of 2 or 3 symbols holds 1 or 2 bytes
    // (never 1 symbol), and padding, when present, completes it to 4.
    let (tail, pad) = (body.len() % 4, s.len() - body.len());
    if tail == 1 || (pad > 0 && tail + pad != 4) {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in body {
        let v = B64.iter().position(|&x| x == c)? as u32;
        acc = (acc << 6) | v;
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
    fn base64_roundtrip() {
        for n in 0..40u8 {
            let v: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(unbase64(base64(&v).as_bytes()), Some(v), "{n}");
        }
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(unbase64(b"aGVsbG8"), Some(b"hello".to_vec()), "unpadded");
        assert_eq!(unbase64(b"a*"), None);
        for bad in [
            &b"a"[..],      // one symbol holds no byte
            b"aGVsbG8==",  // padding past the quantum
            b"aGVs=",      // padding after a full quantum
            b"aGVsbG9=",   // nonzero unused bits
            b"aGVsbA=",    // padding short of the quantum
        ] {
            assert_eq!(unbase64(bad), None, "{}", String::from_utf8_lossy(bad));
        }
        assert_eq!(unbase64(b""), Some(Vec::new()));
        assert_eq!(unbase64(b"aGVsbA=="), Some(b"hell".to_vec()));
    }

    #[test]
    fn picks_negotiate_then_ntlm() {
        let mut h = HeaderMap::new();
        let name = http::header::WWW_AUTHENTICATE;
        h.append(&name, "Basic realm=\"a, b\"".parse().expect("v"));
        assert!(challenge(&h, &name).is_none());
        h.append(&name, "NTLM".parse().expect("v"));
        assert_eq!(challenge(&h, &name), Some((Scheme::Ntlm, Vec::new())));
        h.append(&name, "Negotiate a*".parse().expect("v"));
        assert_eq!(
            challenge(&h, &name),
            Some((Scheme::Ntlm, Vec::new())),
            "a malformed token skips only its challenge"
        );
        h.append(&name, "Negotiate aGk=".parse().expect("v"));
        assert_eq!(
            challenge(&h, &name),
            Some((Scheme::Negotiate, b"hi".to_vec()))
        );
    }

    /// A peer that switches schemes mid-handshake does not get a fresh
    /// leg budget: the legs spent carry over.
    #[test]
    fn switching_schemes_keeps_the_leg_budget() {
        let mut hs = Handshake::new(Scheme::Ntlm, "localhost").expect("credentials");
        hs.legs = MAX_LEGS;
        assert!(hs.step(b"x".to_vec()).is_none(), "spent");
        let mut next = hs.switch(Scheme::Ntlm, "localhost").expect("credentials");
        assert!(next.step(Vec::new()).is_none(), "still spent");
    }

    /// The first leg needs no peer: SSPI yields a token for the user.
    #[test]
    fn first_leg_without_body_for_ntlm() {
        let mut hs = Handshake::new(Scheme::Ntlm, "localhost").expect("credentials");
        let a = hs.step(Vec::new()).expect("NEGOTIATE message");
        assert!(a.value.to_str().expect("ascii").starts_with("NTLM T"));
        assert!(!a.authenticates, "type 1 carries no body");
        assert!(
            hs.step(Vec::new()).is_none(),
            "a bare challenge after the first leg ends it"
        );
    }
}
