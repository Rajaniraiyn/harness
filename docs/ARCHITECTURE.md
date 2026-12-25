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
 bytes ───► │ vt::Decoder ─► edit::Editor ─► app::Session ─► paint::Painter ─► bytes      │ ───► terminal
 index ───► │ find::Index ─► find::rank                                                    │
 body  ───► │ sse::Parser ─► llm::Stream ─► agent::Agent ─► app::Transcript                │
            └──────────────────────────────────────────────────────────────────────────────┘
                     ▲ inputs (bytes, ticks, sizes, responses)       │ effects (write, request, read file)
            ┌────────┴───────────────────────────────────────────────▼─────────┐
            │ capabilities: os::{Terminal, Fs, Env} · rt (time, tasks) · net     │
            ├────────────────────────────┬───────────────────────────────────────┤
            │ real: rt · term · net       │ sim: virtual clock, seeded scheduler,  │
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
  turn) is written against the `os` traits, `rt` and `net`'s `Transport`, so the same code runs
  on the real runtime or inside the simulator.
* **Guard rails, not conventions.** Core crates deny `std::time::Instant::now`,
  `std::thread::spawn`, `std::fs`, `std::net` and `std::env` through clippy
  `disallowed-methods` / `disallowed-types`, so nondeterminism cannot leak in
  by accident.

### Who owns what

```
 net            bytes in chunks, WebSocket messages        the OS's HTTP stack
  └ sse         bytes → events                             any cuts, no copies when whole
     └ json     event → typed value                        code written by the derives
        └ llm   value → delta + universal reply            one `Protocol` per provider
           └ agent   replies, retries, tool calls → next request     no I/O, no clock
              └ hub      sessions, each one ordered log of events
                 ⇅ proto     fields by position, any byte stream
                 app      events → lines, input → requests
                 └ src/      environment, shell and edit tools, wiring
```

Each layer knows only the one below by its types, and can be used without the
ones above. Every crate that is pure by its nature is `#![no_std]` with
`alloc` (`json`, `sse`, `llm`, `agent`, `ansi`, `text`, `vt`, `edit`, `find`,
`paint`, `screen`): files, clocks, threads, sockets and the environment are not
forbidden there but do not exist. `mise run check-targets` compiles them for a
target without an OS, where no dependency could bring them back.

| To add | Write | Nothing else changes |
|---|---|---|
| a provider with a known protocol | a `llm::Provider` value (URL, key) | |
| a vendor users have a key for | a row in `VENDORS` (`src/config.rs`), and its name in `fnox.toml` | |
| a protocol | an `llm::Protocol` | the format keeps what it does not know as raw blocks |
| a tool, an MCP server | an `agent::Tool` in `hub::Setup::tools`: a type for its input, which derives its schema, and a function (`agent::begin`) | it shows output while it runs, and with its answer; the model gets the answer, and later what else it has to hear (`poll_news`) |
| a `/` command | a row in `hub::command::COMMANDS` and its arm in `session::command` | every front end has it, in its menu and its help |
| a new model | `mise run models` | window, efforts and prices follow; the provider's own list needs nothing |
| a server with prices of its own | its host in `llm`'s `catalog::HOSTS`, its name in `compile::SERVERS`, then the same | |
| a question to the user | a `proto::Question`: what is asked, and choices | every front end shows it in its way |
| another front end (a GUI, an editor) | a program that sends lines and shows what comes: `proto` | commands, `@` search, history and questions are the hub's; sessions are shared with the terminals |
| a program with the core inside | `hub::Hub` with your own `Prepare`, `attach`ed over `proto::pipe` | |
| another way to reach the hub | an `os::Conn` (and, over a network, who may connect) | |
| a loop of your own, without sessions | `agent::Turn::next` | |
| another runtime or HTTP client | an `agent::Host` | |

**The log is the truth.** Requests are built from `Agent::log` each time, and
`hub::keep` writes it down as it grows (`Agent::fresh`): a line for each message
in the [store](notes/store.md), a line for where a turn begins, for the model,
and for the instructions and tools, on every byte of which the provider's cache
and the reasoning of some models depend. Going back only adds a line that says
so; a fork is a file that begins with a place in another. What comes back is
read from the end up to the last summary, so its length does not matter, and up
to 1 MB more for people to look at. In debug builds and the simulator the file
is read again after every write and must be what the model sees. Should the
disk fail, the conversation goes on unsaved and says so.

