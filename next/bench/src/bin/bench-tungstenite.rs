//! WebSocket baseline: tungstenite (blocking) over std `TcpStream` [+ rustls].

use std::io::{Read, Write};
use std::net::TcpStream;

use bench::{Sizes, WS_MSG};
use tungstenite::Message;

fn echo(stream: impl Read + Write, url: &str, n: usize) {
    let (mut ws, _) = tungstenite::client(url, stream).expect("handshake");
    let msg = Message::Binary(bytes::Bytes::from_static(WS_MSG));
    pollster::block_on(bench::ws_rounds(n, async || {
        ws.send(msg.clone()).expect("ws send");
        assert_eq!(ws.read().expect("ws recv"), msg, "echo");
    }));
}

fn main() {
    let args = bench::Args::parse();
    match args.scenario.as_str() {
        "noop" => {}
        "ws" => {
            let (url, addr, tls) = bench::ws_target(&args.arg);
            let tcp = TcpStream::connect(&addr).expect("connect");
            tcp.set_nodelay(true).expect("nodelay");
            let n = Sizes::from_args().ws;
            if tls {
                let name = "127.0.0.1".try_into().expect("server name");
                let conn =
                    rustls::ClientConnection::new(bench::tls::insecure(), name).expect("tls");
                echo(rustls::StreamOwned::new(conn, tcp), &url, n);
            } else {
                echo(tcp, &url, n);
            }
        }
        other => bench::unsupported(other),
    }
}
