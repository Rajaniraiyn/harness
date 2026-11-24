//! Many agents at once on a multi-core executor: each one is a `Turn` driven by a task of
//! the `futures` thread pool, so the turns run on several threads while the SDK keeps no
//! thread and no runtime of its own. The program checks that every agent got its own answer.
//!
//! Run with `cargo run --example many_agents [N]` (default 64).

#![expect(clippy::print_stdout, reason = "an example reports on stdout")]

use futures::{executor::ThreadPool, future::join_all, task::SpawnExt};
use harness::{
    agent::{Agent, Conversation, Error, Message, TurnEvent, echo::Echo},
    next,
};

/// Runs one echo turn and returns what the agent said.
async fn ask(agent: Agent, prompt: String) -> Result<String, Error> {
    let mut turn = agent.turn(Conversation::default(), Message::user(prompt));
    let mut answer = String::new();
    while let Some(event) = next(&mut turn).await {
        if let TurnEvent::Text(text) = event? {
            answer.push_str(&text);
        }
    }
    Ok(answer)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let agents: usize = std::env::args().nth(1).map_or(Ok(64), |n| n.parse())?;
    let pool = ThreadPool::new()?;
    let agent = Agent::new(Echo);
    // `Turn` is `Send + 'static`: each pool task owns one.
    let handles = (0..agents)
        .map(|i| pool.spawn_with_handle(ask(agent.clone(), format!("agent {i}"))))
        .collect::<Result<Vec<_>, _>>()?;
    let answers = futures::executor::block_on(join_all(handles));
    for (i, answer) in answers.into_iter().enumerate() {
        let answer = answer?;
        if answer != format!("agent {i}") {
            return Err(format!("agent {i} got {answer:?}").into());
        }
    }
    println!("{agents} agents answered");
    Ok(())
}
