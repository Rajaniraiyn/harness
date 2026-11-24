//! The same SDK on tokio's multi-thread runtime: one HTTP request through `net::Client` and
//! an echo-provider `Turn`, each in its own task.
//!
//! On Linux the runtime also drives rt's epoll set: it claims the set before any rt object
//! exists and one task wraps the set's fd in `AsyncFd` (SPEC §C.1). On Windows and Apple the
//! OS calls rt back itself and nothing else is needed.
//!
//! Run with `cargo run --example tokio [URL]` (default `https://example.com`).

#![expect(clippy::print_stdout, reason = "an example reports on stdout")]

use harness::{
    agent::{Agent, Conversation, Message, TurnEvent, echo::Echo},
    net::{Client, Config, Request},
    next,
};

/// Dispatches rt's callbacks whenever its epoll fd is readable, for the runtime's life.
#[cfg(any(target_os = "linux", target_os = "android"))]
async fn drive(driver: &'static harness::rt::epoll::Driver) -> std::io::Result<()> {
    use std::num::NonZeroU32;
    use tokio::io::{Interest, unix::AsyncFd};

    const BUDGET: NonZeroU32 = NonZeroU32::new(64).expect("64 is not zero");
    // SAFETY: the epoll fd belongs to a `&'static Driver`: it is never closed, so it
    // outlives the `AsyncFd` and its registration.
    let fd = unsafe { AsyncFd::register_with_interest(driver.fd(), Interest::READABLE)? };
    loop {
        let mut readiness = fd.readable().await?;
        if driver.dispatch(BUDGET) < BUDGET.get() {
            // Drained: only now may the edge-triggered readiness clear.
            readiness.clear_ready();
        } else {
            // The budget ran out with events possibly left: let other tasks run, then go on.
            tokio::task::yield_now().await;
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://example.com".to_owned());
    // Claim before creating any rt object: without a driver they fail fast.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let driver = harness::rt::epoll::claim().ok_or("another party drives rt's epoll set")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        tokio::spawn(drive(driver));

        // Streams are plain `Send + 'static` values: spawn them like any future.
        let turn = tokio::spawn(async {
            let mut turn = Agent::new(Echo).turn(Conversation::default(), Message::user("hello"));
            let mut answer = String::new();
            while let Some(event) = next(&mut turn).await {
                if let TurnEvent::Text(text) = event? {
                    answer.push_str(&text);
                }
            }
            Ok::<_, harness::agent::Error>(answer)
        });
        let get = tokio::spawn(async move {
            let client = Client::new(Config::default())?;
            let response = client.send(Request::get(url.as_str())?).await?;
            let status = response.status;
            let mut body = response.body;
            let mut length = 0;
            while let Some(chunk) = next(&mut body).await {
                length += chunk?.len();
            }
            Ok::<_, harness::net::Error>((status, length))
        });
        println!("echo turn: {}", turn.await??);
        let (status, length) = get.await??;
        println!("GET: {status}, {length} bytes");
        Ok(())
    })
}
