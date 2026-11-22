# harness

A small agent harness built on each OS's own machinery: the OS scheduler and
reactor for async work, the OS HTTP stack and TLS for networking, the
terminal or console directly for line editing. No tokio, no TLS library, no
terminal framework. The binary is an echo chat for now; `ping` checks HTTP
latency through the same network client.

```sh
mise run dev                  # build and run (dev profile)
mise run build                # release binary: target/release/harness(.exe)
harness -m my-model "hello"   # a first message, then the REPL
harness ping -c 5 https://example.com
```

In a terminal the REPL is a multiline editor: soft-wrap-exact painting,
history, bracketed paste, OSC 133 prompt marks, and `@` mentions of the work
tree's files (read from git's index, fuzzy-ranked; Tab descends into a
folder, Enter attaches). Piped, it reads plain lines.

## Crates

| Crate | What it is |
|---|---|
| [`rt`](crates/rt/README.md) | Async runtime on the OS scheduler: Windows Thread Pool, GCD, a lazy pool with epoll on Linux and Android |
| [`net`](crates/net/README.md) | HTTP and WebSocket client on the OS stack: WinHTTP (or its own Winsock + SChannel stack, `--features winsock`), NSURLSession, libcurl, Android's HttpEngine |
| `input` | Line editor for Unix terminals and Windows consoles |
| `find` | `@`-mention candidates from `.git/index`, fuzzy scoring |
| `qos` | Scheduling intent per thread (priority, EcoQoS, QoS classes, `SCHED_IDLE`) |

The binary itself (`src/`) is the CLI and the REPL that ties them together.

## Working on it

| Task | Command |
|---|---|
| Tests | `mise run test` |
| Clippy, host | `mise run clippy` |
| Clippy, every OS backend from any host | `mise run check-targets` |
| Miri, Kani, all of the above | `mise run verify` |
| Benchmarks (paired against a baseline with `BENCH_BASE=dir`) | `mise run bench` |
| Smallest binary (nightly), profile-guided binary | `mise run build-min`, `mise run build-pgo` |
| Size anatomy of a binary, or the delta to another | `bash scripts/size-report.sh [bin] [baseline]` |

Rust stable (`rust-toolchain.toml`), edition 2024. The release profile is
tuned per crate for size and speed; why, with the measurements behind it:
[docs/OPTIMIZATION.md](docs/OPTIMIZATION.md). Trade-offs still open:
[docs/DECISIONS.md](docs/DECISIONS.md).
