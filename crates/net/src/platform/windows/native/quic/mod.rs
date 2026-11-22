//! HTTP/3 over our own QUIC v1 client: `SChannel` in QUIC mode for TLS
//! 1.3, `BCrypt` for packet protection, a connected Winsock UDP socket on
//! `rt`'s reactor, a sans-I/O connection ([`conn`]) under an HTTP/3 layer
//! ([`h3`]) shaped like the HTTP/2 one.

mod conn;
mod crypto;
mod frame;
mod h3;
mod hystart;
mod packet;
mod params;
mod qpack;
mod tls;
mod udp;

pub(super) use self::h3::{H3Conn, StreamRef};
pub(super) use self::tls::Credential;

/// Hostile-input test helpers.
#[cfg(test)]
mod fuzz {
    /// Xorshift64: reproducible pseudo-random input.
    pub(super) struct Rng(pub(super) u64);

    impl Rng {
        pub(super) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        pub(super) fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }

        /// A varint value biased to the edges parsers get wrong.
        pub(super) fn edge(&mut self) -> u64 {
            const EDGES: [u64; 14] = [
                0,
                1,
                2,
                3,
                4,
                7,
                63,
                64,
                16_383,
                16_384,
                (1 << 30) - 1,
                1 << 30,
                (1 << 62) - 2,
                (1 << 62) - 1,
            ];
            match self.below(4) {
                0 => EDGES[self.below(EDGES.len() as u64) as usize],
                1 => self.below(1 << 62),
                _ => self.below(4096),
            }
        }

        pub(super) fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }

        /// Up to `max - 1` random bytes.
        pub(super) fn some(&mut self, max: u64) -> Vec<u8> {
            let n = self.below(max) as usize;
            self.bytes(n)
        }
    }
}

#[cfg(test)]
mod live {
    //! Against a real server: `NET_QUIC_TEST=127.0.0.1:port` (e.g. the
    //! bench's `bench-h3-server` direct port), `cargo test -- --ignored`.

    use std::net::UdpSocket;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::conn::{Conn, Event};
    use super::params::Local;
    use super::tls::Credential;
    use crate::platform::windows::native::tls::Verify;

    pub(super) fn local() -> Local {
        Local {
            idle_ms: 30_000,
            max_data: 16 << 20,
            stream_window: 4 << 20,
            max_streams_uni: 16,
        }
    }

