#[path = "../terminal.rs"]
mod terminal;

use std::time::Instant;

use bench::agent::{epoch_us, idle_window, mark, sample, soak_turns};
use bench::{Probe, report};
use harness::agent::{Agent, Conversation, Message, TurnEvent};
use harness::{next, rt};

fn main() {
    let start = Instant::now();
    let args = bench::Args::parse();
    if matches!(args.flavor.as_str(), "cli" | "cli-openai") {
        terminal::run(&args);
        return;
    }
    if args.scenario == "many" {
        many(&args);
        return;
    }
    let workers = if args.scenario == "agent_loaded" {
        16
    } else {
        0
    };
    bench::with_load(workers, || {
        rt::block_on(async {
            let profile = if args.scenario == "agent_soak" {
                "/soak"
            } else {
                ""
            };
            let agent = build_agent(&args, profile);
            match args.scenario.as_str() {
                "agent_soak" => soak(&agent, &build_agent(&args, "/cancel")).await,
                "agent" | "agent_idle" | "agent_stale" | "agent_loaded" => {
                    session(&agent, start).await;
                }
                other => bench::unsupported(other),
            }
        });
    });
}

fn build_agent(args: &bench::Args, profile: &str) -> Agent {
    use harness::agent::{Credentials, Secret, anthropic::Anthropic, echo::Echo, openai::OpenAi};
    if args.flavor == "echo" {
        return Agent::new(Echo);
    }
    let mut config = net::Config::default();
    config.proxy = net::Proxy::None;
    #[cfg(net_test_tls)]
    {
        config.insecure_tls = args.arg.starts_with("https://127.0.0.1:");
    }
    let client = net::Client::new(config).expect("client");
    let base = format!("{}{profile}/v1", args.arg)
        .parse()
        .expect("provider URL");
    match args.flavor.as_str() {
        "openai" => Agent::new(OpenAi::new(client, base, None, "bench-1")),
        "anthropic" => Agent::new(Anthropic::new(
            client,
            base,
            Credentials::fixed(Secret::new("loopback-fixture")),
            "bench-1",
        )),
        other => bench::unsupported(other),
    }
}

async fn turn(agent: &Agent, history: Conversation, phase: &str, id: usize) -> Conversation {
    let started = Instant::now();
    let mut turn = agent.turn(history, Message::user(format!("bench turn {id}")));
    let mut lags = Vec::new();
    let mut first = None;
    let mut count = 0;
    while let Some(event) = next(&mut turn).await {
        if let TurnEvent::Text(text) = event.expect("turn event") {
            let now = epoch_us();
            if first.is_none() {
                first = Some(started.elapsed());
                if phase == "cold" {
                    report("cold_epoch_us", now as f64);
                    sample("first");
                }
            }
            count += 1;
            if let Some(ts) = text
                .strip_prefix("stamp:")
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                lags.push(now.saturating_sub(ts));
            }
        }
    }
    assert!(count > 0, "empty model response");
    if !phase.is_empty() {
        report(
            &format!("{phase}_added_ms"),
            first.expect("first text").as_secs_f64() * 1000.0,
        );
        report(
            &format!("{phase}_wall_ms"),
            started.elapsed().as_secs_f64() * 1000.0,
        );
        if !lags.is_empty() {
            lags.sort_unstable();
            let at = |q: usize| lags[(lags.len() - 1) * q / 100] as f64;
            for (q, metric) in [(50, "p50"), (99, "p99"), (100, "max")] {
                report(&format!("{phase}_lag_{metric}_us"), at(q));
            }
        }
    }
    turn.into_conversation()
}

async fn session(agent: &Agent, start: Instant) {
    let mut history = turn(agent, Conversation::default(), "cold", 0).await;
    report("cold_main_ms", start.elapsed().as_secs_f64() * 1000.0);
    mark("cold");
    mark("turn_start");
    history = turn(agent, history, "turn", 1).await;
    mark("turn_end");
    mark("warm_start");
    let warm = Instant::now();
    history = turn(agent, history, "", 2).await;
    history = turn(agent, history, "", 3).await;
    report("warm_turn_ms", warm.elapsed().as_secs_f64() * 500.0);
    mark("warm_end");
    mark("idle_start");
    rt::sleep(idle_window()).await;
    mark("idle_end");
    mark("mixed_start");
    let (history, _) = bench::agent::join2(turn(agent, history, "mixed", 4), async {
        bench::agent::join_all(
            (0..6)
                .map(|i| turn(agent, Conversation::default(), "", i))
                .collect(),
        )
        .await
    })
    .await;
    mark("mixed_end");
    mark("stale");
    drop(turn(agent, history, "stale", 5).await);
    report("stale_ok", 1.0);
    mark("end");
}

async fn soak(agent: &Agent, cancel: &Agent) {
    let clock = Instant::now();
    let turns = soak_turns();
    for i in 0..turns {
        if i % 10 == 0 {
            mark(&format!("soak_{i}"));
        }
        let mut pending = cancel.turn(Conversation::default(), Message::user("cancel"));
        assert!(
            next(&mut pending).await.expect("first event").is_ok(),
            "cancellation sample"
        );
        drop(pending);
        drop(turn(agent, Conversation::default(), "", i).await);
    }
    mark(&format!("soak_{turns}"));
    report("soak_fail", 0.0);
    report("soak_wall_s", clock.elapsed().as_secs_f64());
}

fn many(args: &bench::Args) {
    let n = bench::scale(64, bench::child_arg(4, 1.0));
    let pool = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .expect("executor");
    #[cfg(target_os = "linux")]
    let _driver = {
        let driver = rt::epoll::claim().expect("claim epoll");
        let fd = driver.fd().try_clone_to_owned().expect("epoll fd");

        let _enter = pool.enter();
        // SAFETY: the duplicated epoll descriptor is owned by the `AsyncFd` and never closed elsewhere.
        let fd = unsafe { tokio::io::unix::AsyncFd::register(fd) }.expect("register epoll");
        pool.spawn(async move {
            loop {
                let mut ready = fd.readable().await.expect("epoll readable");
                if driver.dispatch(std::num::NonZeroU32::new(128).expect("budget")) < 128 {
                    ready.clear_ready();
                }
                tokio::task::yield_now().await;
            }
        })
    };
    pool.block_on(async {
        let agent = build_agent(args, "");
        let probe = Probe::start();
        let mut joins = tokio::task::JoinSet::new();
        for i in 0..n {
            let agent = agent.clone();
            joins.spawn(async move { turn(&agent, Conversation::default(), "", i).await });
        }
        while let Some(result) = joins.join_next().await {
            drop(result.expect("concurrent turn"));
        }
        probe.finish(n);
    });
}
