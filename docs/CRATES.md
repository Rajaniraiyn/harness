# Crates and their contracts

Read with [ARCHITECTURE.md](ARCHITECTURE.md) and [VERIFICATION.md](VERIFICATION.md).
Behaviour references: [reference/](reference/). Where this file and a reference
doc disagree, this file wins (it records deliberate changes).

```
pure (no OS, no clock, #![forbid(unsafe_code)]; `no_std`, but for os and proto)
  text ── graphemes, width: one table, made ahead of time          (no deps)
  ansi ── control sequences as values → bytes, `Size`                      (no deps)
  vt ──── bytes / console records → vt::Input                      (dep: ansi, memchr)
  edit ── buffer, tokens, undo, kill ring, history, menu, keymap   (dep: text, vt)
  md ──── lines of Markdown → pieces of text and how each looks    (dep: text)
  paint ─ prompt-region frames + transcript into scrollback        (dep: text, ansi)
  screen  VT screen model: test oracle + simulator's terminal     (dep: text)
  find ── .git/index → candidates, fuzzy ranking                   (no deps)
  json ── codecs and schemas by `json-derive`                       (dep: json-derive)
  sse ─── bytes → events                                            (dep: memchr)
  llm ─── universal messages ⇄ each provider's protocol            (dep: json, sse)
  agent ─ conversation, retries, tools; `Turn` drives it on a `Host`  (dep: llm, json)
  os ──── capability traits: Terminal, Fs, Env, Conn, Listener     (dep: vt)
  proto ─ front end ⇄ hub: `Ask`, `Tell`, `Event`, `Link`          (dep: os)
async glue (no OS calls of its own; time and tasks via rt)
  hub ─── sessions, models, tools, commands, `@` search, history   (dep: agent, proto, find, edit, net, rt)
  app ─── the terminal front end: prompt, keys, looks              (dep: proto, edit, paint, md, vt, rt)
OS shell (may use unsafe + OS APIs; own clippy.toml)
  rt ──── runtime on the OS scheduler + `sim` feature backend
  net ─── HTTP/WS client on OS stacks + pluggable Transport    (dep: rt)
  term ── os::Terminal on termios / Windows console                (dep: rt, vt, os, ansi)
  ipc ─── the hub's socket and lock; starting this program as one (Windows: any)  (dep: rt, os)
  store ─ sessions on disk, append-only JSON lines               (dep: json)
  sim ─── deterministic world + `dst` seed runner                  (dep: everything)
bin
  harness (src/) ─ environment → Config, the tools, real capabilities
```

Time in pure crates is `core::time::Duration` since a caller-chosen epoch.
Async glue gets it from `rt::now()` (`rt::Instant::since_origin()`).

---

## rt

Reference: [find-rt-qos.md §2](reference/find-rt-qos.md). Same API and backends
(Windows Thread Pool + IOCP socket notifications, GCD, Linux lazy pool + epoll +
timerfd), with these deliberate changes:

```rust
// time — every runtime (real or sim) has a clock; never std::time::Instant in callers
pub struct Instant(/* ns since the runtime's origin */);   // Copy, Ord, Hash, Debug
impl Instant { pub fn since_origin(self) -> Duration; pub fn checked_duration_since(self, earlier) -> Option<Duration>;
               pub fn saturating_duration_since(self, earlier) -> Duration; }
impl Add<Duration> / Sub<Duration> / AddAssign<Duration> for Instant
pub fn now() -> Instant;                           // current runtime's clock
pub fn sleep(Duration) -> Sleep; pub fn sleep_until(Instant) -> Sleep;   // Sleep { deadline, is_elapsed, reset }
pub fn timeout<F>(limit: impl Into<Option<Duration>>, f: F) -> Timeout<F>; // Output = Result<F::Output, Elapsed>
// tasks
pub fn run<F: Future>(f: F) -> F::Output;
pub fn spawn<F: Future + Send + 'static>(f: F) -> JoinHandle<F::Output>;
pub fn spawn_blocking<F: FnOnce() -> R + Send + 'static, R: Send + 'static>(f: F) -> JoinHandle<R>;
pub fn os_callback<R>(f: impl FnOnce() -> R) -> Option<R>;
pub struct JoinHandle<T>;                          // Future + Unpin + Send + Sync; abort(), is_finished()
// io (readiness, sticky) — Unix fds, Windows sockets; Windows `poll_signaled` for a kernel object, in what `run` polls itself
pub struct Interest; pub struct ReadyEvent; pub struct Registration;
// sync
pub mod sync { pub struct AtomicWaker; pub mod oneshot; }
// entropy
pub fn random_u64() -> u64;                        // OS entropy; seeded under sim
// simulation (cargo feature "sim")
#[cfg(feature = "sim")] pub mod sim;
```

