//! HTTP/3 over our own QUIC v1 client: `SChannel` in QUIC mode for TLS
//! 1.3, `BCrypt` for packet protection, a connected Winsock UDP socket on
//! `rt`'s reactor, a sans-I/O connection ([`conn`]) under an HTTP/3 layer
//! ([`h3`]) shaped like the HTTP/2 one.

mod conn;
mod crypto;
mod frame;
mod h3;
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
}
