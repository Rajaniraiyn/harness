# sim — implementation notes

Brief: CRATES.md §sim. A run is `(scenario, seed) → Report`; `dst` sweeps
and replays, `cargo test -p sim` replays `tests/regressions/dst-seeds.txt`
plus a short sweep run twice.

## Scenarios

| name | what runs | localizes to |
|---|---|---|
| `app` | `app::run` (Endpoint agent on the scripted server, `TERM=xterm-256color`, history file on) | app |
| `search` | `app`, with messages often recalled through Ctrl+R (hits, corrected queries, giving up); apart so that `app` seeds keep their meaning | edit |
| `mini` | `sim::mini`: a ~600-line REPL straight from vt/edit/paint/find/net over the same capabilities | world, pure crates |
| `net` | `net::Client` + `SimTransport` without a terminal: SSE reassembly, faults, deadlines, a 768 KiB body read slowly (backpressure) | net |
| `paint` | random editor actions → `Painter` → `Screen` (frames split at random bytes, resizes), invariants after every step | edit, paint, screen |

`app` and `mini` share one generated session (`scenario::generate`) and the
same oracles, so a failure in `app` that `mini` does not show is the app's.

## Determinism

* Scheduling: `rt::sim::Sim::new(seed)` with `Policy::Random`; virtual time.
* World randomness: `rng::Rng::derive(seed, component)` per component (term,
  fs, server, typist, repo, scenario): a component's draws do not shift when
  another draws more.
* No `HashMap`, threads, clocks or OS I/O inside a run (the binary reads the
  wall clock only to print seeds/s). `--check-determinism` runs each seed
  twice and compares trace hash, steps, virtual time and transcript.

## World pieces

* `SimTerminal`: input is a queue (`Bytes`, `Resize`, `Resumed`, `Closed`);
  reads are coalesced or short (seeded); screen replies go back into the
  queue after the key being typed (a terminal never splits its own
  sequences); a resize can land at a seeded byte of the next output write;
  cooked mode (not raw) applies ONLCR; dropping it while raw writes the
  restore bytes (as `term` does). `TermStats::stale_writes` counts writes
  whose frames may have been computed for a size the screen no longer had.
* Typist (`typist::Act`): keys encoded legacy or kitty (once the app pushed
  `CSI > 1 u` and the terminal supports it); escape sequences split with gaps
  just under the decoder's deadlines (≤ 29 ms after `ESC`, ≤ 99 ms inside);
  a legacy lone Esc is followed by ≥ 120 ms; bracketed pastes in pieces;
  bursts; Ctrl+Z → waits for `suspend()` → `fg`; external SIGTSTP/SIGCONT and
  SIGSTOP/SIGCONT. Waits (`Ended`, `Streaming`, `Shown` below the cursor,
  `Quiet`, `Exit`) are on the world's change signal with virtual-time limits.
* `SimFs`: `BTreeMap` tree, `repo()` writes v2–v4 SHA-1/SHA-256 indexes via
  `find::testing`, seeded read/write errors and slow ops (`rt::sleep`);
  implements `find::Probe` too.
* `SimTransport`: per exchange a `Plan` (latency, first byte, reply, piece
  size 1–400 bytes, gaps, CRLF, keep-alive comments) and a `Shape` (reply,
  slow, status + JSON error, refused, reset at a fraction, stall, hang,
  bulk). Native `connect`/`idle` deadlines are enforced by the server on
  virtual time; `total` is the core's. Pause/resume and cancel follow the
  `BodyControl` contract. `ServerLog` is the ground truth for oracles.

## Shrinking

A failing seed is also printed with `--shrink HEX`: the smallest session that
still fails the same way. `Shrink` is a set of things the *generator* leaves
out (one bit per step, one per source of trouble), so turn numbers, waits and
recalls always agree and `tests/dst.rs` checks that any subset passes.

## Oracles (`oracle::check`)

No panic (caught, plus `Sim::panicked`), no deadlock (`rt::sim` panics),
exit status (0; piped: 1 when a reply failed), the typist reached the end
before the app exited, one exchange per message with `stream: true`, the
current `/model`, and the typed text in the last user message; every
exchange ended. On the final screen (logical lines, whitespace-normalized):
each message's lines and each delivered reply in order, each nonce exactly
once (recalled messages twice); cancelled or failed replies at most once;
before Ctrl+D the cursor is inside the prompt region (last OSC 133 `A`) and
the transcript above it; modes restored (bracketed paste, kitty, sync,
focus off, cursor visible); pasted control characters never set a private
mode (`NOISE`).

Relaxations, each for a behaviour a real terminal shares:

* `may_repeat`: a resize while a message was typed may leave a copy of the
  abandoned prompt region above (paint notes: "never climbing into what
  might be transcript"), so a message may show more than once.
* Stale frames (`Report::stale`, ~25% of interactive runs): when the screen
  saw output computed for an old size, rows may be erased or misplaced, so
  only "never shown too often" is checked. Seen in practice: a frame for
  the old width climbs one row too many after a widening reflow and erases
  the reply above (mini 401, app 811).

Stale-write accounting: a write counts as stale only when the app had not
read the current size (`Terminal::size()`) since the screen changed, or a
resize landed inside it. The snapshot checks (cursor / last transcript row
vs the final `A` mark) use the snapshot's own transcript rows (`app 957`:
a later reflow shifted the final screen's rows).

## Findings

* paint: a region that no longer fits after a resize is abandoned and its
  copy stays above (by design; makes messages show twice).
* Races between a resize and frames already computed (app batches events
  and paints once per event, so a frame for bytes typed before a resize is
  written after it): the transcript row above can be erased. Inherent with
  cached sizes; querying `term.size()` per frame narrows it.
* app (fixed): a message submitted while a reply streams was shown as
  "queued until the reply ends" in the middle of that reply's text; now
  the placeholder says it is queued and it is echoed after the reply. The scenario waits for replies (≤ 900 s) so this is rare;
  queued submissions have no oracle yet.
* app (seed `app 22651`, fixed in app, now a regression): on
  `TermEvent::Resize` with `dirty` set, `session.rs` paints the pending
  frame at the old width "so the reflow model starts from the true
  screen". When reply text, not input read before the resize, made it
  dirty, the terminal has already reflowed, so that frame is stale. Its
  `\e[1A` then lands inside the wrapped reply and the reply's first line
  is printed twice. Fix: don't paint at the old size after reading a
  Resize (invalidate and repaint at the new size).
* Legacy Esc typed ahead while the app is still starting is read together
  with the next key (Esc+Enter becomes Alt+Enter, a newline). A real tty
  does the same. The typist now waits until the app has read the Esc
  before it waits out the decoder timeout (`app 14540`, `app 14750`).

## Deferred

* Oracle for queued messages (submit while streaming), Echo agent, `@"…"`
  quoted mentions, folder descend with Tab, Windows
  `TermEvent::Inputs` (records) and win32-input-mode bytes.
* WebSocket servers (`connect_ws` is `Unsupported`).
* Workspace builds unify `rt/sim` into every crate (`cargo build --workspace`);
  the release binary (`-p harness`) is unaffected.