    /// Drive `conn` over `sock` until `done` or 5 s.
    pub(super) fn drive(
        sock: &UdpSocket,
        conn: &mut Conn,
        mut done: impl FnMut(&mut Conn, &[Event]) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 65_536];
        loop {
            let now = Instant::now();
            assert!(now < deadline, "timed out: {conn:?}");
            while conn.poll_transmit(&mut out, now) {
                sock.send(&out).expect("send");
            }
            let wait = conn
                .timeout()
                .map_or(Duration::from_millis(100), |t| t.saturating_duration_since(now))
                .max(Duration::from_millis(1));
            sock.set_read_timeout(Some(wait)).expect("timeout");
            match sock.recv(&mut buf) {
                Ok(n) => conn.recv(&mut buf[..n], Instant::now()),
                Err(_) => conn.on_timeout(Instant::now()),
            }
            let ev: Vec<Event> = conn.events().collect();
            if ev.contains(&Event::HandshakeComplete) {
                conn.verified(Ok(()));
            }
            if done(conn, &ev) {
                return;
            }
            assert!(conn.closed().is_none(), "closed: {:?}", conn.closed());
        }
    }

    /// Many handshakes (point `NET_QUIC_TEST` at a lossy relay): each must
    /// finish despite lost Initial / Handshake packets.
    #[test]
    #[ignore = "needs NET_QUIC_TEST=host:port of an HTTP/3 server"]
    fn handshakes_repeat() {
        for _ in 0..60 {
            handshake_against_server();
        }
    }

    #[test]
    #[ignore = "needs NET_QUIC_TEST=host:port of an HTTP/3 server"]
    fn handshake_against_server() {
        let addr = std::env::var("NET_QUIC_TEST").expect("NET_QUIC_TEST");
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.connect(&addr).expect("connect");
        let cred = Arc::new(Credential::new(Verify::Skip).expect("credential"));
        let mut conn = Conn::new(cred, "localhost", local(), Instant::now()).expect("conn");
        drive(&sock, &mut conn, |c, _| c.is_established());
        conn.close(0x100);
        let mut out = Vec::new();
        while conn.poll_transmit(&mut out, Instant::now()) {
            sock.send(&out).expect("send close");
        }
    }

    /// Public HTTP/3 servers, one per stack where known. Override with
    /// `NET_QUIC_INTEROP=host[:port],...`. Not listed: `www.apple.com`,
    /// `www.microsoft.com` (their Akamai edges answer `SChannel`'s QUIC
    /// `ClientHello` with TLS `internal_error`, `MsQuic` on `SChannel` alike) and
    /// `aws.amazon.com` (`handshake_failure`; `MsQuic`: no answer): the TCP
    /// fallback serves them.
    const INTEROP: &[&str] = &[
        "cloudflare-quic.com",          // Cloudflare (quiche)
        "www.cloudflare.com",           // Cloudflare
        "www.google.com",               // Google (GFE)
        "www.youtube.com",              // Google
        "www.facebook.com",             // Meta (mvfst)
        "www.instagram.com",            // Meta
        "www.bing.com",                 // Microsoft
        "quic.nginx.org",               // nginx
        "www.litespeedtech.com",        // LiteSpeed (lsquic)
        "h2o.examp1e.net",              // h2o (quicly)
        "www.fastly.com",               // Fastly
        "www.akamai.com",               // Akamai
        "d1.awsstatic.com",             // CloudFront (s2n-quic)
        "www.amazon.com",               // Amazon
        "caddyserver.com",              // Caddy (quic-go)
        "interop.seemann.io",           // quic-go
        "www.haproxy.org",              // HAProxy
        "quic.aiortc.org",              // aioquic
        "nghttp2.org:4433",             // ngtcp2
        "test.privateoctopus.com:4433", // picoquic
    ];

    /// One HTTP/3 GET / over our connection (no h3 layer: raw streams), so
    /// a failure names the transport close or the frame at fault.
    fn exchange(target: &str) -> Result<String, String> {
        use std::net::ToSocketAddrs;
        let (host, port) = target.rsplit_once(':').map_or((target, 443), |(h, p)| (h, p.parse().unwrap_or(443)));
        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve: {e}"))?
            .find(std::net::SocketAddr::is_ipv4)
            .ok_or("no IPv4 address")?;
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        sock.connect(addr).map_err(|e| e.to_string())?;
        let cred = Arc::new(Credential::new(Verify::Os).map_err(|e| e.to_string())?);
        let t0 = Instant::now();
        let mut conn = Conn::new(cred, host, local(), t0).map_err(|e| e.to_string())?;
        let deadline = t0 + Duration::from_secs(8);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 65_536];
        let mut handshake = None;
        let mut stream = None;
        let mut response = Vec::new();
        loop {
            let now = Instant::now();
            if now > deadline {
                return Err(format!("timed out (handshake {handshake:?}): {:?}", conn.closed()));
            }
            while conn.poll_transmit(&mut out, now) {
                sock.send(&out).map_err(|e| format!("send: {e}"))?;
            }
            if let Some(c) = conn.closed() {
                return Err(format!("closed after {:?}: {c:?}", now - t0));
            }
            let wait = conn
                .timeout()
                .map_or(Duration::from_millis(100), |t| t.saturating_duration_since(now))
                .clamp(Duration::from_millis(1), Duration::from_millis(200));
            sock.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
            match sock.recv(&mut buf) {
                Ok(n) => conn.recv(&mut buf[..n], Instant::now()),
                Err(_) => conn.on_timeout(Instant::now()),
            }
            for ev in conn.events().collect::<Vec<_>>() {
                match ev {
                    Event::HandshakeComplete => {
                        handshake = Some(t0.elapsed());
                        let verdict = match conn.tls().verify_job() {
                            Ok(Some(job)) => job(),
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        };
                        conn.verified(verdict.clone());
                        verdict.map_err(|e| format!("certificate: {e}"))?;
                        let control = conn.open_uni().ok_or("no uni stream credit")?;
                        conn.write(control, bytes::Bytes::from_static(&[0x00, 0x04, 0x00]), false);
                        let id = conn.open_bidi().ok_or("no bidi stream credit")?;
                        let mut block = Vec::new();
                        super::qpack::encode_request(
                            &mut block,
                            &http::Method::GET,
                            [host, "/"],
                            &http::HeaderMap::new(),
                            None,
                            None,
                        );
                        let mut frames = vec![0x01];
                        super::packet::put_varint(&mut frames, block.len() as u64);
                        frames.extend_from_slice(&block);
                        conn.write(id, frames.into(), true);
                        stream = Some(id);
                    }
                    Event::Readable(id) if Some(id) == stream => {
                        let (data, fin, reset) = conn.read(id);
                        response.extend_from_slice(&data);
                        if let Some(code) = reset {
                            return Err(format!("request reset {code:#x}"));
                        }
                        if fin {
                            let mtu = conn.mtu();
                            return summarize(&response, handshake, t0.elapsed()).map(|r| format!("{r}, mtu {mtu}"));
                        }
                    }
                    Event::Readable(id) | Event::NewUni(id) => drop(conn.read(id)),
                    _ => {}
                }
            }
        }
    }

    /// `status, bytes, handshake time, total` from a whole response stream.
    fn summarize(resp: &[u8], hs: Option<Duration>, total: Duration) -> Result<String, String> {
        let mut r = super::packet::Reader::new(resp);
        // Skip reserved (greased) frame types before HEADERS.
        let head = loop {
            let (Some(ty), Some(len)) = (r.varint(), r.varint()) else {
                return Err("no HEADERS".into());
            };
            let payload = r.bytes(usize::try_from(len).map_err(|e| e.to_string())?).ok_or("short frame")?;
            match ty {
                0x01 => break payload,
                t if t >= 0x21 && (t - 0x21) % 0x1f == 0 => {}
                t => return Err(format!("frame {t:#x} before HEADERS")),
            }
        };
        let block = super::qpack::decode(head, 1 << 16).map_err(|e| crate::NetError::from(e).to_string())?;
        Ok(format!(
            "{:?} {} B, handshake {hs:?}, total {total:?}",
            block.status,
            resp.len()
        ))
    }

    /// The interop matrix against public servers (UDP 443 must be open).
    #[test]
    #[ignore = "network: public HTTP/3 servers"]
    fn interop_public_servers() {
        let list = std::env::var("NET_QUIC_INTEROP").ok();
        let targets: Vec<&str> = list.as_deref().map_or_else(|| INTEROP.to_vec(), |l| l.split(',').collect());
        let mut failed = Vec::new();
        for t in targets {
            match exchange(t) {
                Ok(s) => eprintln!("PASS {t}: {s}"),
                Err(e) => {
                    eprintln!("FAIL {t}: {e}");
                    failed.push(t);
                }
            }
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
    }
}
