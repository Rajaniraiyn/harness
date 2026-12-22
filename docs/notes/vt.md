# vt — implementation notes

Behaviour reference: input-and-repl.md §2, §2.5, §8 (1–8). Deliberate changes and
decisions beyond CRATES.md:

* **Decoder core.** One item decoder (`decode.rs`) written against a `Source`
  whose timed reads either *stall* (the non-blocking `Decoder`) or *time out*
  (the blocking burst model used as the test oracle). No `io::Error`.
* **Expiry places a gap.** `expire(now)` records *where* the bytes stopped
  (`gap` = buffer length at the stall). Bytes that arrive after expiry but
  before the next `next()` start a new item, exactly as a blocking read with a
  gap would give (the reference treated every past-the-end read as timed out,
  which only matched because its caller drained between expire and read).
  `next(now)` never expires anything by itself; `now` only dates new deadlines.
* **Paste** is a decoder state after `CSI 200~` (not a replayed read): only new
  bytes are scanned (5-byte look-back), the body is cut in place past the budget
  (`Decoder::with_max_paste`, default 1 MiB), text = first `max` raw body bytes,
  `\r\n`/`\r` → `\n`, lossy UTF-8. `time_out()` never ends a paste.
* **Shift rule** (kitty `CSI u`, modifyOtherKeys): without Ctrl/Super, Shift is
  folded into the character when the shifted character is known (kitty
  alternate key, or an ASCII letter) → `Shift+a` = `Char('A')`, no SHIFT (same
  as legacy bytes and Windows records). With Ctrl/Super: base char lowercased,
  SHIFT kept (`Ctrl+Shift+a` = `Char('a')` CTRL|SHIFT). Named keys always keep
  SHIFT (`Shift+Enter` = `Enter`+SHIFT). Release events (`:3`) are dropped on
  every final; repeat (`:2`) counts as a press; Caps/Num Lock bits ignored.
* **Replies**: DECRPM `CSI ? m;v $y`, DA1 `CSI ? … c`, kitty `CSI ? f u`, CPR
  `CSI r;c R` (and DECXCPR `CSI ? r;c[;p] R`). Legacy xterm `CSI 1;2R`
  (Shift+F3) is read as a CPR — kitty sends F3 as `CSI 13~`.
* **Mouse**: SGR `CSI < … M/m`, urxvt `CSI b;x;y M` and X10 `CSI M` + 3 raw
  bytes are consumed and dropped.
* **CSI params** up to 64 bytes (reference 32/48); longer → consumed, dropped.
  Parsed once into a 16-field × 3-sub table as bytes arrive (DA1 lists cut at 16).
* **UTF-8** decoded arithmetically (no `str::from_utf8`); a test checks it against std.
* **win32-input-mode in bytes**: records become keys inside the `Decoder`
  (repeat via a held key, surrogates via `win32::Records`); records with
  `vk == 0` feed a nested decoder whose output is drained before any later
  physical key. Records inside that nested decoder are dropped.
* **win32**: `key_from_record` adds F1–F24 and Insert (reference: `None`).
  Unit 0 does not clear a pending high surrogate (as the reference).

## Verification

* Kani (8 harnesses): one item-decoder step, one proof per kind of start, for any first byte + ≤ 4
  following bytes (no panic/stall, in bounds, ≥ 1 byte consumed, ≤ 1 input — totality
  over whole inputs follows by induction); `Mods::from_param` for all u32; the
  coalescing plan (`win32::paste_runs`) for all batches ≤ 6; surrogate joining.
* Not at L4: the `Decoder` state machine itself (stall/gap/paste/compaction). CBMC
  exceeds the 5 GB lane cap even with a model item decoder (symbolic-length `Vec`
  ops), so it is covered at L1/L0: split-vs-blocking, chunk invariance, no-lookahead,
  NeedMore idempotence, early expiry, paste bound, exhaustive 1–2 byte and 14⁴ inputs.
* Under `cfg(kani)` the CSI table is 3 fields (all a ≤ 5-byte input can hold).

Root changes wanted: a `[profile.fuzz]` (cargo-bolero's default profile) or
`--profile verify` in `mise run fuzz`; libFuzzer with ASan needs nightly
(`--sanitizer NONE` works on stable).