`rt::sim` (feature `sim`):

* `Sim::new(seed: u64)`, `Sim::block_on(f)`: runs `f` and every task it spawns
  on **one thread**; virtual clock starts at 0. When no task is runnable the
  clock jumps to the earliest timer; when nothing is runnable and no timer is
  armed the run is **deadlocked** → `block_on` panics with the list of live
  tasks (a DST failure, not a hang).
* Scheduling: among runnable tasks the next one is chosen with the seeded RNG
  (`Policy::Random`, default) or FIFO (`Policy::Fifo`). Timers firing at the
  same instant fire in arm order. Same seed ⇒ same poll order, byte for byte.
* `spawn_blocking` runs the closure as a task on the sim thread.
  `Registration` returns `Unsupported` under sim (the world uses
  channels, not fds). `os_callback` just calls `f`.
* `rt::now()`, `sleep`, `timeout`, `spawn`, `random_u64` dispatch to the sim
  when called inside `Sim::block_on` (thread-local), otherwise to the
  process's one runtime. Without the feature there is no dispatch cost.
* `sim::rng()` gives the world access to the same seeded stream; `sim::trace()`
  records (time, task id, event) for determinism checks.
* Waking a sim task from another thread is a bug → panic.
* No scheduling classes: everything runs at the priority the program was
  started with (on battery too: `ipc::process::hurry`), and there is one timer
  driver.
* `rt::linux::spawn_thread` starts every worker thread on Linux, with signals
  sent to the process blocked, so they reach only the main thread, which owns
  the terminal.

## net

References: [net-core.md](reference/net-core.md), [net-backends.md](reference/net-backends.md).
Client, ClientOptions, Request, Response, BodyStream, WsConnection/WsMessage,
NetError. Deliberate changes:

* One set of options for every OS, the ones this program sets. Left out: a
  preferred HTTP version, what a network may cost, accepting certificates
  unseen, a proxy other than the system's, no cookies, other limits on
  redirects and connecting, headers and a URL to start from. A deadline for
  a whole request is `rt::timeout` around it.
* Bytes in, bytes out: framing is `sse`'s, encoding `json`'s, so a body or a
  WebSocket message can feed either.

* Backends: Linux libcurl (`dlopen`, by libc: `platform/dl.rs`), Apple NSURLSession, Windows **WinHTTP only**
  (no Winsock/QUIC stack); elsewhere `Unsupported`.
* The backend contract is a public trait, so the simulator can plug in:

```rust
pub mod transport {
    pub struct Prepared { /* as in the reference: method, url: Url, headers, body, idle, decompress, h3 */ }
    pub struct ChunkSender;  pub struct Head;  pub struct HeadInfo;  pub enum Chunk<'a>;  pub enum Pushed;
    pub trait BodyControl: Send + Sync + 'static { fn set_paused(&self, paused: bool); fn cancel(&self); }
    pub trait Transport: Send + Sync + 'static {
        fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError>;
        fn learns_alt_svc(&self) -> bool { false }
        fn warm_up(&self) {}
        fn connect_ws(&self, req: Prepared) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> { /* Unsupported */ }
    }
    pub trait WsTransport: Send + Debug {
        fn send(&mut self, text: Bytes) -> Result<(), NetError>;   // queued
        fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>>;
    }                                                              // dropped: closed
}
ClientOptions::transport(Arc<dyn Transport>)   // default: the platform backend
```

