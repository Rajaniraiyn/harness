# `rt`

OS-native async runtime — normalize the API, specialize under the hood.

```rust
rt::run(async { /* … */ });

#[rt::main]
async fn main() { /* … */ }
```

| OS | Scheduler | I/O / timers |
|----|-----------|--------------|
| Apple | GCD (`dispatch2`) | dispatch sources / dispatch timer sources |
| Windows | Thread Pool | socket notifications / TP timers |
| Linux, Android | lazy pool, shared injector | epoll / one timerfd driver |

Blocking entry points (`rt::run`, `LocalSet::block_on`) park with `std::thread`.

## Design

- **One allocation per task** — header (state, join waker, vtable) + future/output in one `Arc`; it is the waker, the queue entry (`Runnable`, a thin pointer) and the `JoinHandle` target. Phases `IDLE/SCHEDULED/RUNNING/NOTIFIED/COMPLETE`: N wakes queue one job, wakes after completion are no-ops, `poll_budget` only counts self-wakes and re-queues without an extra wake.
- **`JoinHandle<T>: Future<Output = T>`** — resumes the task's panic in the awaiter; panics if the task was cancelled (runtime dropped). Dropping detaches.
- **Handle-scoped** — tasks carry their runtime, so nested `rt::spawn` stays on it. Without one, a single lazily created process default runtime is used.
- **Backend contract** (`src/platform/mod.rs`) — backends implement `Scheduler` (async + blocking lanes), `Timer` (one-shot nudge; core re-arms early wakes and computes leeway) and `IoSource` (arm / re-arm; core keeps sticky readiness and an `armed` bit). OS knobs are `cfg`-gated `Builder` fields (`private_pool` on Windows, `private_queue` on Apple).
- **Lazy timers** — a `Sleep` / `Timeout` costs nothing until its first pending poll; `reset` re-arms in place; drop cancels. Leeway: 1/16 of the delay, ≤ 15 ms, none below 1 ms.
- **Sticky readiness** — `Registration::poll_ready` returns a `ReadyEvent` that stays set until `clear_ready` (after `WouldBlock`); `poll_io` wraps the loop.
- **`rt::sync::oneshot`** — fire-once `Sender::complete(&self)` for FFI callback contexts; drop = `Cancelled`.

`qos` supplies scheduling intent. `net` uses `rt` timers but stays executor-agnostic.
