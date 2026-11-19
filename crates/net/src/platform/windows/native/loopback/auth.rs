//! Proxies and Windows authentication over loopback: absolute-form
//! forwarding, `CONNECT` tunnels, and `Negotiate` (NTLM on a machine
//! without a domain) answered by an SSPI acceptor, for servers (`401`) and
//! proxies (`407`), with the body counted per leg.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{SEC_E_OK, SEC_I_CONTINUE_NEEDED};
use windows_sys::Win32::Security::Authentication::Identity as id;
use windows_sys::Win32::Security::Credentials::SecHandle;

use super::super::auth::{base64, unbase64};
use crate::{Client, Request};

/// Server side of `Negotiate` (one per connection).
struct Acceptor {
    cred: SecHandle,
    ctx: SecHandle,
    started: bool,
}

impl Acceptor {
    fn new() -> Self {
        let mut cred = SecHandle::default();
        // SAFETY: inbound default credentials; `cred` receives the handle.
        let s = unsafe {
            id::AcquireCredentialsHandleW(
                null(),
                id::NEGOSSP_NAME_W,
                id::SECPKG_CRED_INBOUND,
                null(),
                null(),
                None,
                null(),
                &raw mut cred,
                null_mut(),
            )
        };
        assert_eq!(s, SEC_E_OK, "inbound credentials");
        Self {
            cred,
            ctx: SecHandle::default(),
            started: false,
        }
    }

    /// `(accepted, token to send back)`.
    fn step(&mut self, token: &[u8]) -> (bool, Vec<u8>) {
        let mut input = token.to_vec();
        let mut ins = [id::SecBuffer {
            cbBuffer: input.len() as u32,
            BufferType: id::SECBUFFER_TOKEN,
            pvBuffer: input.as_mut_ptr().cast(),
        }];
        let in_desc = id::SecBufferDesc {
            ulVersion: id::SECBUFFER_VERSION,
            cBuffers: 1,
            pBuffers: ins.as_mut_ptr(),
        };
        let mut outs = [id::SecBuffer {
            cbBuffer: 0,
            BufferType: id::SECBUFFER_TOKEN,
            pvBuffer: null_mut(),
        }];
        let mut out_desc = id::SecBufferDesc {
            ulVersion: id::SECBUFFER_VERSION,
            cBuffers: 1,
            pBuffers: outs.as_mut_ptr(),
        };
        let mut attrs = 0u32;
        // SAFETY: valid credential / context; descriptors outlive the call.
        let s = unsafe {
            id::AcceptSecurityContext(
                &raw const self.cred,
                if self.started {
                    &raw const self.ctx
                } else {
                    null()
                },
                &raw const in_desc,
                id::ASC_REQ_ALLOCATE_MEMORY | id::ASC_REQ_CONNECTION,
                id::SECURITY_NATIVE_DREP,
                &raw mut self.ctx,
                &raw mut out_desc,
                &raw mut attrs,
                null_mut(),
            )
        };
        self.started = true;
        let out = if outs[0].pvBuffer.is_null() {
            Vec::new()
        } else {
            // SAFETY: SSPI-allocated `cbBuffer` bytes, freed right after.
            let v = unsafe {
                std::slice::from_raw_parts(outs[0].pvBuffer.cast::<u8>(), outs[0].cbBuffer as usize)
            }
            .to_vec();
            // SAFETY: SSPI-allocated, freed once.
            unsafe { id::FreeContextBuffer(outs[0].pvBuffer) };
            v
        };
        assert!(
            s == SEC_E_OK || s == SEC_I_CONTINUE_NEEDED,
            "AcceptSecurityContext: {s:#x}"
        );
        (s == SEC_E_OK, out)
    }
}

impl Drop for Acceptor {
    fn drop(&mut self) {
        // SAFETY: handles created above, freed once.
        unsafe {
            if self.started {
                id::DeleteSecurityContext(&raw const self.ctx);
            }
        }
        // SAFETY: as above.
        unsafe { id::FreeCredentialsHandle(&raw const self.cred) };
    }
}

/// One request as an authenticating server saw it.
#[derive(Debug, Clone)]
struct Leg {
    body: String,
    /// Credentials it carried.
    authorized: bool,
}

pub(super) struct Head {
    line: String,
    fields: Vec<(String, String)>,
}

impl Head {
    /// A field's value (`name` lowercase).
    pub(super) fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.0 == name)
            .map(|f| f.1.as_str())
    }
}

