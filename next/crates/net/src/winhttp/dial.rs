//! Memory-only Alt-Svc observations and single-flight HTTP/3 connection setup.

use std::{
    future::poll_fn,
    sync::{Arc, Mutex, Weak},
    task::Poll,
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;

use super::{H3, ffi::lock};
use crate::{Error, Headers, Kind, Url};

const MAX_ORIGINS: usize = 16;
const LARGE_UPLOAD: u64 = 1 << 20;

#[derive(Debug, Default)]
pub(super) struct Dials {
    origins: Arc<Mutex<Vec<Origin>>>,
}

impl Dials {
    pub(super) async fn admit(&self, url: &Url, len: Option<u64>) -> Result<Permit, Error> {
        let mut permit = Permit::default();
        if !url.scheme_is_https() || len.is_some_and(|len| len > LARGE_UPLOAD) {
            return Ok(permit);
        }
        let key = key(url);
        let mut ticket: Option<Arc<Waiter>> = None;
        poll_fn(|cx| {
            if let Some(waiter) = &ticket {
                waiter.waker.register(cx.waker());
            }
            let mut origins = lock(&self.origins);
            if let Some(waiter) = &ticket
                && let Some(result) = *lock(&waiter.result)
            {
                permit.h3 = result?;
                return Poll::Ready(Ok(()));
            }
            let Some(origin) = origins.iter_mut().find(|origin| origin.key.as_ref() == key) else {
                return Poll::Ready(Ok(()));
            };
            if origin.expires <= Instant::now() {
                if !matches!(origin.state, State::Dialing(_)) {
                    origin.state = State::Cold;
                }
                return Poll::Ready(Ok(()));
            }
            match &mut origin.state {
                State::Dialing(waiting) => {
                    let waiter = ticket.get_or_insert_with(|| {
                        let waiter = Arc::new(Waiter::default());
                        waiter.waker.register(cx.waker());
                        waiter
                    });
                    let weak = Arc::downgrade(waiter);
                    waiting.retain(|w| w.strong_count() != 0);
                    if !waiting.iter().any(|queued| queued.ptr_eq(&weak)) {
                        waiting.push(weak);
                    }
                    Poll::Pending
                }
                State::Cold => {
                    origin.state = State::Dialing(Vec::new());
                    permit.h3 = true;
                    permit.pilot = Some((Arc::clone(&self.origins), key.into()));
                    Poll::Ready(Ok(()))
                }
                State::Warm | State::Serial => {
                    permit.h3 = true;
                    Poll::Ready(Ok(()))
                }
            }
        })
        .await?;
        Ok(permit)
    }

    pub(super) fn cool(&self, url: &Url) {
        if let Some(origin) = lock(&self.origins)
            .iter_mut()
            .find(|origin| origin.key.as_ref() == key(url))
            && matches!(origin.state, State::Warm)
        {
            origin.state = State::Cold;
        }
    }

    pub(super) fn observe(&self, url: &Url, headers: &Headers) {
        if !url.scheme_is_https() {
            return;
        }
        let Some(age) = headers
            .get_all("alt-svc")
            .find_map(|line| alt_svc(url, line))
        else {
            return;
        };
        let now = Instant::now();
        let expires = now
            .checked_add(age)
            .unwrap_or_else(|| now + Duration::from_secs(u64::from(u32::MAX)));
        let key = key(url);
        let mut origins = lock(&self.origins);
        if let Some(origin) = origins.iter_mut().find(|origin| origin.key.as_ref() == key) {
            origin.expires = expires;
        } else if !age.is_zero() {
            if origins.len() >= MAX_ORIGINS {
                let Some(index) = origins
                    .iter()
                    .position(|origin| !matches!(origin.state, State::Dialing(_)))
                else {
                    return;
                };
                origins.remove(index);
            }
            origins.push(Origin {
                key: key.into(),
                expires,
                state: State::Cold,
            });
        }
    }
}

fn key(url: &Url) -> &str {
    &url.as_str()[..url.as_str().len() - url.path_and_query().len()]
}

#[derive(Debug)]
struct Origin {
    key: Box<str>,
    expires: Instant,
    state: State,
}

#[derive(Debug)]
enum State {
    Cold,
    Dialing(Vec<Weak<Waiter>>),
    Warm,
    Serial,
}

#[derive(Debug, Default)]
struct Waiter {
    waker: AtomicWaker,
    result: Mutex<Option<Result<bool, Error>>>,
}

type Pilot = (Arc<Mutex<Vec<Origin>>>, Box<str>);

/// The elected pilot releases waiters as soon as WinHTTP reports its protocol.
#[derive(Debug, Default)]
pub(super) struct Permit {
    pub(super) h3: bool,
    pilot: Option<Pilot>,
}

impl Permit {
    pub(super) fn is_pilot(&self) -> bool {
        self.pilot.is_some()
    }

    pub(super) fn connected(&mut self, protocol: u32) {
        let state = match protocol {
            0 => State::Serial,
            bits if bits & H3 != 0 => State::Warm,
            _ => State::Cold,
        };
        self.release(state, Some(Ok(protocol & H3 != 0)));
    }

    pub(super) fn failed(&mut self, error: Error) {
        let shared = matches!(error.kind, Kind::Dns | Kind::Connect | Kind::Tls);
        self.release(State::Cold, shared.then_some(Err(error)));
    }

    fn release(&mut self, next: State, result: Option<Result<bool, Error>>) {
        let Some((origins, key)) = self.pilot.take() else {
            return;
        };
        let waiting = {
            let mut origins = lock(&origins);
            let Some(origin) = origins.iter_mut().find(|origin| origin.key == key) else {
                return;
            };
            let (next, result) = if origin.expires <= Instant::now() {
                (State::Cold, result.map(|result| result.map(|_| false)))
            } else {
                (next, result)
            };
            let State::Dialing(waiting) = std::mem::replace(&mut origin.state, next) else {
                return;
            };
            let waiting: Vec<_> = waiting
                .into_iter()
                .filter_map(|waiter| waiter.upgrade())
                .collect();
            for waiter in &waiting {
                *lock(&waiter.result) = result;
            }
            waiting
        };
        for waiter in waiting {
            waiter.waker.wake();
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.release(State::Cold, None);
    }
}

/// Only h3 at the existing authority can be selected by WinHTTP's protocol mask.
fn alt_svc(url: &Url, line: &str) -> Option<Duration> {
    if line.trim().eq_ignore_ascii_case("clear") {
        return Some(Duration::ZERO);
    }
    for alternative in split_quoted(line, ',') {
        let mut fields = split_quoted(alternative, ';');
        let Some((protocol, target)) = fields.next()?.trim().split_once('=') else {
            continue;
        };
        if protocol.trim() != "h3" {
            continue;
        }
        let Some(target) = target
            .trim()
            .strip_prefix('"')
            .and_then(|target| target.strip_suffix('"'))
        else {
            continue;
        };
        let Some((host, port)) = target.rsplit_once(':') else {
            continue;
        };
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        if (!host.is_empty() && !host.eq_ignore_ascii_case(url.host()))
            || port.parse() != Ok(url.port())
        {
            continue;
        }
        let mut age = 86_400;
        for field in fields {
            if let Some((key, value)) = field.trim().split_once('=')
                && key.trim().eq_ignore_ascii_case("ma")
            {
                let value = value.trim().trim_matches('"');
                if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                age = value.parse().ok()?;
            }
        }
        return Some(Duration::from_secs(age));
    }
    None
}

fn split_quoted(input: &str, delimiter: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    input.split(move |character| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ => {}
        }
        character == delimiter && !quoted
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future as _,
        pin::pin,
        task::{Context, Waker},
    };

    #[test]
    fn observes_only_the_original_authority() {
        let url = Url::try_from("https://example.test:8443/path").unwrap();
        for unsupported in [r#"h3=":443""#, r#"h3="elsewhere:8443""#, r#"h3-29=":8443""#] {
            assert_eq!(alt_svc(&url, unsupported), None);
        }
        assert_eq!(
            alt_svc(&url, r#"h2=":8443", h3="EXAMPLE.test:8443"; ma=3"#),
            Some(Duration::from_secs(3))
        );
        assert_eq!(alt_svc(&url, "clear"), Some(Duration::ZERO));
    }

    #[test]
    fn one_pilot_and_waiters_follow_the_negotiated_protocol() {
        let dials = Dials::default();
        let url = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        headers.append("alt-svc", r#"h3=":443""#).unwrap();
        dials.observe(&url, &headers);
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = pin!(dials.admit(&url, None));
        let Poll::Ready(Ok(mut pilot)) = first.as_mut().poll(&mut cx) else {
            panic!("pilot")
        };
        let mut second = pin!(dials.admit(&url, None));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let mut large = pin!(dials.admit(&url, Some(LARGE_UPLOAD + 1)));
        assert!(matches!(large.as_mut().poll(&mut cx), Poll::Ready(Ok(permit)) if !permit.h3));
        pilot.connected(0);
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(permit)) if !permit.h3));
    }
}
