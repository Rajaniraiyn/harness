# app: implementation notes

Contract: CRATES.md §app (`Caps`, `Config`, `AgentConfig`, `run`). Behaviour
reference: input-and-repl.md §3.5–3.6, §5, §7.4.

## Shape

* `session.rs` — interactive loop, one task. Each iteration: drain the
  `vt::Decoder`, apply inputs, paint once (suggestions asked at most once per
  frame), write once, then wait on one `poll_fn` over: the running turn, the
  mention load, the history save, up to 256 terminal events, the decoder
  deadline (`rt::sleep_until(Instant::from_origin(d))`).
* `piped.rs` — non-interactive (also `TERM=dumb`): `\n`-separated lines,
  replies written as plain text (control characters other than `\n`/`\t`
  dropped). With a first message only that is answered (stdin not read).
  Exit 1 when any turn or command failed.
* `agent.rs` — a `Turn` is a boxed `Send` future polled inline by the session
  (no task): dropping it cancels the request (drops the body). Echo sleeps
  `ECHO_WORD_DELAY` between words. Endpoint: POST, SSE via
  `completion.rs` (`net::SseDecoder` + `json::fields`); a JSON reply (error
  status or a server ignoring `stream`) is read whole (≤ 64 KiB). A failed or
  cancelled turn leaves no trace in the conversation.
* `json.rs` — encoder + total, depth-bounded (64) field walker:
  `choices[0].delta.content`, `choices[0].message.content`, `error.message`,
  `error` (string).
* `transcript.rs` — streamed text → whole lines for `Painter::print_above`
  (cut at `\n`, or at the last space within `cols − 1`, or hard); the
  unfinished tail is the footer while a reply streams.
* `mention.rs` — reference §5.3 semantics; the index is discovered/read/parsed
  in an `rt::spawn` task through `os::Fs`, lazily on the first `@`; one stat
  per new `@` (keyed by its start offset) to pick up a rewritten index; only a
  changed listing triggers `Editor::refresh_suggestions`.
* `command.rs` — `/help`, `/clear`, `/model [name]`, `/exit` (`/quit`,
  `exit`, `quit`, `:q`); only `/` + letters is a command (`/usr/bin …` is a
  message). The menu hides when the word is exactly the only match, so
  Enter submits.

## Decisions

* The submitted input stays on screen as the finished prompt line (paint
  `finish`), so typed messages are not echoed again; the CLI's first message
  and queued messages (Enter during a reply) are echoed `> text`.
* Enter during a reply queues the line (commands too, except `/exit`): the
  input leaves the region without a final frame and the placeholder reads
  "1 message queued"; queued lines are echoed and run in order once the
  reply ends, so nothing ever lands between a reply's lines (`app 10`).
* Resize: never paint for the old geometry once a resize is known (the
  terminal has already reflowed; the painter models the reflow from the
  bytes it last wrote) — `app 22651`. The size is also re-read with
  `Terminal::size()` right before every frame / `print_above` / `leave`, so
  a frame is laid out for the current window even when the resize
  notification is still queued (`app 811`).
* Remaining (inherent) race: a resize landing *while the terminal consumes
  a frame* reflows a half-written region; no output protocol makes cursor
  climbs survive that (relative moves and DECSC both refer to rows the
  reflow just changed). The sim's stale-frame relaxation now applies only
  to that case (and to apps that don't re-read the size): `TermStats::
  stale_writes` no longer counts writes made after the app read the
  current size (app: 15 of 2000 seeds stale vs 461 for `mini`).
* Esc (menu closed, no search) or Ctrl+C during a reply cancels it
  (status 130 in OSC 133 `D`); errors give `D;1`.
* An unknown terminal size (`0×0`) is laid out as 80×24 (`os::Size::or_fallback`).
* `paint::Caps::for_env(term, None)`: `os::Env` carries no `NO_COLOR`
  (cross-crate gap; see below).
* History: loaded before the first frame, saved after each non-empty submit
  in a background task (one write in flight, coalesced), awaited at exit.

## Testing

`testing` feature: `ScriptTerm` (scripted events on the runtime clock,
writes into a `screen::Screen`, `Closed` after the script) and `MemFs`.
`tests.rs` runs `app::run` under `rt::sim::Sim` end to end (echo, history,
commands, menus, mentions with a generated `.git/index`, cancel, resize +
suspend, endpoint SSE through a scripted `Transport`, piped mode).

A livelock found while writing them (an `@` re-triggering an index stat
forever, with zero virtual time passing) was not caught by the simulator's
deadlock detection or time limit; a step limit in `rt::sim` would catch it.

## Cross-crate gaps

* `os::Env` has no `no_color`; `Config` has no room for it either.
* Binary size is dominated by std (backtrace symbolizer gimli/addr2line/
  miniz/demangle ≈ 100 KB, `.eh_frame` ≈ 85 KB), `net` + curl backend and
  `rt` (≈ 165 KB); `app` + `harness` ≈ 76 KB of `.text`.
