//! QUIC companion to the shared loopback TLS origin.

use std::{
    net::SocketAddr,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};

use bytes::{Buf, Bytes, BytesMut};
use quinn::{Endpoint, crypto::rustls::QuicServerConfig};

pub(crate) struct Origin {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Origin {
    pub(crate) fn start() -> Self {
        let (ready, addr) = mpsc::sync_channel(1);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("HTTP/3 fixture runtime")
                .block_on(async move {
                    let (_, config) = super::server::tls();
                    let mut config = (*config).clone();
                    config.alpn_protocols = vec![b"h3".to_vec()];
                    let crypto = QuicServerConfig::try_from(config).expect("QUIC TLS config");
                    let endpoint = Endpoint::server(
                        quinn::ServerConfig::with_crypto(Arc::new(crypto)),
                        SocketAddr::from(([127, 0, 0, 1], 0)),
                    )
                    .expect("bind QUIC loopback");
                    ready
                        .send(endpoint.local_addr().expect("QUIC loopback address"))
                        .expect("publish QUIC loopback address");
                    let mut tasks = tokio::task::JoinSet::new();
                    tokio::pin!(stopped);
                    loop {
                        tokio::select! {
                            _ = &mut stopped => break,
                            Some(incoming) = endpoint.accept() => {
                                tasks.spawn(async move {
                                    if let Ok(connection) = incoming.await {
                                        let _ = serve(connection).await;
                                    }
                                });
                            }
                            _ = tasks.join_next(), if !tasks.is_empty() => {}
                        }
                    }
                    endpoint.close(0u8.into(), b"done");
                    tasks.shutdown().await;
                });
        });
        Self {
            addr: addr.recv().expect("QUIC fixture started"),
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

type TestError = Box<dyn std::error::Error + Send + Sync>;

async fn serve(connection: quinn::Connection) -> Result<(), TestError> {
    let mut h3 = ::h3::server::Connection::new(h3_quinn::Connection::new(connection)).await?;
    let mut streams = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = h3.accept() => match accepted? {
                Some(resolver) => { streams.spawn(reply(resolver)); }
                None => break,
            },
            _ = streams.join_next(), if !streams.is_empty() => {}
        }
    }
    Ok(())
}

async fn reply(
    resolver: ::h3::server::RequestResolver<h3_quinn::Connection, Bytes>,
) -> Result<(), TestError> {
    let (request, mut stream) = resolver.resolve_request().await?;
    let mut body = BytesMut::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        let n = chunk.remaining();
        body.extend_from_slice(&chunk.copy_to_bytes(n));
    }
    if request.uri().path() != "/echo" {
        body.extend((0..251u8).cycle().take(1 << 20));
    }
    let mut response = http::Response::builder().header("content-length", body.len());
    if request.uri().path() == "/clear-alt" {
        response = response.header("alt-svc", "clear");
    }
    let response = response.body(())?;
    stream.send_response(response).await?;
    stream.send_data(body.freeze()).await?;
    stream.finish().await?;
    Ok(())
}
