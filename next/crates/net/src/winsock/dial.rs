//! RFC 8305 races resolver-ordered addresses, interleaved by family.

use std::{
    future::poll_fn,
    net::SocketAddr,
    sync::Arc,
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;
use rt::{Qos, Timer};

use super::{
    dns, os_error,
    socket::{Done, Link},
};
use crate::{Error, Kind};

const STAGGER: Duration = Duration::from_millis(250);
const MIN_STAGGER: Duration = Duration::from_millis(10);

fn interleave(addrs: Vec<SocketAddr>) -> impl Iterator<Item = SocketAddr> {
    let first_v4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (first, second): (Vec<_>, Vec<_>) =
        addrs.into_iter().partition(|a| a.is_ipv4() == first_v4);
    let mut first = first.into_iter();
    let mut second = second.into_iter();
    let mut preferred = true;
    std::iter::from_fn(move || {
        preferred = !preferred;
        if preferred {
            second.next().or_else(|| first.next())
        } else {
            first.next().or_else(|| second.next())
        }
    })
}

pub(super) async fn connect(host: &str, port: u16, qos: Qos) -> Result<Link, Error> {
    race(dns::resolve(host, port).await?, qos, |addr, wake| {
        Link::connect(addr, qos, wake)
    })
    .await
}

async fn race(
    addrs: Vec<SocketAddr>,
    qos: Qos,
    mut start: impl FnMut(SocketAddr, &Waker) -> std::io::Result<(Link, super::socket::ResultSlot)>,
) -> Result<Link, Error> {
    let mut addrs = interleave(addrs).peekable();
    let mut attempts = Vec::new();
    let mut next_at = Instant::now();
    let mut first_allowed = next_at;
    let mut timer: Option<Delay> = None;
    let mut last_error = Error::new(Kind::Connect, "no address connected");
    poll_fn(|cx| {
        loop {
            let mut index = 0;
            while index < attempts.len() {
                let (_, done): &(_, super::socket::ResultSlot) = &attempts[index];
                match done.poll(cx) {
                    Poll::Ready(Ok(Done::Connected)) => {
                        return Poll::Ready(Ok(attempts.swap_remove(index).0));
                    }
                    Poll::Ready(result) => {
                        if let Err(err) = result {
                            last_error = os_error(Kind::Connect, "ConnectEx", &err);
                        }
                        attempts.swap_remove(index);
                        next_at = first_allowed;
                    }
                    Poll::Pending => index += 1,
                }
            }
            if addrs.peek().is_none() {
                return if attempts.is_empty() {
                    Poll::Ready(Err(last_error))
                } else {
                    Poll::Pending
                };
            }
            if Instant::now() < next_at {
                if timer.is_none() {
                    timer = Some(Delay::new(qos)?);
                }
                if let Some(timer) = &mut timer {
                    timer.fired.register(cx.waker());
                    timer.arm(next_at);
                }
                if Instant::now() < next_at {
                    return Poll::Pending;
                }
            }
            let Some(addr) = addrs.next() else {
                return Poll::Ready(Err(last_error));
            };

            let now = Instant::now();
            first_allowed = now + MIN_STAGGER;
            match start(addr, cx.waker()) {
                Ok(attempt) => {
                    attempts.push(attempt);
                    next_at = now + STAGGER;
                }
                Err(err) => {
                    last_error = os_error(Kind::Connect, "ConnectEx", &err);
                    next_at = first_allowed;
                }
            }
        }
    })
    .await
}

struct Delay {
    timer: Timer,
    fired: Arc<AtomicWaker>,
    armed: Option<Instant>,
}

impl Delay {
    fn new(qos: Qos) -> Result<Self, Error> {
        let fired: Arc<AtomicWaker> = Arc::default();
        let completed = Arc::clone(&fired);
        let timer = Timer::new(qos, move || completed.wake())
            .map_err(|e| os_error(Kind::Io, "connection stagger timer", &e))?;
        Ok(Self {
            timer,
            fired,
            armed: None,
        })
    }

    fn arm(&mut self, at: Instant) {
        if self.armed != Some(at) {
            self.timer.set(at);
            self.armed = Some(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaves_in_resolver_order() {
        let a = "[::1]:1".parse().unwrap();
        let b = "[::2]:1".parse().unwrap();
        let c = "127.0.0.1:1".parse().unwrap();
        assert_eq!(interleave(vec![a, b, c]).collect::<Vec<_>>(), [a, c, b]);
        assert_eq!(interleave(vec![c, a, b]).collect::<Vec<_>>(), [c, a, b]);
    }

    #[test]
    fn a_pending_first_attempt_does_not_hold_up_the_other_family() {
        use std::net::TcpListener;
        let v6 = TcpListener::bind("[::1]:0").unwrap();
        let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let first = v6.local_addr().unwrap();
        let second = v4.local_addr().unwrap();
        let mut started = Vec::new();
        rt::block_on(race(vec![first, second], Qos::Default, |addr, wake| {
            started.push(addr);
            let (link, signal) = Link::connect(addr, Qos::Default, wake)?;
            if addr == first {
                // Hold the first completion pending independently of the test host's network.
                Ok((link, Arc::default()))
            } else {
                Ok((link, signal))
            }
        }))
        .unwrap();
        assert_eq!(
            started,
            [first, second],
            "the stagger started the other family"
        );
    }
}
