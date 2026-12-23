# The harness in Blood

An experiment, finished: the Linux terminal harness, written again in
[Blood](https://github.com/anomalyco/blood) 0.0.19 with the features and the look of the Rust one,
to compare the two. The Rust one is the real one, and stays it.

| 2026-12-23, x86-64 | Rust | Blood |
|---|---|---|
| smallest build | 593,760 B | 561,920 B (with the undocumented `--strip-blame`) |
| normal build | 755,120 B | 770,624 B (the same, `--opt 2`) |
| a 6 MB reply through a pipe: CPU, time | 120 ms, 85 ms | 96 ms, 98 ms |
| memory after that reply at a terminal | 23 MB | 42 MB |
| CPU for a key in a mention, 100,000 files | 3 ms | 5 ms |

Start, a key and idle memory are the same (`bench.py`; a laptop in low-power mode, so roughly).
Rust's own end-to-end tests passed against it, last before the newest changes for speed.

```sh
mise trust && mise install   # Blood, and the Clang it links with (1.8 GB, only here)
mise run build-min           # build/harness-min; `build` is the faster one
mise run test                # models, simulations, properties
mise run check               # types, ownership, capabilities, lints
mise run uninstall           # all of it gone again
```

`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, and optionally `*_BASE_URL` and `HARNESS_MODEL`; then
`build/harness-min`, or `build/harness-min "a question" | cat`.

## How it is made

| | |
|---|---|
| `llm`, `sse`, `price` | Anthropic's Messages and OpenAI's Responses API, one conversation for both |
| `agent` | the loop, a state machine |
| `hub`, `log`, `proto` | sessions, and what is said between them and their terminals |
| `front`, `piped`, `command`, `files`, `keys`, `edit`, `paint`, `transcript`, `text` | what is typed and what is shown |
| `os`, `disk`, `net`, `ipc`, `shell`, `server`, `main` | the ones that touch the system |

- **Effects.** A function without `needs` cannot do I/O; the compiler sees to it. So everything but
  the last row is a pure function of events, and tests can run those in any order.
- **Capabilities.** `package.blood` lists what the program may use, and every C function it calls.
  Requests go through the system's libcurl.
- **Refinement types and contracts.** `type Retry = u64 where self <= 4`. Constants are checked by
  the compiler, everything else when it runs: these are not proofs.
- **A model** (`agent_tests`) of the agent, in every state it can reach and with every event there:
  calls are answered before anything else is sent, text is not shown twice, every turn ends. Then
  the real `Agent`, fed response bodies of both APIs, has to match the model on every edge.
  The bounds: 3 messages, 2 rounds of 2 calls each. Four bugs put into the model must be found.
- **A simulation** from a seed: broken connections, commands in any order, a user
  who types into all of it. `blood test -k "whatever happens" --seeds 1000`

## What it does not have

Windows and macOS. Blood is young and says so; its own TLS is unaudited, hence curl.
