//! Properties of the framing: what is sent arrives, however it is cut.

use std::collections::VecDeque;
use std::io;
use std::task::{Context, Poll, Waker};

use os::Conn;

use crate::wire::{Wire, read, written};
use crate::{Ask, Event, Link, Open, Tell, Var, pipe};

/// A stream that hands over a few bytes at a time and is often not ready.
struct Cut {
    inner: crate::Pipe,
    sizes: VecDeque<u8>,
    spare: Vec<u8>,
}

impl Cut {
    /// How much goes through now; `None`: not now.
    fn size(&mut self) -> Option<usize> {
        let n = self.sizes.pop_front()?;
        self.sizes.push_back(n);
        (n % 4 != 0).then_some(usize::from(n))
    }
}

impl Conn for Cut {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        let n = match self.size() {
            Some(n) => n,
            None if self.sizes.is_empty() => usize::MAX,
            None => return Poll::Pending,
        };
        if self.spare.is_empty() {
            let r = std::task::ready!(self.inner.poll_read(cx, &mut self.spare));
            assert_eq!(r.expect("a pipe"), self.spare.len());
        }
        let n = n.min(self.spare.len());
        buf.extend(self.spare.drain(..n));
        Poll::Ready(Ok(n))
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        match self.size() {
            Some(n) => self.inner.poll_write(cx, &bytes[..n.min(bytes.len())]),
            None if self.sizes.is_empty() => self.inner.poll_write(cx, bytes),
            None => Poll::Pending,
        }
    }
}

/// Messages arrive whole and in order, then the end does.
fn prop_link(texts: &[String], sizes: &[u8]) {
    // Something has to get through.
    let sizes: VecDeque<u8> = sizes.iter().copied().chain([1]).collect();
    let (a, b) = pipe();
    let cut = |inner, sizes: &VecDeque<u8>| {
        Box::new(Cut {
            inner,
            sizes: sizes.clone(),
            spare: Vec::new(),
        })
    };
    let mut from = Link::new(cut(a, &sizes));
    let mut to = Link::new(cut(b, &sizes));
    let mut cx = Context::from_waker(Waker::noop());
    let sent: Vec<Ask> = texts
        .iter()
        .map(|t| Ask::Enter { text: t.clone() })
        .collect();
    for ask in &sent {
        from.send(ask);
    }
    let mut from = Some(from);
    let mut got = Vec::new();
    loop {
        if let Some(link) = &mut from
            && link.poll_flush(&mut cx).is_ready()
        {
            assert_eq!(link.backlog(), 0);
            from = None;
        }
        match to.poll_next::<Ask>(&mut cx) {
            Poll::Ready(Ok(Some(ask))) => got.push(ask),
            Poll::Ready(Ok(None)) => break,
            Poll::Ready(Err(e)) => panic!("{e}"),
            Poll::Pending => {}
        }
    }
    assert_eq!(got, sent);
}

/// Anything may arrive: it is a message or an error, never a panic.
fn prop_total(bytes: &[u8]) {
    let (mut a, b) = pipe();
    let mut cx = Context::from_waker(Waker::noop());
    if !bytes.is_empty() {
        let _ = a.poll_write(&mut cx, bytes);
    }
    drop(a);
    let mut link = Link::new(Box::new(b));
    while let Poll::Ready(Ok(Some(ask))) = link.poll_next::<Ask>(&mut cx) {
        assert_eq!(read(&written(&ask)).as_ref(), Some(&ask));
    }
}

#[test]
fn link() {
    bolero::check!()
        .with_type::<(Vec<String>, Vec<u8>)>()
        .for_each(|(texts, sizes)| prop_link(texts, sizes));
}

#[test]
fn total() {
    bolero::check!().for_each(prop_total);
}

/// Every message there can be is read as it was written, and no part of it
/// is one.
fn prop_same<T: Wire + PartialEq + std::fmt::Debug>(message: &T) {
    let bytes = written(message);
    assert_eq!(read(&bytes).as_ref(), Some(message));
    let step = bytes.len() / 64 + 1;
    for end in (0..bytes.len()).step_by(step) {
        assert_eq!(read::<T>(&bytes[..end]), None, "cut at {end}");
    }
}

#[test]
fn asks_are_read_as_written() {
    bolero::check!().with_type::<Ask>().for_each(prop_same);
}

#[test]
fn tells_are_read_as_written() {
    bolero::check!().with_type::<Tell>().for_each(|tell| {
        prop_same(tell);
        if let Tell::Event { event } = tell {
            assert_eq!(crate::event_message(event), written(tell));
        }
    });
}

/// There is one way to write a message: what can be read is written the same.
#[test]
fn messages_are_written_one_way() {
    bolero::check!().for_each(|bytes| {
        if let Some(tell) = read::<Tell>(bytes) {
            assert_eq!(written(&tell), bytes);
        }
        if let Some(ask) = read::<Ask>(bytes) {
            assert_eq!(written(&ask), bytes);
        }
    });
}

/// It is what it says and little else: no names.
#[test]
fn a_message_is_its_fields() {
    let event = Event::Text { text: "hi".into() };
    assert_eq!(
        crate::event_message(&event),
        [11, 1, 2, 0, 0, 0, 0, 0, 0, 0, b'h', b'i']
    );
    assert_eq!(written(&Ask::Leave { ask: true }), [9, 1]);
}

/// A length nobody could mean is refused at once, not waited or made room for.
#[test]
fn a_huge_length_is_an_error() {
    let (mut a, b) = pipe();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(a.poll_write(&mut cx, &[0xff; 4]).is_ready());
    let mut link = Link::new(Box::new(b));
    assert!(matches!(
        link.poll_next::<Ask>(&mut cx),
        Poll::Ready(Err(_))
    ));
    let mut many = vec![7];
    u64::MAX.put(&mut many);
    assert_eq!(read::<Tell>(&many), None);
}

#[test]
fn keys_stay_out_of_debug_output() {
    let open = Open {
        env: vec![Var {
            name: "K".into(),
            value: "s3cret".into(),
        }],
        ..Open::default()
    };
    assert!(!format!("{:?}", Ask::Open { open }).contains("s3cret"));
}

#[test]
fn a_full_pipe_makes_the_writer_wait() {
    let (a, b) = pipe();
    let (mut a, mut b) = (Link::new(Box::new(a)), Link::new(Box::new(b)));
    let mut cx = Context::from_waker(Waker::noop());
    let text = "x".repeat(100_000);
    a.send(&Ask::Enter { text: text.clone() });
    assert!(a.poll_flush(&mut cx).is_pending());
    assert!(b.poll_next::<Ask>(&mut cx).is_pending());
    assert!(a.poll_flush(&mut cx).is_ready());
    let got = b.poll_next::<Ask>(&mut cx);
    assert!(matches!(got, Poll::Ready(Ok(Some(Ask::Enter { text: t }))) if t == text));
    drop(b);
    a.send(&Ask::Cancel);
    assert!(matches!(a.poll_flush(&mut cx), Poll::Ready(Err(_))));
}
