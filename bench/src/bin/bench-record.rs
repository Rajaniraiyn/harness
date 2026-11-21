//! Control (Windows): "option B" — `SChannel` does the TLS 1.3 handshake in message mode
//! (`ISC_REQ_MESSAGES`, traffic secrets exported), the record layer is ours over `BCrypt`
//! (`src/vendor/record_bcrypt.rs`: net's record layer as of before its removal in 4b8471b,
//! kept here so this control still runs). Flavor
//! `sspi` is the same client with `EncryptMessage` / `DecryptMessage` on a stream-mode
//! context instead, without `bench-sspi`'s per-record buffer shuffling, so the two differ
//! only in who protects records.
//!
//! Driver mode: `bench-record <scenario> https://addr [flavor]` (`cold`, `seq`, `big`,
//! `handshake`), as `bench-sspi`. Lab mode: `bench-record lab` starts its own rustls
//! servers (TLS 1.3 / 1.2-only / `KeyUpdate`-sending) and prints the key-export probes,
//! in-memory seal/open throughput and end-to-end tables.

#![expect(
    clippy::fn_params_excessive_bools,
    reason = "control harness: one flag per call site (TLS 1.3 only, close, decrypt into)"
)]

#[cfg(windows)]
#[path = "../vendor/record_bcrypt.rs"]
#[allow(
    dead_code,
    unexpected_cfgs,
    reason = "net's module (kani proofs, unused API)"
)]
mod record_bcrypt;

#[cfg(windows)]
#[allow(dead_code, reason = "shape-only mirrors")]
mod stubs {
    // Mirrors of net's `native::tls` seam and `error::NetError` (shape only), so
    // `record_bcrypt.rs` compiles outside net.
    pub(crate) mod tls {
        use std::ops::Range;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) struct Sizes {
            pub header: usize,
            pub trailer: usize,
            pub max_plaintext: usize,
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub(crate) enum Open {
            Incomplete,
            Data { used: usize, plain: Range<usize> },
            Closed,
        }

        pub(crate) trait Record: Send {
            fn sizes(&self) -> Sizes;
            fn seal(
                &mut self,
                record: &mut [u8],
                len: usize,
            ) -> Result<usize, crate::error::NetError>;
            fn open(
                &mut self,
                buf: &mut [u8],
                reply: &mut Vec<u8>,
            ) -> Result<Open, crate::error::NetError>;
            fn close_notify(&mut self, out: &mut Vec<u8>);
        }
    }

    pub(crate) mod error {
        #[derive(Debug)]
        pub(crate) enum NetError {
            Tls(String),
        }
    }
}
#[cfg(windows)]
use stubs::{error, tls};

