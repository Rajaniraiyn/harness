//! QUIC packet protection (RFC 9001 §5) on `BCrypt`: HKDF over the HMAC
//! pseudo-handles, AES-GCM payload protection and AES-ECB header
//! protection. Keys are `BCrypt` key objects created once per secret, so
//! sealing or opening a packet is one `BCryptEncrypt` / `BCryptDecrypt`
//! plus one ECB block for the header mask.
//!
//! Only the AES-GCM suites: the TLS credential disables ChaCha20-Poly1305
//! (`BCrypt` has no raw `ChaCha20` for its header protection), as `MsQuic`'s
//! `SChannel` backend does.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Security::Cryptography as cr;

use crate::{Code, Error, Kind};

/// AEAD tag length (both suites).
pub(crate) const TAG: usize = 16;
/// Header-protection sample length.
pub(crate) const SAMPLE: usize = 16;

/// QUIC v1 initial salt (RFC 9001 §5.2).
const INITIAL_SALT: [u8; 20] = [
    0x38, 0x76, 0x2c, 0xf7, 0xf5, 0x59, 0x34, 0xb3, 0x4d, 0x17, 0x9a, 0xe6, 0xa4, 0xc8, 0x0c, 0xad,
    0xcc, 0xbb, 0x7f, 0x0a,
];

/// A TLS 1.3 AES-GCM cipher suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Suite {
    /// `TLS_AES_128_GCM_SHA256`.
    Aes128,
    /// `TLS_AES_256_GCM_SHA384`.
    Aes256,
}

impl Suite {
    const fn key_len(self) -> usize {
        match self {
            Self::Aes128 => 16,
            Self::Aes256 => 32,
        }
    }

    /// Hash (and secret) length.
    pub(crate) const fn hash_len(self) -> usize {
        match self {
            Self::Aes128 => 32,
            Self::Aes256 => 48,
        }
    }

    const fn hmac(self) -> cr::BCRYPT_ALG_HANDLE {
        match self {
            Self::Aes128 => cr::BCRYPT_HMAC_SHA256_ALG_HANDLE,
            Self::Aes256 => cr::BCRYPT_HMAC_SHA384_ALG_HANDLE,
        }
    }
}

use zeroize::Zeroizing;

fn check(st: i32, what: &'static str) -> Result<(), Error> {
    if st == 0 {
        Ok(())
    } else {
        Err(Error::new(Kind::Tls, what).with_code(Code::Os(st)))
    }
}

/// `HMAC(key, parts...)` into `out` (the suite's hash length).
fn hmac(suite: Suite, key: &[u8], parts: &[&[u8]], out: &mut [u8]) -> Result<(), Error> {
    // Inputs here are a label (< 64 bytes) plus a counter, or a short IKM.
    let mut input = Zeroizing::new([0u8; 128]);
    let mut n = 0;
    for p in parts {
        input[n..n + p.len()].copy_from_slice(p);
        n += p.len();
    }
    // SAFETY: HMAC pseudo-handle; key / input / output valid for their lengths.
    let st = unsafe {
        cr::BCryptHash(
            suite.hmac(),
            key.as_ptr(),
            key.len() as u32,
            input.as_ptr(),
            n as u32,
            out.as_mut_ptr(),
            out.len() as u32,
        )
    };
    check(st, "BCryptHash(HMAC)")
}

/// HKDF-Extract (RFC 5869) into a `hash_len` PRK.
fn extract(suite: Suite, salt: &[u8], ikm: &[u8], prk: &mut [u8]) -> Result<(), Error> {
    hmac(suite, salt, &[ikm], prk)
}

/// TLS 1.3 `HKDF-Expand-Label(secret, "tls13 " + label, "", out.len())`,
/// for outputs up to one hash long (every QUIC key, IV, mask and secret):
/// one HMAC block, `T(1)`.
pub(crate) fn expand_label(
    suite: Suite,
    secret: &[u8],
    label: &[u8],
    out: &mut [u8],
) -> Result<(), Error> {
    let mut info = [0u8; 64];
    let len = out.len() as u16;
    info[..2].copy_from_slice(&len.to_be_bytes());
    info[2] = (6 + label.len()) as u8;
    info[3..9].copy_from_slice(b"tls13 ");
    info[9..9 + label.len()].copy_from_slice(label);
    info[9 + label.len()] = 0; // empty context
    let info = &info[..10 + label.len()];
    let hash = suite.hash_len();
    debug_assert!(out.len() <= hash, "expand_label: one block only");
    let mut t = Zeroizing::new([0u8; 48]);
    hmac(suite, secret, &[info, &[1]], &mut t[..hash])?;
    out.copy_from_slice(&t[..out.len()]);
    Ok(())
}

