//! HTTP end to end on the platform's own stack, against a loopback server
//! written here (`std::net`, one thread per connection). On Linux each test
//! skips when the host has no libcurl.
#![cfg(not(miri))]
#![expect(clippy::unwrap_used, reason = "tests")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use bytes::Bytes;
use net::{Client, NetError, Request, Response, TimeoutPhase};

type Peer = BufReader<TcpStream>;

/// A loopback server: `handle` runs per connection on its own thread, with
/// how many there were before.
fn serve(handle: impl Fn(Peer, usize) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        std::thread::scope(|s| {
            for (i, conn) in listener.incoming().enumerate() {
                let handle = &handle;
                s.spawn(move || handle(BufReader::new(conn.unwrap()), i));
            }
        });
    });
    format!("http://127.0.0.1:{port}")
}

/// A request's head; empty at the end of the connection.
fn read_head(r: &mut Peer) -> String {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if !matches!(r.read_line(&mut head), Ok(1..)) {
            return String::new();
        }
    }
    head.to_ascii_lowercase()
}

/// `None`: this host has no stack.
async fn send(client: &Client, req: Request) -> Option<Result<Response, NetError>> {
    match client.send(req).await {
        Err(NetError::Unsupported(_)) if cfg!(target_os = "linux") => None,
        sent => Some(sent),
    }
}

fn client() -> Client {
    Client::builder().build().unwrap()
}

/// Header bytes are not text of any encoding, a name may repeat, and there
/// may be many of them.
#[test]
fn a_head_arrives_as_sent() {
    let long = "y".repeat(20_000);
    let head =
        format!("HTTP/1.1 404 No\r\nX-Long: {long}\r\nX-Empty:\r\nX-Two: 1\r\nX-Two:  2 \r\n");
    let url = serve(move |mut r, _| {
        read_head(&mut r);
        let mut all = head.clone().into_bytes();
        all.extend_from_slice(b"X-Bytes: caf\xe9 \x81\r\nContent-Length: 2\r\n\r\nhi");
        r.get_mut().write_all(&all).unwrap();
    });
    rt::run(async {
        let Some(sent) = send(&client(), Request::get(url)).await else {
            return;
        };
        let r = sent.unwrap();
        assert_eq!(r.status.as_u16(), 404);
        assert_eq!(r.headers.get("x-long").unwrap().as_bytes().len(), 20_000);
        assert_eq!(r.headers.get("x-empty").unwrap(), "");
        assert_eq!(r.headers.get_all("x-two").count(), 2);
        if !cfg!(target_vendor = "apple") {
            assert!(r.headers.get_all("x-two").eq(["1", "2"]));
            let bytes = r.headers.get("x-bytes").unwrap().as_bytes();
            assert_eq!(bytes, b"caf\xe9 \x81");
        }
        assert_eq!(r.text().await.unwrap(), "hi");
    });
}

/// What a packed body is unpacked, its head describes what is read.
#[test]
fn a_packed_body_is_unpacked() {
    let text = "some words, ".repeat(5000);
    let Some(packed) = net::pack(text.as_bytes(), "gzip") else {
        return;
    };
    let url = serve(move |mut r, _| {
        assert!(read_head(&mut r).contains("gzip"));
        let len = packed.len();
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {len}\r\n\r\n");
        r.get_mut().write_all(head.as_bytes()).unwrap();
        r.get_mut().write_all(&packed).unwrap();
    });
    rt::run(async {
        let Some(sent) = send(&client(), Request::get(url)).await else {
            return;
        };
        let r = sent.unwrap();
        assert!(!r.headers.contains_key("content-encoding"));
        assert_eq!(r.text().await.unwrap(), text);
    });
}

