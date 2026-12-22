//! Deterministic simulation tests: the client over a scripted transport
//! inside `rt::sim`, on virtual time (net-core.md §8 properties 5, 9, 10).

use std::sync::Arc;
use std::time::Duration;

use crate::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use rt::sim::Sim;

use crate::fake::Fake;
use crate::transport::{ChunkSender, Head, Prepared, Transport};
use crate::{Client, NetError, Request, TimeoutPhase};

const SEEDS: u64 = 64;

/// The next exchange the client starts (polled on virtual time).
async fn accept(fake: &Fake) -> (Prepared, ChunkSender) {
    loop {
        if let Some(x) = fake.take() {
            return x;
        }
        rt::sleep(Duration::from_millis(1)).await;
    }
}

fn client(fake: &Arc<Fake>, total: Option<Duration>) -> Client {
    let mut o = Client::builder().transport(Arc::clone(fake) as Arc<dyn Transport>);
    if let Some(t) = total {
        o = o.timeout(t);
    }
    o.build().expect("client")
}

/// A head that never comes fails at the total deadline, on virtual time.
#[test]
fn stalled_head_times_out_on_virtual_time() {
    for seed in 0..SEEDS {
        let sim = Sim::new(seed);
        let fake = Fake::new();
        let c = client(&fake, Some(Duration::from_secs(30)));
        let err = sim.block_on(async {
            let server = rt::spawn({
                let fake = Arc::clone(&fake);
                async move {
                    let (_req, tx) = accept(&fake).await;
                    rt::sleep(Duration::from_secs(3600)).await;
                    drop(tx);
                }
            });
            let err = c
                .send(Request::get("http://sim.test/"))
                .await
                .expect_err("deadline");
            server.abort();
            err
        });
        assert!(
            matches!(
                err,
                NetError::Timeout {
                    phase: TimeoutPhase::Total
                }
            ),
            "seed {seed}: {err:?}"
        );
        let at = sim.now().since_origin();
        assert!(
            at >= Duration::from_secs(30) && at < Duration::from_secs(31),
            "seed {seed}: {at:?}"
        );
    }
}

/// One paced SSE run: the events read and the trace hash.
fn paced_sse(seed: u64) -> (Vec<String>, u64) {
    let sim = Sim::new(seed).record(true);
    let fake = Fake::new();
    let c = client(&fake, Some(Duration::from_secs(10)));
    let got = sim.block_on(async {
        let server = rt::spawn({
            let fake = Arc::clone(&fake);
            async move {
                let (_req, tx) = accept(&fake).await;
                tx.respond(Head::with_status(StatusCode::OK, HeaderMap::new(), None));
                for i in 0..20u32 {
                    rt::sleep(Duration::from_millis(u64::from(i % 3) * 50)).await;
                    // Events split across pushes at arbitrary points.
                    let text = format!("id: {i}\ndata: {i}\n\n");
                    let (a, b) = text.as_bytes().split_at(text.len() / 2);
                    tx.push(Bytes::copy_from_slice(a));
                    tx.push(Bytes::copy_from_slice(b));
                }
                tx.close();
            }
        });
        let resp = c
            .send(Request::get("http://sim.test/events"))
            .await
            .expect("head");
        let mut events = resp.events();
        let mut got = Vec::new();
        while let Some(e) = events.next_frame().await {
            got.push(e.expect("event").data_str().expect("utf8").to_owned());
        }
        // Past the 10 s deadline: the completed stream stays as it ended.
        rt::sleep(Duration::from_secs(20)).await;
        assert!(events.next_frame().await.is_none(), "fused");
        assert_eq!(events.decoder().last_event_id(), "19");
        server.await;
        got
    });
    (got, sim.trace().hash())
}

/// SSE events paced by the server arrive in order on every schedule; a
/// body that completes before the deadline outlives it; a seed replays
/// the same run.
#[test]
fn paced_sse_stream_is_schedule_independent() {
    let want: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    for seed in 0..SEEDS {
        assert_eq!(paced_sse(seed).0, want, "seed {seed}");
    }
    assert_eq!(paced_sse(7).1, paced_sse(7).1, "same seed, same trace");
}

/// A sender dropped without an end fails the consumer instead of hanging
/// (the simulator would report a deadlock).
#[test]
fn dropped_sender_fails_the_body() {
    for seed in 0..SEEDS {
        let sim = Sim::new(seed);
        let fake = Fake::new();
        let c = client(&fake, None);
        let res = sim.block_on(async {
            let server = rt::spawn({
                let fake = Arc::clone(&fake);
                async move {
                    let (_req, tx) = accept(&fake).await;
                    tx.respond(Head::with_status(StatusCode::OK, HeaderMap::new(), None));
                    tx.push(&b"partial"[..]);
                    rt::sleep(Duration::from_millis(5)).await;
                    drop(tx);
                }
            });
            let resp = c
                .send(Request::get("http://sim.test/"))
                .await
                .expect("head");
            let r = resp.bytes().await;
            server.await;
            r
        });
        assert!(res.is_err(), "seed {seed}: {res:?}");
    }
}
