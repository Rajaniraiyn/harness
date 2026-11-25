//! The Winsock stack under a multi-thread executor: one shared `Client`, many tasks on a
//! work-stealing pool, so every future is polled, woken and dropped from several threads
//! (the SDK has no runtime of its own; the embedder's executor is the only concurrency).
//! Requests complete, are cancelled at every depth, and the client is dropped while
//! operations are still in flight.
#![cfg(all(windows, feature = "winsock"))]

#[expect(
    dead_code,
    reason = "the shared server exposes fixtures used by other test binaries"
)]
mod support;

use std::{
    future::poll_fn,
    pin::Pin,
    sync::{Mutex, MutexGuard, PoisonError},
    task::Poll,
};

use futures::{
    executor::ThreadPool,
    future::{Either, join_all, select},
    task::SpawnExt,
};
use futures_core::Stream;
use net::{Client, Config, Proxy, Request};
use support::server;

const TASKS: usize = 64;
const ROUNDS: usize = 40;
/// Rounds of the tests whose cancellations close their sockets: each round opens new
/// connections, and the OS's ephemeral ports and `TIME_WAIT` entries are finite.
const CHURN_ROUNDS: usize = 10;

/// The tests run one at a time: together their connection bursts would overflow the
/// loopback server's accept backlog, which refuses connections (an environment limit, not
/// the client under test).
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

fn client() -> Client {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    Client::new(config).expect("Winsock client")
}

fn pool() -> ThreadPool {
    ThreadPool::builder()
        .pool_size(16)
        .create()
        .expect("thread pool")
}

async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Pending for `polls` polls, each re-scheduled at once: the executor may resume the task
/// on another worker every time.
async fn yields(polls: usize) {
    let mut left = polls;
    poll_fn(|cx| {
        if left == 0 {
            return Poll::Ready(());
        }
        left -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Runs `task(client, index)` as `TASKS` tasks on the pool, all sharing one client.
fn run<F, Fut>(client: &Client, task: F)
where
    F: Fn(Client, usize) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let pool = pool();
    let handles: Vec<_> = (0..TASKS)
        .map(|i| {
            pool.spawn_with_handle(task(client.clone(), i))
                .expect("spawn")
        })
        .collect();
    testkit::block_on(join_all(handles));
}

#[test]
fn many_tasks_share_one_client() {
    let _serial = serial();
    let url = server::start().url("/bytes?n=20000&tag=winsock_conc_get");
    run(&client(), move |client, _| {
        let url = url.clone();
        async move {
            for _ in 0..ROUNDS {
                let response = client
                    .send(Request::get(url.as_str()).expect("request"))
                    .await
                    .expect("response");
                let mut body = response.body;
                let mut len = 0;
                while let Some(chunk) = next(&mut body).await {
                    len += chunk.expect("body").len();
                }
                assert_eq!(len, 20_000);
            }
        }
    });
}

#[test]
fn requests_cancelled_at_every_depth_leave_the_client_working() {
    let _serial = serial();
    let origin = server::start();
    let (small, big) = (
        origin.url("/small?tag=winsock_conc_cancel"),
        origin.url("/bytes?n=1048576&chunked=1&tag=winsock_conc_cancel"),
    );
    let client = client();
    run(&client, move |client, i| {
        let (small, big) = (small.clone(), big.clone());
        async move {
            for round in 0..CHURN_ROUNDS {
                let url = if (i + round) % 3 == 0 { &big } else { &small };
                let request = Box::pin(client.send(Request::get(url.as_str()).expect("request")));
                // Dropped after a few polls: before the head, or a poll later.
                match select(request, Box::pin(yields((i * 7 + round) % 9))).await {
                    Either::Left((response, _)) => {
                        let mut body = response.expect("response").body;
                        // Read a little, or all of it, or none: then drop the body.
                        for _ in 0..(i + round) % 4 {
                            if next(&mut body).await.is_none() {
                                break;
                            }
                        }
                    }
                    Either::Right(((), request)) => drop(request),
                }
            }
        }
    });
    // The client still serves after all of it.
    let url = origin.url("/small?tag=winsock_conc_after");
    testkit::block_on(async {
        let response = client
            .send(Request::get(url.as_str()).expect("request"))
            .await
            .expect("response");
        assert_eq!(response.status.get(), 200);
    });
}

#[test]
fn clients_dropped_while_requests_are_in_flight() {
    let _serial = serial();
    let url = server::start().url("/bytes?n=1048576&chunked=1&tag=winsock_conc_drop");
    let pool = pool();
    for round in 0..CHURN_ROUNDS {
        let client = client();
        let handles: Vec<_> = (0..TASKS / 2)
            .map(|i| {
                let (client, url) = (client.clone(), url.clone());
                pool.spawn_with_handle(async move {
                    let request =
                        Box::pin(client.send(Request::get(url.as_str()).expect("request")));
                    if let Either::Left((Ok(response), _)) =
                        select(request, Box::pin(yields(i % 5))).await
                    {
                        let mut body = response.body;
                        let _ = next(&mut body).await;
                    }
                })
                .expect("spawn")
            })
            .collect();
        // Every task finishes; the last client reference goes with the last task.
        drop(client);
        testkit::block_on(join_all(handles));
        let _ = round;
    }
}
