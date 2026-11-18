//! Control (Windows): raw `SChannel` through SSPI over a std `TcpStream`, with a minimal
//! HTTP/1.1 exchange and no client stack: the floor under WinHTTP, curl.exe and the
//! native-tls clients. `https` only. `handshake` = TCP + TLS handshake + one
//! `Connection: close` GET per connection (`p50/p99_hs_us` = connect + handshake alone);
//! flavor `fresh` acquires a credential handle per connection (`SChannel`'s session cache
//! hangs off it, so no resumption), the default reuses one. `big` also reports `enc_mb_s`:
//! `EncryptMessage` over 16 KiB records in memory.

#[cfg(windows)]
mod sspi {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK, SEC_I_CONTEXT_EXPIRED, SEC_I_CONTINUE_NEEDED,
        SEC_I_RENEGOTIATE,
    };
    use windows_sys::Win32::Security::Authentication::Identity::{
        AcquireCredentialsHandleW, DecryptMessage, DeleteSecurityContext, EncryptMessage,
        FreeContextBuffer, FreeCredentialsHandle, ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_CONFIDENTIALITY,
        ISC_REQ_MANUAL_CRED_VALIDATION, ISC_REQ_REPLAY_DETECT, ISC_REQ_SEQUENCE_DETECT,
        ISC_REQ_STREAM, InitializeSecurityContextW, QueryContextAttributesW,
        SCH_CRED_MANUAL_CRED_VALIDATION, SCH_CRED_NO_DEFAULT_CREDS, SCH_CREDENTIALS,
        SCH_CREDENTIALS_VERSION, SECBUFFER_DATA, SECBUFFER_EMPTY, SECBUFFER_EXTRA,
        SECBUFFER_STREAM_HEADER, SECBUFFER_STREAM_TRAILER, SECBUFFER_TOKEN, SECBUFFER_VERSION,
        SECPKG_ATTR_STREAM_SIZES, SECPKG_CRED_OUTBOUND, SecBuffer, SecBufferDesc,
        SecPkgContext_StreamSizes, UNISP_NAME_W,
    };
    use windows_sys::Win32::Security::Credentials::SecHandle;

    const FLAGS: u32 = ISC_REQ_SEQUENCE_DETECT
        | ISC_REQ_REPLAY_DETECT
        | ISC_REQ_CONFIDENTIALITY
        | ISC_REQ_ALLOCATE_MEMORY
        | ISC_REQ_STREAM
        | ISC_REQ_MANUAL_CRED_VALIDATION;

    /// Outbound `SChannel` credential; manual validation (the server cert is self-signed).
    pub(crate) struct Cred(SecHandle);

    impl Cred {
        pub(crate) fn new() -> Self {
            let sch = SCH_CREDENTIALS {
                dwVersion: SCH_CREDENTIALS_VERSION,
                dwFlags: SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_DEFAULT_CREDS,
                ..Default::default()
            };
            let mut h = SecHandle {
                dwLower: 0,
                dwUpper: 0,
            };
            // SAFETY: `sch` and `h` are valid for the call; null = defaults.
            let s = unsafe {
                AcquireCredentialsHandleW(
                    null(),
                    UNISP_NAME_W,
                    SECPKG_CRED_OUTBOUND,
                    null(),
                    (&raw const sch).cast(),
                    None,
                    null(),
                    &raw mut h,
                    null_mut(),
                )
            };
            assert_eq!(s, SEC_E_OK, "AcquireCredentialsHandleW");
            Self(h)
        }
    }

    impl Drop for Cred {
        fn drop(&mut self) {
            // SAFETY: acquired in `new`, freed once.
            unsafe { FreeCredentialsHandle(&raw const self.0) };
        }
    }

    fn buf(ty: u32, p: *mut u8, len: usize) -> SecBuffer {
        SecBuffer {
            cbBuffer: len as u32,
            BufferType: ty,
            pvBuffer: p.cast(),
        }
    }

    fn desc(b: &mut [SecBuffer]) -> SecBufferDesc {
        SecBufferDesc {
            ulVersion: SECBUFFER_VERSION,
            cBuffers: b.len() as u32,
            pBuffers: b.as_mut_ptr(),
        }
    }

    /// A TLS connection: `rx[..have]` = ciphertext not yet decrypted, `plain` = plaintext
    /// not yet consumed.
    pub(crate) struct Tls<'c> {
        cred: &'c Cred,
        tcp: TcpStream,
        ctx: SecHandle,
        sizes: SecPkgContext_StreamSizes,
        rx: Vec<u8>,
        have: usize,
        tx: Vec<u8>,
        plain: Vec<u8>,
    }

    impl<'c> Tls<'c> {
        /// TCP connect + full (or resumed) handshake.
        pub(crate) fn connect(addr: &str, cred: &'c Cred) -> Self {
            let tcp = TcpStream::connect(addr).expect("connect");
            tcp.set_nodelay(true).expect("nodelay");
            let mut t = Self {
                cred,
                tcp,
                ctx: SecHandle {
                    dwLower: 0,
                    dwUpper: 0,
                },
                sizes: SecPkgContext_StreamSizes::default(),
                rx: vec![0; 64 * 1024],
                have: 0,
                tx: Vec::new(),
                plain: Vec::new(),
            };
            t.handshake();
            // SAFETY: established context; `sizes` is the out-struct this attribute fills.
            let s = unsafe {
                QueryContextAttributesW(
                    &raw const t.ctx,
                    SECPKG_ATTR_STREAM_SIZES,
                    (&raw mut t.sizes).cast(),
                )
            };
            assert_eq!(s, SEC_E_OK, "QueryContextAttributesW");
            t
        }

        /// Read more ciphertext from the socket.
        fn fill(&mut self) {
            if self.have == self.rx.len() {
                self.rx.resize(2 * self.rx.len(), 0);
            }
            let n = self.tcp.read(&mut self.rx[self.have..]).expect("read");
            assert!(n > 0, "connection closed");
            self.have += n;
        }

        /// Keep the unprocessed tail `(ptr, len)` (a `SECBUFFER_EXTRA`) at the front of `rx`.
        fn keep_extra(&mut self, extra: Option<&SecBuffer>) {
            self.have = extra.map_or(0, |x| {
                let n = x.cbBuffer as usize;
                self.rx.copy_within(self.have - n..self.have, 0);
                n
            });
        }

        /// Drive `InitializeSecurityContextW` to `SEC_E_OK`: from scratch (no context yet),
        /// or over the post-handshake bytes left after `SEC_I_RENEGOTIATE` (TLS 1.3 tickets).
        fn handshake(&mut self) {
            let target: Vec<u16> = "127.0.0.1\0".encode_utf16().collect();
            let mut first = self.ctx.dwLower == 0 && self.ctx.dwUpper == 0;
            loop {
                let mut input = [
                    buf(SECBUFFER_TOKEN, self.rx.as_mut_ptr(), self.have),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                ];
                let mut output = [buf(SECBUFFER_TOKEN, null_mut(), 0)];
                let (in_desc, mut out_desc) = (desc(&mut input), desc(&mut output));
                let mut attrs = 0;
                // SAFETY: handles and buffer descriptors are valid for the call; the first
                // call creates `ctx`, later ones update it in place (new-context = null).
                let s = unsafe {
                    InitializeSecurityContextW(
                        &raw const self.cred.0,
                        if first { null() } else { &raw const self.ctx },
                        target.as_ptr(),
                        FLAGS,
                        0,
                        0,
                        if first { null() } else { &raw const in_desc },
                        0,
                        if first { &raw mut self.ctx } else { null_mut() },
                        &raw mut out_desc,
                        &raw mut attrs,
                        null_mut(),
                    )
                };
                first = false;
                let out = output[0];
                if out.cbBuffer > 0 && !out.pvBuffer.is_null() {
                    // SAFETY: SSPI allocated `cbBuffer` bytes at `pvBuffer` (ALLOCATE_MEMORY).
                    let token = unsafe {
                        std::slice::from_raw_parts(out.pvBuffer.cast::<u8>(), out.cbBuffer as usize)
                    };
                    self.tcp.write_all(token).expect("write");
                    // SAFETY: SSPI-allocated, freed once.
                    unsafe { FreeContextBuffer(out.pvBuffer) };
                }
                match s {
                    SEC_E_INCOMPLETE_MESSAGE => self.fill(),
                    SEC_E_OK | SEC_I_CONTINUE_NEEDED => {
                        self.keep_extra(input.iter().find(|b| b.BufferType == SECBUFFER_EXTRA));
                        if s == SEC_E_OK {
                            return;
                        }
                        if self.have == 0 {
                            self.fill();
                        }
                    }
                    other => panic!("InitializeSecurityContextW: {other:#x}"),
                }
            }
        }

        /// Decrypt until at least one plaintext byte is appended to `plain`.
        fn recv(&mut self) {
            loop {
                if self.have == 0 {
                    self.fill();
                }
                let mut b = [
                    buf(SECBUFFER_DATA, self.rx.as_mut_ptr(), self.have),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                ];
                let d = desc(&mut b);
                // SAFETY: established context; `b` describes `rx[..have]`, decrypted in place.
                let s = unsafe { DecryptMessage(&raw const self.ctx, &raw const d, 0, null_mut()) };
                match s {
                    SEC_E_INCOMPLETE_MESSAGE => self.fill(),
                    SEC_E_OK | SEC_I_RENEGOTIATE => {
                        let before = self.plain.len();
                        for x in b.iter().filter(|x| x.BufferType == SECBUFFER_DATA) {
                            // SAFETY: `x` points into `rx`, `cbBuffer` bytes of plaintext.
                            let data = unsafe {
                                std::slice::from_raw_parts(
                                    x.pvBuffer.cast::<u8>(),
                                    x.cbBuffer as usize,
                                )
                            };
                            self.plain.extend_from_slice(data);
                        }
                        self.keep_extra(b.iter().find(|x| x.BufferType == SECBUFFER_EXTRA));
                        if s == SEC_I_RENEGOTIATE {
                            self.handshake();
                        }
                        if self.plain.len() > before {
                            return;
                        }
                    }
                    SEC_I_CONTEXT_EXPIRED => panic!("server closed the TLS session"),
                    other => panic!("DecryptMessage: {other:#x}"),
                }
            }
        }

        /// Encrypt one record (≤ max message) into `tx`; returns its length.
        pub(crate) fn seal(&mut self, data: &[u8]) -> usize {
            let head = self.sizes.cbHeader as usize;
            let tail = self.sizes.cbTrailer as usize;
            self.tx.resize(head + data.len() + tail, 0);
            self.tx[head..head + data.len()].copy_from_slice(data);
            let ptr = self.tx.as_mut_ptr();
            // SAFETY: header / data / trailer are disjoint ranges of `tx`.
            let mut bufs = unsafe {
                [
                    buf(SECBUFFER_STREAM_HEADER, ptr, head),
                    buf(SECBUFFER_DATA, ptr.add(head), data.len()),
                    buf(SECBUFFER_STREAM_TRAILER, ptr.add(head + data.len()), tail),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                ]
            };
            let message = desc(&mut bufs);
            // SAFETY: established context; `bufs` describes `tx`, encrypted in place.
            let status = unsafe { EncryptMessage(&raw const self.ctx, 0, &raw const message, 0) };
            assert_eq!(status, SEC_E_OK, "EncryptMessage");
            bufs[..3].iter().map(|x| x.cbBuffer as usize).sum()
        }

        /// Max plaintext bytes per record.
        pub(crate) fn max_record(&self) -> usize {
            self.sizes.cbMaximumMessage as usize
        }

        /// GET `path` with an optional extra `header`; returns the body length.
        pub(crate) fn get(&mut self, path: &str, header: Option<bench::Header>) -> usize {
            let extra = header.map_or_else(String::new, |(k, v)| format!("{k}: {v}\r\n"));
            let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n");
            let n = self.seal(req.as_bytes());
            self.tcp.write_all(&self.tx[..n]).expect("write");
            let end = loop {
                if let Some(i) = memchr::memmem::find(&self.plain, b"\r\n\r\n") {
                    break i + 4;
                }
                self.recv();
            };
            let head = std::str::from_utf8(&self.plain[..end]).expect("head");
            assert!(head.starts_with("HTTP/1.1 200"), "status: {head}");
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .expect("content-length");
            self.plain.drain(..end);
            let mut got = 0;
            loop {
                let take = self.plain.len().min(len - got);
                self.plain.drain(..take);
                got += take;
                if got == len {
                    return len;
                }
                self.recv();
            }
        }
    }

    impl Drop for Tls<'_> {
        fn drop(&mut self) {
            // SAFETY: context created by `handshake`, deleted once.
            unsafe { DeleteSecurityContext(&raw const self.ctx) };
        }
    }
}

