//! Deterministic simulation tests: the client over a scripted transport
//! inside `rt::sim`, on virtual time (net-core.md §8 properties 5, 9, 10).

use std::sync::Arc;
use std::time::Duration;

use crate::http::header::ALT_SVC;
use crate::http::{HeaderMap, HeaderValue, StatusCode, Version};
use bytes::Bytes;
use rt::sim::Sim;

use crate::fake::Fake;
use crate::transport::{ChunkSender, Connection, Head, HeadInfo, Prepared, Transport};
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

/// What the Alt-Svc policy should decide, restated: one origin's
/// advertisement and penalty.
#[derive(Clone, Copy, Default)]
struct Origin {
    advertised_until: Duration,
    broken_until: Duration,
    strikes: u32,
}

impl Origin {
    fn wants_h3(&self, now: Duration) -> bool {
        self.advertised_until > now && self.broken_until <= now
    }

    fn answered(
        &mut self,
        sent: Duration,
        now: Duration,
        h3: bool,
        version: Version,
        dialed: bool,
    ) {
        if h3 && version == Version::Http3 {
            (self.broken_until, self.strikes) = (Duration::ZERO, 0);
        } else if h3 && dialed && (self.strikes == 0 || self.broken_until <= sent) {
            self.strikes += 1;
            self.broken_until = now + crate::altsvc::penalty(self.strikes);
        }
    }
}

/// Servers that advertise, withdraw and lose HTTP/3 (UDP blocked) at
/// random, requests that overlap, minutes to days in between: every request
/// asks for HTTP/3 exactly when the model says so.
#[test]
fn alt_svc_follows_the_model() {
    const HOSTS: usize = 3;
    let mut tried = 0;
    for seed in 0..SEEDS {
        let sim = Sim::new(seed).time_limit(Duration::from_hours(24 * 3650));
        let fake = Fake::learning();
        let c = client(&fake, None);
        let mut state = seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut below = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) % n
        };
        tried += sim.block_on(async {
            let mut model = [Origin::default(); HOSTS];
            let mut udp = [true; HOSTS];
            let mut tried = 0;
            for step in 0..150 {
                let scale = [1, 60, 3600, 86_400][below(4) as usize];
                rt::sleep(Duration::from_secs(below(40) * scale)).await;
                let h = below(HOSTS as u64) as usize;
                if below(5) == 0 {
                    udp[h] = !udp[h];
                }
                // Overlapping requests: all decided now, answered in turn.
                let sent = rt::now().since_origin();
                let want = model[h].wants_h3(sent);
                let mut running = Vec::new();
                for _ in 0..=below(3) {
                    let c = c.clone();
                    running.push(rt::spawn(async move {
                        c.send(Request::get(format!("https://h{h}.test/"))).await
                    }));
                }
                let mut exchanges = Vec::new();
                for _ in &running {
                    exchanges.push(accept(&fake).await);
                }
                for (prepared, tx) in exchanges {
                    assert_eq!(prepared.h3, want, "seed {seed} step {step} h{h}");
                    tried += u32::from(want);
                    // Some answers outlast a penalty that began meanwhile.
                    let slow = [1, 1, 1, 400][below(4) as usize];
                    rt::sleep(Duration::from_millis(below(3000) * slow)).await;
                    let version = if prepared.h3 && udp[h] {
                        Version::Http3
                    } else {
                        Version::Http2
                    };
                    let info = HeadInfo {
                        connection: [Connection::Dialed, Connection::Pooled]
                            [usize::from(below(4) == 0)],
                        ..HeadInfo::default()
                    };
                    let mut headers = HeaderMap::new();
                    let ma = below(200_000);
                    let field = match below(6) {
                        0 => Some("clear".to_owned()),
                        1 | 2 => Some(format!("h3=\":443\"; ma={ma}")),
                        3 => Some("h2=\":443\"".to_owned()),
                        _ => None,
                    };
                    if let Some(f) = &field {
                        headers.append(
                            ALT_SVC,
                            HeaderValue::from_bytes(f.as_bytes()).expect("a field"),
                        );
                    }
                    let dialed = info.connection == Connection::Dialed;
                    tx.respond_with(
                        Head::with_status(StatusCode::OK, headers, Some(version)),
                        info,
                    );
                    tx.close();
                    // Its request (any of `running`) takes the head at this instant.
                    let now = rt::now().since_origin();
                    rt::sleep(Duration::from_millis(1)).await;
                    model[h].answered(sent, now, prepared.h3, version, dialed);
                    match field.as_deref() {
                        Some(f) if f.starts_with("h3") => {
                            model[h].advertised_until = now + Duration::from_secs(ma);
                        }
                        Some(_) => model[h].advertised_until = Duration::ZERO,
                        None => {}
                    }
                }
                for request in running {
                    request.await.expect("a response");
                }
            }
            tried
        });
    }
    assert!(tried > 1000, "HTTP/3 was asked for only {tried} times");
}