/// Read a head (and its `Content-Length` body) from `conn`. A request that
/// expects `100 Continue` gets it first, unless `decline` says to answer
/// without the body (`None` body: it was never sent).
pub(super) fn read_request(
    conn: &mut TcpStream,
    buf: &mut Vec<u8>,
    decline: impl Fn(&Head) -> bool,
) -> Option<(Head, Option<Vec<u8>>)> {
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut chunk = [0u8; 4096];
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let text = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let line = lines.next().unwrap_or_default().to_owned();
    let fields: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len: usize = fields
        .iter()
        .find(|f| f.0 == "content-length")
        .and_then(|f| f.1.parse().ok())
        .unwrap_or(0);
    let head = Head { line, fields };
    if head.field("expect") == Some("100-continue") {
        if decline(&head) {
            buf.drain(..end);
            return Some((head, None));
        }
        conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").ok()?;
    }
    while buf.len() < end + len {
        let mut chunk = [0u8; 4096];
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = buf[end..end + len].to_vec();
    buf.drain(..end + len);
    Some((head, Some(body)))
}

/// A server that wants `Negotiate` with `status` (`407`: as a forwarding proxy)
/// and answers `ok <request line> <body>` once authenticated, then closes
/// the connection (so the next request starts a fresh one).
fn negotiate_server(status: u16) -> (u16, Arc<Mutex<Vec<Leg>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let legs = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&legs);
    let (ask, answer) = if status == 407 {
        ("Proxy-Authenticate", "proxy-authorization")
    } else {
        ("WWW-Authenticate", "authorization")
    };
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut acceptor = Acceptor::new();
            let mut buf = Vec::new();
            let token_of = |head: &Head| {
                head.field(answer)
                    .and_then(|v| v.strip_prefix("Negotiate "))
                    .and_then(|t| unbase64(t.as_bytes()))
            };
            // Like http.sys: an unauthenticated request is declined before
            // its body is read.
            while let Some((head, body)) =
                read_request(&mut conn, &mut buf, |h| token_of(h).is_none())
            {
                let token = token_of(&head);
                // A declined body was never sent: the connection is done after the reply.
                let owed = body.is_none();
                let body = body.unwrap_or_default();
                seen.lock().expect("legs").push(Leg {
                    body: String::from_utf8_lossy(&body).into_owned(),
                    authorized: token.is_some(),
                });
                let reply = match token {
                    None => format!(
                        "HTTP/1.1 {status} No\r\n{ask}: Negotiate\r\nContent-Length: 0\r\n\r\n"
                    ),
                    Some(t) => {
                        let (accepted, out) = acceptor.step(&t);
                        if accepted {
                            let text =
                                format!("ok {} {}", head.line, String::from_utf8_lossy(&body));
                            format!(
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
                                text.len()
                            )
                        } else {
                            format!(
                                "HTTP/1.1 {status} No\r\n{ask}: Negotiate {}\r\nContent-Length: 0\r\n\r\n",
                                base64(&out)
                            )
                        }
                    }
                };
                if conn.write_all(reply.as_bytes()).is_err()
                    || reply.contains("Connection: close")
                    || owed
                {
                    break;
                }
            }
        }
    });
    (port, legs)
}

fn bodies(legs: &Mutex<Vec<Leg>>) -> Vec<String> {
    legs.lock()
        .expect("legs")
        .drain(..)
        .map(|l| l.body)
        .collect()
}

/// A server's `Negotiate` challenge is answered with the user's
/// credentials on the same connection: the first contact sends a small
/// body unauthenticated once, the NTLM negotiation leg without it, the
/// final leg with it; a fresh connection later answers up front (body
/// once). A large body on first contact waits for the server's go-ahead
/// (`Expect: 100-continue`): the challenge comes first and the body goes
/// out once, with the leg that authenticates.
#[test]
fn server_negotiate_ntlm_legs() {
    let (port, legs) = negotiate_server(401);
    let c = super::native();
    let url = format!("http://127.0.0.1:{port}/x");
    rt::run(async {
        for want in [&["abc", "", "abc"][..], &["", "abc"]] {
            let r = c.send(Request::post(&url).body("abc")).await.expect("send");
            assert_eq!(r.status, 200, "authenticated");
            assert_eq!(&*r.text().await.expect("body"), "ok POST /x HTTP/1.1 abc");
            assert_eq!(bodies(&legs), want);
        }
    });
    let (port, legs) = negotiate_server(401);
    let url = format!("http://127.0.0.1:{port}/big");
    let big = "b".repeat(100 << 10);
    rt::run(async {
        let t = std::time::Instant::now();
        for want in [&["", "", big.as_str()][..], &["", big.as_str()]] {
            let r = c
                .send(Request::post(&url).body(big.clone()))
                .await
                .expect("send");
            assert_eq!(r.status, 200, "authenticated");
            assert_eq!(bodies(&legs), want);
        }
        // The challenge arrived at once: no expectation timeout was waited out.
        assert!(
            t.elapsed() < Duration::from_millis(900),
            "{:?}",
            t.elapsed()
        );
    });
    // Autologon::Never: the challenge goes to the caller.
    let never = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .autologon(crate::Autologon::Never)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let r = rt::run(never.send(Request::get(&url))).expect("send");
    assert_eq!(r.status, 401);
    assert!(legs.lock().expect("legs").iter().all(|l| !l.authorized));
}

