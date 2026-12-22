# harness

A small coding agent for the terminal, and the pieces to build others from:
a pure agent core, one lossless message format over the Anthropic Messages
and OpenAI Responses APIs, and thin shells over each OS. It is built on each OS's own machinery — the terminal or
console directly, the OS scheduler for async work, the OS HTTP stack and TLS
for networking — and built so every piece of logic can be simulated
deterministically, fuzzed, and, where it pays, proved.

The REPL is an inline chat: the transcript goes into the terminal's own
scrollback, the prompt stays as a small footer region below it, with `@`
mentions of the work tree's files and `/` commands.

```sh
mise install                  # the toolchain; the rest is installed when a task first needs it
export ANTHROPIC_API_KEY=…    # and/or OPENAI_API_KEY
mise run dev                  # build and run (dev profile)
mise run build                # release binary, fast and small: target/dist/harness
mise run build-min            # the smallest: target/dist/min/harness
harness fix the failing test  # words are the first message
git diff | harness            # not on a terminal: plain lines in, replies out
```

There are no flags to learn; the environment says the rest (`harness --help`):

| Variable | |
|---|---|
| `ANTHROPIC_API_KEY`, or `ANTHROPIC_AUTH_TOKEN` | Claude models |
| `OPENAI_API_KEY` | OpenAI models, through the Responses API |
| `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` | another server speaking the same protocol; it may need no key |
| `HARNESS_MODEL` | the model to start with, `id` or `provider/id`; `/model` lists and switches, mid-conversation too |

In the conversation, `/help` lists the commands: `/model [id]`, `/effort
[level]` (how hard the model thinks; `default` leaves it to the provider),
`/clear`, `/exit`. They work through a pipe too:

```sh
printf '/effort high\nfind the bug in src/shell.rs' | harness
```

To look around without a key, `mise run play` starts it against scripted
replies on this machine: ask it to "summarize this repo", or "what is the
meaning of life".

The agent runs shell commands without asking and without a sandbox.

## Layout

| Crate | Kind | What |
|---|---|---|
| `text` | pure | graphemes, display width |
| `ansi` | pure | terminal control sequences as values, joined at compile time |
| `vt` | pure | terminal input decoding (bytes, console records → keys, paste, focus, replies) |
| `edit` | pure | editor model: buffer with atomic tokens, undo, kill ring, history, menu, keymap |
| `paint` | pure | inline painter: prompt region frames, transcript into scrollback |
| `screen` | pure | VT screen model (test oracle, the simulator's terminal) |
| `find` | pure | `.git/index` candidates, fuzzy ranking |
| `json` | pure | JSON codecs and tool schemas derived at compile time, borrowing from the input |
| `sse` | pure | server-sent events from bytes cut anywhere |
| `llm` | pure | the message format, and each provider's protocol to and from it |
| `agent` | pure | the loop: conversation, retries, tools; a driver over any runtime |
| `os` | pure | capability traits: `Terminal`, `Fs`, `Env` |
| `app` | async glue | REPL session, mentions, commands, how a turn looks |
| `rt` | OS shell | async runtime on Windows Thread Pool / GCD / epoll, plus a deterministic `sim` backend |
| `qos` | OS shell | per-thread scheduling intent |
| `net` | OS shell | HTTP and WebSocket on WinHTTP / NSURLSession / libcurl, pluggable transport |
| `term` | OS shell | termios / Windows console |
| `sim` | test | deterministic world, fault injection, `dst` seed runner |
| `src/` | binary | environment → `Config`, the shell tool, wiring |

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · contracts:
[docs/CRATES.md](docs/CRATES.md) · verification conventions:
[docs/VERIFICATION.md](docs/VERIFICATION.md) · behaviour of the previous
implementation: [docs/reference/](docs/reference/).

## Verification layers

| Task | Layer |
|---|---|
| `mise run test` | L0 unit/golden + L1 property tests (bolero, random inputs) |
| `mise run e2e` | the real binary against local servers for both APIs ([emulate](https://emulate.dev); offline, no keys); `HARNESS_BIN=<path>` tests another build of it |
| `mise run fuzz <crate> <harness> [secs]` | L2 coverage-guided fuzzing of the same harnesses |
| `mise run dst [--seeds N \| --seed S \| --check-determinism]` | L3 deterministic simulation of the whole app |
| `mise run prove` | L4 proofs (Verus, Kani) of what changed since they last held; `prove:vt` for one crate, `mise run --force prove` for all |
| `mise run miri` | L5 undefined-behaviour check |
| `mise run loom` | L6 concurrency models of the runtime and the body exchange |
| `mise run verify` | the everyday gate: lint, L0/L1 and the proofs, e2e, a short DST sweep |
| `mise run check-targets` | clippy for Linux, macOS and Windows from any host, tests included, and the agent core for WebAssembly |

## Building alongside agents

Tasks take turns, machine-wide, through mise's task locks: two cargo commands
at a time (release builds, Miri and fuzzing run alone), one set of proofs. A
task that waits says for whom. Each ends after 30 minutes (proofs 15), and no
prover may take more than 6 GB. A bare `cargo` command waits for nobody, so
prefer the task.

Tasks for every OS are in `mise.toml`, those that need Linux or macOS (Kani,
fuzzing) in `mise.unix.toml`, the recorded profile in `mise.linux.toml`;
elsewhere they do not exist. None has been run on macOS or Windows yet.