/// Owned `BCRYPT_KEY_HANDLE`.
#[derive(Debug)]
struct Key(cr::BCRYPT_KEY_HANDLE);

// SAFETY: BCrypt key handles may be used from any thread; operations on one
// handle are serialized by `&mut` / single-owner use.
unsafe impl Send for Key {}

impl Key {
    fn new(alg: cr::BCRYPT_ALG_HANDLE, secret: &[u8]) -> Result<Self, Error> {
        let mut h = null_mut();
        // SAFETY: pseudo algorithm handle; BCrypt allocates the key object.
        let st = unsafe {
            cr::BCryptGenerateSymmetricKey(
                alg,
                &raw mut h,
                null_mut(),
                0,
                secret.as_ptr(),
                secret.len() as u32,
                0,
            )
        };
        check(st, "BCryptGenerateSymmetricKey")?;
        Ok(Self(h))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: created in `new`, destroyed once.
        unsafe { cr::BCryptDestroyKey(self.0) };
    }
}

/// Header-protection key (AES-ECB).
#[derive(Debug)]
pub(crate) struct HeaderKey(Key);

impl HeaderKey {
    /// The 5-byte mask for `sample` (RFC 9001 §5.4.3).
    pub(crate) fn mask(&self, sample: &[u8; SAMPLE]) -> Result<[u8; 5], Error> {
        let mut out = [0u8; SAMPLE];
        let mut written = 0;
        // SAFETY: ECB key; one 16-byte block in and out; no IV, no padding.
        let st = unsafe {
            cr::BCryptEncrypt(
                (self.0).0,
                sample.as_ptr(),
                SAMPLE as u32,
                null(),
                null_mut(),
                0,
                out.as_mut_ptr(),
                SAMPLE as u32,
                &raw mut written,
                0,
            )
        };
        check(st, "BCryptEncrypt(ECB)")?;
        Ok([out[0], out[1], out[2], out[3], out[4]])
    }
}

/// Payload-protection key + IV of one direction and key phase.
pub(crate) struct PacketKey {
    key: Key,
    iv: Zeroizing<[u8; 12]>,
}

impl std::fmt::Debug for PacketKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PacketKey").finish_non_exhaustive()
    }
}

impl PacketKey {
    fn from_secret(suite: Suite, secret: &[u8]) -> Result<Self, Error> {
        let n = suite.key_len();
        let mut key = Zeroizing::new([0u8; 32]);
        let mut iv = Zeroizing::new([0u8; 12]);
        expand_label(suite, secret, b"quic key", &mut key[..n])?;
        expand_label(suite, secret, b"quic iv", &mut iv[..])?;
        Ok(Self {
            key: Key::new(cr::BCRYPT_AES_GCM_ALG_HANDLE, &key[..n])?,
            iv,
        })
    }

    fn nonce(&self, pn: u64) -> Zeroizing<[u8; 12]> {
        let mut n = self.iv.clone();
        for (b, p) in n[4..].iter_mut().zip(pn.to_be_bytes()) {
            *b ^= p;
        }
        n
    }