/// Plain `http://` through an explicit proxy goes in absolute form, and the
/// proxy's `407` is answered like a server's `401`.
#[test]
fn forward_proxy_absolute_form_with_negotiate() {
    let (port, legs) = negotiate_server(407);
    let c = Client::builder()
        .proxy(
            crate::ProxyOptions::custom(Some(&format!("127.0.0.1:{port}")), None, None)
                .expect("proxy"),
        )
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    rt::run(async {
        for want in [&["data", "", "data"][..], &["", "data"]] {
            let r = c
                .send(Request::post("http://net-proxy.invalid/p?q").body("data"))
                .await
                .expect("send");
            assert_eq!(
                &*r.text().await.expect("body"),
                "ok POST http://net-proxy.invalid/p?q HTTP/1.1 data"
            );
            assert_eq!(bodies(&legs), want);
        }
    });
}

/// WebSocket (and TLS) origins get a `CONNECT` tunnel; a `407` on it is
/// answered on the same connection before the upgrade goes through.
#[test]
fn connect_tunnel_with_proxy_negotiate() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        let mut acceptor = Acceptor::new();
        let mut buf = Vec::new();
        // The tunnel, authenticated.
        loop {
            let (head, _) = read_request(&mut conn, &mut buf, |_| false).expect("CONNECT");
            log.lock().expect("log").push(head.line.clone());
            let token = head
                .fields
                .iter()
                .find(|f| f.0 == "proxy-authorization")
                .and_then(|f| f.1.strip_prefix("Negotiate "))
                .and_then(|t| unbase64(t.as_bytes()));
            let reply = match token.map(|t| acceptor.step(&t)) {
                None => {
                    "HTTP/1.1 407 No\r\nProxy-Authenticate: Negotiate\r\nContent-Length: 0\r\n\r\n"
                        .to_owned()
                }
                Some((false, out)) => format!(
                    "HTTP/1.1 407 No\r\nProxy-Authenticate: Negotiate {}\r\nContent-Length: 0\r\n\r\n",
                    base64(&out)
                ),
                Some((true, _)) => "HTTP/1.1 200 Connection established\r\n\r\n".to_owned(),
            };
            conn.write_all(reply.as_bytes()).expect("reply");
            if reply.starts_with("HTTP/1.1 200") {
                break;
            }
        }
        // Inside the tunnel: the upgrade, answered as the origin.
        let (head, _) = read_request(&mut conn, &mut buf, |_| false).expect("upgrade");
        log.lock().expect("log").push(head.line.clone());
        let key = head
            .fields
            .iter()
            .find(|f| f.0 == "sec-websocket-key")
            .map(|f| f.1.clone())
            .expect("key");
        let accept = super::super::ws::accept_key(key.as_bytes()).expect("sha1");
        let reply = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        conn.write_all(reply.as_bytes()).expect("101");
        let _ = conn.read(&mut [0u8; 64]);
    });
    let c = Client::builder()
        .proxy(
            crate::ProxyOptions::custom(Some(&format!("127.0.0.1:{port}")), None, None)
                .expect("proxy"),
        )
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let ws = rt::run(c.connect_ws(Request::get("ws://net-tunnel.invalid/chat"))).expect("upgrade");
    drop(ws);
    let lines = seen.lock().expect("log").clone();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines[..3]
            .iter()
            .all(|l| l == "CONNECT net-tunnel.invalid:80 HTTP/1.1"),
        "{lines:?}"
    );
    assert_eq!(lines[3], "GET /chat HTTP/1.1");
}
