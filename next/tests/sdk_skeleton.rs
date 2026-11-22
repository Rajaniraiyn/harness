//! The Phase 0 walking skeleton's library half (SPEC §10.2 step 3): `Client` over a
//! `MockTransport` → `sse::events`, and an echo `Turn`, on an executor that is not rt's,
//! with a thread census proving the library spawned nothing.

use std::{future::poll_fn, pin::Pin};

use harness::{
    Stream,
    agent::{Agent, Conversation, Message, TurnEvent, echo::Echo},
    net::{
        Client, Config, Request, sse,
        testing::{MockTransport, Reply},
    },
};

async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// One test in this binary, so the thread census sees only its own threads.
#[test]
fn sdk_walking_skeleton() {
    let before = testkit::threads().expect("census");
    client_to_sse_events();
    echo_turn_streams_and_commits();
    testkit::assert_no_new_threads(&before, "client, sse and a turn on a foreign executor");
}

fn client_to_sse_events() {
    let mock = MockTransport::default();
    mock.push(Reply::sse(
        "event: delta\ndata: hel\ndata: lo\n\n: keep-alive\n\ndata: [DONE]\n\n",
    ));
    let client = Client::with_transport(Config::default(), mock.clone());

    let (first, second) = testkit::block_on(async {
        let request = Request::get("https://api.example.com/v1/stream").expect("request");
        let response = client.send(request).await.expect("send");
        let mut events = sse::events(response).expect("an event stream");
        let first = next(&mut events).await.expect("first").expect("ok");
        let second = next(&mut events).await.expect("second").expect("ok");
        assert!(next(&mut events).await.is_none(), "clean end");
        (first, second)
    });
    assert_eq!(first.event.as_deref(), Some("delta"));
    assert_eq!(&*first.data, "hel\nlo");
    assert_eq!(&*second.data, "[DONE]");
    assert_eq!(mock.requests()[0].url.host(), "api.example.com");
}

fn echo_turn_streams_and_commits() {
    let agent = Agent::new(Echo);
    let mut turn = agent.turn(Conversation::default(), Message::user("hello"));
    let events: Vec<TurnEvent> = testkit::block_on(async {
        let mut events = Vec::new();
        while let Some(event) = next(&mut turn).await {
            events.push(event.expect("echo never fails"));
        }
        events
    });
    assert!(
        matches!(&events[0], TurnEvent::Text(text) if &**text == "hello"),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(TurnEvent::Done(_))),
        "{events:?}"
    );
    let conversation = turn.into_conversation();
    assert_eq!(conversation.messages.len(), 2, "user + assistant committed");
}
