//! Credentials are wiped when dropped (SPEC §4.7, §10.4).
//!
//! A global allocator wrapper looks at every block as it is freed and counts the blocks that
//! still hold the marker secret. Byte buffers (the only blocks a secret lives in) are initialized (the
//! wrapper allocates zeroed memory), so reading one before it is returned is sound, and
//! nothing is read after free; the test is Miri-clean. A control proves the detector sees a leak.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    pin::pin,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use harness::{
    agent::{CredentialRequest, Credentials, Secret, Text},
    net::{Headers, Url},
};

/// What the freed blocks are searched for.
const MARKER: &[u8] = b"zeroize-marker-3f9c1d7a5b-secret";

/// The freed blocks that held [`MARKER`].
static LEAKS: AtomicUsize = AtomicUsize::new(0);

struct Watch;

// SAFETY: every method forwards to `System` with the layout it was given; `realloc` is an
// allocation, a copy and a free through the same wrapper, so no block ever has uninitialized
// bytes or is freed unchecked.
unsafe impl GlobalAlloc for Watch {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` comes from the caller of the allocator, who guarantees it is valid.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as in `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // Only byte-aligned blocks are scanned: a string or byte buffer. A block of typed values
        // may hold padding, which is uninitialized and must not be read.
        if layout.align() == 1 {
            // SAFETY: `block` is live with `layout.size()` initialized bytes until the free
            // below (the wrapper hands out zeroed memory; byte buffers have no padding).
            let bytes = unsafe { std::slice::from_raw_parts(block, layout.size()) };
            if bytes.windows(MARKER.len()).any(|window| window == MARKER) {
                LEAKS.fetch_add(1, Ordering::SeqCst);
            }
        }
        // SAFETY: `block` was allocated by `System` with `layout` (see `alloc`).
        unsafe { System.dealloc(block, layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return ptr::null_mut();
        };
        // SAFETY: `new_layout` is valid and not zero-sized when the caller's `new_size` is not.
        let new = unsafe { self.alloc(new_layout) };
        if !new.is_null() {
            // SAFETY: both blocks are live, at least `min` bytes long, and distinct.
            unsafe { ptr::copy_nonoverlapping(block, new, layout.size().min(new_size)) };
            // SAFETY: `block` was allocated through this wrapper with `layout`.
            unsafe { self.dealloc(block, layout) };
        }
        new
    }
}

#[global_allocator]
static WATCH: Watch = Watch;

fn marker() -> String {
    String::from_utf8(MARKER.to_vec()).expect("ascii marker")
}

fn leaks() -> usize {
    LEAKS.load(Ordering::SeqCst)
}

fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("not immediately ready"),
    }
}

fn request() -> CredentialRequest {
    CredentialRequest {
        provider: "test",
        endpoint: "https://example.com/".parse::<Url>().expect("url"),
        model: Text::from_static("m"),
    }
}

/// One test, so no other thread frees marker blocks while a count is being compared.
#[test]
fn secrets_are_zeroed_before_their_memory_is_freed() {
    // The control: a plain copy of the marker that is dropped as is is seen.
    let before = leaks();
    drop(marker());
    assert_eq!(leaks(), before + 1, "the detector must see an unwiped drop");

    // A secret, its clones, and what a lookup hands out.
    let before = leaks();
    let secret = Secret::new(marker());
    let copy = secret.clone();
    assert_eq!(copy.expose().as_bytes(), MARKER);
    drop(secret);
    drop(copy);
    let credentials = Credentials::fixed(Secret::new(marker()));
    let looked_up = ready(credentials.lookup(request())).expect("secret");
    assert_eq!(looked_up.expose().as_bytes(), MARKER);
    drop(looked_up);
    drop(credentials);
    assert_eq!(
        leaks(),
        before,
        "Secret, its clone and a lookup leave no copy"
    );

    // A sensitive header and its clones, and everything that prints them.
    let before = leaks();
    let secret = Secret::new(marker());
    let mut headers = Headers::new();
    headers
        .insert_sensitive("x-api-key", secret.expose())
        .expect("header");
    let clone = headers.clone();
    let shown = format!("{secret:?} {headers:?} {clone:?}");
    let needle = std::str::from_utf8(MARKER).expect("ascii marker");
    assert!(!shown.contains(needle));
    drop(shown);
    drop(secret);
    drop(headers);
    drop(clone);
    assert_eq!(leaks(), before, "sensitive headers are wiped on drop");

    #[cfg(all(feature = "openai", not(miri)))]
    a_provider_request_leaves_no_copy();
}

/// A whole request through a provider and the scripted transport leaves no copy either:
/// the `Bearer` value, the headers the transport saw and the request itself. (The transport
/// needs the OS event loop, which Miri does not have.)
#[cfg(all(feature = "openai", not(miri)))]
fn a_provider_request_leaves_no_copy() {
    use harness::{
        agent::{Conversation, Message, ModelRequest, Provider, openai::OpenAi},
        net::{
            Client, Config,
            testing::{MockTransport, Reply},
        },
        next,
        rt::block_on,
    };

    let mock = MockTransport::new();
    mock.push(Reply::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ));
    let provider = OpenAi::new(
        Client::with_transport(Config::default(), mock.clone()),
        "https://api.test/v1".parse().expect("url"),
        Some(Credentials::fixed(Secret::new(marker()))),
        "m",
    );
    let mut conversation = Conversation::default();
    conversation.messages.push(Message::user("hi"));
    let before = leaks();
    {
        let request = ModelRequest::new(&conversation, &[], 8.try_into().expect("non-zero"));
        let mut stream = provider.stream(request);
        let deltas = block_on(async {
            let mut deltas = 0;
            while next(&mut stream).await.is_some() {
                deltas += 1;
            }
            deltas
        });
        assert_eq!(deltas, 2);
        let seen = mock.requests();
        assert_eq!(
            seen[0].headers.get("authorization").map(str::len),
            Some("Bearer ".len() + MARKER.len()),
            "the request did carry the credential"
        );
    }
    drop(provider);
    drop(mock);
    assert_eq!(
        leaks(),
        before,
        "no copy of the credential outlives the request"
    );
}
