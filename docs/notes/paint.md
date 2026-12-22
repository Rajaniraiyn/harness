# paint and screen: implementation notes

## screen

* Cells hold a whole grapheme cluster (first char + optional rest); a char
  joins the previous cluster when `text` finds no boundary between them, and a
  cluster that grows (VS16) takes the next cell if the cursor is right after
  it. Widths are `text::grapheme_cols`, clamped to the screen width. This
  matches paint's layout by construction (real terminals differ on emoji
  ZWJ/VS16; that is documented in the reference).
* Erase uses the default rendition (no BCE). `ED 3` clears scrollback.
* Reflow (`set_reflow(true)`): soft-wrapped rows are joined (trailing blank
  cells of a wrapped row — the gap of an early-wrapped wide char — dropped),
  rewrapped, the cursor keeps its cell offset in its line; a cursor right
  after a line that now ends at the margin is left pending-wrap on its last
  row. Screen top = min(rows − height, cursor row).
* Kani: the whole `Screen` (nested `Vec`s of cells) blew the 5G cap even at
  2x2 with 4 bytes over a 24-byte alphabet, so cursor arithmetic lives in
  `motion::Cur` (used by `Screen` for every cursor change) and is proved for
  any 4 operations with any parameters on screens up to 4x4. The byte parser
  is covered by the exhaustive 1-2 byte test and the bolero harnesses. The
  Unicode seam (`uni.rs`) swaps in an ASCII model under `cfg(kani)`.

## paint

* Rows are laid out *as painted*: `text::visible` is applied while building
  the painted row (tokens replaced by labels), so the layout sees exactly the
  bytes the terminal gets (tabs are already spaces; no tab-spill logic).
* Resize: the painter keeps the bytes of the last painted region. On a width
  change it splits them into hard lines (`\r\n`), measures cluster widths and
  computes where a reflowing terminal puts the cursor relative to the region
  top (exact for the `screen` reflow model). `Caps::reflow = false` keeps the
  row (xterm truncates). If the region no longer fits the new height it is
  abandoned: the next paint starts on a fresh line below the cursor
  (`ESC[K \r\n`), never climbing into what might be transcript.
* `print_above` takes no `View`: it replays the stored region bytes below the
  printed lines (same size only; after a size change the region is dropped
  and the next `frame` paints afresh).
* A live line that only grew is appended where it ends (`Tail`,
  `extend_live`): the cursor goes there and the new text is written. A line that took a new
  row, or whose last cluster goes on, gets a frame. The region bytes kept for
  resizing grow with it. `a_grown_line_looks_painted_at_once` compares every
  step with a full paint. A 3 KB reply: 13 KB written, 65 KB before.
* "Cursor-only" is decided by a word-at-a-time fingerprint of everything but the
  cursor (plus the cursor while a menu is open, for the query underline).
* OSC 133: `finish` sends `C`; `command_done(status)` queues `D;status` for
  the start of the next paint; while a command runs, frames carry no `A/B`.
* `finish` does not emit the exact-fill line break on the last row, so there
  is no blank line between the submitted input and what follows.
