# `rt`

Async runtime backed by OS schedulers.

```rust
rt::run(async { /* … */ });
```

| OS | Scheduler | I/O / timers |
|----|-----------|--------------|
| Apple | GCD (`dispatch2`) | dispatch sources / one timer source per driver |
| Windows | Thread Pool | socket notifications / one TP timer + high-res wait per driver |
| Linux, Android | lazy pool, shared injector | epoll / one timerfd per driver |

The blocking entry point (`rt::run`) parks with `std::thread`.

## Design

- **One allocation per task** — header (state, join waker, vtable) + future/output in one `Arc`; it is the waker, the queue entry (`Runnable`, a thin pointer) and the `JoinHandle` target. Phases `IDLE/SCHEDULED/RUNNING/NOTIFIED/COMPLETE`: N wakes queue one job, wakes after completion are no-ops; a task woken while it is being polled (by itself or by anything else) is polled again in place, up to 64 polls in a row, then re-queued without an extra wake.
- **`JoinHandle<T>: Future<Output = T>`** — resumes the task's panic in the awaiter; panics if the task was cancelled (runtime dropped). Dropping detaches.
- **Runtime-scoped** — tasks carry their runtime, so nested `rt::spawn` stays on it. Without one, a single lazily created process default runtime is used.
- **Worker turns** — an async-lane job runs as a turn: a task it wakes or spawns onto its own runtime goes into the thread's LIFO slot and runs next (≤ 256 per turn, a newer offer pushes the older one to the OS queue, a parking worker hands its slot back). So spawn→join and ping-pong handoffs between tasks of one runtime stay off the OS queue as long as each finds the slot free and the turn's budget lasts.
- **Lanes** (`src/queue/lane.rs`: every async lane, and the Windows / Linux blocking lanes) — one `LaneState` holds the run queue and its consumer accounting; a backend only says how a consumer starts (`Submit`): an OS callback (Windows work object, GCD queue) or a thread that parks on the lane lock (Linux). Woken tasks run before newly spawned ones (every 61st pop prefers a new one); consumers take batches once tasks prove cheap, a fair share among the consumers draining at that moment (not the pool ceiling); one consumer starts at a time while a backlog persists, and a callback that has drained for 1 ms with a backlog left hands its thread back to the OS after its current batch.
- **Wake batches** — an OS callback that wakes many tasks at once (timer expiry, IOCP / epoll batch) queues them up to 64 per lane lock; a lone wake still costs one lock, a burst of thousands one per 64.
- **Backend contract** (`src/platform/mod.rs`) — backends implement `Scheduler` (their async lane, which the trait queues onto, and a blocking lane), `Timer` (one OS alarm per timer driver; core re-arms early fires and computes leeway) and `IoSource` (arm / re-arm; core keeps sticky readiness and an `armed` bit). `Builder` has only intent knobs: `qos` and `worker_ceiling` everywhere, `blocking_concurrency` where the OS pool does not size itself (not Apple).
- **Timers** — each QoS class has one alarm for the earliest `deadline + leeway`.
  A sleep enters the driver's ordered map on its first pending poll. An
  earlier reset re-keys the entry; a later one only stores the deadline (the
  entry fires at the old one and that poll re-inserts it). Drop removes it. The driver defers disarming until
  the end of the worker turn, `run` poll or OS callback so a replacement sleep
  in the same turn can reuse the alarm. See [timer leeway](src/time.rs) for
  the per-class policy.
- **Sticky readiness** — `Registration::poll_ready` returns a `ReadyEvent`, bound to that registration, that stays set until `clear_ready` (after `WouldBlock`); each direction has its own tick, so a clear never drops readiness of its direction that arrived after the snapshot and ignores the other direction's. `poll_io` wraps the loop.
- **`rt::sync::oneshot`** — fire-once `Sender::complete(&self)` for FFI callback contexts; drop = `Cancelled`.

`qos` supplies scheduling intent. `net` uses `rt` timers but stays executor-agnostic.
