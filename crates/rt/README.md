# `rt`

OS-native async runtime — normalize the API, specialize under the hood.

```rust
rt::run(async { /* … */ });

#[rt::main]
async fn main() { /* … */ }
```

| OS | Scheduler | Park / I/O |
|----|-----------|------------|
| Apple | GCD (`dispatch2`) | dispatch sources |
| Windows | Thread Pool | IOCP |
| Linux | thin steal | epoll |
| Android | thin steal | ALooper |

## Design

- **Concrete park in `run`** — `OsPark` is monomorphized (no `dyn Park` on the hot path).
- **Task phase machine** — `Idle` / `Polling` / `Notified` so `Future::poll` never runs under the future mutex; wakes coalesce instead of contending.
- **Handle-scoped spawn** — `Handle` / `Runtime` schedule through their `PlatformRuntime`, not only process globals.
- **FFI leases** — workspace crate `lease::ArcCtx` names the `Arc`↔C-callback ownership contract (`leak` / `as_ref` / `borrow_fire` / `reclaim`).
- **Shared readiness** — `RegReady` (`AtomicWaker` + masked bits) is the reactor cell on every OS.

`qos` supplies scheduling intent. Steal / GCD / TP workers honor `RuntimeBuilder::qos`. For HTTP, `net::ClientBuilder::network_qos` defaults to **Utility** (network-transfer class) — see `net` README.

`net` stays executor-free (optional feature `rt` → `send_blocking`).

Safe-surface unit tests (`park`, `io::RegReady`, `lease::ArcCtx`, task phase) are MIRI-clean when the `miri` component is available for the toolchain.
