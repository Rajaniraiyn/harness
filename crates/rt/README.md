# `rt`

OS-native async runtime — normalize the API, specialize under the hood.

```rust
rt::run(async { /* … */ });

#[rt::main]
async fn main() { /* … */ }
```

| OS | Scheduler | I/O / timers |
|----|-----------|--------------|
| Apple | GCD (`dispatch2`) | dispatch sources / one timer source per driver |
| Windows | Thread Pool | socket notifications / one TP timer + high-res wait per driver |
| Linux, Android | lazy pool, shared injector | epoll / one timerfd per driver |

Blocking entry points (`rt::run`, `LocalSet::block_on`) park with `std::thread`.

## Design

- **One allocation per task** — header (state, join waker, vtable) + future/output in one `Arc`; it is the waker, the queue entry (`Runnable`, a thin pointer) and the `JoinHandle` target. Phases `IDLE/SCHEDULED/RUNNING/NOTIFIED/COMPLETE`: N wakes queue one job, wakes after completion are no-ops, the poll budget (64) only counts self-wakes and re-queues without an extra wake.
- **`JoinHandle<T>: Future<Output = T>`** — resumes the task's panic in the awaiter; panics if the task was cancelled (runtime dropped). Dropping detaches.
- **Handle-scoped** — tasks carry their runtime, so nested `rt::spawn` stays on it. Without one, a single lazily created process default runtime is used.
- **Worker turns** — an async-lane job runs as a turn: a task it wakes or spawns onto its own runtime goes into the thread's LIFO slot and runs next (≤ 256 per turn, a newer offer pushes the older one to the OS queue, a parking worker hands its slot back). Spawn→join and ping-pong never touch the OS queue.
- **Lane queues** (Windows, Linux) — woken tasks run before newly spawned ones (every 61st pop prefers a new one); consumers take batches once tasks prove cheap, a fair share among the consumers draining at that moment (not the pool ceiling); Windows submits one callback at a time while a backlog persists and hands threads back to the pool every 1 ms.
- **Wake batches** — an OS callback that wakes many tasks at once (timer expiry, IOCP / epoll batch) queues them up to 64 per lane lock; a lone wake still costs one lock, a burst of thousands one per 64.
- **Backend contract** (`src/platform/mod.rs`) — backends implement `Scheduler` (async + blocking lanes), `Timer` (one OS alarm per timer driver; core re-arms early fires and computes leeway) and `IoSource` (arm / re-arm; core keeps sticky readiness and an `armed` bit). `Builder` has only intent knobs: `qos` everywhere, `worker_ceiling` / `blocking_concurrency` where the OS pool does not size itself (not Apple).
- **Timers** — one driver per QoS class: sleeps live in sharded ordered maps, one OS alarm is armed for the earliest `deadline + leeway`. A `Sleep` / `Timeout` costs nothing until its first pending poll (then one map insert, a syscall only if it becomes the earliest); `reset` re-keys in place; drop removes. Leeway follows the class (none below 1 ms): `Background` 1/4 ≤ 100 ms, `Utility` 1/8 ≤ 50 ms, `Default` / `UserInitiated` 1/16 ≤ 15 ms, `UserInteractive` 1/32 ≤ 1 ms (Windows: always the high-resolution path). An expiry scans shards with pending timers. Dropping the last sleep disarms the alarm at the end of the worker turn / `run` poll / OS callback (a timeout replaced within the turn costs nothing), and a Windows switch between coarse and precise cancels the other source: an idle process gets no stray callback.
- **Sticky readiness** — `Registration::poll_ready` returns a `ReadyEvent` that stays set until `clear_ready` (after `WouldBlock`); `poll_io` wraps the loop.
- **`rt::sync::oneshot`** — fire-once `Sender::complete(&self)` for FFI callback contexts; drop = `Cancelled`.

`qos` supplies scheduling intent. `net` uses `rt` timers but stays executor-agnostic.
