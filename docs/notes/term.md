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
* **A panic of a release build** is one trap instruction (SIGILL on x86, SIGTRAP
  on Arm, an exception on Windows; `panic=immediate-abort`): no panic hook, no
  message. The fault handler (Windows: the unhandled-exception filter), there from
  `Tty::open` on, gives the terminal back and says that it was a bug. Debug
  builds say which.
* **Unix input fd stays blocking.** `O_NONBLOCK` is a property of the open file
  description shared with the shell; reads happen only after a zero-timeout
  `poll(2)` confirmed the (possibly stale) reactor readiness.
* **Every way out.** Also SIGABRT, and faults (SIGSEGV/BUS/FPE/ILL/TRAP, on
  the alternate stack), after which std's own handler still reports a stack
  overflow. A process in the background leaves the terminal to the shell, so
  SIGTTOU cannot stop it inside its exit handler. Restore bytes go out one per
  `POLLOUT`: on our blocking fd more could hang on a stalled terminal.
* **One thread takes signals.** `rt::linux::spawn_thread` starts every worker with the
  process signals blocked, so a restore interrupts drawing instead of mixing
  with it. After a crash on a worker, `write` parks: nothing is drawn any more.
* **Job control.** `suspend()` (the app's Ctrl+Z) restores, raises SIGTSTP and
  re-applies raw + `Modes::enable` before it returns (after `bg` that stops until
  `fg`); the next `poll_event` yields `Resumed`. External SIGTSTP goes through the
  same handler. Continued without a restore (SIGSTOP), the old modes are undone
  first: kitty's flags are a stack. `tests/job_control.rs` runs all of this with
  the real binary under a real shell.
* **Sizes.** `0×0` when unknown (trait contract), not the reference's 80×24.
* **Windows probe.** `probe.rs` (tested on every host) looks with a `vt::Decoder`
  for the reports among the bytes read since `CSI ? 9001 $ p CSI c`. Confirmed → bytes (incl. replies) go
  to the app as `Bytes`; refused/timeout (500 ms, `rt::sleep`) → `?9001l`, records
  mode for good, buffered bytes decoded here with `time_out()` → `Inputs`.
* **Windows console calls** are answered by another process, 70k to 200k cycles
  each, so a key makes as few as it can: `ReadConsoleInputExW` that does not wait
  says that nothing is left, and the size is not asked again right after a read
  that brought no size record (only where the window shows the whole buffer: a
  window that is a part of it changes without a record).
* **Windows waits for the console** on the thread that runs the program, in the
  same call as for wakes (`rt::windows::poll_signaled`): a wait in the thread
  pool cost each key a thread switch more. So `poll_event` is for the future that
  `rt::run` drives, not for a task; a debug build checks it.
* **Non-interactive.** stdin read on `rt::spawn_blocking` (64 KiB), cancel-safe
  (the in-flight read stays in the `Tty`); `Closed` at EOF; no escapes written.
* **`RealFs::write_atomic`** creates missing parent dirs (fresh state dir), then
  temp file `.<name>.<pid>.<n>.tmp` + `sync_all` + rename.

Windows has been used in a pseudo-console (typing, pastes, `@`, history, tools,
resizes); open: consoles without VT input. `mise run e2e` is for Unix.