    fn info(
        nonce: &mut [u8; 12],
        aad: &[u8],
        tag: &mut [u8],
    ) -> cr::BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
        cr::BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: size_of::<cr::BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: cr::BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pbNonce: nonce.as_mut_ptr(),
            cbNonce: 12,
            pbAuthData: aad.as_ptr().cast_mut(),
            cbAuthData: aad.len() as u32,
            pbTag: tag.as_mut_ptr(),
            cbTag: TAG as u32,
            ..Default::default()
        }
    }

    /// Encrypt `payload` in place; the tag goes to `tag`.
    pub(crate) fn seal(
        &self,
        pn: u64,
        aad: &[u8],
        payload: &mut [u8],
        tag: &mut [u8; TAG],
    ) -> Result<(), Error> {
        let mut nonce = self.nonce(pn);
        let info = Self::info(&mut nonce, aad, tag);
        let mut written = 0;
        let len = payload.len() as u32;
        let p = payload.as_mut_ptr();
        // SAFETY: GCM key; in-place encryption (BCrypt allows pbOutput ==
        // pbInput); `info` points at live nonce / aad / tag buffers.
        let st = unsafe {
            cr::BCryptEncrypt(
                self.key.0,
                p,
                len,
                (&raw const info).cast(),
                null_mut(),
                0,
                p,
                len,
                &raw mut written,
                0,
            )
        };
        check(st, "BCryptEncrypt(GCM)")
    }

    /// Decrypt `payload` (ciphertext followed by the tag) in place; returns
    /// the plaintext length, or `None` if authentication failed.
    pub(crate) fn open(&self, pn: u64, aad: &[u8], payload: &mut [u8]) -> Option<usize> {
        let len = payload.len().checked_sub(TAG)?;
        let (body, tag) = payload.split_at_mut(len);
        let mut nonce = self.nonce(pn);
        let info = Self::info(&mut nonce, aad, tag);
        let mut written = 0;
        let p = body.as_mut_ptr();
        // SAFETY: as in `seal`; `info.pbTag` holds the received tag.
        let st = unsafe {
            cr::BCryptDecrypt(
                self.key.0,
                p,
                len as u32,
                (&raw const info).cast(),
                null_mut(),
                0,
                p,
                len as u32,
                &raw mut written,
                0,
            )
        };
        (st == 0).then_some(len)
    }
}

/// One direction's keys of one packet-number space: payload key, header key,
/// and (1-RTT) the secret the next key phase derives from.
pub(crate) struct DirKeys {
    pub(crate) suite: Suite,
    pub(crate) packet: PacketKey,
    pub(crate) header: HeaderKey,
    secret: Zeroizing<[u8; 48]>,
}

/// Never the secret: a connection's `Debug` (a test's timeout message)
/// would print it.
impl std::fmt::Debug for DirKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirKeys")
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}

/// The packet protection key and zeroizing secret for a derived key phase.
pub(crate) type Phase = (PacketKey, Zeroizing<[u8; 48]>);

impl DirKeys {
    /// Keys from a traffic secret (`quic key` / `quic iv` / `quic hp`).
    pub(crate) fn from_secret(suite: Suite, secret: &[u8]) -> Result<Self, Error> {
        let n = suite.key_len();
        let mut hp = Zeroizing::new([0u8; 32]);
        expand_label(suite, secret, b"quic hp", &mut hp[..n])?;
        let mut s = Zeroizing::new([0u8; 48]);
        s[..secret.len()].copy_from_slice(secret);
        Ok(Self {
            suite,
            packet: PacketKey::from_secret(suite, secret)?,
            header: HeaderKey(Key::new(cr::BCRYPT_AES_ECB_ALG_HANDLE, &hp[..n])?),
            secret: s,
        })
    }

    /// The next key phase's payload key (`quic ku`, RFC 9001 §6); the
    /// header key does not change. Returns (packet key, its secret).
    pub(crate) fn next_phase(&self) -> Result<Phase, Error> {
        let h = self.suite.hash_len();
        let mut next = Zeroizing::new([0u8; 48]);
        expand_label(self.suite, &self.secret[..h], b"quic ku", &mut next[..h])?;
        Ok((PacketKey::from_secret(self.suite, &next[..h])?, next))
    }

    /// Replace the payload key with the next phase's (the secret too).
    pub(crate) fn set_phase(&mut self, (packet, secret): Phase) -> PacketKey {
        self.secret = secret;
        std::mem::replace(&mut self.packet, packet)
    }
}

/// Constant-time equality (stateless reset tokens).
pub(crate) fn ct_eq(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let d = a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
    std::hint::black_box(d) == 0
}

