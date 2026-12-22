# Reference: `crates/input` (line editor) and the `harness` binary (REPL / CLI)

Source of truth: reference clone `/tmp/harness-rust-src/repo` (read-only). This document
describes observed behaviour precisely enough to rebuild it. File:line pointers are to
the reference tree.

Sizes: `vt.rs` 1211, `paint.rs` 1736, `platform/windows.rs` 1166, `editor.rs` 919,
`buffer.rs` 803, `platform/unix.rs` 605, `grapheme.rs` 494 (+ generated `grapheme/table.rs`
1409), `display.rs` 264, `bind.rs` 249, `menu.rs` 189, `history.rs` 123, `keys.rs` 114,
`lib.rs` 88, `platform/mod.rs` 87. Binary: `src/cli.rs` 542, `src/agent.rs` 335,
`src/cmd/ping.rs` 168, `src/main.rs` 39.

---

## 0. Architecture at a glance

```
OS bytes / console records
   │  platform::{unix,windows}::Term   (raw mode, signals, reactor readiness, size, write)
   ▼
vt::Pending  (never blocks; stalls report a deadline)  ──►  keys::KeyEvent
   ▼
Helper::action(key) -> bind::Action       (default_action = built-in keymap)
   ▼
Session::act / menu_action  ──►  buffer::LineBuf (text, cursor, tokens, dirty rows)
   ▼                                   history::History, menu::Menu
paint::Painter::render  ──►  one String frame  ──►  Term::write (one syscall, retried)
```

- Dependencies: `memchr`, `unicode-width` (0.2), `rt` (own async runtime: reactor,
  `spawn_blocking`, `timeout`, `Registration`, Windows `HandleWait`), Unix: `rustix`
  (termios, poll, pipe, fs, stdio), `libc` (sigaction only), `errno`; Windows:
  `windows-sys` (Console, Threading). No crossterm/termwiz. Dev: `unicode-segmentation`
  (reference oracle for own grapheme code).
- Already a partly sans-IO design: `vt::Pending` is a pure byte→key state machine
  driven by `extend`/`next_key`/`deadline`/`expire`; `LineBuf`, `History`, `Menu`,
  `Painter` are pure (Painter produces a `String`, never writes). The impure parts are
  `platform/*` and `Editor::read_line`'s async loop.
- Release profile: `panic = "abort"`, `input`/`harness`/`find` at `opt-level = "s"` (z
  measured 44% slower repaint, 51% slower search), everything else `"z"`/3.

---

## 1. Public API (`lib.rs` re-exports)

```rust
pub use bind::{Action, default_action};
pub use editor::{Editor, Helper};
pub use keys::{KeyCode, KeyEvent, Mods};
pub use menu::Suggestion;
#[cfg(fuzzing)] pub mod fuzz { pub fn decode(data: &[u8]); }   // fuzz entry, hidden
```

### 1.1 Keys (`keys.rs`)

| Type | Definition |
|---|---|
| `Mods(u8)` | bitset: `SHIFT=1`, `ALT=2` (Option on macOS), `CTRL=4`, `SUPER=8` (Cmd/Win, only if forwarded). `NONE`, `is_empty`, `contains(other)` (all bits), `union`, `BitOr`, `BitOrAssign`. `pub(crate) from_flags<N>(flags:u32, table:[(u32,Mods);N])`. |
| `KeyCode` (`#[non_exhaustive]`) | `Char(char)` (with CTRL it is the **lowercase** letter), `Enter`, `Tab` (Shift+Tab = Tab+SHIFT), `Backspace`, `Delete`, `Left`, `Right`, `Up`, `Down`, `PageUp`, `PageDown`, `Home`, `End`, `Esc` (lone), `Paste(String)` (line ends normalized to `\n`). No F-keys, Insert, mouse, focus. |
| `KeyEvent { code, mods }` | `new(code, mods)`, `plain(code)`. Derives Clone, Debug, PartialEq, Eq, Hash. |

### 1.2 `Action` (`bind.rs`, `#[non_exhaustive]`)

`Insert(char)`, `InsertText(String)`, `Newline`, `Accept`, `Interrupt`, `Eof`, `Suspend`,
`ClearScreen`, `MoveLeft`, `MoveRight`, `MoveWordLeft`, `MoveWordRight`, `MoveLineStart`,
`MoveLineEnd`, `MoveUp`, `MoveDown`, `PageUp`, `PageDown`, `MoveBufStart`, `MoveBufEnd`,
`DeleteLeft`, `DeleteRight`, `DeleteWordLeft`, `DeleteWordRight`, `DeleteToLineStart`,
`DeleteToLineEnd`, `HistoryPrev`, `HistoryNext`, `Complete`, `Dismiss`, `CompletePrev`,
`Ignore`. `pub fn default_action(KeyEvent) -> Action`.

### 1.3 `Helper` trait (static dispatch; `Editor<H>` owns `H` by value)

```rust
pub trait Helper {
    fn action(&mut self, key: KeyEvent) -> Action { default_action(key) }
    fn suggest(&mut self, line: &str, cursor: usize)
        -> Option<(usize, impl Iterator<Item = Suggestion>)> { None }   // RPITIT
    fn accepted(&mut self, suggestion: &Suggestion) {}
    fn poll_changed(&mut self, cx: &mut Context<'_>) -> Poll<()> { Poll::Pending }
}
impl Helper for () {}
```

- `suggest`: `Some((start, items))` → accepting replaces `line[start..cursor]` with
  `item.insert`. Called **at most once per painted frame**, only when `(rev, cursor)`
  changed or `poll_changed` returned Ready (keys typed faster than frames never query).
- `poll_changed`: polled while waiting for keys; Ready ⇒ re-run `suggest` for the
  unchanged line (background load landed).

### 1.4 `Suggestion` (`menu.rs`, `#[non_exhaustive]`, builder)

Fields: `insert: String`, `label: String` (main text), `detail: String` (dim, left-trimmed
with `…`), `label_marks: Vec<usize>` / `detail_marks: Vec<usize>` (byte offsets to bold),
`token: Option<String>` (once accepted, paint inserted text — minus trailing
whitespace — as this atomic label; the line keeps full text). `Suggestion::new(insert)`
sets `label = insert.trim_end()`. Builders: `.label()`, `.detail()`, `.marks(l, d)`,
`.token()`.

### 1.5 `Editor<H = ()>`

| Method | Behaviour |
|---|---|
| `Editor::new()` / `Default` | `with_helper(())` |
| `Editor::with_helper(h)` | no I/O; terminal probed on first `read_line` |
| `Editor::is_interactive() -> bool` (assoc fn) | `stdin.is_terminal() && stdout.is_terminal()` |
| `set_exit_status(i32)` | only if a `C` mark was sent; next prompt emits `OSC 133;D;status` |
| `set_placeholder(text)` | dim italic hint while buffer empty (empty string = none) |
| `async read_line(&mut self, prompt:&str) -> io::Result<Option<String>>` | `Ok(Some)` line, `Ok(None)` EOF, `Err(Interrupted)` Ctrl+C, `Err(ResourceBusy)` another editor raw, `Err(Unsupported)` `TERM=dumb`. Prompt may contain SGR/OSC (zero width). |

Cancellation: dropping the future restores the terminal (Raw guard drop), keeps the
half-typed `LineBuf` and type-ahead (in `Term`); the next call repaints fresh at the
current cursor row (old frame stays on screen). On completion (any result) the line is
reset to empty. Non-interactive: an in-flight `spawn_blocking` read is kept in
`Tty::Cooked(Some(handle))` and resumed by the next call **without re-printing the
prompt**.

Internals: `Editor { s: Session<H>, line: LineBuf, tty: Option<Tty> }`,
`Tty::{Cooked(Option<JoinHandle<..>>), Interactive{term, caps}}`,
`Session { helper, history, executed: bool, status: Option<i32>, paint: Painter,
suggested: Option<(rev, cursor)>, dismissed: bool }`.

### 1.6 Binary usage

`src/agent.rs`: `Editor::with_helper(Mentions)` (so `Editor<Mentions>` is monomorphized in
`harness`), `set_placeholder("message")`, `read_line("> ")` inside `rt::run(async { loop
{..} })`, `set_exit_status(0)` after each echoed reply. Non-interactive: prompt `""`,
`Mentions::default()` (no index load).