/// Credentials, whatever their name, stay with the origin they are for.
#[test]
fn credentials_do_not_follow_to_another_origin() {
    let (tx, rx) = mpsc::channel();
    let other = serve(move |mut r, _| {
        tx.send(read_head(&mut r)).unwrap();
        let _ = write!(r.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    });
    let (at_home, home) = mpsc::channel();
    let url = serve(move |mut r, _| {
        loop {
            let head = read_head(&mut r);
            let to = match head.split(' ').nth(1) {
                Some("/a") => "/b",
                Some("/b") => &other,
                _ => return,
            };
            at_home.send(head).unwrap();
            let _ = write!(
                r.get_mut(),
                "HTTP/1.1 307 Go\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
            );
        }
    });
    let req = Request::get(format!("{url}/a"))
        .header("authorization", "Bearer s3cret")
        .and_then(|r| r.header("x-api-key", "s3cret"))
        .and_then(|r| r.secret_header("x-mine", "s3cret"))
        .and_then(|r| r.header("x-plain", "kept"));
    rt::run(async {
        let Some(sent) = send(&client(), req.unwrap()).await else {
            return;
        };
        assert_eq!(sent.unwrap().status.as_u16(), 200);
    });
    let Ok(first) = home.try_recv() else { return };
    for head in [first, home.try_recv().unwrap()] {
        assert_eq!(head.matches("s3cret").count(), 3, "{head}");
    }
    let away = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(away.contains("x-plain: kept"), "{away}");
    assert!(!away.contains("s3cret"), "{away}");
}

/// A kept connection that closes in the face of the next request says
/// nothing about it: it goes out again on a new one.
#[test]
fn a_request_survives_a_stale_connection() {
    let url = serve(|mut r, i| {
        while !read_head(&mut r).is_empty() {
            write!(
                r.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{i}"
            )
            .unwrap();
            if i == 0 {
                read_head(&mut r);
                return;
            }
        }
    });
    let c = client();
    rt::run(async {
        for want in ["0", "1", "1"] {
            let Some(sent) = send(&c, Request::get(&url)).await else {
                return;
            };
            assert_eq!(sent.unwrap().text().await.unwrap(), want);
        }
    });
}

/// Bytes that say when nobody holds them any more.
struct Told(Vec<u8>, mpsc::Sender<()>);

impl AsRef<[u8]> for Told {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Told {
    fn drop(&mut self) {
        let _ = self.1.send(());
    }
}

/// A body goes out whole, also over a redirect that keeps it, and what is
/// answered at length does not hold on to what was asked.
#[test]
fn a_body_is_sent_and_let_go_of() {
    const LEN: usize = 3 << 20;
    let asked = AtomicUsize::new(0);
    let (go_on, goes_on) = mpsc::channel::<()>();
    let goes_on = std::sync::Mutex::new(goes_on);
    let url = serve(move |mut r, _| {
        loop {
            let head = read_head(&mut r);
            if head.is_empty() {
                return;
            }
            let mut body = vec![0; LEN];
            r.read_exact(&mut body).unwrap();
            assert!(body.iter().all(|&b| b == 7), "as it was");
            if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                write!(
                    r.get_mut(),
                    "HTTP/1.1 307 Go\r\nLocation: /b\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
                continue;
            }
            write!(
                r.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nab"
            )
            .unwrap();
            let _ = goes_on.lock().unwrap().recv();
            write!(r.get_mut(), "cd").unwrap();
        }
    });
    let (tx, let_go) = mpsc::channel();
    let body = Bytes::from_owner(Told(vec![7; LEN], tx));
    rt::run(async {
        let req = Request::post(url).body(body);
        let Some(sent) = send(&client(), req).await else {
            return;
        };
        let r = sent.unwrap();
        if cfg!(windows) {
            let_go.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        go_on.send(()).unwrap();
        assert_eq!(r.text().await.unwrap(), "abcd");
    });
}

/// An answer before the request's body was taken, on a connection that ends
/// with it.
#[test]
fn an_answer_may_come_early() {
    let url = serve(|mut r, _| {
        read_head(&mut r);
        write!(
            r.get_mut(),
            "HTTP/1.1 413 Too much\r\nContent-Length: 2\r\n\r\nno"
        )
        .unwrap();
        // (All of it, or closing would reset the connection.)
        let _ = r.get_ref().shutdown(std::net::Shutdown::Write);
        let _ = std::io::copy(&mut r, &mut std::io::sink());
    });
    rt::run(async {
        for _ in 0..20 {
            let req = Request::post(&url).body(vec![1u8; 4 << 20]);
            let Some(sent) = send(&client(), req).await else {
                return;
            };
            let r = sent.unwrap();
            assert_eq!(r.status.as_u16(), 413);
            assert_eq!(r.text().await.unwrap(), "no");
        }
    });
}

#[test]
fn a_silent_body_is_given_up() {
    let url = serve(|mut r, _| {
        read_head(&mut r);
        write!(
            r.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab"
        )
        .unwrap();
        let _ = r.read(&mut [0]);
    });
    let c = Client::builder().idle_timeout(Duration::from_millis(300));
    rt::run(async {
        let Some(sent) = send(&c.build().unwrap(), Request::get(url)).await else {
            return;
        };
        let got = sent.unwrap().bytes().await;
        assert_eq!(got, Err(NetError::timeout(TimeoutPhase::Idle)));
    });
}