#[cfg(windows)]
fn main() {
    use std::time::Instant;

    use bench::{BIG_LEN, Probe, Sizes, ns_since, percentiles, report};
    use sspi::{Cred, Tls};

    let t0 = Instant::now();
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    if args.scenario == "noop" {
        return;
    }
    let Some(addr) = args.arg.strip_prefix("https://") else {
        bench::unsupported("plain http");
    };
    let cred = Cred::new();
    match args.scenario.as_str() {
        "cold" => bench::report_cold(t0, Tls::connect(addr, &cred).get("/small", None)),
        "seq" => {
            let mut tls = Tls::connect(addr, &cred);
            tls.get("/small", None);
            let mut lat = Vec::with_capacity(sizes.seq);
            let p = Probe::start();
            for _ in 0..sizes.seq {
                let t = Instant::now();
                tls.get("/small", None);
                lat.push(ns_since(t) / 1000);
            }
            p.finish(sizes.seq);
            percentiles("lat_us", &mut lat);
        }
        "handshake" => {
            let fresh = args.flavor == "fresh";
            Tls::connect(addr, &cred).get("/small", Some(bench::CLOSE));
            let (mut lat, mut hs) = (Vec::new(), Vec::new());
            let p = Probe::start();
            for _ in 0..sizes.handshake {
                let t = Instant::now();
                let own = fresh.then(Cred::new);
                let mut tls = Tls::connect(addr, own.as_ref().unwrap_or(&cred));
                hs.push(ns_since(t) / 1000);
                tls.get("/small", Some(bench::CLOSE));
                drop(tls);
                lat.push(ns_since(t) / 1000);
            }
            p.finish(sizes.handshake);
            percentiles("lat_us", &mut lat);
            percentiles("hs_us", &mut hs);
        }
        "big" => {
            let mut tls = Tls::connect(addr, &cred);
            let p = Probe::start();
            let bytes: usize = (0..sizes.big).map(|_| tls.get("/big", None)).sum();
            assert_eq!(bytes, sizes.big * BIG_LEN, "short body");
            report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
            p.finish(sizes.big);
            let record = vec![b'x'; tls.max_record().min(16 * 1024)];
            let t = Instant::now();
            let n = bytes / record.len();
            for _ in 0..n {
                std::hint::black_box(tls.seal(&record));
            }
            report(
                "enc_mb_s",
                (n * record.len()) as f64 / 1e6 / t.elapsed().as_secs_f64(),
            );
        }
        other => bench::unsupported(other),
    }
}

#[cfg(not(windows))]
fn main() {
    bench::unsupported("sspi");
}
