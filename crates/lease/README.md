# `lease`

FFI ownership for `rt` / `net`:

| Type | Role |
|------|------|
| `ArcCtx` | Recurring callbacks → owner reclaim |
| `BoxCtx` | One-shot work item |
| `ExclusiveArc` | Fire XOR Drop (`try_reclaim` ≤ 1) |

`mise run miri` · `mise run kani` · `mise run verify`
