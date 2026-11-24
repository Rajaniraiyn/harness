//! WebSocket baseline: tokio-tungstenite on tokio multi-thread [+ tokio-rustls].

use bench::{Sizes, WS_MSG};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

async fn echo(stream: impl AsyncRead + AsyncWrite + Unpin, url: &str, n: usize) {
    let (mut ws, _) = tokio_tungstenite::client_async(url, stream)
        .await
        .expect("handshake");
    let msg = Message::Binary(bytes::Bytes::from_static(WS_MSG));
    bench::ws_rounds(n, async || {
        ws.send(msg.clone()).await.expect("ws send");
        let echo = ws.next().await.expect("ws open").expect("ws recv");
        assert_eq!(echo, msg, "echo");
    })
    .await;
}

fn main() {
    let args = bench::Args::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        match args.scenario.as_str() {
            "noop" => {}
            "ws" => {
                let (url, addr, tls) = bench::ws_target(&args.arg);
                let tcp = TcpStream::connect(&addr).await.expect("connect");
                tcp.set_nodelay(true).expect("nodelay");
                let n = Sizes::from_args().ws;
                if tls {
                    let name = "127.0.0.1".try_into().expect("server name");
                    let tls = tokio_rustls::TlsConnector::from(bench::tls::insecure())
                        .connect(name, tcp)
                        .await
                        .expect("tls");
                    echo(tls, &url, n).await;
                } else {
                    echo(tcp, &url, n).await;
                }
            }
            other => bench::unsupported(other),
        }
    });
}
