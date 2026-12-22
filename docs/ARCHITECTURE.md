# Architecture

A small agent harness that sits on each OS's own machinery (terminal or
console, scheduler, HTTP stack and TLS) and is built so that every piece of
logic can be run deterministically, fuzzed, and — where it pays — proved.

The behaviour reference is the earlier Rust harness (documented in
[`reference/`](reference/)). This is a fresh implementation, not a port: the
structure below is what changes.

## 1. Functional core, OS shell

```
            ┌──────────────────────────── pure, deterministic ───────────────────────────┐
 bytes ───► │ vt::Decoder ─► edit::Editor ─► app::State ─► paint::Frame ─► bytes          │ ───► terminal
 index ───► │ find::Index ─► find::rank                                                    │
 body  ───► │ sse::Parser / frames ─► agent::Turn ─► app::State                            │
            └──────────────────────────────────────────────────────────────────────────────┘
                     ▲ inputs (bytes, ticks, sizes, responses)       │ effects (write, request, read file)
            ┌────────┴───────────────────────────────────────────────▼─────────┐
            │ os capabilities: Clock · Terminal · Fs · Http · Spawn · Entropy    │
            ├────────────────────────────┬───────────────────────────────────────┤
            │ real: rt · term · net · qos │ sim: virtual clock, seeded scheduler,  │
            │ (epoll/GCD/Thread Pool,     │ VT screen model, in-memory fs, scripted│
            │  termios/console, libcurl/  │ HTTP servers with fault injection      │
            │  NSURLSession/WinHTTP)      │                                        │
            └────────────────────────────┴───────────────────────────────────────┘
```

* **Cores are sans-IO state machines.** A core never reads a clock, spawns a
  thread, touches a file or a socket, or draws randomness. Time and bytes come
  in as arguments; work to do goes out as values. Parsers take arbitrary chunk
  boundaries.
* **The shell is thin and the OS does the work.** Terminal modes, signals,
  scheduling, DNS, TLS, HTTP/2 and HTTP/3, proxies and cookies come from the
  OS. We do not ship a TLS library, an HTTP stack, or a terminal framework.
* **One capability boundary.** Async glue (the REPL loop, a streaming agent
  turn) is written against the `os` capability traits, so the same code runs
  on the real runtime or inside the simulator.
* **Guard rails, not conventions.** Core crates deny `std::time::Instant::now`,
  `std::thread::spawn`, `std::fs`, `std::net` and `std::env` through clippy
  `disallowed-methods` / `disallowed-types`, so nondeterminism cannot leak in
  by accident.

## 2. Verification layers

Every property is written once and run at whichever layer you ask for.

| Layer | What | Command | Cost |
|---|---|---|---|
| L0 unit | examples, golden screens | `mise run test` | seconds |
| L1 property | the same harnesses with random inputs (bolero, test engine) | `mise run test` | seconds |
| L2 fuzz | the same harnesses, coverage-guided (libFuzzer / AFL) | `mise run fuzz <target>` | minutes–hours |
| L3 simulation | whole app under seeds: virtual time, faults, reordering | `mise run dst [--seeds N] [--seed S]` | minutes |
| L4 bounded proof | the same harnesses under Kani (all inputs up to a bound) | `mise run prove [harness]` | minutes |
| L5 UB check | Miri on unsafe-bearing code that has no FFI | `mise run miri` | about 7 min |
| L6 concurrency | loom models of the runtime's primitives and net's body exchange | `mise run loom` | minutes |

`mise run verify` runs L0–L1 plus a short budget of L3/L4; CI-depth runs set
budgets via environment. A failing seed or fuzz input is saved under
`tests/regressions/` and replayed by L0 forever after.

What sits at which layer:

| Component | Proved (Kani) | Fuzzed | Simulated | Notes |
|---|---|---|---|---|
| `vt` decoder | no panic, bounded state, chunking-invariance | ✓ | ✓ | input is attacker-controlled (paste, remote) |
| `edit` buffer | cursor on grapheme boundary, mentions atomic, undo∘redo = id | ✓ | ✓ | |
| `paint` | frame fits the screen, cursor lands where the model says | ✓ | ✓ (VT screen model) | |
| `find` | index parser never reads out of bounds; score monotone in matches | ✓ | | `.git/index` is untrusted input |
| `sse` / frames | output independent of chunk boundaries | ✓ | ✓ | |
| `altsvc` | parse/serialize round-trip, merge commutative | ✓ | ✓ | |
| `rt` | task state word; lane consumer counts (inductive: any number of consumers); alarm window and leeway; batch share | | loom, exhaustive lane model | the one place with real concurrency |
| `net` types | status codes, URL authority, id table | ✓ | | `http` crate as oracle |
| `net` backends | — | | sim via the same `Http` trait | FFI: reviewed, smoke-tested on each OS |

## 3. Determinism contract

* The simulator owns all time (`os::Instant` is a newtype, never
  `std::time::Instant` in cores), all scheduling (a seeded run queue picks the
  next ready task), all entropy, and every external byte.
* A run is `(seed, scenario) → trace`. Same pair, same trace, byte for byte;
  the simulator asserts this by running each seed twice in `--check-determinism`.
* Faults are part of the seed: short reads and writes, `EINTR`, resizes at any
  byte, lone `ESC` timeouts, HTTP chunk splits, stalls, resets, timeouts,
  out-of-order completions.
* Oracles: invariants checked after every step (editor/paint properties) plus
  end-of-run checks on the simulated screen (what a user would actually see).

## 4. DX and performance

* Dev builds: many small crates, `opt-level = 0` for ours and 3 for deps,
  `mold` on Linux, `cargo check` across every OS target from any host.
* Release: size by default, speed where bytes flow or keys repaint, measured.
  Size and startup are tracked by `mise run size`; `mise run build-min`
  (nightly) also rebuilds std for size.
* The binary links only what it uses (features such as `net/ws`), and starts
  without the OS HTTP stack: that loads for sessions with an endpoint.
* No proc-macro frameworks in the product dependency graph.