**An agent is a conversation inside a tool call** (`hub::sub`, a tool like
any other: each is told which agent calls it): a `Chat` like
any other, fresh or a fork of the one that asked, whose events are the call's
output and whose last reply is its result. It has no agents of its own, and
dropping the call ends it.

**One hub, many front ends.** A session is a task that owns the conversation
and one ordered log of what happened (`proto::Event`). Whoever attaches gets
the log from its start and then what follows, so all front ends of a session
show the same without syncing anything: input goes to the hub and comes back
as an event. A front end that does not keep up holds the turn back after 1 MB,
as its terminal would.

**A front end only shows.** It sends what the user entered, as it is
(`Ask::Enter`), and what they answered; it paints what the hub tells. What a
line means, which commands there are, what fits after a `/` or an `@`, which
messages wait, what has to be asked first and what was entered before are the
hub's to know, once for all front ends. A question is data: a prompt, choices,
which is the present one, whether anything else may be typed. What is left to
a front end is what is its own: keys, the text being edited, colours, and what
to do while an answer is on its way. The terminal holds keys back until the
hub has answered a line, so typing ahead works, and waits up to 20 ms for the
menu, so that it does not flicker.

**Messages steer.** What is said during a turn waits in the hub until the
turn's next request: then all of it goes in as one user message, after the
results of the tools. What the turn no longer takes begins the next one, all
together. The log is only ever added to, so the provider's prompt cache and
the reasoning tied to the conversation stay good.

**Compacting is a turn.** The model is asked to sum up as one more message, so
it reads the conversation from the provider's cache, and `Agent::context` then
begins at the summary; the log keeps the rest. Both vendors can also do this on
their side, but what comes back is theirs alone: after a change of model there
would be nothing to read. If anything goes wrong nothing has changed. The hub
does it by itself when a conversation is idle, long and about to drop out of
the cache (`Chat::idle`).

**It is also a step.** When the next request would be longer than
`agent::Model::full`, the agent sums up first and the same turn goes on from
there; what the user just said is not summed up but follows as it is. That is
a quarter of what the model reads, but no less than 100,000 tokens and no more
than 80% of it, and always before the length from which each token costs more:
all of a conversation is read again with every request, and read worse the
longer it is. The last reply says how long the conversation was, the rest is
guessed from its size. How long is too long is what the provider's list of
models says, else what the table does (below).

**Going back and apart.** `Agent::rewind` cuts the log where a turn began, and
undoes the summaries made since; `Agent::fork` copies it. Both keep the
beginning of the conversation, and so what the provider has in its cache. The
log that viewers see is not cut: it says that the conversation went back.

**What fails goes on.** A turn ends when the work does, or when nothing helps:

* A request that failed in passing is sent again, eight times over two minutes.
  Of a reply that was cut, what it said stays, and the model goes on from
  there (`agent::CUT`); so it does after one that ran into its output limit
  (`agent::LENGTH`), three times in a row. A server silent for five minutes
  counts as cut.
* Where the server says that the prompt is too long, results the model did not
  see yet are cut to their ends. If that does not help, the conversation starts
  over with how it began and the last of it. The window is known from then on.
* The same calls with the same results five times in a row: the model is told;
  after ten the turn ends.

**Facts about models are data.** `llm::Provider::facts` has what a model at a
server reads, writes, takes for an effort and costs, from a table of 5 KB that
is part of the program: nothing is downloaded, parsed or allocated for it.
`mise run models` writes it from models.dev, and it is checked in with a line
of words for each model, to be reviewed like code. What a server says of its
models comes first, and what nobody says stays unknown. Prices are only for
the server they are of, known by its host; the other facts also hold behind a
gateway, where three in four of the servers that have the model grant them.
A DeepSeek price is missing on purpose: it doubles at some hours.

