# app: implementation notes

Contract: CRATES.md §app (`Caps`, `Config`, `run`). Behaviour
reference: input-and-repl.md §3.5–3.6, §5, §7.4.

## Shape

* `session.rs`: the interactive loop, one task. Each iteration: drain the
  `vt::Decoder`, apply inputs, paint once (suggestions asked at most once per
  frame), write once, then wait on one `poll_fn` over: up to 256 terminal
  events, the turn, the mention load, the model list, the history save, the
  decoder deadline (`rt::sleep_until(Instant::from_origin(d))`). The terminal
  is polled first: a key never waits for a flood of output.
* `piped.rs`: non-interactive (also `TERM=dumb`): `\n`-separated lines,
  replies written as plain text (control characters other than `\n`/`\t`
  dropped). With a first message only that is answered (stdin not read).
  Exit 1 when any turn or command failed.
* `chat.rs`: the conversation: `agent::Agent`, the model and its effort, the
  turn under way (polled inline, no task: dropping it cancels the request and
  the tools).
* `host.rs`: `agent::Host` on `net` and `rt`: requests, bodies, sleeping, tools.
* `models.rs`: providers and the models they list; which one a name means.
* `save.rs`: the history file, read once and written in the background.
* `transcript.rs`: `agent::Event`s → whole lines for `Painter::print_above`;
  the unfinished one is the live line.
* `mention.rs`: reference §5.3 semantics; the index is discovered/read/parsed
  in an `rt::spawn` task through `os::Fs`, lazily on the first `@`; one stat
  per new `@` (keyed by its start offset) to pick up a rewritten index; only a
  changed listing triggers `Editor::refresh_suggestions`.
* `command.rs`: one table and one executor for both front ends; what only a
  front end can do (clear the screen, exit, wait for the model list) comes
  back as `Then`. Only `/` + letters is a command (`/usr/bin …` is a message).
  The menu hides when the word is exactly the only match, so Enter submits.

## Decisions

* The submitted input stays on screen as the finished prompt line (paint
  `finish`), so typed messages are not echoed again; the CLI's first message
  and messages sent during a reply are echoed `> text`.
* Enter during a reply sends the message to the hub at once, which hands
  everything waiting to the model with its next request, after the results of
  the tools. The input leaves the region without a final frame, the
  message waits in sight above the input, and is echoed where the
  model got it (`Event::Said`), so nothing lands inside a paragraph of the
  reply (`app 10`). A command waits for the end of the turn, and so does what
  is typed after it.
* Up on the first row takes back all that waits, to be edited in front of
  what is being typed. The hub decides what the model did not get yet
  (`Ask::Unsay`). Esc needs no rule of its own: the turn ends, and what waits
  begins the next one.
* Nothing is below the input but the menu. The status, what waits and the
  hints of a search or a question are `paint::View::notes`, above it.
* "Compact first" puts the switch in the queue and runs `/compact`: when that
  is done the switch runs, and has no cache left to ask about.
* A short dim rule with the turn's tokens separates it from the next;
  `/usage` has the whole conversation's, what was summed up included.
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
  current size (app: 15 of 2000 seeds stale).
* Esc (menu closed, no search) or Ctrl+C during a reply cancels it
  (status 130 in OSC 133 `D`); errors give `D;1`.
* An unknown terminal size (`0×0`) is 80×24 from `ansi::Size::new` on: past the
  terminal there is no size 0.
* History: loaded right after the first frame (keys typed meanwhile wait in
  the terminal), saved after each non-empty submit
  in a background task (one write in flight, coalesced), awaited at exit.

## Testing

`testing.rs`, for tests only: `ScriptTerm` (scripted events on the runtime clock,
writes into a `screen::Screen`, `Closed` after the script) and `MemFs`.
`tests.rs` runs `app::run` under `rt::sim::Sim` end to end (echo, history,
commands, menus, mentions with a generated `.git/index`, cancel, resize +
suspend, both providers' SSE through a scripted `Transport`, piped mode).

A livelock found while writing them (an `@` re-triggering an index stat
forever, with zero virtual time passing) is why `Sim::step_limit` exists.
