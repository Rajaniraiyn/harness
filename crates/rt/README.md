# `rt`

OS-native async runtime — normalize the API, specialize under the hood.

```rust
rt::run(async { /* … */ });

#[rt::main]
async fn main() { /* … */ }
```

| OS | Scheduler | Park / I/O / timers |
|----|-----------|---------------------|
| Apple | GCD (`dispatch2`) | semaphore / dispatch sources / dispatch timer sources |
| Windows | Thread Pool | WaitOnAddress / socket notifications / TP timers |
| Linux | lazy thread pool | futex / epoll / one timerfd driver |
| Android | lazy thread pool | ALooper / epoll / one timerfd driver |

## Design

- **One allocation per task** — `Arc<Task>` is the future slot, the waker and the queue entry; wakes never allocate (Linux/Android). Phases `IDLE/SCHEDULED/RUNNING/NOTIFIED/COMPLETE`: N wakes queue one job, wakes after completion are no-ops, and `poll_budget` only counts self-wakes.
- **`JoinHandle<T>: Future<Output = T>`** — resumes the task's panic in the awaiter; panics if the task was cancelled (runtime dropped, or it became unreachable). `#[must_use]`; dropping detaches.
- **Handle-scoped** — tasks carry their runtime, so nested `rt::spawn` stays on it. Without one, a single lazily created process default runtime is used. Dropping a `Runtime` stops its workers and cancels queued tasks.
- **Lazy, shrinking pools** (Linux/Android) — workers start on demand up to the ceiling, exit after `idle_timeout` above `worker_floor`; `spawn_blocking` has its own pool bounded by `blocking_concurrency`. QoS is applied once per worker thread.
- **Lazy timers** — a `Sleep`/`Timeout` arms its OS timer on first pending poll, `reset` re-arms in place, drop cancels.
- **Sticky readiness** — `Registration::poll_ready` returns a `ReadyEvent` that stays set until `clear_ready` (after `WouldBlock`); `poll_io` wraps the loop.
- **Extension point** — `rt::os::OsBuilder` via `Builder::os(..)`; OS internals are private.

`qos` supplies scheduling intent. For HTTP, `net::ClientBuilder::network_qos` defaults to **Utility** — see `net` README. `net` stays executor-free (optional feature `rt` → `send_blocking`).