**Requests are compressed.** All of a conversation goes out with every request,
and uploads are slow. From 16 KB on it is gzip for Anthropic (which refuses
anything else) and zstd for OpenAI (which documents it), a third of the size;
435 KB take 4 ms and 1.6 ms. The libraries are the system's: libcurl has both
in the process already, macOS has zlib; Windows has nothing for it, so there
`net` has a small gzip of its own (18 ms for the same, built for size, on a
laptop's battery). A server that
is not known to take it gets plain JSON, and so does one that answers 400 or
415. Only what is new could be compressed each time; that would save those
milliseconds, and cost the memory of every conversation's compressed form.

**OpenAI is told only what is new.** Its server remembers, on a WebSocket, the
last reply it gave there and all before it. So a turn opens one, says the
whole conversation once, and then only the results of each round (`hub`'s
`line`, `llm::socket`).

* The log stays the only truth. A line knows the id of the reply it gave last,
  and a hash of the whole request which that answered, with the address and
  the headers. Both are worked out anew from the log for every request; if
  either differs, the socket is closed and a new one gets everything. So what
  rewinds, compacts, clears or changes the model tells the line nothing.
* A reply counts as remembered only if it would go back just as it came: not
  one that was cut off, or had a call whose arguments had to be mended.
* The server forgot, or the connection is an hour old: all of it once more, on
  a new one, and nobody hears of it. The socket ends after it was asked: that
  is a reply that broke off, like any other. There is no other way to cancel
  than to close it.
* There is no socket to be had: a plain request, which tells what is wrong. If
  that gets through, the conversation does not try again.
* The line is let go 25 s after the turn. What it holds is not worth more, and
  Windows would wake for a sign of life every 30 s. The first request of a
  turn is then whole again, and not compressed: that is in no document.
* Other servers get plain requests, and so does what only warms the cache.

**The cache is the budget.** What a conversation costs is mostly how often it
is read anew, so:

* Requests only ever grow at the end, down to the ids made up for calls of
  another vendor.
* Anthropic caches what it is asked to: up to the end of the system prompt
  (tools included), and up to the last message, a mark that moves along by
  itself. OpenAI does the latter unasked, and explicit marks would gain
  nothing on a log that only grows. `prompt_cache_key` leads all requests of a
  conversation to the same machine, for servers and models that need it.
* `Usage::keeps` has how long the tokens just written are kept, where a reply
  says; else `Provider::keeps` has what the vendors document. Other servers
  are left alone.
* Shortly before that is over the hub repeats the last request with nothing to
  generate (`Agent::warm`), while a tool runs and for half an hour after the
  last request. What comes back is counted and is not in the log. It fails: it
  is not tried again.
* The hub sees that a change of model or effort throws a cached conversation
  away, and asks whether it is meant.

**The program is its own daemon.** There is nothing to install and no second
binary. Who finds no hub binds the socket, starts this program again with the
listening socket as its input, and connects; the connection waits in the
socket until the hub accepts it, so nobody polls or tries again. A lock file
settles who starts it, and lets a hub that leaves be sure that nobody is on
the way. The hub is on its own (`setsid`; on Windows no console, and out of the
terminal's job where that lets it), holds no file or directory of whoever
started it, and leaves by itself. All of this is the same code on every OS
(`ipc`), Windows included, which has Unix sockets too; its reactor can wait for
them from Windows 11 on. A process is called what its file is on macOS and
Windows, so there the hub is started through a second name (a hard link) of the
program, `agent-hub`, next to the socket. The version of `proto`
is in the socket's name, so an updated program starts its own hub next to the
old one. What this costs: a crash of the hub ends every turn in it (the
conversations are on disk), and the HTTP stack's own variables (proxies, certificates) are those of the
terminal that started it.

**A session is a task, not a thread.** Measured with 16 of them: with a thread
each, a piece of a reply arrives 20 µs sooner (360 instead of 380 µs) and an
answer to a front end 10 µs sooner; eight long replies at once take as long and
as much CPU. An idle session then costs 37 KB instead of 20. Tasks already run
on as many threads as there is work for, and what blocks has threads of its own.

**The shell tool loses no work** (`src/shell.rs`).

* The model gets the first and last 16 KB of what a command says. If there is
  more, all of it is in a file from then on (up to 64 MB), which the answer
  names. Files older than a week go when a new one is made.
* A command that outlasts its timeout is answered with what there is so far and
  goes on in the background, which is one step, so the model knows of every
  one there: at most 8 of a session, each with two sleeping
  threads and 32 KB. Its output is always read, so it never blocks on a full
  pipe. How it ended comes from `Tool::poll_news`.
* It belongs to the `Shell` value, so to the session. On Unix a small `sh` waits
  on a pipe for each and kills its process group when the hub is gone, also
  after a `kill -9`; on Windows a job object does. What left its process group
  (`setsid`) is out of reach on Unix.
* A command inherits no file of the hub, whoever opened it, and on Linux the
  kernel ends commands first when memory runs out (`oom_score_adj`).
* On Windows a command takes 0.12 s, where it took 1.3. `PowerShell` starts
  while the model still writes the command (`Tool::expect`) and reads it from its
  input; one whose command did not come goes with the reply (`Tool::settle`). And on battery Windows
  holds back processes without a window, to a third of the speed: the hub, the
  shell and, as its job tells of them, all it starts ask not to be
  (`ipc::process::hurry`).

**The edit tool changes text, not files it remembers** (`src/edit.rs`). It
looks for the exact text in the file as it is now, so there is no reading first
and no state to be wrong: what somebody else changed is not found. All changes
of a call are found in the file as it was, then made together or not at all,
and the file is replaced whole. Line endings are the file's, whatever the
model writes. What fails says what to do next: the line that is not the same,
or the lines it could be. The user sees a diff; the model, which knows what it
wrote, hears "done". It goes wherever the shell can.

**Lossless.** `llm::Message` keeps everything a provider sent, signatures and
unknown blocks included, and which server it came from. Sent back there it is
the same, also to another model: the vendors want that and leave out
themselves what it cannot read. Another server, also one with the same
protocol, gets text, calls and results, and never reasoning as text, which
models start to imitate; the log keeps it for the way back.

**The terminal does the layout.** Transcript lines are printed whole, once;
wrapping, reflow, scrollback, selection and links are the terminal's. Only
the line being written and the prompt below it are ever repainted, and a line
that only grew is not: what is new is written after what is there.

**Control sequences are values.** `ansi::Seq` names each one; `seq![…]` joins
constant ones into a `&'static [u8]` while compiling, `Seq::write` formats the
ones with arguments. No crate above spells out an escape.

## 2. Verification layers

Every property is written once and run at whichever layer you ask for.

| Layer | What | Command | Cost |
|---|---|---|---|
| L0 unit | examples, golden screens | `mise run test` | seconds |
| L1 property | the same harnesses with random inputs (bolero, test engine) | `mise run test` | seconds |
| End to end | the binary against servers we did not write, both APIs | `mise run e2e` | seconds |
| L2 fuzz | the same harnesses, coverage-guided (libFuzzer) | `mise run fuzz <crate> <harness>` | minutes–hours |
| L3 simulation | whole app under seeds: virtual time, faults, reordering | `mise run dst [--seeds N] [--seed S]` | minutes |
| L4 proof | the same properties under Kani (all inputs up to a bound); arithmetic under Verus (no bound) | `mise run prove` (one crate: `prove:vt`) | a second if nothing changed, else up to minutes |
| L5 UB check | Miri: what threads share under 16 schedules each, then every crate that runs without the OS | `mise run miri` | about 12 min |
| L6 concurrency | loom models of the runtime's primitives and net's body exchange | `mise run loom` | minutes |

`mise run verify` runs lint, L0, L1, L4, end to end and a short L3 sweep; the
others are run when what they cover changes. A failing seed is saved in
`tests/regressions/dst-seeds.txt`, a fuzz finding becomes a named test; L0
replays both forever after.

What sits at which layer:

| Component | Proved (Kani; `rt`'s consumer counts: Verus) | Fuzzed | Simulated | Notes |
|---|---|---|---|---|
| `vt` decoder | no panic, bounded state, chunking-invariance | ✓ | ✓ | input is attacker-controlled (paste, remote) |
| `edit` buffer | cursor on grapheme boundary, mentions atomic, undo∘redo = id | ✓ | ✓ | |
| `paint` | frame fits the screen, cursor lands where the model says | ✓ | ✓ (VT screen model) | |
| `find` | index parser never reads out of bounds; score monotone in matches | ✓ | | `.git/index` is untrusted input |
| `sse` | | ✓ any cuts, same events | ✓ | |
| `json` | strings, escapes and skipping stay in bounds | ✓ both ways | ✓ | |
| `llm` | | ✓ any cuts; replies survive the round trip | ✓ | fake servers in `llm::testing`; e2e checks those |
| `agent` | | ✓ random hosts: calls and results pair up, what was said is not said again | ✓ | |
| `altsvc` | parse/serialize round-trip, merge commutative | ✓ | ✓ | |
| `rt` | task state word; lane consumer counts (inductive: any number of consumers); alarm window and leeway; batch share | | loom, exhaustive lane model | the one place with real concurrency |
| `net` types | status codes, URL authority, id table | ✓ | | `http` crate as oracle |
| `proto` | a stream cut anywhere, nothing lost; one way to write a message | ✓ both ways | ✓ | |
| `hub`, `ipc` | — | | ✓ many front ends that come, go, stall and lag | the lock between two hubs: a test with threads |
| `net` backends | — | | sim via the same `Transport` trait | FFI: reviewed, smoke-tested on each OS |

## 3. Determinism contract

* The simulator owns all time (`rt::Instant` is a newtype, never
  `std::time::Instant` in cores), all scheduling (a seeded run queue picks the
  next ready task), all entropy, and every external byte.
* A run is `(seed, scenario) → trace`. Same pair, same trace, byte for byte;
  the simulator asserts this by running each seed twice in `--check-determinism`.
* Faults are part of the seed: short reads and writes, `EINTR`, resizes at any
  byte, lone `ESC` timeouts, HTTP chunk splits, stalls, resets, timeouts,
  out-of-order completions.
* Oracles: invariants checked after every step (editor/paint properties) plus
  end-of-run checks on the simulated screen (what a user would actually see)
  and on every request: what it says, and that there was a reason to send it.

## 4. DX and performance

* Dev builds: many small crates, `opt-level = 0` for ours and 3 for deps,
  `mise run check-targets` checks every OS from any host.
* Release (`mise run build`): everything at opt-level "z", std too, which is
  rebuilt for it. A key and a streamed reply are mostly what the system does for
  us: with "3" for the crates bytes flow through a key costs the same, a reply of
  400 KB 2 of its terminal's 17 million cycles less, and the binary is 171 KB
  larger. A function a measurement finds hot says `#[optimize(speed)]` itself;
  what it calls is as a rule inlined there only if marked `#[inline]`. The flags
  are in `.cargo/dist.toml`. It needs nightly, for std; plain
  `cargo build --release` works on stable, without that.
* On Linux a recorded profile decides instead (`.cargo/profiled.toml`): crates at
  "3", then the terminal session in `tests/providers.rs` runs on an instrumented
  build, and what ran is inlined and laid out for speed, the rest made small.
  It is recorded with every build; two builds can differ by a few bytes of
  layout. A crate whose level changes gets new symbol names, so recording and
  using must share settings (the `record` profile inherits `release`). The steps
  are the `build:*` tasks.
* The binary links only what it uses and starts
  without the OS HTTP stack: that loads when the user begins to type.
* Windows: `harness.manifest` asks for the segment heap (after six long replies
  the hub has 2.9 MB committed instead of 4.3) and long paths; Winsock
  and the random numbers, like WinHTTP, load when first called (a start costs a
  fifth fewer cycles). `CreateProcessW` is called directly (`ipc::process`):
  `std::process` is 18 KB there and searches `PATH` each time. A recorded profile
  was tried and left out: 15 KB less, and no faster.
* The same code took 684 KB there and 613 on Linux, both without a recorded
  profile: 42 KB are
  tables for unwinding, which the system's ABI asks for (and which rule out
  LLVM's outliner), the rest mostly its calling convention.
* Ten open terminals take 4.3 MB together, the hub included (15.6 MB when each
  had a core of its own), and nothing wakes up while they are idle.
* Files are read, not mapped. For `.git/index`, the largest one, reading is 5%
  of the work and mapping it saved nothing up to 10 000 files and 5% at
  100 000, while a file cut short under a mapping kills the process.
* One set of derives of our own (`json-derive`, on `syn`): build time only,
  and what it writes is what one would write by hand.