/// Initial keys for a client's first destination connection ID:
/// (client → server, server → client).
pub(crate) fn initial(dcid: &[u8]) -> Result<(DirKeys, DirKeys), Error> {
    let s = Suite::Aes128;
    let mut prk = Zeroizing::new([0u8; 32]);
    extract(s, &INITIAL_SALT, dcid, &mut prk[..])?;
    let mut c = Zeroizing::new([0u8; 32]);
    let mut sv = Zeroizing::new([0u8; 32]);
    expand_label(s, &prk[..], b"client in", &mut c[..])?;
    expand_label(s, &prk[..], b"server in", &mut sv[..])?;
    Ok((
        DirKeys::from_secret(s, &c[..])?,
        DirKeys::from_secret(s, &sv[..])?,
    ))
}

/// Check a Retry packet's integrity tag (RFC 9001 §5.8): AES-128-GCM with
/// the fixed v1 key and nonce over `odcid` + the packet minus its tag.
pub(crate) fn retry_valid(odcid: &[u8], packet: &[u8]) -> bool {
    let Some(body) = packet.len().checked_sub(TAG) else {
        return false;
    };
    let Ok(key) = Key::new(cr::BCRYPT_AES_GCM_ALG_HANDLE, &RETRY_KEY) else {
        return false;
    };
    let pk = PacketKey {
        key,
        iv: Zeroizing::new(RETRY_NONCE),
    };
    let mut aad = Vec::with_capacity(1 + odcid.len() + body);
    aad.push(odcid.len() as u8);
    aad.extend_from_slice(odcid);
    aad.extend_from_slice(&packet[..body]);
    let mut tag = packet[body..].to_vec();
    // Packet number 0: the nonce is used as is.
    pk.open(0, &aad, &mut tag) == Some(0)
}

/// RFC 9001 §5.8: the Retry integrity key and nonce of QUIC v1.
const RETRY_KEY: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_NONCE: [u8; 12] = [
    0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb,
];

/// A Retry packet `body` with its integrity tag for `odcid` (tests: a
/// server's Retry).
#[cfg(test)]
pub(crate) fn retry_sealed(odcid: &[u8], body: &[u8]) -> Vec<u8> {
    let key = Key::new(cr::BCRYPT_AES_GCM_ALG_HANDLE, &RETRY_KEY).expect("key");
    let pk = PacketKey {
        key,
        iv: Zeroizing::new(RETRY_NONCE),
    };
    let mut aad = vec![odcid.len() as u8];
    aad.extend_from_slice(odcid);
    aad.extend_from_slice(body);
    let mut tag = [0u8; TAG];
    pk.seal(0, &aad, &mut [], &mut tag).expect("seal");
    let mut out = body.to_vec();
    out.extend_from_slice(&tag);
    out
}

