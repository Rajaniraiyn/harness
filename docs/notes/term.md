# term — implementation notes

Behaviour reference: input-and-repl.md §6, §8 (28). Decisions beyond CRATES.md:

* **One lease, two OSes.** `lease.rs` is the pure transition function
  (`FREE → CLAIMED → RAW → RESTORING → CLAIMED → FREE`, `RAW|RESTORING → FATAL`)
  plus an atomic wrapper and `Slot<T>` (data written only in `CLAIMED`, read only
  after leaving `RAW`). Unix (termios + restore bytes) and Windows (console modes
  + UTF-16 restore bytes) both use it. Proved in `verify.rs` (Kani + exhaustive
  tests): `FATAL` absorbing, restore idempotent, slots never read before publish.
* **Restore bytes are the app's.** `Modes::restore` is stored in the slot and
  written by `leave_raw`, drop, the panic hook, fatal signals (SIGTERM/HUP/INT/QUIT
  if at default), SIGTSTP (if at default) and the Windows control handler
  (close/logoff/shutdown take the lease to `FATAL`; Ctrl+C/Break restore only).
* **Unix input fd stays blocking.** `O_NONBLOCK` is a property of the open file
  description shared with the shell; reads happen only after a zero-timeout
  `poll(2)` confirmed the (possibly stale) reactor readiness.
* **Job control.** `Tty::suspend()` (the app's Ctrl+Z) restores and raises
  SIGTSTP; on `fg` the next `poll_event` re-applies raw + `Modes::enable` and
  yields `Resumed`. External SIGTSTP goes through the same handler. Not in
  `os::Terminal` yet (see below).
* **Sizes.** `0×0` when unknown (trait contract), not the reference's 80×24.
* **Windows probe.** Pure scanner (`probe.rs`, tested on every host) over the
  bytes read since `CSI ? 9001 $ p CSI c`. Confirmed → bytes (incl. replies) go
  to the app as `Bytes`; refused/timeout (500 ms, `rt::sleep`) → `?9001l`, records
  mode for good, buffered bytes decoded here with `time_out()` → `Inputs`.
* **Non-interactive.** stdin read on `rt::spawn_blocking` (64 KiB), cancel-safe
  (the in-flight read stays in the `Tty`); `Closed` at EOF; no escapes written.
* **`RealFs::write_atomic`** creates missing parent dirs (fresh state dir), then
  temp file `.<name>.<pid>.<n>.tmp` + `sync_all` + rename.

Open: `os::Terminal` has no `suspend`; the app needs `Tty::suspend` (or a trait
method) for Ctrl+Z. Windows code is type-checked only from Linux.