---

## 2. Input decoding (`vt.rs`)

### 2.1 Constants

| Name | Value | Meaning |
|---|---|---|
| `ESC_TIMEOUT` | 30 ms | gap after `ESC` that makes it a lone Esc |
| `SEQ_TIMEOUT` | 100 ms | gap abandoning a started sequence / UTF-8 char |
| `PASTE_END` | `ESC [ 2 0 1 ~` | bracketed paste end |
| `MAX_PASTE` | 1 MiB | paste bytes kept; rest dropped as it arrives |
| CSI param buffer | 32 bytes | longer → `unsupported` |
| record/report scan `MAX` | 48 bytes | `csi()` gives up past this |

### 2.2 Blocking decoder `decode(first, &mut impl ByteSource)`

`ByteSource::next_byte(timeout: Option<Duration>) -> io::Result<Option<u8>>` (`None` =
timed out or EOF) and `unread()` (give back last byte). Returns `Ok(None)` for
"consumed, no key".

First byte:

| Byte | Key |
|---|---|
| `\r` 0x0D | `Enter` (ICRNL off) |
| `\n` 0x0A | `Ctrl+j` |
| `\t` 0x09 | `Tab` |
| 0x7F | `Backspace` |
| 0x1B | escape (below) |
| 0x00 | `Ctrl+' '` |
| 0x01–0x1A (other than above) | `Ctrl+<0x60+b>` (0x08 → `Ctrl+h`, deliberately not Ctrl+Backspace) |
| 0x1C–0x1F | `Ctrl+\`, `Ctrl+]`, `Ctrl+^`, `Ctrl+_` (`b \| 0x40`) |
| 0x20–0x7E | `Char(b)` plain |
| 0xC2–0xDF / 0xE0–0xEF / 0xF0–0xF4 | UTF-8 lead of 2/3/4 bytes |
| 0x80–0xC1, 0xF5–0xFF | dropped (`None`) |

UTF-8: each continuation read with `SEQ_TIMEOUT`; byte not `10xxxxxx` → `unread()` it and
drop the lead alone (8-bit Meta, stray byte); timeout → drop; final `from_utf8` failure
(overlong `E0 80..`, surrogate `ED A0..`) → dropped (bytes consumed).

After `ESC` (read with `ESC_TIMEOUT`):

| Next | Result |
|---|---|
| timeout/EOF | `Esc` |
| `[` | CSI (below) |
| `O` | SS3 (below) |
| `ESC` | read again (`ESC_TIMEOUT`), and ALT is added to whatever follows: none → `Alt+Esc`; `[`→CSI+ALT (`ESC ESC [A` = Alt+Up, macOS Option mappings); `O`→SS3+ALT; else alt-byte (Alt is idempotent) |
| other `b` | alt-byte: `0x7F`/`0x08` → `Alt+Backspace`; `0x1B` → `Alt+Esc`; else `decode(b)` with ALT added (so `ESC \r` = Alt+Enter, `ESC é` = Alt+é, `ESC a` = Alt+a) |

SS3 `ESC O` (next with `SEQ_TIMEOUT`): timeout → `Alt+Char('O')`; a digit `m` → rxvt form
`ESC O <m> <final>`: final via `cursor_key` with `mods_from_param(m)`, timeout → None;
otherwise `cursor_key(b)` or `M` → `Enter`; anything else (e.g. `P` = F1) → None.

`cursor_key`: `A` Up, `B` Down, `C` Right, `D` Left, `H` Home, `F` End.

CSI `ESC [`: bytes read with `SEQ_TIMEOUT`; timeout → None (truncated sequence dropped,
following bytes decode normally — test: `ESC[1;` gap `q` → `q`).

- 0x30–0x3F stored while `len < 32`; 0x20–0x3F otherwise (intermediates, overflow) set
  `unsupported`; 0x40–0x7E final; any other byte (C0, DEL, ≥0x80) → None (malformed;
  that byte is consumed).
- `unsupported` or first param byte in `<`..`?` (`<` SGR mouse, `=`, `>`, `?` reports/DA)
  → None.
- `param(i)`: i-th `;` field, keep text before first `:` (kitty sub-params), parse u32.
- `mods = mods_from_param(p(1).unwrap_or(1))`; `mods_from_param(n)` = bits of `n-1`
  (saturating): 1 Shift, 2 Alt, 4 Ctrl, 8 Super (Meta also → Super).

| Final | Result |
|---|---|
| `A B C D H F` | cursor key with `mods` (`CSI 1;5C` Ctrl+Right, `CSI 1;9D` Super+Left) |
| `Z` | `Tab` + SHIFT + mods |
| `~` with p0 = 1/7 | Home; 3 Delete; 4/8 End; 5 PageUp; 6 PageDown (all + mods) |
| `~` with p0 = 27 | xterm modifyOtherKeys `CSI 27;mods;code~` → `codepoint_key(p2, mods)` |
| `~` with p0 = 200 | bracketed paste: `Paste(read_paste())` |
| `~` other (2 Insert, 11.. F-keys) | None |
| `u` | fixterms/kitty `CSI code;mods u` → `codepoint_key(p0, mods)` |
| anything else (`I`/`O` focus, `M` X10 mouse w/o `<`, `R` CPR…) | None |

`codepoint_key`: 13 Enter, 9 Tab, 8/127 Backspace, 27 Esc, else `Char(c)` if valid and
not control, else None.

Paste body (`read_paste`): reads with **no timeout** until the buffer ends with
`PASTE_END`, strips it, `normalize_newlines` (`\r\n` and lone `\r` → `\n`; lossy UTF-8).
An `ESC` inside the body that is not the full end marker is kept as text (`a\x1b[201x`).

### 2.3 Non-blocking state machine `Pending` (what platforms actually use)

```rust
struct Pending { buf: Vec<u8>, pos: usize, stall: Option<Stall{len, deadline: Option<Instant>}>, expired: bool }
enum Decoded { Key(KeyEvent), Nothing, NeedMore, Win32(Win32Key), Report(Report) }
```

API: `spare(n) -> &mut [u8]` + `commit(read, n)` (Unix zero-copy read), `extend(&[u8])`,
`ready()`, `deadline()`, `expire(now)`, `time_out()` (Windows), `next_key()`.

Algorithm ("re-decode on stall"): `next_key` replays `buf[pos..]` through the blocking
`decode` with a `Replay` source. Running out of bytes returns `WouldBlock` and records
`wanted` timeout; Pending then stores `Stall { len: buf.len(), deadline: now + wanted }`
(`None` for the untimed paste) and returns `NeedMore`. Once `expire(now)` sees
`deadline <= now` it sets `expired`; the next replay answers past-the-end timed reads
with `None` (timeout), giving exactly the blocking result.

- `ready()` = unread bytes exist and (no stall, or expired, or new bytes since stall).
  Prevents busy loops.
- `expire` only fires for **its own** deadline (another decoder's earlier deadline does
  not cut it short).
- Compaction: in `spare`, drop consumed prefix when `pos*2 >= buf.len()`; stall `len`
  adjusted.
- Paste fast path: while stalled untimed (paste), scan only new bytes (from
  `stall.len - 5`, so a marker straddling reads is found) for `PASTE_END` instead of
  re-decoding; over budget (`keep` = first `~` after pos + 1 + MAX_PASTE) the middle is
  cut in place keeping the last 5 bytes, so the buffer stays bounded at ~MAX_PASTE+read.
  Measured: 1 MiB colored paste in 4 KiB reads 682 ms → 8.3 ms.
- Before generic decode, `csi()` pre-recognizes forms carrying records and replies:
  - `ESC [ Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` (non-private, ≥1 digit) → `Win32(Win32Key {
    vk, unit: Uc, down: Kd!=0, state: Cs, repeat: Rc (default 1 if <6 fields, min 1) })`;
    up to 6 params (a 7th `;` → Other), values saturate, u16 fields overflow → 0.
  - `ESC [ ? mode ; value $ y` → `Report::Mode{mode, value}` (DECRPM).
  - `ESC [ ? … c` → `Report::Attributes` (DA1).
  - A prefix of these (after `ESC [` plus ≥1 byte, < 48) → `Incomplete` → stall with
    `SEQ_TIMEOUT`; once expired, falls through to `decode` which drops it.
  - `ESC` alone or `ESC [` alone → left to `decode` (keeps the 30 ms Esc gap).
- Unix ignores `Win32` and `Report` (continue).

### 2.4 Kitty / modifyOtherKeys / bracketed paste / focus / mouse — what is requested

| Platform | Enabled on raw entry | Disabled on exit |
|---|---|---|
| Unix | `ESC[?2004h` (bracketed paste) **only** | `ESC[?2004l ESC[?2026l ESC[?25h` |
| Windows VT input | `ESC[?9001h ESC[?2004h ESC[>1u ESC[>4;2m` (win32-input-mode, paste, kitty "disambiguate", modifyOtherKeys 2) | `ESC[?9001l ESC[?2004l ESC[<u ESC[>4;0m` then `ESC[?2026l ESC[?25h` |

Kitty/fixterms `CSI u` and `CSI 27;…~` are decoded on Unix if the terminal sends them
unrequested. Mouse and focus reports are never requested; if they arrive they are
consumed as `Nothing`.

### 2.5 Windows console input (`platform/windows.rs`)

Two modes, chosen per `Term`:

1. **Records** (`ReadConsoleInputW`, `KEY_EVENT`, `WINDOW_BUFFER_SIZE_EVENT`).
2. **VT input** (`ENABLE_VIRTUAL_TERMINAL_INPUT` + `?9001h`): record chars are terminal
   bytes, decoded by `Pending` (`bytes`); serialized records come back as
   `Decoded::Win32`. Records with `vk == 0` (host-synthesized text, e.g. remote
   terminal sequences over SSH/ConPTY) are fed to a second `Pending` (`chars`), which
   is drained before any following physical key so ordering is preserved.

Probe: on first raw entry with VT input, write `ESC[?9001$p ESC[c`, state
`Probing(now+500ms)`. Reply `?9001;1$y` or `;3$y` → `Records` confirmed. DA1 first, or
`?9001;<other>$y`, or deadline passes → `records_only()`: VT input off for good,
`VT_KEYS_OFF` written, in-mode back to raw records, buffered bytes decoded once with
`time_out()` then discarded. Console refusing VT input → `Off` immediately.

`typed(k)`: skip key-ups except `VK_MENU` key-up with a unit (Alt+Numpad composition →
plain char); UTF-16 surrogates joined across records (`join_utf16`: high waits, unpaired
low skipped, 0 → no char); repeat clamped 1..=64.

`key_from_record(vk, ch, state)`:
- Mods from `SHIFT_PRESSED`, `LEFT|RIGHT_ALT_PRESSED`, `LEFT|RIGHT_CTRL_PRESSED` (no Super).
- Named VKs keep all mods: RETURN Enter, TAB, BACK Backspace, ESCAPE, DELETE, arrows,
  PRIOR PageUp, NEXT PageDown, HOME, END.
- Bare modifiers/locks (SHIFT, CONTROL, MENU, PAUSE, CAPITAL, LWIN, RWIN, APPS, NUMLOCK,
  SCROLL) → None; F-keys etc. → None.
- Printable char with Ctrl+Alt both (AltGr = RightAlt+LeftCtrl) → plain char.
- Ctrl + VK `A`..`Z` → lowercase letter with mods.
- Printable char → char with mods **minus Shift** (Shift is folded into the char).
- C0 char with Ctrl (Ctrl+]、Ctrl+Space) → `(c|0x40)` lowercased (0 → `' '`).
- Dead keys (no char) → None.

Paste heuristic `coalesce_paste` (runs after every `fill`, both modes): if ≥2 plain text
keys (unmodified Char, Enter→`\n`, Tab→`\t`) are in the queue, a trailing plain Enter is
held back, each run of ≥2 consecutive text keys becomes one `Paste(String)` (a 1-key run
stays a key), non-text keys split runs, then the trailing Enter is re-appended (so
type-ahead `ls⏎` submits). `fill` keeps reading while the last queued event is a plain
Enter and more records are pending (don't judge Enter before the burst is in).
Resize events are deduplicated when consecutive.

---

## 3. Buffer / editor model

### 3.1 `LineBuf` (`buffer.rs`)

| Field | Invariant |
|---|---|
| `text: String` | line breaks are `\n` only — every insert/set passes `one_break` (`\r\n`, `\r` → `\n`) |
| `cursor: usize` | byte index, always a grapheme boundary, never strictly inside a token |
| `unchanged: Unchanged{head, tail}` | rows untouched since painter last took it (`ALL = (MAX, MAX)`; default `(0,0)` = re-measure all) |
| `rev: u64` | bumped on every text/token change (not cursor motion) |
| `tokens: Vec<Token{range, label}>` | sorted, disjoint, non-empty, no `\n`, both edges grapheme boundaries |

All text edits go through `splice(range, with)`:
1. `touch(range)`: head = min(head, `\n` count before range.start); tail = min(tail,
   `\n` count after range.end); `rev += 1`.
2. Tokens wholly before kept; wholly after shifted by `with.len() - range.len()`;
   overlapping dropped (become plain text — the text itself stays unless deleted).
3. Replace text.
4. Drop tokens whose edge equals `range.start` or `range.start+with.len()` and is no
   longer a grapheme boundary (e.g. combining mark typed right after a token).
5. `cursor = grapheme_end(text, end)` then `snap_end` (out of any token, to its end).

Operations:

| Op | Behaviour |
|---|---|
| `insert(ch)` / `insert_str(s)` | splice at cursor |
| `replace_before_cursor(start, with)` | `start = floor_char_boundary(min(start, cursor))`, splice `start..cursor` |
| `set(s)` (history recall) | text = one_break(s), tokens cleared, cursor = end, rev++, unchanged reset |
| `take()` | returns text, empties buffer, clears tokens |
| `move_left/right` | prev/next grapheme, then snap to token start/end (tokens are jumped over) |
| `move_word_left` | `prev_word`: back over non-word graphemes, then over word graphemes; snap start |
| `move_word_right` | `next_word`: forward over non-word, then word; snap end |
| word char | `char::is_alphanumeric() \|\| '_'` (class of grapheme's last char going back, first char going forward) |
| `move_line_start/end` | to after previous `\n` / before next `\n` (current buffer row, not screen row) |
| `move_buf_start/end` | 0 / len |
| `set_cursor(pos)` | inside a token → nearer edge (ties → start) |
| `delete_left` | if a token ends exactly at cursor: **remove the token only** (text unchanged, becomes editable, suggestions return); else delete previous grapheme |
| `delete_right` | next grapheme, extended to token end (whole token deleted) |
| `delete_word_left/right` | to prev_word (snapped to token start) / next_word (snapped to end) |
| `delete_to_line_start/end` | row-local |
| `take_shell_continuation` | if text ends with an odd number of `\` → replace last `\` with `\n`, true |
| `add_token(range, label)` | silently ignored unless non-empty, in bounds, grapheme-boundary edges, no `\n`, no overlap |
| `is_edit_point(pos)` | ≤ len, grapheme boundary, not strictly inside a token |
| `token_ends_at(pos)`, `tokens_in(row_range)` (binary search by start) | |

No undo/redo, no kill ring/yank (Ctrl+K/U/W delete without saving), no transpose.
`cursor_row()` counts `\n` before cursor. Helpers: `row_ranges`, `row_range(i)`
(past end → empty at len), `line_start`, `line_end`.

### 3.2 Graphemes and width (`grapheme.rs`, `display.rs`)

- Own UAX #29 extended grapheme segmentation (Unicode 17.0.0), rules GB3–GB13 + GB9c
  (Indic conjunct) + GB999. Classes: Other, Cr, Lf, Control, Extend, ExtendInCb, Linker,
  Zwj, RegionalIndicator, Prepend, SpacingMark, L, V, T, Syllable(→Lv/Lvt
  arithmetically: `(cp-0xAC00)%28==0` → LV), Pictographic, Consonant.
- Table: `RUNS: [u32; 1365]` = `start_cp << 5 | class`, sorted, first run U+0080;
  `BLOCKS: [u16; 512]` index per 256-cp block (`BLOCK_SHIFT = 8`) into RUNS; lookups
  cache the last run (`Lookup {lo, hi, class}`). ASCII classified inline. Generated by
  `scripts/gen-grapheme.py` from UCD.
- API: `next_boundary(s, at)`, `prev_boundary(s, at)`, `is_boundary(s, at)`,
  `indices(s)` iterator, `graphemes(s)`.
- `display.rs` fast paths decided from neighbouring bytes: two adjacent ASCII bytes are
  a boundary unless `\r\n`. `prev_grapheme`, `next_grapheme`, `grapheme_end(s, cur)`
  (cur if boundary else end of containing cluster).
- `TAB_COLS = 4` (fixed, not tab stops). `grapheme_cols(g)`: tab 4, control char 1
  (painted `?`), else `unicode_width::UnicodeWidthStr::width(g)`. `cols(s)` sum;
  `plain_ascii(s)` = all bytes 0x20..0x7E.
- `visible(s, out)`: tabs → 4 spaces, every control char (C0, DEL, C1) → `?` (pasted
  escapes can never reach the terminal). `cols(visible(s)) == cols(s)`.
- `strip_escapes(prompt)`: removes `CSI … final(0x40–0x7E)`, `OSC … (BEL | ESC \)`, nF
  (`ESC` intermediates 0x20–0x2F + final), other `ESC x` drops both.
- `col_to_offset(line, col)`: first grapheme whose end column exceeds `col`.

### 3.3 History (`history.rs`)

- In-memory only (no file, no search). `MAX_ENTRIES = 1000`, `MAX_BYTES = 1 MiB` (the
  newest entry always kept regardless of size).
- `push(line)`: skip empty and repeat-of-newest; drop oldest until within both bounds.
- `rewind()` at each `read_line`: `at = len`, draft cleared.
- `step(Up, editing)`: at 0 → None; leaving the draft position saves `editing` as draft;
  `step(Down)`: past draft → None; returning to `len` yields the draft.
- Recall uses `LineBuf::set` → cursor at end, tokens lost.

### 3.4 Keybindings (`default_action`)

Precedence: `Paste(s)` → `InsertText(s)`; then Ctrl (without Alt) + emacs letter; then
any SUPER chord; then CTRL chord; then ALT chord; then SHIFT chord; then plain.

| Key | Action |
|---|---|
| Ctrl+A / Ctrl+E | MoveLineStart / MoveLineEnd |
| Ctrl+B / Ctrl+F | MoveLeft / MoveRight |
| Ctrl+P / Ctrl+N | MoveUp / MoveDown |
| Ctrl+D | Eof (EOF on empty buffer, else delete right) |
| Ctrl+H | DeleteLeft |
| Ctrl+J | Newline |
| Ctrl+M | Accept |
| Ctrl+W | DeleteWordLeft |
| Ctrl+U / Ctrl+K | DeleteToLineStart / DeleteToLineEnd |
| Ctrl+L | ClearScreen |
| Ctrl+C | Interrupt |
| Ctrl+Z | Suspend |
| Ctrl+I | Complete |
| other Ctrl+letter | falls to ctrl_chord → Ignore |
| Super+Left / Right | MoveLineStart / MoveLineEnd |
| Super+Up / Down | MoveBufStart / MoveBufEnd |
| Super+Backspace / Delete | DeleteToLineStart / DeleteToLineEnd |
| Super+Enter | Accept on macOS, Newline elsewhere |
| other Super | Ignore |
| Ctrl+Left / Right | MoveWordLeft / MoveWordRight |
| Ctrl+Enter | Newline |
| Ctrl+Backspace / Delete | DeleteWordLeft / DeleteWordRight |
| Ctrl+Up / Down | HistoryPrev / HistoryNext (non-Windows); MoveBufStart / MoveBufEnd (Windows) |
| Ctrl+Home / End | MoveBufStart / MoveBufEnd |
| Alt+Left, Alt+B / Alt+Right, Alt+F | MoveWordLeft / MoveWordRight |
| Alt+Up / Down | MoveUp / MoveDown |
| Alt+PageUp / PageDown | PageUp / PageDown |
| Alt+Enter | Newline |
| Alt+Backspace | DeleteWordLeft |
| Alt+Delete, Alt+D | DeleteWordRight |
| Alt+< / Alt+> | MoveBufStart / MoveBufEnd |
| other Alt | Ignore |
| Shift+Enter | Newline |
| Shift+Tab | CompletePrev |
| other Shift+key | as plain |
| Enter | Accept |
| Tab | Complete |
| Esc | Dismiss |
| Backspace / Delete | DeleteLeft / DeleteRight |
| Left / Right / Up / Down | MoveLeft / MoveRight / MoveUp / MoveDown |
| PageUp / PageDown | PageUp / PageDown |
| Home / End | MoveLineStart / MoveLineEnd |
| printable Char | Insert(c) |
| anything else | Ignore |

### 3.5 Action semantics (`Session::act`)

First `menu_action` (only for MoveUp, MoveDown, HistoryPrev, HistoryNext, Complete,
CompletePrev, Accept, Dismiss): re-runs `suggest` (earlier keys in the burst may have
changed it); if the menu is open the action is consumed (§5). Otherwise:

| Action | Effect | Repaint |
|---|---|---|
| Insert / InsertText / Newline | insert (`\n` for Newline) | Full |
| Accept, trailing odd `\` | backslash → newline | Full |
| Accept | `finish(line,"")`, `mark_executed` (OSC 133;C), write, `executed=true`, `status=None`, `take()` text, `history.push` → `Ok(Some(text))` | — |
| Interrupt | `finish(line,"^C")`, write → `Err(Interrupted)` | — |
| Eof on empty buffer; Suspend on empty buffer on Windows | `finish(line,"")` → `Ok(None)` | — |
| Eof (non-empty) / DeleteRight | delete_right | Full if changed else Nothing |
| Suspend (Unix, non-empty) | render Full, `leave("")`, write, `term.suspend()` (SIGTSTP) | Full |
| Suspend (Windows, non-empty) | Ignore | Nothing |
| ClearScreen | push `ESC[H ESC[2J`, forget region | Full |
| Move* (horizontal, buf) | motion | Cursor |
| MoveUp/MoveDown | `paint.move_rows(1)` if possible (screen rows, follows soft wrap) → Cursor; else history step | Cursor / Full / Nothing |
| HistoryPrev/Next | history step (`set`) | Full or Nothing |
| PageUp/PageDown | `move_rows(page_rows)` (budget−1, ≥1), no history | Cursor |
| Delete* | edit | Full if changed |
| Complete (no menu) | push BEL `\x07` | Nothing |
| Dismiss / CompletePrev (no menu) / Ignore | — | Nothing |

### 3.6 Event loop (`Session::edit`)

```
pending = Full; burst = 0
loop:
  ev = if burst == 256 { None } else { term.try_read()? }
  None  => repaint = take(pending); if suggest(line) { repaint = Full }
           paint.render(line, repaint); send(); 
           if burst was 256 { yield_now() } else { wait_input() }; burst = 0; continue
  burst += 1
  Key(k)  => act(helper.action(k)) ; pending = max(pending, repaint) or return
  Resize  => render pending (min Full) at OLD size + send, then paint.resize(line, size)
  Redraw (Unix, SIGCONT) => pending = Full
  Eof (Unix hangup/EOF/EIO) => finish(line,""), send ignoring errors, Ok(None)
```

`wait_input`: deadline = `term.deadline()`; `poll_fn` that first polls
`helper.poll_changed` (Ready → `suggested = None`, return), else `term.poll_input(cx)`;
wrapped in `rt::timeout(deadline - now)`; on timeout `term.expire(now)`. `Repaint` is
ordered `Nothing < Cursor < Full` and merged with max. Before raw entry `stdout().flush()`.
At `read_line_on` start: raw guard, `paint.begin(prompt, caps, size)`, if `executed`
then `mark_finished(status)` (OSC 133;D), `history.rewind()`, `suggested=None`,
`dismissed=false`.

`Caps::for_term($TERM)`: `TERM=linux` → no OSC 133, no sync; `NO_COLOR` set and
non-empty → no SGR. `TERM=dumb` (on a tty) → `Err(Unsupported, "TERM=dumb is not
supported")` before anything. Piped streams ignore TERM entirely.

---

## 4. Painting (`paint.rs`)

### 4.1 State

`Painter { prompt, cont (continuation gutter, one ASCII byte per prompt column),
placeholder, max_rows = 8, caps, width (≥1, default 80), height (≥1, default 24), wtop
(first visible screen row), shown: Option<(wtop, wend)>, goal: Option<(cursor, col)>,
cursor: Pos (terminal cursor relative to region top-left), last: Pos (end of last painted
row), done, rows: Vec<Pos> (layout cache: end position per buffer row), row_buf, menu,
menu_shown, frame: String }`.

`Pos{row, col}`; `rows()` = `row+1`.

### 4.2 Layout (soft-wrap exact)

`cells(prefix, body, width)` iterates grapheme boundaries with screen positions,
starting at column `prefix` (= prompt / gutter width, same for every row):

```rust
// per grapheme g of width gw
if p.col > 0 && p.col + gw > w && g != "\t" { p = (p.row+1, 0) }   // wide char wraps early, leaving a gap
start = p; p.col += gw;
if p.col >= w { p = (p.row + p.col / w, p.col % w) }            // tab spaces wrap one by one
yield (byte_offset, start); finally yield (body.len(), p)
```

- `layout(prefix, body, w)` = end Pos. A row that fills exactly to the margin ends at
  `(row+1, 0)` (gets an explicit line break, so the terminal is never left in
  pending-wrap state).
- `cursor_pos(prefix, body, cur, w)`: ASCII fast path `at(prefix+cur)`; else position of
  first boundary ≥ cur (so before an early-wrapped wide char the cursor sits at the
  start of the next row, not in the gap).
- `row_start(prefix, body, w, k)`: first boundary on screen row ≥ k and spill columns
  (spaces of a tab begun on row k−1).
- `offset_at(prefix, body, w, Pos)`: boundary on that screen row nearest the column
  without passing; row's first if col is before it.
- Rows are laid out **as painted**: tokens replaced by their labels (`painted()`),
  with `to_painted`/`to_buffer` offset mapping (inside a label → token start).
- Cache: `measure()` takes `line.take_unchanged()`, keeps `head` first and `tail` last
  cached rows, re-lays out only the middle; cache cleared on width change / `begin`.

### 4.3 Window and row cap

- `menu_rows = min(items, MAX_ROWS=6, height-1)` (0 when `done`).
- `budget = max(1, min(max_rows=8, height - menu_rows))` input screen rows.
- `window(cur, total)`: `top = min(wtop, cur)`; if `cur >= top+budget` then
  `top = cur+1-budget`; `top = min(top, total - budget)`; `end = min(top+budget, total)`
  — stable, scrolls minimally, never leaves budget unused while content above is hidden.
- With the menu open, `wend = clamp(cur+1, wtop+1, wend)`: rows below the cursor's
  screen row are hidden so the list sits directly under the `@` row.
- A buffer row taller than the budget is clipped mid-row (no gutter on a top-clipped
  continuation; tab spill spaces re-emitted).
- Gutter marks on hidden content: first painted gutter row when rows above hidden → `↑`;
  last row when rows below hidden → `↓`; both → `↕`. Painted dim, replacing the first
  gutter cell (only if gutter non-empty). Row 0 (prompt row) never gets a mark.

### 4.4 Full frame bytes (exact order)

```
[ESC[?2026h]            if caps.sync
ESC[?25l                hide cursor
[ESC[<n>A]              climb to region top if cursor.row > 0
\r ESC[J                column 0, erase to end of screen
for each visible buffer row i:
   [\r\n]               if row starts below wtop
   lead:  row 0: [OSC 133;A;cl=w|cl=line BEL] prompt [placeholder]   (cl=w if >1 buffer row)
          other: [OSC 133;A;k=s BEL] gutter (mark?)
          [OSC 133;B BEL]
   body run (tokens ESC[1;36m label ESC[0m, open @ query ESC[4;36m … ESC[0m, rest visible())
   [\r\n]               if row ended exactly at margin (row_end.col==0 && row_end.row>k0 && fully shown)
menu rows (§5) if open
ESC[<n>A | ESC[<n>B     to target row; ESC[<col+1>G
ESC[?25h
[ESC[?2026l]
```

- No diffing: every Full repaint rewrites the whole owned region from its top.
- `Repaint::Cursor` with unchanged window (`shown == (wtop,wend)`): only
  `ESC[nA`/`ESC[nB` + `ESC[colG` (no hide/show, no sync). If the window must scroll it
  becomes Full.
- Placeholder: only when text empty and not `done`; truncated to
  `width - 1 - cont.len() % width` columns; style `ESC[2;3m … ESC[0m`. The placeholder and
  prompt are written raw (not passed through `visible`); the cursor stays at the prompt end.
- Styles (off entirely under `NO_COLOR`): reset `ESC[0m`, dim `ESC[2m`, placeholder
  `ESC[2;3m`, token `ESC[1;36m`, active query `ESC[4;36m`, selected row `ESC[7m`,
  selected detail `ESC[2;7m`, match mark `ESC[1m`.
- Continuation gutter: prompt with escapes stripped; each grapheme → its width of `' '`
  if whitespace else `'.'` (`"> "` → `". "`, `"你 "` → `".. "`). Prompt must be a single
  row.
- After a frame, `cursor = (last.row + menu_rows, last.col)` then `move_to(target)`.

Example (width 10, prompt `> `, text `abcdefghijkl`, cursor end):
`ESC[?25l\rESC[J> abcdefghijklESC[5GESC[?25h`. Exact fill `abcdefgh`:
`ESC[?25l\rESC[J> abcdefgh\r\nESC[1GESC[?25h`.

### 4.5 Session end / OSC 133 / misc

- `finish(line, suffix)`: `done = true`, Full render (no menu, no placeholder, but
  still windowed: hidden rows of a long input stay hidden), then `leave(suffix)`.
- `leave(suffix)`: `move_to(last)`; `ESC[J` if a menu was shown; suffix (`""` or `"^C"`);
  `\r\n`; forget (`cursor = origin`, `shown = None`).
- OSC 133 (BEL-terminated): `A;cl=…`/`A;k=s` per row, `B` after prompt/gutter, `C` after
  accept (`mark_executed`), `D` or `D;<status>` at the next prompt if a `C` was sent.
- `clear_screen`: `ESC[H ESC[2J`, forget.
- Resize (`resize(line, (w,h))`): find the text at the window's top-left using the old
  layout (buffer row `ti`, byte offset), set new size, clear cache, re-measure, compute
  where that text lands after host reflow → `wtop = min(that, cur)`,
  `cursor.row = min(cur - wtop, height-1)`, `shown = None`. Assumes the host reflows
  soft-wrapped lines. The editor first paints any pending change at the old size.
- Vertical motion `move_rows(line, n, dir)`: walks screen rows across soft wrap and
  buffer rows; target column = `goal.col` if `goal.cursor == line.cursor` (sticky goal
  column across short rows) else current column; result via `offset_at` → `to_buffer`
  → `set_cursor` (never inside a token). Returns false on the first/last screen row
  (then the editor uses history).

---

## 5. Suggestions menu and mentions

### 5.1 Editor side

`suggest(line)`: skip if `(rev, cursor)` unchanged; a text change clears `dismissed`
(helper-only changes do not); close menu; unless `dismissed` or a token ends at the
cursor, call `helper.suggest`; accept result only if `start <= cursor &&
is_edit_point(start)`. Returns whether visible state changed.

`menu_action` with menu open:

| Action | Effect |
|---|---|
| MoveUp / HistoryPrev / CompletePrev (Shift+Tab) | selection up (wraps) |
| MoveDown / HistoryNext | selection down (wraps) |
| Dismiss (Esc) | close, `dismissed = true` (hidden until next text edit; cursor motion keeps it hidden) |
| Complete (Tab) on folder (`insert.trim_end()` ends with `/`) | replace `start..cursor` with insert, **no token**, query stays open (descend) |
| Complete on file / Accept (Enter) on anything | replace; folder on Enter gets `trim_end + " "`; if `token` set, `add_token(start .. start + insert.trim_end().len(), label)` |
| any accept | `helper.accepted(&pick)` |

Enter with the menu open never submits the line.

`Menu { start, items, sel, top }`: `visible(rows)` scrolls `top` only enough to keep `sel`
in view; `take_selected` moves the pick out and closes.

### 5.2 Painting the list

- Anchor column = screen column of `menu.start` on its row; `indent = min(anchor,
  width/2)`; `room = width - indent - 1` (rows never reach the last column, never wrap).
- Hint ` n/total` (dim) on the last row if `total > rows` and it fits in `room`.
- Each row: `\r\n`, `indent` spaces, row style (`ESC[7m` if selected), `›` (selected) or
  ` `, ` `, label with marks bold (`ESC[1m` g `ESC[0m` + row style restored), then if
  detail and `room > 2`: two spaces, detail style, detail left-trimmed (`…` + whole
  trailing graphemes that fit, marks shifted), trailing ` ` if selected and room, reset,
  hint.
- The open query `menu.start..cursor` in the input row is underlined cyan.

### 5.3 `Mentions` helper (`src/agent.rs`) and `find` queries

- State: `files: Option<find::Files>`, `loading: Option<(rt::Runtime, JoinHandle<Option<find::Files>>)>`.
- `load()`: background runtime `rt::Builder::new().qos(qos::Qos::Background).build()`,
  `spawn_blocking(|| index.or_else(|| find::Index::discover(cwd)).and_then(load))`.
  Started immediately in interactive mode; never in piped mode.
- `refresh()`: on a new mention (empty query), if not loading and `files.is_stale()` (one
  stat of git index) → reload with `files.index().clone()`; old listing serves meanwhile.
- `poll_load(cx)` (= `poll_changed`): when the job lands, `files.update(newer)` or set
  first listing; a failed reload keeps the old one; drops the runtime.
- `files()`: takes a finished job without waiting (noop waker).
- `mention(before_cursor) -> Option<(start, query, quoted)>`: `@` must start a word
  (preceded by start, whitespace, `(`, `[`, `{`, `'`). First `@"` with no closing quote
  before the cursor wins (`quoted`, may hold spaces and `@`). Otherwise last word-start
  `@`; rest must not start with `"` nor contain whitespace.
- `suggest`: `files.search(query, MENTION_LIMIT=50).marked()` → `(path, marks)`, skipping
  paths containing `"`. Split at last `/` (ignoring trailing): `label = name`, `detail =
  folder`, marks split by offset; `insert = mention_text(path, quote)`; `token =
  "@" + name` (files and folders).
- `mention_text(path, quote)`: quote `"` if path has whitespace or the user opened one;
  folder → `@{q}{path}` (open, no space); file → `@{q}{path}{q} `.
- `accepted`: `files.boost(mentioned_path(insert))` (strip trailing ws, one `@`, quotes).
- Until the first load lands or outside a git work tree: no suggestions.

---

## 6. Platform layer

### 6.1 Contract (`platform/mod.rs`)

`Term::open() -> io::Result<Option<Term>>` (None → cooked fallback), `raw() ->
Raw<'_>` guard (Deref to Term, Drop = `leave_raw`; `ResourceBusy` if another editor holds
it), `try_read() -> Option<Event>`, `poll_input(cx)`, `deadline()`, `expire(now)`,
`size() -> (cols, rows)`, `write(&str)`, Unix `suspend()`. `Event::{Key, Resize,
Redraw (unix), Eof (unix)}`. `install_panic_hook(restore)` chains once per process,
runs restore before the previous hook (needed because release is `panic=abort`).

### 6.2 Unix (`platform/unix.rs`)

- `open`: `tcgetattr(stdin)` fails → None. Zero-timeout `poll` of stdin erroring or
  `POLLNVAL` (macOS `/dev/tty`-style device fds) → None (cooked). Create self-pipe
  (non-blocking, CLOEXEC; macOS via fcntl) once per process, publish write fd in an
  atomic; install panic hook.
- Raw mode (from current cooked termios, re-read under the lease each session):
  `lflag -= ECHO|ICANON|IEXTEN|ISIG`; `iflag -= IXON|ICRNL|INLCR|IGNCR|ISTRIP|INPCK|PARMRK|BRKINT`;
  `VMIN=1, VTIME=0`; **OPOST kept** (so `\n` output still works; frames use `\r\n`).
  Applied with `TCSANOW`, then `ESC[?2004h`.
- Lease state machine (static `AtomicU8`): `FREE → CLAIMED → RAW → RESTORING → CLAIMED →
  FREE`; `RAW|RESTORING → FATAL` (terminal). Saved cooked termios in a static
  `UnsafeCell<MaybeUninit<Termios>>` written only in CLAIMED. `restore_tty` (async-signal
  safe, idempotent): CAS RAW→RESTORING, `tcsetattr(saved)` first, then write `EXIT_SEQ`,
  CAS back to CLAIMED. `leave_raw`: restore, put back replaced sigactions, spin
  (`yield_now`) CAS CLAIMED→FREE.
- Signals (installed per raw session, `SA_RESTART`, empty mask; previous dispositions
  restored on leave):
  - SIGWINCH, SIGCONT (always replaced): set atomic flag, write one byte to self-pipe
    (EAGAIN ignored), errno saved/restored.
  - SIGTERM, SIGHUP, SIGINT, SIGQUIT: only if currently `SIG_DFL`. Handler: take lease to
    FATAL, restore modes, write EXIT_SEQ if it was RAW, reset to `SIG_DFL`, `raise(sig)`.
  - Ctrl+C/Z/\ are keys (ISIG off); SIGINT only arrives via `kill`.
- Reading: readiness from `rt` reactor (epoll/kqueue/GCD) on `fcntl_dupfd_cloexec`
  duplicates of stdin and the pipe read end (`rt::Registration::new(fd, READABLE)`).
  `poll_input`: if either registration reports, confirm with one zero-timeout
  `poll(2)` of both (readiness may be stale); stale → `clear_ready` and loop.
  The poll result is cached in `known` so `next_event` doesn't poll again.
- `next_event` order: WINCH flag → `Resize`; CONT flag → re-apply raw + `Redraw`; decode
  pending bytes (ignore Nothing/Win32/Report); else use `known` or poll; drain pipe if
  woke; no input → `None`; `fill()` one `read(2)` of 4096 into `Pending::spare`;
  `Ok(0)` or `EIO` → `Eof`; short read (`< 4096`) ⇒ `known = NOTHING` (burst ends without
  another poll); EINTR/EAGAIN → retry. Measured 7 → 2 polls per key.
- `size()`: `tcgetwinsize` on stdout then stdin, first with `ws_col > 0`; rows ≥1;
  fallback 80×24.
- `write`: `write_all` loop; EINTR retry; EAGAIN → **blocking** `poll(POLLOUT)`;
  `Ok(0)` → WriteZero.
- `suspend` (Ctrl+Z): write EXIT_SEQ, cooked termios, `raise(SIGTSTP)`, clear CONT flag,
  re-apply raw. The editor then repaints Full below the old frame.

### 6.3 Windows (`platform/windows.rs`)

- `open`: std handles must exist and `GetConsoleMode` succeed on both (MSYS pty pipes →
  None). If output lacks `ENABLE_VIRTUAL_TERMINAL_PROCESSING`, probe setting it (under the
  `OWNED` lease) and revert; failure → None (pre-Win10 → cooked). Install
  `SetConsoleCtrlHandler(on_ctrl)` once (restore, return FALSE) and panic hook.
- `enter_raw`: CAS `OWNED`; re-read both modes; publish handles/modes in statics;
  `ACTIVE = RAW`. Output: `| PROCESSED_OUTPUT | WRAP_AT_EOL_OUTPUT |
  VIRTUAL_TERMINAL_PROCESSING`. Input `raw_in` = original `& !(ECHO_INPUT | LINE_INPUT |
  PROCESSED_INPUT | VIRTUAL_TERMINAL_INPUT) | WINDOW_INPUT`, plus `VIRTUAL_TERMINAL_INPUT`
  unless known Off. VT on → write `VT_KEYS_ON`, probe if Unknown.
- `restore_console`: CAS RAW→RESTORING, input mode first, `VT_KEYS_OFF` if set, `EXIT_SEQ`,
  output mode, IDLE. `leave_raw` waits while RESTORING, then releases OWNED.
- Waiting: `rt::windows::HandleWait` (Thread Pool wait on the console input handle).
  `poll_input` Ready if queue non-empty, `bytes`/`chars` ready, or
  `GetNumberOfConsoleInputEvents > 0` (key-ups count; `try_read` consumes them).
- `try_read`: decode VT (deadline expiry may finish a key), pop queue, else if records
  pending `fill()` (`ReadConsoleInputW` 64 records).
- `size()`: `GetConsoleScreenBufferInfo`: cols = `dwSize.X` (buffer width, where the
  console wraps), rows = window height; fallback 80×24.
- `write`: UTF-8 → UTF-16 in a reused buffer, `WriteConsoleW` chunks of 8192 units, never
  splitting a surrogate pair (console code page untouched).
- No SIGCONT/Eof events; Ctrl+Z on empty buffer = EOF; Ctrl+C is a key.

### 6.4 Non-TTY fallback

- `Editor::is_interactive()` false (either stream not a tty), or `Term::open` → None:
  `Tty::Cooked`. Each `read_line` prints the prompt (if non-empty, flushed) then runs
  `cooked_line` on `rt::spawn_blocking`: `stdin.lock().read_until(b'\n')`, 0 bytes →
  `Ok(None)`, strip `\r\n` or `\n`, invalid UTF-8 → lossy. No escapes emitted at all.

---

## 7. The binary (`src/`)

### 7.1 `main.rs`

```rust
match cli::parse() {
    Ok(Cli::Ping(p))  => rt::run(p.run()),
    Ok(Cli::Agent(a)) => a.run(),          // drives its own rt::run
    Err(code)         => code,             // help/version (0) or usage error (2), already printed
}
```

macOS-only test: `otool -L` of the test exe must not list `Foundation.framework` (lazy
loading of `net`'s Foundation symbols).

### 7.2 CLI (`cli.rs`, `lexopt`)

Root: `harness [-m --model <MODEL>] [SUBCOMMAND | [--] PROMPT]`.

| Arg | Effect |
|---|---|
| `-m`, `--model <M>` (also `--model=M`) | banner model; else env `HARNESS_MODEL`; else `""` (shown as `echo`) |
| `-h`, `--help` | print ROOT_HELP to stdout, exit 0 |
| `-V`, `--version` | `harness <ver>\n`, exit 0 |
| `ping …` (first positional) | ping subcommand |
| `help [ping\|help]` | that page; unknown or extra arg → usage error |
| other positional | the single first chat message; a second → error |
| `--` | every following word is the prompt (only one allowed), even `ping`, `help`, `-V`; a trailing `--` after a prompt is fine |

Errors (stderr, exit 2): `error: <msg>\n[\n  tip: <tip>\n]\n<usage>\n\nFor more
information, try '--help'.` Unknown long flag gets `a similar argument exists:
'--<known>'` when optimal-string-alignment distance ≤ 2 and < flag length. Messages:
`unexpected argument '<arg>' found`, `invalid value '<raw>' for '<flag>': <why>`,
`the following required arguments were not provided:\n  <URL>`.

`ping [FLAGS] <URL>`:

| Flag | Default | Validation |
|---|---|---|
| `-c`, `--count` | 4 | `NonZeroU32` |
| `-i`, `--interval` | 1 s | decimal seconds |
| `-W`, `--timeout` | 10 s | decimal seconds, ≥ 1 ms, `Instant::now() + t` must not overflow |
| `-X`, `--method` | GET | `GET` or `HEAD`, case-insensitive, trimmed |
| `<URL>` | required | trimmed, non-empty, not ending `://`; `https://` prepended if no `://` |

`seconds(s)`: `int[.frac]`, digits only, `int`/`frac` not both empty, ≤ 9 fraction
digits, no sign/exponent/inf; integer overflow → None.

### 7.3 `ping` (`cmd/ping.rs`)

`net::Client::builder().user_agent("harness-ping/<ver>").timeout(t)`. Prints
`PING <url> (<METHOD>)`, then per request `  i: status=<s> ttfb=<d> total=<d>[ bytes=<n>][ error=<e>]`
(body streamed via `next_chunk`, counted not buffered; bytes omitted for HEAD) or
`  i: error=<e>`; `rt::sleep(interval)` between requests (skipped if zero). Summary:
`--- <url> ping statistics ---`, `<n> requests transmitted, <ok> received, <loss>% loss`
(`(1000*loss + n/2)/n` tenths), `ttfb min/avg/max = a/b/c` if any ok; all failed → stderr
`harness ping: all requests failed`, exit 1. A body error counts as failure.
`fmt_dur`: µs < 1000 → 3 decimals; < 100 000 → 2; else 1; round half up; integer fixed
point (no float formatting, saved 15 KB).

### 7.4 Agent / echo REPL (`agent.rs`)

1. `model = trim(model)` or `"echo"`. `interactive = Editor::is_interactive()`.
2. Print `harness · <model>`.
3. If a prompt argument (trimmed, non-empty): print `<model>> <msg>`; if not
   interactive, exit 0 (no stdin read).
4. Editor with `Mentions::load()` (interactive) or default; placeholder `message`
   (interactive); prompt `> ` or `""`.
5. `rt::run` loop: `Ok(None)` → exit; `Err(Interrupted)` → next line; other error →
   `harness: <err>` exit 1 (e.g. `TERM=dumb`); trimmed empty → skip; `exit`, `quit`, `:q`,
   `/exit`, `/quit` → exit; else print `<model>> <line>` and `set_exit_status(0)`.

No model calls exist; the "agent" is an echo.

---

## 8. Invariants to prove / fuzz in the rewrite

Decoder:
1. Totality: any byte sequence, any read split, any deadline expiry pattern — no panic,
   every `next_key` step consumes ≥1 byte or returns `NeedMore`; ≤ 1 key per input byte.
2. Split-invariance: `Pending` fed in arbitrary bursts with expiry at each gap yields the
   same keys as the blocking decoder over the same bursts (existing randomized test).
3. A complete key's bytes are never needed after it is returned (no lookahead beyond
   the sequence, except the documented `unread` of one byte).
4. `NeedMore` with no new bytes and no expiry is idempotent (`ready()` false: no busy loop).
5. Paste: memory bounded by `MAX_PASTE + read size + const`; text after the end marker
   is intact; result has no `\r`; result is valid UTF-8.
6. `expire(t)` with `t < deadline` changes nothing.
7. `mods_from_param(n)` ⊆ {S,A,C,Super}; `mods_from_param(0) == mods_from_param(1) == NONE`.
8. Windows: `coalesce_paste` preserves the multiset/order of text chars; a single key is
   never turned into a paste; trailing plain Enter stays last; surrogate join never
   yields a lone surrogate.

Buffer:
9. Cursor ≤ len, on a char boundary and a grapheme boundary, after every op.
10. Cursor never strictly inside a token.
11. Tokens sorted, disjoint, non-empty, on grapheme boundaries, contain no `\n`.
12. Text never contains `\r`.
13. `Unchanged{head,tail}` exact: `head + tail < min(old_rows, new_rows)` and those rows
    are byte-identical; `(MAX,MAX)` ⇒ text unchanged.
14. `rev` changes iff text or tokens changed.
15. `delete_left` right after a token removes only the token marker (text unchanged).
16. `shell_continuation(s) ⇔ trailing backslash count is odd`.
17. History: ≤ 1000 entries and ≤ 1 MiB (except a single oversized newest); no empty
    entries, no adjacent duplicates; Up×k then Down×k returns the draft.
18. Menu: `sel < len` whenever open; window `top ≤ sel < top+rows`.

Graphemes / width:
19. Own segmentation equals the reference (`unicode-segmentation` / GraphemeBreakTest)
    for all inputs; fast neighbour paths equal full segmentation.
20. `prev_grapheme(next_grapheme(i)) == i` on boundaries; `grapheme_end` idempotent.
21. `visible(s)` contains no control chars and `cols(visible(s)) == cols(s)`.

Painter (model check against a terminal emulator, as the existing `Screen` test does):
22. After each frame the emulated cursor equals `Painter.cursor` and shows the grapheme
    after the buffer cursor.
23. No frame moves above the region's top row; frames never wrap the menu rows; no frame
    contains a C0/C1 control from user text.
24. ASCII layout: `end.col < width`, `end.row*width + end.col == prefix + len`, appending
    advances; width 0 treated as 1 (no div by zero).
25. Visible input rows ≤ budget; menu rows ≤ min(6, height−1); total ≤ height.
26. Cursor-only frame == full frame's final cursor position when window unchanged.
27. Layout cache after edits equals a fresh layout of every row.
28. Restore: raw → any exit path (normal, drop, panic, fatal signal, console close)
    leaves cooked modes and `?2004l ?2026l ?25h` written; lease state machine never
    returns from FATAL; restore idempotent.

CLI: 29. any argv parses or stops without panic; parsed ping URL never ends with `://`;
`seconds` round-trips `secs.nanos`; every plain digit string ≤ u64::MAX accepted.

---

## 9. Existing verification

### 9.1 Unit tests (`#[test]` counts include shared `checks` helpers)

| File | Tests | Highlights |
|---|---|---|
| `vt.rs` | 21 | records/replies, Pending never waits, paste spans reads, colored 16k-line paste scanned once, paste over budget cut, **`pending_matches_blocking_decode`** (5000 random rounds over 26 pieces), expire own deadline, compaction, arrows, lone-Esc gap, truncated CSI, ctrl bytes, tilde keys, super arrows, CSI u / modifyOtherKeys, non-key reports, bracketed paste, UTF-8 incl. 8-bit Meta, newline normalization, mod bits, **`every_short_sequence_decodes`** (exhaustive 1- and 2-byte, all 14⁴ 4-byte arrangements of structural bytes; step 37 under Miri) |
| `buffer.rs` | 15 | tokens atomic for motion/delete, shift/drop on edits, add_token rejects, token invariants for every op × cursor, word hops, continuation, emoji delete, combining-mark joins, CR→LF, edit invariants over every boundary × 12 ops, unchanged-row accumulation, completion replace |
| `paint.rs` | 21 | gutter, ASCII/wide/tab layout, exact frames, OSC 133 frames, **`frames_match_a_terminal_model`** (300 random sessions × 40 steps, widths 2–12, budgets 1–5, emulator `Screen`), menu painting/hint, menu under mid-multiline cursor, tokens as labels, vertical motion (wrap, margin, wide, tokens), window scroll, clipped tall row, cache follows edits, resize, control chars sanitized |
| `display.rs` | 7 | widths, escape stripping, visible==cols, emoji, fast paths vs full segmentation, 1 MiB ASCII step locality |
| `grapheme.rs` | 5 | Unicode version matches reference, table sorted, 40k random strings vs `unicode-segmentation` (+ boundary/prev checks), **every code point** in 12 contexts (~13M segmentations, threaded), conformance samples |
| `editor.rs` | 6 | mention cycle (Tab descend, Enter attach, Backspace un-token), helper-driven re-suggest, piped reads leave thread free (spawns self as child with pipes), completion never inside token/cluster, Esc hides until edit |
| `windows.rs` | 9 | win32 records + synthesized text, restore once, ordering, probe confirm/fallback/timeout, VT sequences incl. surrogates/repeat, named keys, chords/AltGr/dead keys, surrogate join, burst→paste |
| `unix.rs` | 1 | fatal restore keeps the lease |
| `history.rs`, `menu.rs`, `bind.rs` | 2, 2, 1 | |
| `src/cli.rs` | 8 | incl. 20k random argv, 20k `seconds` round-trips, OSA distance |
| `src/agent.rs` | 2 | mention parsing, mention_text/mentioned_path round trip |
| `src/cmd/ping.rs` | 1 | duration formatting incl. saturation |

### 9.2 Kani (`cargo kani -p input`, `--output-format=terse`)

| Proof | Bound / property |
|---|---|
| `vt::verify::decoder_total_and_progressing` | any ≤5-byte input, unwind 8: `decode_all` no panic, progress, keys ≤ bytes |
| `buffer::verify::shell_cont_parity` | concrete cases |
| `buffer::verify::trailing_backslash_parity` | `"x" + n×'\\'`, n ≤ 6 |
| `buffer::verify::one_edit_invariants` | ≤4-byte text over `{a,_,␠,\n,\r}`, any cursor (not inside `\r\n`), any op: invariants 9 + 13 |
| `buffer::verify::two_edits_keep_cursor_valid` | same domain, 2 ops: char boundary |
| `paint::verify::ascii_layout` | prefix ≤ 64, len ≤ 16, width 1..=64: invariant 24 |
| `paint::verify::zero_width_is_safe` | width 0, prefix ≤ 2²⁰ |

Kani domains are ASCII-only to avoid the Unicode table.

### 9.3 Miri

`cargo +nightly miri test -p input --lib` (mise task `miri`); exhaustive loops sampled
(step 37); process-spawning test ignored under Miri.

### 9.4 Fuzz (`fuzz/`, cargo-fuzz, nightly, separate workspace)

`fuzz_targets/vt_decode.rs` → `input::fuzz::decode(data)`: first byte = seed, read size
`seed % 64 + 1`; feeds chunks into `Pending::extend`, loops `next_key`; on `NeedMore` with
a deadline calls `expire(now + 1h)`; stops at `NeedMore` without deadline or error.
Run: `cargo +nightly fuzz run vt_decode -- -max_total_time=60`. (Also `git_index` for
`find`.)

### 9.5 Benchmarks / measured numbers

- PGO trainer `examples/pgo-train.rs`: types a scripted session into the REPL in a real
  pty / ConPTY (2 ms between keys, 60 ms after lone Esc): 20× (UTF-8/CJK/combining
  typing, arrows, Ctrl+Left, Home/End, Ctrl+W, Backspace, Enter, `@src/` Tab `ma` Enter,
  `@RE` Esc, bracketed paste with CRLF+tab, history Up/Up/Down, Ctrl+U), then `exit`;
  asserts `message` placeholder was painted. Also 200 piped lines.
- Grapheme steps from neighbour bytes (release, 2026-11-22): Ctrl+Left over a 20,000-byte
  word 2,253 → 92 µs; 2,000 Left steps 404 → 6.4 µs; deleting 4,000 words 4,088 → 1,968 µs.
- Own grapheme table vs `unicode-segmentation`: −23.5 KB binary; forward segmentation
  39–56% faster, one previous-boundary step 7–38% slower.
- Paste rescans only new bytes: 1 MiB colored paste in 4 KiB reads 682 → 8.3 ms.
- Unix one poll per wait: 7 → 2 polls/key (`ppoll` 225 → 67 for 30 keys, reads 39).
- opt-level: `"z"` vs `"s"` on input/harness: 3000-key repaint 429 vs 298 ms (+44%);
  find typing on 93k-file index 85 vs 56 ms.
- Sizes: input `.text` 36 KB; REPL editor future 608 B; `harness.exe` 508,416 B
  (Windows, 2026-11-22); idle REPL (piped): 3.9 MB working set, 0 ms CPU over 5 s, 4
  threads.

---

## 10. Known limitations / gaps (observed in code)

- `TERM=dumb` on a tty is rejected ("reject for now", no cooked fallback on a terminal).
- One editor per process (static lease); second concurrent raw → `ResourceBusy`.
- No undo/redo, no kill ring / yank, no transpose, no reverse history search, no
  persistent history, no F-keys/Insert, no mouse, no focus handling.
- Unix never requests kitty keyboard / modifyOtherKeys, so Shift+Enter/Ctrl+Enter only
  work where the terminal sends distinct sequences unasked; Ctrl+J / Alt+Enter are the
  portable newline keys.
- Kitty `CSI u` with Shift reports `Char(lower)+SHIFT` → `Insert(lower)` (shift lost) if a
  terminal sends it; `:` sub-params (event types, alternate keys) are discarded.
- Repaint is full-region rewrite (no diffing); cursor-only moves are the only shortcut.
- Final frame is still windowed: a submitted input taller than 8 screen rows leaves only
  the visible window in scrollback.
- Prompt assumed single-row; tab is a fixed 4 columns; width from `unicode-width`
  may disagree with some terminals (emoji ZWJ/VS16).
- Resize assumes host reflow of soft-wrapped lines; Windows uses buffer width.
- `write_all` blocks the thread in `poll(POLLOUT)` on EAGAIN.
- Windows: burst heuristic can misclassify very fast typed text as a paste (by design).
- Paste capped at 1 MiB (excess silently dropped); history 1000 entries / 1 MiB;
  menu ≤ 6 rows; `MENTION_LIMIT` 50; paths containing `"` are never suggested.
- `Action::Complete` with no menu rings the bell (`\x07`) — no generic completion.
- Mentions only work inside a git work tree (index-based `find`).
