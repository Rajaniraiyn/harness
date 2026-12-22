# harness

A small agent harness built on each OS's own machinery — the terminal or
console directly, the OS scheduler for async work, the OS HTTP stack and TLS
for networking — and built so every piece of logic can be simulated
deterministically, fuzzed, and, where it pays, proved.

The REPL is an inline chat: the transcript goes into the terminal's own
scrollback, the prompt stays as a small footer region below it, with `@`
mentions of the work tree's files and `/` commands.

```sh
mise install                  # toolchain + verification tools
mise run dev                  # build and run (dev profile)
mise run build                # release binary: target/release/harness
```

## Layout

| Crate | Kind | What |
|---|---|---|
| `text` | pure | graphemes, display width |
| `vt` | pure | terminal input decoding (bytes, console records → keys, paste, focus, replies) |
| `edit` | pure | editor model: buffer with atomic tokens, undo, kill ring, history, menu, keymap |
| `paint` | pure | inline painter: prompt region frames, transcript into scrollback |
| `screen` | pure | VT screen model (test oracle, the simulator's terminal) |
| `find` | pure | `.git/index` candidates, fuzzy ranking |
| `os` | pure | capability traits: `Terminal`, `Fs`, `Env` |
| `app` | async glue | REPL session, mentions, commands, agent turns |
| `rt` | OS shell | async runtime on Windows Thread Pool / GCD / epoll, plus a deterministic `sim` backend |
| `qos` | OS shell | per-thread scheduling intent |
| `net` | OS shell | HTTP, SSE, WebSocket on WinHTTP / NSURLSession / libcurl, pluggable transport |
| `term` | OS shell | termios / Windows console |
| `sim` | test | deterministic world, fault injection, `dst` seed runner |

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · contracts:
[docs/CRATES.md](docs/CRATES.md) · verification conventions:
[docs/VERIFICATION.md](docs/VERIFICATION.md) · behaviour of the previous
implementation: [docs/reference/](docs/reference/).

## Verification layers

| Task | Layer |
|---|---|
| `mise run test` | L0 unit/golden + L1 property tests (bolero, random inputs) |
| `mise run fuzz <crate> <harness> [secs]` | L2 coverage-guided fuzzing of the same harnesses |
| `mise run dst [-- --seeds N \| --seed S \| --check-determinism]` | L3 deterministic simulation of the whole app |
| `mise run prove [crate]` | L4 bounded proofs (Kani) |
| `mise run miri` | L5 undefined-behaviour check |
| `mise run loom` | L6 concurrency models of the runtime and the body exchange |
| `mise run verify` | the everyday gate: lint + L0/L1 + short DST + proofs |
| `mise run check-targets` | clippy for Linux, macOS and Windows from any host |

## Building alongside agents

Every heavy command goes through `scripts/q`, a FIFO build queue with two
lanes so a long proof never blocks a quick check:

| Lane | Slots | Per-job cap | Timeout |
|---|---|---|---|
| build | 2 (Miri, fuzzing, `--release` take both) | 4 GB + 1 GB swap | 30 min |
| kani | 1 | 5 GB, no swap (dies fast instead of thrashing) | 15 min |

Same-shape build jobs are merged into one cargo run (`-p a` + `-p b` →
`-p a -p b`); an identical request joins the job already queued or running;
jobs run detached, so a caller that times out doesn't kill its build. Each run
is a systemd user scope with a low CPU weight and `CARGO_BUILD_JOBS = nproc / 2`.
Tune with `Q_SLOTS`, `Q_MEM`, `Q_SWAP`, `Q_TIMEOUT`, `Q_KANI_MEM`, `Q_KANI_TIMEOUT`.

```sh
scripts/q cargo test -p vt      # queued (or joined); streams the log; exits with cargo's code
scripts/q status                # what is running / waiting, per lane
scripts/q clean                 # drop stale entries and day-old logs
```