* A WebSocket sends text and is closed by dropping it: no pings, no binary
  messages, no closing with a code of one's own. `idle_timeout` counts while
  somebody waits for a message; `rest` says whether one that nobody listens to
  is still open.
* All deadlines use `rt` timers, so under `rt::sim` they run on virtual time.
* Pure parts (Alt-Svc parse/merge/serialize, policy: redirects,
  URL join, expected length, header rules) live in modules with no OS
  dependencies and carry the properties from net-core.md §8.

## term

Reference: [input-and-repl.md §6](reference/input-and-repl.md). Implements
`os::Terminal` for Unix (termios via rustix, SIGWINCH/SIGCONT self-pipe, fd
readiness through `rt::Registration`, restore on panic and fatal signals,
`Modes::restore` written from the handler) and Windows (console modes,
`ReadConsoleInputExW` records decoded with `vt::win32` → `TermEvent::Inputs`, or
VT input → `TermEvent::Bytes`; `rt::windows::poll_signaled`; console-close
restore). Non-interactive stdin yields `TermEvent::Bytes` of whatever arrives.
Also `term::RealFs` implementing `os::Fs` over `rt::spawn_blocking`.

## vt

Reference §2. A non-blocking `Decoder` (the reference's `Pending`):
`extend(&[u8])` / `spare`+`commit`, `next(now) -> Step { Input(vt::Input) | NeedMore { deadline: Option<Duration> } }`,
`expire(now)`. Plus `vt::win32`: pure decoding of console key records (a plain
struct mirror of `KEY_EVENT_RECORD`, no windows-sys) and paste coalescing.
Deliberate changes: decode kitty keyboard `CSI u` fully (Shift kept, event
types/alternate keys parsed, release events dropped), F-keys and Insert, focus
`CSI I`/`CSI O` → `Input::Focus`, `Report` replies (DECRPM, DA1, kitty flags,
CPR). Encoders for what we request: `vt::modes::{enable, restore}` bytes.

## ansi

`Seq`, `Sgr`, `Mode`, `Mark`, `Color`: what the crates below write to a
terminal, by name. `seq![Seq::Hide, Seq::Column(1)]` is an exactly sized
`&'static [u8]` built at compile time; `Seq::write(&mut Vec<u8>)` is for
arguments known only at run time. A test compares every one with the bytes a
terminal expects.

## edit

Reference §3, §5.1. Pure editor model: `Buffer` (text, cursor, atomic tokens,
dirty-row tracking, `rev`), `History`, `Menu`, `Action`, `default_action(KeyEvent)`,
`Editor::apply(Action) -> Outcome`. Deliberate additions: undo/redo (grouped by
edit kind, tokens restored), kill ring + yank / yank-pop, transpose, history
serialization (pure `to_bytes`/`from_bytes`; the app persists it via `os::Fs`),
reverse history search state machine. Every op keeps the invariants in
input-and-repl.md §8 (9–18); `Editor::check()` asserts them.

## paint

Reference §4, §5.2. Pure painter: `Painter::frame(&View, Size, &mut Vec<u8>)`,
cursor-only frames, `print_above(&Line)` (a line for the terminal's
scrollback above the prompt region, printed with the next frame), `finish(&View, Size, &mut Vec<u8>)` (final frame shows the whole
submitted input, not the 8-row window), OSC 133 marks, synchronized output.
`View` is plain data (prompt, text, cursor, token ranges + labels, placeholder,
menu items + selection + anchor column, notes above the input, a footer below
all, the live line) so paint
does not depend on edit. All of these but the input are `Line`s: text in runs of
one `Style`. A short screen does without the footer first, then without notes. The live
line is the one still being written; it takes half the screen at most. While it
only grows, `frame` writes just the new text; with nothing new, nothing.

## md

Markdown as it streams. `Markdown::line` takes a finished line and gives its
pieces, `peek` those of the line being written; between lines it keeps 16 bytes
(inside a code block, column widths of a table), so how a stream was cut cannot
matter. Marks go once they are known to be marks; one that nothing closes stays.
Lines are not joined, wrapped, framed or indented. A row of a table is as wide as
the rows above it need. Code is coloured by what most languages share.

## screen

A VT screen model good enough to be the oracle for paint and the simulator's
terminal: printable text with wide chars and xterm autowrap (pending-wrap),
CR/LF/BS/TAB, scrolling into a scrollback buffer, CUU/CUD/CUF/CUB/CHA/CUP/VPA,
EL/ED, SGR (tracked per cell), DECSET/DECRST tracking (25, 2004, 2026, 1004, kitty
push/pop), OSC 133 marks recorded, BEL counted, resize (no reflow, and an
optional reflow mode). Queries: cursor, row text, cell, scrollback, modes.
Unknown sequences are recorded, never panic.

## find

Reference: [find-rt-qos.md §1](reference/find-rt-qos.md). Same index parsing
(v2–v4, SHA-1/SHA-256, sparse/skip-worktree), folder synthesis, two-stage
ranking (mask prefilter, greedy, fzf-v2 DP rescoring of the best `limit × 8`),
same bonuses and tie-breaks. Finding the repository is `hub::discover`.

## proto

Messages by position (`Wire`): both ends are this program, so there are no names
in them, nothing to escape and nothing to look up, and a field or variant left
out does not compile. Each comes behind its length, over any `os::Conn`. A front
end in another language needs something in between that speaks for it. `VERSION`
counts every change of the format; the hub's socket has it in its name, so two builds that
differ do not meet. `Link` buffers both directions; `pipe()` is a connection
inside the process.

| A front end asks | and is told |
|---|---|
| `Open` (directory, environment), first | `Opened`, then the log so far as `Event`s and what follows |
| `Enter`: a line the user entered, a message or a `/` command | `Event`s, `Ran`, `Note`, `Help`, or a `Question` |
| `Answer`: a choice's value, or none | what the command would have been told |
| `Suggest`: a text and where the cursor is; `Took`: what was picked | `Suggestions`: what fits there |
| `Unsay`: take back what waits | `Unsaid` |
| `Cancel`, `History`, `Warm`, `Leave` | `State`, `History`, —, `Bye` or a `Question` |

A front end need ask what fits only for an input that begins with a `/`, or
behind an `@`; of several asks at once the hub answers the last. `State` comes
whenever it changes: whether the session works, what waits, and
how many of this front end's asks are done with (`seen`). So a front end knows
when a line has had its effect without a request having an id. A message taken
during a turn steers it; `Event::Said` tells when the model got it. A
`Question` is a prompt and `Choice`s; `SURE` marks one whose first choice is
yes. `words` has the sentences the hub and every front end
need: tokens, usage, what a compaction did.

## hub

`Hub::new(client, fs, background, keep, prepare)`: `fs` is where `@` looks,
`keep` where conversations and entered lines are written down, if anywhere; `prepare` makes a session's model
configuration and tools from what its front end said of its place. `attach`
serves one connection, `serve` a listener until nobody has been connected and
nothing has run for `IDLE` (10 s). The log joins pieces of text, shares what is
in the conversation too with it, and keeps the last 4 MB.

* Closing a connection only stops watching. `/exit` ends the session, unless
  others watch it.
* `/resume` and `/fork` move a `Viewer` to another session, whole: its
  connection, its question and what it was told.
* A session nobody watches goes on, if the hub is one that stays
  (`background`); one in the front end's own process ends with it.
* Sessions share the HTTP client, the history of what was entered and, in the
  same directory, the list of its files.

## ipc

`connect(dir, version, argument)` finds the hub or starts one, `inherit(dir,
version)` is the hub's side; what differs between Unix and Windows is in `sys`.
The directory must be the user's alone (0700), or it is refused: keys go
through the socket. `keep_files` has no new process inherit a file (one system
call on Linux). On Windows `process` starts one, the hub or a shell, with the
handles and the job it is given, and has the system not hold it back
(`hurry`).

## store

One append-only file of JSON lines a session ([notes](notes/store.md)). It
knows nothing of messages: `llm::Message` is `json::Encode + Decode`, and
everything in it survives.

```rust
Store::new(Arc<dyn Disk>)                          // `Os::new(state_dir)`, `testing::Memory`
Store::{create(now, random, cwd, from), open(id)}  // -> Session: the only writer
Store::read(id, entry, &mut each)                  // the way back from an entry, newest first
Store::recent(cwd, limit)                          // -> Vec<Saved>
Session::{append(now, &Body), rewind(now, to)}     // -> the entry's number
Session::sync()                                    // -> a closure for `rt::spawn_blocking`
```

All of it blocks, for microseconds but for `sync`. `Disk` and `File` are
the seam for the simulator: `testing::Memory` (feature `testing`) fails and
loses power when told to.

## app

The front end: reads `os::Terminal` events, decodes with `vt`, edits with `edit`,
paints with `paint`. Lines go to the hub as they are; what it tells is shown by
`Transcript` (pure) and printed above the prompt. A `proto::Question` takes the
prompt's place, with search, keys and marks. Non-interactive: plain lines in,
plain replies out.

Entry point (stable contract for the binary and the simulator):

```rust
pub struct Caps {
    pub term: Box<dyn os::Terminal>,
    pub env: os::Env,
    pub hub: Box<dyn os::Conn>,    // a socket, or one end of `proto::pipe`
    pub open: proto::Open,         // the place the session is to run in
}
pub async fn run(caps: Caps, first: Option<String>) -> std::io::Result<i32>;   // exit status
```

* Runs entirely on `rt` (time via `rt::now`/`rt::sleep`, tasks via `rt::spawn`),
  so under `rt::sim` the whole session is deterministic.
* After every handled event, in debug builds and under sim, it calls
  `Editor::check()` and `Painter::check()` (invariant oracles).
* Tools may run at once. While they do, each is a row above the input (the
  first with its newest line); a call that is over is printed, in the order of
  the calls: a row with how it went and how long it took, then the first two and
  last three lines of its output (one line left out is shown instead). Of a diff
  it is twelve each, and the row counts them. The model gets what the tool returns.
* Below the input are the keys that matter now, the model, its effort, how full
  the conversation is (`Tell::State`) and the directory, as far as they fit.
* A colour repeats what a sign or word says. Under `NO_COLOR` Markdown is shown
  as it was written. `screens.txt` has what all of it looks like, as a test.
* Esc / Ctrl+C during a turn has the hub cancel it: the body is dropped (→ transport
  cancel), so are the tools, and the log keeps what was said.
* One command table for the terminal and for pipes: `/help`, `/clear`,
  `/compact [focus]`, `/model [id]`, `/effort [level|default]`, `/resume [number]`, `/usage`,
  `/exit [stop|background]` (menu at line start).
  A level is offered if it is known that the model takes it (`llm::Provider::facts`).
  Through a pipe nobody is asked about the prompt cache.

## sim

A `World` on `rt::sim`: `SimTerminal` (a `screen::Screen` + scripted typist with
timing jitter, resizes at any byte, short writes), `SimFs` (in-memory tree incl.
a generated `.git/index`), `SimTransport` (both providers' servers, scripted: chunk
splits, stalls, resets, timeouts, tool calls), `SimTool` (does what its input
says). A turn is all exchanges for one message. Scenario generators from the seed; oracles
after every step; `dst` binary: `--seeds N`, `--seed S` (replay + trace),
`--check-determinism` (each seed twice, traces equal).