#[cfg(windows)]
mod conn {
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
        SCH_CREDENTIALS_VERSION, SEC_TRAFFIC_SECRETS, SECBUFFER_DATA, SECBUFFER_EMPTY,
        SECBUFFER_EXTRA, SECBUFFER_STREAM_HEADER, SECBUFFER_STREAM_TRAILER, SECBUFFER_TOKEN,
        SECBUFFER_TRAFFIC_SECRETS, SECBUFFER_VERSION, SECPKG_ATTR,
        SECPKG_ATTR_APPLICATION_PROTOCOL, SECPKG_ATTR_CONNECTION_INFO, SECPKG_ATTR_SESSION_INFO,
        SECPKG_ATTR_STREAM_SIZES, SECPKG_CRED_OUTBOUND, SP_PROT_TLS1_3_CLIENT, SecBuffer,
        SecBufferDesc, SecPkgContext_ApplicationProtocol, SecPkgContext_ConnectionInfo,
        SecPkgContext_SessionInfo, SecPkgContext_StreamSizes, SecTrafficSecret_None,
        TLS_PARAMETERS, UNISP_NAME_W,
    };
    use windows_sys::Win32::Security::Credentials::SecHandle;

    use crate::record_bcrypt::{Client13, Context, Read as Rec, Session13, Step};

    /// Receive buffer: room for several 16 KiB records per socket read.
    const RX: usize = 256 * 1024;

    /// Outbound `SChannel` credential, manual validation (self-signed server).
    pub(crate) struct Cred(pub(crate) SecHandle);

    impl Cred {
        /// `tls13_only`: disable everything but TLS 1.3 (`TLS_PARAMETERS`).
        pub(crate) fn new(tls13_only: bool) -> Self {
            let mut params = TLS_PARAMETERS {
                grbitDisabledProtocols: !SP_PROT_TLS1_3_CLIENT,
                ..Default::default()
            };
            let sch = SCH_CREDENTIALS {
                dwVersion: SCH_CREDENTIALS_VERSION,
                dwFlags: SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_DEFAULT_CREDS,
                cTlsParameters: u32::from(tls13_only),
                pTlsParameters: &raw mut params,
                ..Default::default()
            };
            let mut h = SecHandle {
                dwLower: 0,
                dwUpper: 0,
            };
            // SAFETY: `sch`, `params` and `h` are valid for the call.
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

    /// Ciphertext buffer `rx[start..have]` with compaction only when the tail is full.
    struct Rx {
        buf: Vec<u8>,
        start: usize,
        have: usize,
    }

    impl Rx {
        fn new() -> Self {
            Self {
                buf: vec![0; RX],
                start: 0,
                have: 0,
            }
        }

        fn pending(&mut self) -> &mut [u8] {
            &mut self.buf[self.start..self.have]
        }

        fn consume(&mut self, n: usize) {
            self.start += n;
            if self.start == self.have {
                self.start = 0;
                self.have = 0;
            }
        }

        /// One socket read (compacting first if the tail is full).
        fn fill(&mut self, tcp: &mut TcpStream) -> usize {
            if self.have == self.buf.len() {
                if self.start == 0 {
                    self.buf.resize(self.buf.len() * 2, 0);
                } else {
                    self.buf.copy_within(self.start..self.have, 0);
                    self.have -= self.start;
                    self.start = 0;
                }
            }
            let n = tcp.read(&mut self.buf[self.have..]).expect("read");
            assert!(n > 0, "connection closed");
            self.have += n;
            n
        }
    }

    /// One record layer under test.
    pub(crate) trait Conn {
        /// Protect and send `plain`.
        fn send(&mut self, plain: &[u8]);
        /// Receive until at least one plaintext byte reaches `sink`.
        fn recv(&mut self, sink: &mut dyn FnMut(&[u8]));
        /// Seal `plain` into an internal buffer (in-memory benchmark); returns the bytes.
        fn seal_only(&mut self, plain: &[u8]) -> usize;
        /// Raw ciphertext read off the socket into memory, unprocessed.
        fn capture(&mut self, until: &mut dyn FnMut(&[u8]) -> bool) -> Vec<u8>;
        /// Decrypt a captured stream in memory; returns plaintext bytes.
        fn open_captured(&mut self, wire: Vec<u8>, into: bool) -> usize;
        /// Whether `SChannel` resumed a session.
        fn resumed(&self) -> bool;
    }

    // ---- option B -------------------------------------------------------------------

    /// `SChannel` message-mode handshake + `BCrypt` records.
    pub(crate) struct Bcrypt {
        tcp: TcpStream,
        session: Box<Session13<Context>>,
        rx: Rx,
        tx: Vec<u8>,
        resumed: bool,
        /// ALPN queried right at `SEC_E_OK` (before any ticket is fed back).
        pub(crate) alpn_at_done: Option<Vec<u8>>,
        /// Receive straight into `user` (one copy fewer, as a `read(&mut buf)` API would).
        pub(crate) into: Option<Vec<u8>>,
    }

    impl Bcrypt {
        pub(crate) fn connect(
            addr: &str,
            cred: &Cred,
        ) -> Result<Self, crate::record_bcrypt::Error> {
            let mut tcp = TcpStream::connect(addr).expect("connect");
            tcp.set_nodelay(true).expect("nodelay");
            let mut hs = Client13::new(
                cred.0,
                "127.0.0.1",
                ISC_REQ_MANUAL_CRED_VALIDATION,
                &alpn_h1(),
            );
            let mut out = Vec::new();
            hs.start(&mut out)?;
            tcp.write_all(&out).expect("write");
            let mut rx = Rx::new();
            loop {
                rx.fill(&mut tcp);
                out.clear();
                let step = hs.read(rx.pending(), &mut out);
                tcp.write_all(&out).expect("write");
                match step? {
                    Step::More { consumed } => rx.consume(consumed),
                    Step::Done { consumed, session } => {
                        rx.consume(consumed);
                        let resumed = hs_resumed(session.sink().handle());
                        let alpn_at_done = session.sink().alpn().map(<[u8]>::to_vec);
                        return Ok(Self {
                            tcp,
                            session,
                            rx,
                            tx: Vec::new(),
                            resumed,
                            alpn_at_done,
                            into: None,
                        });
                    }
                }
            }
        }

        /// Negotiated ALPN (and the raw query status / negotiation status, for the probe).
        pub(crate) fn alpn(&self) -> (Option<Vec<u8>>, i32, i32) {
            let mut a = SecPkgContext_ApplicationProtocol::default();
            let s = query(
                self.session.sink().handle(),
                SECPKG_ATTR_APPLICATION_PROTOCOL,
                &mut a,
            );
            (
                self.session.sink().alpn().map(<[u8]>::to_vec),
                s,
                a.ProtoNegoStatus,
            )
        }

        pub(crate) fn session(&mut self) -> &mut Session13<Context> {
            &mut self.session
        }

        /// Open records in `rx` until data reached `sink` or more bytes are needed.
        fn drain(&mut self, sink: &mut dyn FnMut(&[u8])) -> Option<bool> {
            let mut got = false;
            loop {
                let r = if let Some(user) = self.into.as_mut() {
                    let pending = &self.rx.buf[self.rx.start..self.rx.have];
                    match self.session.open_into(pending, user).expect("open_into") {
                        Some(Rec::Data { consumed, data }) => {
                            sink(&user[data]);
                            got = true;
                            self.rx.consume(consumed);
                            continue;
                        }
                        Some(r) => r,
                        None => unreachable!("user buffer holds a whole record"),
                    }
                } else {
                    let start = self.rx.start;
                    match self.session.open(self.rx.pending()).expect("open") {
                        Rec::Data { consumed, data } => {
                            sink(&self.rx.buf[start + data.start..start + data.end]);
                            got = true;
                            self.rx.consume(consumed);
                            continue;
                        }
                        r => r,
                    }
                };
                match r {
                    Rec::Incomplete { .. } => return Some(got),
                    Rec::Control { consumed } => self.rx.consume(consumed),
                    Rec::Closed { consumed } => {
                        self.rx.consume(consumed);
                        return got.then_some(true);
                    }
                    Rec::Data { .. } => unreachable!("handled above"),
                }
            }
        }
    }

    impl Conn for Bcrypt {
        fn send(&mut self, plain: &[u8]) {
            self.tx.clear();
            self.session.seal(plain, &mut self.tx).expect("seal");
            self.tcp.write_all(&self.tx).expect("write");
        }

        fn recv(&mut self, sink: &mut dyn FnMut(&[u8])) {
            loop {
                if self.drain(sink).expect("server closed") {
                    return;
                }
                self.rx.fill(&mut self.tcp);
            }
        }

        fn seal_only(&mut self, plain: &[u8]) -> usize {
            self.tx.clear();
            self.session.seal(plain, &mut self.tx).expect("seal");
            self.tx.len()
        }

        fn capture(&mut self, until: &mut dyn FnMut(&[u8]) -> bool) -> Vec<u8> {
            capture(&mut self.tcp, &mut self.rx, until)
        }

        fn open_captured(&mut self, wire: Vec<u8>, into: bool) -> usize {
            self.rx = Rx {
                have: wire.len(),
                buf: wire,
                start: 0,
            };
            if into {
                self.into = Some(vec![0; 16 * 1024 + 256]);
            }
            let mut n = 0;
            while self.rx.have > 0 {
                let before = self.rx.start;
                self.drain(&mut |d| n += d.len()).expect("closed");
                if self.rx.start == before && self.rx.have > 0 {
                    break; // partial trailing record
                }
            }
            n
        }

        fn resumed(&self) -> bool {
            self.resumed
        }
    }

    /// `SEC_APPLICATION_PROTOCOLS` offering `http/1.1` (layout as option A's `alpn_buffer`).
    fn alpn_h1() -> Vec<u8> {
        let list = b"http/1.1";
        let mut b = Vec::new();
        b.extend_from_slice(&((4 + 2 + list.len()) as u32).to_le_bytes());
        b.extend_from_slice(&2i32.to_le_bytes()); // SecApplicationProtocolNegotiationExt_ALPN
        b.extend_from_slice(&(list.len() as u16).to_le_bytes());
        b.extend_from_slice(list);
        b
    }

    /// The first flight a message-mode client sends (probe).
    pub(crate) fn client_hello(cred: &Cred) -> Vec<u8> {
        let mut hs = Client13::new(
            cred.0,
            "127.0.0.1",
            ISC_REQ_MANUAL_CRED_VALIDATION,
            &alpn_h1(),
        );
        let mut out = Vec::new();
        hs.start(&mut out).expect("start");
        out
    }

    /// `SSL_SESSION_RECONNECT` from `SECPKG_ATTR_SESSION_INFO`.
    fn hs_resumed(ctx: &SecHandle) -> bool {
        let mut info = SecPkgContext_SessionInfo::default();
        query(ctx, SECPKG_ATTR_SESSION_INFO, &mut info) == SEC_E_OK && info.dwFlags & 1 != 0
    }

    /// `QueryContextAttributesW` into `out`.
    pub(crate) fn query<T>(ctx: &SecHandle, attr: SECPKG_ATTR, out: &mut T) -> i32 {
        // SAFETY: live context; `out` is the attribute's out-struct (caller's choice of T).
        unsafe { QueryContextAttributesW(ctx, attr, std::ptr::from_mut::<T>(out).cast()) }
    }

    /// Read raw bytes into memory until `until(all so far)`; keeps what `rx` held first.
    fn capture(tcp: &mut TcpStream, rx: &mut Rx, until: &mut dyn FnMut(&[u8]) -> bool) -> Vec<u8> {
        let mut wire = rx.pending().to_vec();
        rx.consume(rx.have - rx.start);
        let mut chunk = vec![0; RX];
        while !until(&wire) {
            let n = tcp.read(&mut chunk).expect("read");
            assert!(n > 0, "closed");
            wire.extend_from_slice(&chunk[..n]);
        }
        wire
    }

    // ---- baseline: stream-mode SSPI -------------------------------------------------

    const FLAGS: u32 = ISC_REQ_SEQUENCE_DETECT
        | ISC_REQ_REPLAY_DETECT
        | ISC_REQ_CONFIDENTIALITY
        | ISC_REQ_ALLOCATE_MEMORY
        | ISC_REQ_STREAM
        | ISC_REQ_MANUAL_CRED_VALIDATION;

    /// Stream-mode `SChannel`: `EncryptMessage` / `DecryptMessage`.
    pub(crate) struct Sspi {
        tcp: TcpStream,
        ctx: SecHandle,
        cred: SecHandle,
        sizes: SecPkgContext_StreamSizes,
        rx: Rx,
        tx: Vec<u8>,
        /// Traffic secrets `SChannel` reported in stream mode (probe).
        pub(crate) secrets_seen: usize,
    }

    impl Sspi {
        pub(crate) fn connect(addr: &str, cred: &Cred) -> Self {
            let tcp = TcpStream::connect(addr).expect("connect");
            tcp.set_nodelay(true).expect("nodelay");
            let mut t = Self {
                tcp,
                ctx: SecHandle {
                    dwLower: 0,
                    dwUpper: 0,
                },
                cred: cred.0,
                sizes: SecPkgContext_StreamSizes::default(),
                rx: Rx::new(),
                tx: Vec::new(),
                secrets_seen: 0,
            };
            t.handshake();
            let s = query(&t.ctx, SECPKG_ATTR_STREAM_SIZES, &mut t.sizes);
            assert_eq!(s, SEC_E_OK, "stream sizes");
            t
        }

        pub(crate) fn ctx(&self) -> &SecHandle {
            &self.ctx
        }

        /// Negotiated `SP_PROT_*`.
        pub(crate) fn protocol(&self) -> u32 {
            let mut info = SecPkgContext_ConnectionInfo::default();
            query(&self.ctx, SECPKG_ATTR_CONNECTION_INFO, &mut info);
            info.dwProtocol
        }

        /// Stream-mode ISC loop over `rx`; also offers `SECBUFFER_TRAFFIC_SECRETS` outputs.
        fn handshake(&mut self) {
            const W: usize = (size_of::<SEC_TRAFFIC_SECRETS>() + 64).div_ceil(4);
            let target: Vec<u16> = "127.0.0.1\0".encode_utf16().collect();
            let mut first = self.ctx.dwLower == 0 && self.ctx.dwUpper == 0;
            let mut slots = [[0u32; W]; 4];
            loop {
                let pending = self.rx.pending();
                let mut input = [
                    buf(SECBUFFER_TOKEN, pending.as_mut_ptr(), pending.len()),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                ];
                let mut output = [
                    buf(SECBUFFER_TOKEN, null_mut(), 0),
                    buf(0, null_mut(), 0),
                    buf(0, null_mut(), 0),
                    buf(0, null_mut(), 0),
                    buf(0, null_mut(), 0),
                ];
                for (o, s) in output[1..].iter_mut().zip(&mut slots) {
                    s.fill(0);
                    *o = buf(
                        SECBUFFER_TRAFFIC_SECRETS,
                        s.as_mut_ptr().cast(),
                        size_of_val(s),
                    );
                }
                let (in_desc, mut out_desc) = (desc(&mut input), desc(&mut output));
                let mut attrs = 0;
                // SAFETY: handles and buffer descriptors are valid for the call.
                let s = unsafe {
                    InitializeSecurityContextW(
                        &raw const self.cred,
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
                for o in &output[1..] {
                    if o.BufferType == SECBUFFER_TRAFFIC_SECRETS && !o.pvBuffer.is_null() {
                        // SAFETY: our u32-aligned slot, header-sized at least.
                        let t = unsafe { &*o.pvBuffer.cast::<SEC_TRAFFIC_SECRETS>() };
                        if t.TrafficSecretType != SecTrafficSecret_None {
                            self.secrets_seen += 1;
                        }
                    }
                }
                let out = output[0];
                if out.cbBuffer > 0 && !out.pvBuffer.is_null() {
                    // SAFETY: SSPI allocated `cbBuffer` bytes at `pvBuffer`.
                    let token = unsafe {
                        std::slice::from_raw_parts(out.pvBuffer.cast::<u8>(), out.cbBuffer as usize)
                    };
                    self.tcp.write_all(token).expect("write");
                    // SAFETY: SSPI-allocated, freed once.
                    unsafe { FreeContextBuffer(out.pvBuffer) };
                }
                match s {
                    SEC_E_INCOMPLETE_MESSAGE => {
                        self.rx.fill(&mut self.tcp);
                    }
                    SEC_E_OK | SEC_I_CONTINUE_NEEDED => {
                        let extra = input
                            .iter()
                            .find(|b| b.BufferType == SECBUFFER_EXTRA)
                            .map_or(0, |b| b.cbBuffer as usize);
                        let used = self.rx.have - self.rx.start - extra;
                        self.rx.consume(used);
                        if s == SEC_E_OK {
                            return;
                        }
                        if self.rx.have == 0 {
                            self.rx.fill(&mut self.tcp);
                        }
                    }
                    other => panic!("InitializeSecurityContextW: {other:#x}"),
                }
            }
        }

        /// Decrypt records in `rx` until data reached `sink` or more bytes are needed.
        fn drain(&mut self, sink: &mut dyn FnMut(&[u8])) -> bool {
            let mut got = false;
            while self.rx.have > self.rx.start {
                let pending = self.rx.pending();
                let len = pending.len();
                let mut b = [
                    buf(SECBUFFER_DATA, pending.as_mut_ptr(), len),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                    buf(SECBUFFER_EMPTY, null_mut(), 0),
                ];
                let d = desc(&mut b);
                // SAFETY: established context; `b` describes `rx` pending bytes, in place.
                let s = unsafe { DecryptMessage(&raw const self.ctx, &raw const d, 0, null_mut()) };
                match s {
                    SEC_E_INCOMPLETE_MESSAGE => return got,
                    SEC_E_OK | SEC_I_RENEGOTIATE => {
                        for x in b.iter().filter(|x| x.BufferType == SECBUFFER_DATA) {
                            if x.cbBuffer > 0 {
                                // SAFETY: points into `rx`, `cbBuffer` plaintext bytes.
                                let data = unsafe {
                                    std::slice::from_raw_parts(
                                        x.pvBuffer.cast::<u8>(),
                                        x.cbBuffer as usize,
                                    )
                                };
                                sink(data);
                                got = true;
                            }
                        }
                        let extra = b
                            .iter()
                            .find(|x| x.BufferType == SECBUFFER_EXTRA)
                            .map_or(0, |x| x.cbBuffer as usize);
                        self.rx.consume(len - extra);
                        if s == SEC_I_RENEGOTIATE {
                            self.handshake();
                        }
                    }
                    SEC_I_CONTEXT_EXPIRED if got => {
                        self.rx.consume(len);
                        return true;
                    }
                    SEC_I_CONTEXT_EXPIRED => panic!("server closed the TLS session"),
                    other => panic!("DecryptMessage: {other:#x}"),
                }
            }
            got
        }
    }

    impl Conn for Sspi {
        fn send(&mut self, plain: &[u8]) {
            let n = self.seal_only(plain);
            self.tcp.write_all(&self.tx[..n]).expect("write");
        }

        fn recv(&mut self, sink: &mut dyn FnMut(&[u8])) {
            loop {
                if self.drain(sink) {
                    return;
                }
                self.rx.fill(&mut self.tcp);
            }
        }

        /// One `EncryptMessage` per ≤ max-message chunk, appended like `Session13::seal`.
        fn seal_only(&mut self, plain: &[u8]) -> usize {
            let head = self.sizes.cbHeader as usize;
            let tail = self.sizes.cbTrailer as usize;
            let max = self.sizes.cbMaximumMessage as usize;
            self.tx.clear();
            for chunk in plain.chunks(max) {
                let at = self.tx.len();
                self.tx.resize(at + head + chunk.len() + tail, 0);
                self.tx[at + head..at + head + chunk.len()].copy_from_slice(chunk);
                let ptr = self.tx[at..].as_mut_ptr();
                // SAFETY: header / data / trailer are disjoint ranges of `tx`.
                let mut bufs = unsafe {
                    [
                        buf(SECBUFFER_STREAM_HEADER, ptr, head),
                        buf(SECBUFFER_DATA, ptr.add(head), chunk.len()),
                        buf(SECBUFFER_STREAM_TRAILER, ptr.add(head + chunk.len()), tail),
                        buf(SECBUFFER_EMPTY, null_mut(), 0),
                    ]
                };
                let message = desc(&mut bufs);
                // SAFETY: established context; `bufs` describes `tx`, encrypted in place.
                let s = unsafe { EncryptMessage(&raw const self.ctx, 0, &raw const message, 0) };
                assert_eq!(s, SEC_E_OK, "EncryptMessage");
                let n: usize = bufs[..3].iter().map(|x| x.cbBuffer as usize).sum();
                self.tx.truncate(at + n);
            }
            self.tx.len()
        }

        fn capture(&mut self, until: &mut dyn FnMut(&[u8]) -> bool) -> Vec<u8> {
            capture(&mut self.tcp, &mut self.rx, until)
        }

        fn open_captured(&mut self, wire: Vec<u8>, _into: bool) -> usize {
            self.rx = Rx {
                have: wire.len(),
                buf: wire,
                start: 0,
            };
            let mut n = 0;
            self.drain(&mut |d| n += d.len());
            n
        }

        fn resumed(&self) -> bool {
            hs_resumed(&self.ctx)
        }
    }

    impl Drop for Sspi {
        fn drop(&mut self) {
            // SAFETY: context created by `handshake`, deleted once.
            unsafe { DeleteSecurityContext(&raw const self.ctx) };
        }
    }

    // ---- HTTP/1.1 over either -------------------------------------------------------

    /// GET `path`; returns the body length (body bytes are counted, not copied).
    pub(crate) fn get(c: &mut dyn Conn, path: &str, close: bool) -> usize {
        let extra = if close { "Connection: close\r\n" } else { "" };
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n");
        c.send(req.as_bytes());
        let mut head = Vec::new();
        let mut body = 0usize;
        let mut want = None;
        while want.is_none_or(|w| body < w) {
            c.recv(&mut |d: &[u8]| {
                if want.is_some() {
                    body += d.len();
                    return;
                }
                head.extend_from_slice(d);
                if let Some(i) = memchr::memmem::find(&head, b"\r\n\r\n") {
                    let h = std::str::from_utf8(&head[..i]).expect("head");
                    assert!(h.starts_with("HTTP/1.1 200"), "status: {h}");
                    want = Some(content_length(h));
                    body = head.len() - i - 4;
                }
            });
        }
        assert_eq!(Some(body), want, "pipelined response bytes");
        body
    }

    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .expect("content-length")
    }
}

#[cfg(windows)]
mod lab {
    //! Standalone experiments: own rustls servers, probes, tables.

    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use windows_sys::Win32::Foundation::SEC_E_OK;
    use windows_sys::Win32::Security::Authentication::Identity::{
        SECPKG_ATTR_EAP_KEY_BLOCK, SECPKG_ATTR_SESSION_KEY, SP_PROT_TLS1_2_CLIENT,
        SP_PROT_TLS1_3_CLIENT, SecPkgContext_EapKeyBlock, SecPkgContext_SessionKey,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };

    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;

    /// Opt out of EcoQoS (hybrid CPUs park throttled processes on E-cores at low clock),
    /// unless `BENCH_RECORD_ECO=1`.
    fn high_qos() -> bool {
        if std::env::var_os("BENCH_RECORD_ECO").is_some_and(|v| v == "1") {
            return false;
        }
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: current-process pseudo-handle; `state` is the documented struct.
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        ok != 0
    }

    use crate::conn::{Bcrypt, Conn, Cred, Sspi, get, query};

    /// Server knobs.
    #[derive(Clone, Copy)]
    pub(crate) struct Opts {
        tls12: bool,
        /// rustls suite name filter (`None` = provider default order).
        suite: Option<&'static str>,
    }

    /// rustls server on an ephemeral port: `/small`, `/big`, `/keyupdate` (sends a
    /// `KeyUpdate` before the `/small` response).
    fn serve(opts: Opts) -> String {
        let ck = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).expect("cert");
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        if let Some(name) = opts.suite {
            provider
                .cipher_suites
                .retain(|s| format!("{:?}", s.suite()).contains(name));
        }
        let versions: &[&rustls::SupportedProtocolVersion] = if opts.tls12 {
            &[&rustls::version::TLS12]
        } else {
            &[&rustls::version::TLS13]
        };
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(vec![ck.cert.der().clone()], key)
            .expect("cert");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let config = Arc::new(config);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let config = Arc::clone(&config);
                std::thread::spawn(move || {
                    let _ = conn.set_nodelay(true);
                    let tls = rustls::ServerConnection::new(config).expect("server conn");
                    let _ = handle(rustls::StreamOwned::new(tls, conn));
                });
            }
        });
        addr
    }

    fn handle(
        stream: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    ) -> std::io::Result<()> {
        let small = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            bench::SMALL_BODY.len()
        )
        .into_bytes()
        .into_iter()
        .chain(bench::SMALL_BODY.iter().copied())
        .collect::<Vec<u8>>();
        let mut big = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            bench::BIG_LEN
        )
        .into_bytes();
        big.resize(big.len() + bench::BIG_LEN, b'x');
        let mut r = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            if path == "/alpn" {
                let got = r.get_ref().conn.alpn_protocol().map(<[u8]>::to_vec);
                #[expect(clippy::print_stdout, reason = "lab probe")]
                {
                    println!("  (server side ALPN: {:?})", got.map(String::from_utf8));
                }
            }
            let mut close = false;
            loop {
                line.clear();
                if r.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if line == "\r\n" {
                    break;
                }
                close |= line.to_ascii_lowercase().starts_with("connection: close");
            }
            let s = r.get_mut();
            match path.as_str() {
                "/big" => s.write_all(&big)?,
                "/keyupdate" => {
                    s.conn
                        .refresh_traffic_keys()
                        .map_err(std::io::Error::other)?;
                    s.write_all(&small)?;
                }
                _ => s.write_all(&small)?,
            }
            s.flush()?;
            if close {
                s.conn.send_close_notify();
                s.flush()?;
                return Ok(());
            }
        }
    }

    /// This thread's CPU cycles (exact, unlike the 15.6 ms `GetThreadTimes` quantum).
    fn thread_cycles() -> u64 {
        let mut c = 0u64;
        // SAFETY: pseudo-handle for the current thread; valid out-param.
        let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &raw mut c) };
        assert!(ok != 0, "QueryThreadCycleTime");
        c
    }

    /// Wall time + this thread's cycles for `f`.
    fn timed<R>(f: impl FnOnce() -> R) -> (R, Duration, u64) {
        let (c, w) = (thread_cycles(), Instant::now());
        let r = f();
        (r, w.elapsed(), thread_cycles().saturating_sub(c))
    }

    fn mbs(bytes: usize, d: Duration) -> f64 {
        bytes as f64 / 1e6 / d.as_secs_f64()
    }

    type Connect<'a> = &'a dyn Fn(&str, &Cred) -> Box<dyn Conn>;

    fn bcrypt(addr: &str, cred: &Cred) -> Box<dyn Conn> {
        Box::new(Bcrypt::connect(addr, cred).expect("bcrypt connect"))
    }

    fn sspi(addr: &str, cred: &Cred) -> Box<dyn Conn> {
        Box::new(Sspi::connect(addr, cred))
    }

    #[expect(clippy::print_stdout, reason = "lab report")]
    pub(crate) fn run() {
        println!(
            "EcoQoS opt-out: {}
",
            high_qos()
        );
        let part = std::env::var("BENCH_RECORD_PART").unwrap_or_default();
        let on = |p: &str| part.is_empty() || part.split(',').any(|x| x == p);
        let t13 = serve(Opts {
            tls12: false,
            suite: None,
        });
        let t12 = serve(Opts {
            tls12: true,
            suite: None,
        });
        if on("probes") {
            probes(&t13, &t12);
        }
        if on("e2e") {
            end_to_end(&t13);
        }
        if !on("mem") {
            return;
        }
        let suites = [
            (
                "AES_256_GCM",
                serve(Opts {
                    tls12: false,
                    suite: Some("AES_256_GCM"),
                }),
            ),
            (
                "AES_128_GCM",
                serve(Opts {
                    tls12: false,
                    suite: Some("AES_128_GCM"),
                }),
            ),
            (
                "CHACHA20",
                serve(Opts {
                    tls12: false,
                    suite: Some("CHACHA20"),
                }),
            ),
        ];
        println!("\n## in-memory record throughput (one core, MB/s of plaintext)\n");
        println!("| suite | op | record | bcrypt | sspi | bcrypt/sspi |");
        println!("|---|---|---:|---:|---:|---:|");
        for (name, addr) in &suites {
            let cred = Cred::new(true);
            let Ok(probe) = Bcrypt::connect(addr, &cred) else {
                println!("| {name} | – | – | SChannel refused | | |");
                continue;
            };
            drop(probe);
            for size in [64, 1024, 16 * 1024] {
                let b = best(|| seal_rate(&mut *bcrypt(addr, &cred), size));
                let s = best(|| seal_rate(&mut *sspi(addr, &cred), size));
                println!(
                    "| {name} | seal | {size} | {b:.0} | {s:.0} | {:.2} |",
                    b / s
                );
            }
            for (label, path, n) in [("open", "/big", 6), ("open", "/small", 20_000)] {
                let b = best2(|| open_rate(&mut *bcrypt(addr, &cred), path, n, false));
                let s = best2(|| open_rate(&mut *sspi(addr, &cred), path, n, false));
                let rec = if path == "/big" { "16384" } else { "small" };
                println!(
                    "| {name} | {label} | {rec} | {:.0} | {:.0} | {:.2} |",
                    b.0,
                    s.0,
                    b.0 / s.0
                );
                if path == "/small" {
                    println!(
                        "| {name} | open ns/record | small | {:.0} | {:.0} | {:.2} |",
                        b.1,
                        s.1,
                        s.1 / b.1
                    );
                }
            }
            let b = best2(|| open_rate(&mut *bcrypt(addr, &cred), "/big", 6, true));
            println!(
                "| {name} | open_into (caller buf) | 16384 | {:.0} | – | – |",
                b.0
            );
        }
    }

    /// Best of 5 runs (higher is better).
    fn best(f: impl Fn() -> f64) -> f64 {
        (0..5).map(|_| f()).fold(0.0, f64::max)
    }

    /// Best of 5 by the first field.
    fn best2(f: impl Fn() -> (f64, f64)) -> (f64, f64) {
        (0..5)
            .map(|_| f())
            .fold((0.0, 0.0), |a, b| if b.0 > a.0 { b } else { a })
    }

    /// Seal `size`-byte plaintexts in memory for ~0.3 s; MB/s.
    fn seal_rate(c: &mut dyn Conn, size: usize) -> f64 {
        let data = vec![b'x'; size];
        let n = (300_000_000 / size.max(1)).clamp(1000, 2_000_000);
        // Warm-up.
        for _ in 0..100 {
            std::hint::black_box(c.seal_only(&data));
        }
        let ((), wall, _) = timed(|| {
            for _ in 0..n {
                std::hint::black_box(c.seal_only(&data));
            }
        });
        mbs(n * size, wall)
    }

    /// Pipeline `n` GETs, capture the raw response stream, then decrypt it in memory.
    /// Returns (MB/s of plaintext, ns per record).
    fn open_rate(c: &mut dyn Conn, path: &str, n: usize, into: bool) -> (f64, f64) {
        get(c, "/small", false); // settle tickets
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").repeat(n);
        c.send(req.as_bytes());
        let per = if path == "/big" {
            bench::BIG_LEN + 64
        } else {
            bench::SMALL_BODY.len() + 40
        };
        // Wait for at least n responses' worth of records, then let the stream go idle.
        let mut records = 0usize;
        let mut seen = 0usize;
        let wire = c.capture(&mut |w: &[u8]| {
            while let Ok(Some(len)) = crate::record_bcrypt::record_len(&w[seen..]) {
                seen += len;
                records += 1;
            }
            seen == w.len() && w.len() >= n * per && (path == "/big" || records >= n)
        });
        let bytes = wire.len();
        let recs = count_records(&wire);
        let (plain, wall, _) = timed(|| c.open_captured(wire, into));
        assert!(
            recs >= n && plain * 2 >= bytes,
            "decrypted {plain} of {bytes}"
        );
        (mbs(plain, wall), wall.as_nanos() as f64 / recs as f64)
    }

    fn count_records(mut w: &[u8]) -> usize {
        let mut n = 0;
        while let Ok(Some(len)) = crate::record_bcrypt::record_len(w) {
            w = &w[len..];
            n += 1;
        }
        n
    }

    #[expect(clippy::print_stdout, reason = "lab report")]
    fn probes(t13: &str, t12: &str) {
        println!("## key-export probes\n");
        // Stream mode: does SChannel fill SECBUFFER_TRAFFIC_SECRETS?
        let any = Cred::new(false);
        let s = Sspi::connect(t13, &any);
        println!(
            "- stream mode (ISC_REQ_STREAM, no MESSAGES) + TLS 1.3: {} traffic secrets reported, protocol {:#x}",
            s.secrets_seen,
            s.protocol()
        );
        drop(s);
        // Message mode against TLS 1.3 / 1.2.
        let only13 = Cred::new(true);
        let hello = crate::conn::client_hello(&only13);
        println!(
            "- message-mode ClientHello: {} B, ALPN 'http/1.1' present: {}",
            hello.len(),
            memchr::memmem::find(&hello, b"http/1.1").is_some()
        );
        match Bcrypt::connect(t13, &only13) {
            Ok(mut b) => {
                let body = get(&mut b, "/small", false);
                let suite = b.session().tx().suite();
                get(&mut b, "/alpn", false);
                let (alpn, qs, ns) = b.alpn();
                let alpn = alpn.map(|a| String::from_utf8_lossy(&a).into_owned());
                println!(
                    "  (ALPN query status {qs:#x}, negotiation status {ns}; at SEC_E_OK: {:?})",
                    b.alpn_at_done.as_deref().map(String::from_utf8_lossy)
                );
                println!(
                    "- message mode + TLS 1.3: OK ({suite:?}, ALPN {alpn:?}), GET /small -> {body} B"
                );
            }
            Err(e) => println!("- message mode + TLS 1.3: FAILED {e}"),
        }
        match Bcrypt::connect(t12, &any) {
            Ok(_) => println!("- message mode, 1.2+1.3 cred, TLS 1.2-only server: unexpectedly OK"),
            Err(e) => println!("- message mode, 1.2+1.3 cred, TLS 1.2-only server: {e} ({e:?})"),
        }
        // TLS 1.2 stream: the legacy key attributes.
        let s = Sspi::connect(t12, &any);
        let mut sk = SecPkgContext_SessionKey::default();
        let r1 = query(s.ctx(), SECPKG_ATTR_SESSION_KEY, &mut sk);
        let mut eap = SecPkgContext_EapKeyBlock::default();
        let r2 = query(s.ctx(), SECPKG_ATTR_EAP_KEY_BLOCK, &mut eap);
        println!(
            "- TLS 1.2 stream (protocol {:#x}, is 1.2: {}): SECPKG_ATTR_SESSION_KEY -> {r1:#x}, SECPKG_ATTR_EAP_KEY_BLOCK -> {r2:#x} (EAP PRF output, not record keys)",
            s.protocol(),
            s.protocol() & SP_PROT_TLS1_2_CLIENT != 0
        );
        let _ = (r1 == SEC_E_OK, SP_PROT_TLS1_3_CLIENT);
        // Resumption from tickets fed back in message mode.
        let cred = Cred::new(true);
        let mut first = Bcrypt::connect(t13, &cred).expect("first");
        get(&mut first, "/small", false); // tickets arrive and are fed to SChannel
        drop(first);
        let (second, wall, _) = timed(|| Bcrypt::connect(t13, &cred).expect("second"));
        println!(
            "- message mode resumption after feeding NewSessionTicket: resumed = {} ({} us)",
            second.resumed(),
            wall.as_micros()
        );
        let mut ss = Sspi::connect(t13, &cred);
        get(&mut ss, "/small", false);
        drop(ss);
        let s2 = Sspi::connect(t13, &cred);
        println!(
            "- stream mode resumption, same cred: resumed = {}",
            s2.resumed()
        );
        // KeyUpdate from the server, and one from us.
        let mut b = Bcrypt::connect(t13, &cred).expect("ku");
        let n = get(&mut b, "/keyupdate", false);
        let n2 = get(&mut b, "/small", false);
        b.session().rekey();
        let n3 = get(&mut b, "/small", false);
        let n4 = get(&mut b, "/keyupdate", false);
        println!(
            "- KeyUpdate: server-initiated -> {n} B, then {n2} B; client rekey -> {n3} B; again server -> {n4} B (all OK)"
        );
    }

    #[expect(clippy::print_stdout, reason = "lab report")]
    fn end_to_end(addr: &str) {
        println!("\n## end-to-end over loopback (client thread CPU only; server in-process)\n");
        println!("| scenario | metric | bcrypt | sspi | bcrypt/sspi |");
        println!("|---|---|---:|---:|---:|");
        let cred = Cred::new(true);
        let modes: [(&str, Connect<'_>); 2] = [("bcrypt", &bcrypt), ("sspi", &sspi)];
        let mut rows: Vec<(String, [f64; 2])> = Vec::new();
        let mut put = |name: String, i: usize, v: f64| {
            if let Some(r) = rows.iter_mut().find(|r| r.0 == name) {
                r.1[i] = v;
            } else {
                let mut a = [0.0; 2];
                a[i] = v;
                rows.push((name, a));
            }
        };
        for (i, (_, connect)) in modes.iter().enumerate() {
            // big: 10 x 10 MiB on one connection (best of 3).
            let mut best = (0.0f64, f64::MAX);
            for _ in 0..3 {
                let mut c = connect(addr, &cred);
                get(&mut *c, "/small", false);
                let (bytes, wall, cpu) =
                    timed(|| (0..10).map(|_| get(&mut *c, "/big", false)).sum::<usize>());
                let rate = mbs(bytes, wall);
                if rate > best.0 {
                    best = (rate, cpu as f64 / bytes as f64);
                }
            }
            put("tls_big | mb_s".into(), i, best.0);
            put("tls_big | client cycles/byte".into(), i, best.1);
            // seq: 10k small GETs.
            let mut c = connect(addr, &cred);
            get(&mut *c, "/small", false);
            let n = 10_000;
            let ((), wall, cpu) = timed(|| {
                for _ in 0..n {
                    get(&mut *c, "/small", false);
                }
            });
            put("tls_seq | ops_s".into(), i, f64::from(n) / wall.as_secs_f64());
            put(
                "tls_seq | client kcycles/op".into(),
                i,
                cpu as f64 / 1e3 / f64::from(n),
            );
            // handshake: 200 fresh connections (cred reused: resumption allowed).
            let n = 200;
            let mut hs = Vec::with_capacity(n);
            let ((), _, cpu) = timed(|| {
                for _ in 0..n {
                    let t = Instant::now();
                    let mut c = connect(addr, &cred);
                    hs.push(t.elapsed().as_micros() as f64);
                    get(&mut *c, "/small", true);
                }
            });
            hs.sort_by(f64::total_cmp);
            put("tls_handshake | p50_hs_us".into(), i, hs[n / 2]);
            put(
                "tls_handshake | client kcycles/conn".into(),
                i,
                cpu as f64 / 1e3 / n as f64,
            );
        }
        for (name, [b, s]) in rows {
            println!("| {name} | {b:.2} | {s:.2} | {:.2} |", b / s);
        }
    }
}

#[cfg(windows)]
fn main() {
    use std::time::Instant;

    use bench::{BIG_LEN, Probe, Sizes, ns_since, percentiles, report};
    use conn::{Bcrypt, Conn, Cred, Sspi, get};

    let t0 = Instant::now();
    let args = bench::Args::parse();
    if args.scenario == "lab" {
        lab::run();
        return;
    }
    let sizes = Sizes::from_env();
    if args.scenario == "noop" {
        return;
    }
    let Some(addr) = args.arg.strip_prefix("https://") else {
        bench::unsupported("plain http");
    };
    let stream = args.flavor == "sspi";
    // TLS 1.3 only on the BCrypt path (1.2 has no secret export).
    let cred = Cred::new(!stream);
    let connect = |cred: &Cred| -> Box<dyn Conn> {
        if stream {
            Box::new(Sspi::connect(addr, cred))
        } else {
            Box::new(Bcrypt::connect(addr, cred).expect("handshake"))
        }
    };
    match args.scenario.as_str() {
        "cold" => bench::report_cold(t0, get(&mut *connect(&cred), "/small", false)),
        "seq" => {
            let mut c = connect(&cred);
            get(&mut *c, "/small", false);
            let mut lat = Vec::with_capacity(sizes.seq);
            let p = Probe::start();
            for _ in 0..sizes.seq {
                let t = Instant::now();
                get(&mut *c, "/small", false);
                lat.push(ns_since(t) / 1000);
            }
            p.finish(sizes.seq);
            percentiles("lat_us", &mut lat);
        }
        "handshake" => {
            get(&mut *connect(&cred), "/small", true);
            let (mut lat, mut hs) = (Vec::new(), Vec::new());
            let p = Probe::start();
            for _ in 0..sizes.handshake {
                let t = Instant::now();
                let mut c = connect(&cred);
                hs.push(ns_since(t) / 1000);
                get(&mut *c, "/small", true);
                drop(c);
                lat.push(ns_since(t) / 1000);
            }
            p.finish(sizes.handshake);
            percentiles("lat_us", &mut lat);
            percentiles("hs_us", &mut hs);
        }
        "big" => {
            let mut c = connect(&cred);
            get(&mut *c, "/small", false);
            let p = Probe::start();
            let bytes: usize = (0..sizes.big).map(|_| get(&mut *c, "/big", false)).sum();
            assert_eq!(bytes, sizes.big * BIG_LEN, "short body");
            report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
            p.finish(sizes.big);
            let record = vec![b'x'; 16 * 1024];
            let n = bytes / record.len();
            let t = Instant::now();
            for _ in 0..n {
                std::hint::black_box(c.seal_only(&record));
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
    bench::unsupported("bench-record");
}