/// Fill `buf` from the OS RNG (connection IDs, stateless-reset tokens).
pub(crate) fn random(buf: &mut [u8]) -> Result<(), Error> {
    // SAFETY: `buf` is writable for its length; null = system-preferred RNG.
    let st = unsafe {
        cr::BCryptGenRandom(
            null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            cr::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    check(st, "BCryptGenRandom")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// RFC 9001 Appendix A.1: initial secrets and keys for DCID 8394c8f03e515708.
    #[test]
    fn rfc9001_initial_keys() {
        let dcid = hex("8394c8f03e515708");
        let mut prk = [0u8; 32];
        extract(Suite::Aes128, &INITIAL_SALT, &dcid, &mut prk).expect("extract");
        assert_eq!(
            prk.to_vec(),
            hex("7db5df06e7a69e432496adedb00851923595221596ae2ae9fb8115c1e9ed0a44"),
            "initial_secret"
        );
        let mut c = [0u8; 32];
        expand_label(Suite::Aes128, &prk, b"client in", &mut c).expect("client in");
        assert_eq!(
            c.to_vec(),
            hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea"),
            "client_initial_secret"
        );
        let mut key = [0u8; 16];
        expand_label(Suite::Aes128, &c, b"quic key", &mut key).expect("key");
        assert_eq!(key.to_vec(), hex("1f369613dd76d5467730efcbe3b1a22d"), "key");
        let mut iv = [0u8; 12];
        expand_label(Suite::Aes128, &c, b"quic iv", &mut iv).expect("iv");
        assert_eq!(iv.to_vec(), hex("fa044b2f42a3fd3b46fb255c"), "iv");
        let mut hp = [0u8; 16];
        expand_label(Suite::Aes128, &c, b"quic hp", &mut hp).expect("hp");
        assert_eq!(hp.to_vec(), hex("9f50449e04a0e810283a1e9933adedd2"), "hp");
    }

    /// RFC 9001 A.2: the header-protection mask of the client Initial.
    #[test]
    fn rfc9001_client_initial_mask() {
        let (client, _) = initial(&hex("8394c8f03e515708")).expect("initial");
        let sample: [u8; 16] = hex("d1b1c98dd7689fb8ec11d242b123dc9b")
            .try_into()
            .expect("16");
        assert_eq!(
            client.header.mask(&sample).expect("mask").to_vec(),
            hex("437b9aec36"),
            "mask"
        );
    }

    /// RFC 9001 A.3: the server Initial (`ServerHello` in a CRYPTO frame) opens.
    #[test]
    fn rfc9001_server_initial_opens() {
        let (_, server) = initial(&hex("8394c8f03e515708")).expect("initial");
        let mut packet = hex(
            "cf000000010008f067a5502a4262b5004075c0d95a482cd0991cd25b0aac406a
             5816b6394100f37a1c69797554780bb38cc5a99f5ede4cf73c3ec2493a1839b3
             dbcba3f6ea46c5b7684df3548e7ddeb9c3bf9c73cc3f3bded74b562bfb19fb84
             022f8ef4cdd93795d77d06edbb7aaf2f58891850abbdca3d20398c276456cbc4
             2158407dd074ee",
        );
        // Header: 1 + 4 version + 1 + 0 dcid + 1 + 8 scid + 1 token len + 2 length = 18; pn at 18.
        let pn_at = 18;
        let sample: [u8; 16] = packet[pn_at + 4..pn_at + 20].try_into().expect("16");
        let mask = server.header.mask(&sample).expect("mask");
        packet[0] ^= mask[0] & 0x0f;
        let pn_len = usize::from(packet[0] & 3) + 1;
        for i in 0..pn_len {
            packet[pn_at + i] ^= mask[1 + i];
        }
        assert_eq!(pn_len, 2, "pn length");
        let pn = u64::from(u16::from_be_bytes([packet[pn_at], packet[pn_at + 1]]));
        assert_eq!(pn, 1, "packet number");
        let (header, payload) = packet.split_at_mut(pn_at + pn_len);
        let n = server
            .packet
            .open(pn, header, payload)
            .expect("authenticates");
        assert_eq!(&payload[..4], &hex("02000000")[..], "ACK frame first");
        assert_eq!(n, payload.len() - TAG, "plaintext length");
    }

    #[test]
    fn debug_leaves_secrets_out() {
        let k = DirKeys::from_secret(Suite::Aes128, &[0xab; 32]).expect("keys");
        let shown = format!("{k:?}");
        assert!(!shown.contains("171") && !shown.contains("ab"), "{shown}");
    }

    /// RFC 9001 A.4: the Retry integrity tag.
    #[test]
    fn rfc9001_retry_tag() {
        let odcid = hex("8394c8f03e515708");
        let mut retry =
            hex("ff000000010008f067a5502a4262b5746f6b656e04a265ba2eff4d829058fb3f0f2496ba");
        assert!(retry_valid(&odcid, &retry), "valid");
        retry[10] ^= 1;
        assert!(!retry_valid(&odcid, &retry), "tampered");
    }

    #[test]
    fn seal_open_roundtrip_and_key_update() {
        let s = Suite::Aes256;
        let secret = [7u8; 48];
        let mut k = DirKeys::from_secret(s, &secret).expect("keys");
        let mut buf = *b"hello quic payload";
        let mut tag = [0u8; TAG];
        k.packet.seal(42, b"hdr", &mut buf, &mut tag).expect("seal");
        let mut ct = buf.to_vec();
        ct.extend_from_slice(&tag);
        assert_eq!(k.packet.open(42, b"hdr", &mut ct), Some(18), "opens");
        assert_eq!(&ct[..18], b"hello quic payload", "plaintext");
        ct[0] ^= 1;
        assert_eq!(k.packet.open(42, b"hdr", &mut ct), None, "tamper fails");
        let phase = k.next_phase().expect("ku");
        k.set_phase(phase);
    }
}
