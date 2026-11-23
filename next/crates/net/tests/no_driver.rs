//! A request made where nobody drives the epoll set fails with an error, not a panic or a hang.
//!
//! Its own process: any concurrent `rt::block_on` would claim the set for everyone.

#![cfg(target_os = "linux")]

use std::{
    future::Future,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use net::{
    Client, Config, Kind, Request,
    testing::{MockTransport, Reply},
};

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// A plain park executor: not rt's, so the epoll set has no driver.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park();
    }
}

#[test]
fn a_refused_timer_is_an_error() {
    let mock = MockTransport::new();
    mock.push(Reply::hang())
        .push(Reply::new(200).chunk("a").pending());
    let client = Client::with_transport(Config::default(), mock);
    let request = Request::get("http://a.test/").expect("request");
    let error = block_on(client.send(request)).expect_err("a hung head needs a timer");
    assert_eq!(error.kind, Kind::Unsupported);
    assert_eq!(error.ctx, "timer");

    // A body that never waits needs no timer; one that waits fails the read, once.
    let request = Request::get("http://a.test/").expect("request");
    let response = block_on(client.send(request)).expect("an answered head needs no timer");
    let mut body = response.body;
    let mut next = || {
        block_on(std::future::poll_fn(|cx| {
            futures_core::Stream::poll_next(std::pin::Pin::new(&mut body), cx)
        }))
    };
    assert!(next().expect("chunk").is_ok());
    let error = next()
        .expect("error")
        .expect_err("the idle clock needs a timer");
    assert_eq!((error.kind, error.ctx), (Kind::Unsupported, "timer"));
    assert!(next().is_none());
}
