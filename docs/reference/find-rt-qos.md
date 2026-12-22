# Reference: `find`, `rt`, `qos` (behavioural spec for a re-implementation)

Source: reference repo `crates/find`, `crates/rt`, `crates/qos`, plus the parts of
`docs/OPTIMIZATION.md`, `docs/DECISIONS.md`, `bench/RESULTS.md` and `mise.toml` that concern
them. Read-only study; nothing was built or run. Sizes: find ~1.9k lines, rt ~10k, qos ~0.6k.

Dependency graph:

```
qos  (no workspace deps; windows-sys / dispatch2 / libc+rustix per OS)
 ^
rt   (qos, atomic-waker; dispatch2 on Apple, rustix on Linux/Android, windows-sys on Windows)
find (memchr only; independent of rt)
```

Consumers:

| Crate / binary | Uses |
|---|---|
| `src/agent.rs` (harness binary) | `find::{Index, Files}`; `rt::Builder::new().qos(Qos::Background).build()` + `spawn_blocking` to load the index off the UI thread; `JoinHandle::is_finished` / poll |
| `crates/input` | `rt::run`, `rt::spawn_blocking` (cooked line read), `rt::timeout`, `rt::Registration` + `Interest::READABLE` (Unix tty fds), `rt::windows::HandleWait` (console input handle) |
| `crates/net` | heavy: `rt::run` (68), `rt::os_callback` (21, WinHTTP/FFI callbacks), `rt::timeout` (18), `rt::sync::oneshot` (16), `rt::sleep`/`Sleep`/`sleep_until`, `rt::spawn`, `spawn_blocking`, `Registration` (Winsock UDP/TCP), `Builder`; `qos::Qos::*`, `qos::set_current` |
| `bench/*` | `bench-rt` adapter (`Runtime::new`, `spawn`, `spawn_blocking`, `sleep`, `block_on`), soak, netref |
| `fuzz/fuzz_targets/git_index.rs` | `find::fuzz::index(data)` (cfg(fuzzing) only) |

Build profile notes (DECISIONS.md section 1): release is fat LTO, cgu=1, `panic = "abort"`, strip.
`rt`/`net` at opt-level 3 (data path); `find` at `"s"` (typing path; `"z"` measured 51% slower
search); `qos` follows the `"z"` default. PGO: find typing -12% to -20%, rt scheduling -6%.

---

## 1. `find`: workspace file lookup for `@`-mentions

### 1.1 Model

- The candidate set comes only from git's index file (`.git/index`). No process spawn, no
  directory walk, no watcher, no `.gitignore` evaluation. Outside a git work tree: no candidates.
- Folders are synthesized from file paths (`src/` appears next to `src/main.rs`). Folder
  entries end with `/`.
- Memory: one `String` of `\0`-terminated paths + 12 bytes per candidate (8-byte `Entry`
  `{start: u32, len: u16, base: u16}` + a parallel `u32` class mask). Folder entries reuse the
  bytes of the first file path in them (same `start`, shorter `len`).
- Exact-capacity shrink after load (`shrink_to_fit` on paths/entries/masks): -2.4 MB committed on
  a 93k-file index (paths were reserved at index_len/2).

### 1.2 Public API

```rust
pub struct Index(git::Repo);              // Clone + Send; cheap
impl Index {
    pub fn discover(dir: &Path) -> Option<Self>;  // None outside a work tree
    pub fn load(&self) -> Option<Files>;         // blocking read; None if unreadable/malformed
}
pub struct Files { .. }
impl Files {
    pub fn open(dir: &Path) -> Option<Self>;     // discover + load
    pub fn index(&self) -> &Index;
    pub fn is_stale(&self) -> bool;              // one stat(): (len, mtime) changed?
    pub fn update(&mut self, newer: Files);      // swap in reload, keep boosts
    pub fn boost(&mut self, path: &str);         // MRU boost (unknown paths ignored)
    pub fn iter(&self) -> impl Iterator<Item=&str>; // path order; folders end in '/'
    pub fn len(&self) -> usize; pub fn is_empty(&self) -> bool;
    pub fn search<'f,'q>(&'f mut self, query: &'q str, limit: usize) -> Hits<'f,'q>;
}
pub struct Hits<'f,'q>;
impl Hits { pub fn paths(self) -> impl Iterator<Item=&'f str>;
            pub fn marked(self) -> impl Iterator<Item=(&'f str, Vec<usize>)>; } // byte offsets
#[cfg(fuzzing)] pub mod fuzz { pub fn index(data: &[u8]); }
```

Intended caller protocol (harness `Mentions`): load on a Background-QoS runtime's blocking lane
at startup; when a new `@` mention starts call `is_stale()` (one `stat`, never per keystroke); if
stale, reload in background and `update()`; a failed reload keeps the old listing. After a
mention is accepted, `boost(path)`.

### 1.3 Repository discovery (`git::discover`)

1. `std::path::absolute(dir)`; walk `ancestors()`.
2. First ancestor `root` where `root/.git` has metadata:
   - directory -> `git_dir = root/.git`
   - file -> read it, require prefix `gitdir:`, `git_dir = root.join(trimmed rest)` (worktrees,
     submodules). Missing prefix -> `None` (does not keep walking).
3. `prefix` = components of `dir` relative to `root`, each `to_str()` (non-UTF-8 -> `None`),
   joined with `/` and a trailing `/` (empty at root). Listed paths are relative to `dir`.
4. Hash length: 32 if SHA-256 else 20. SHA-256 detection: read `git_dir/commondir` (if present,
   `common = git_dir.join(trim(contents))`, else `git_dir`), read `common/config`, mini-parse:
   track `[section]` (name before `]`, trimmed, case-insensitive `extensions`); within it a line
   `key = value` with key (trimmed, case-insensitive) `objectformat`; value cut at first `#`
   or `;`, trimmed, quotes trimmed, case-insensitive `sha256`. Last setting wins. Subsections and
   continuation lines are not handled.
5. `index = git_dir/index`.

### 1.4 Index loading (`Files::load`)

- Open the file once; size, stamp and bytes all from that handle (git replaces the index by
  rename, so a path-based re-stat might see a different file).
- `len > 256 MiB` -> `None`. Read exactly `len` bytes with `read_exact`.
- Trailing checksum is stripped but NOT verified.
- Stamp = `(len, mtime)`; `is_stale()` compares a fresh `metadata(path)` stamp.
- On success: rebuild entries/masks, clear narrowing state and the recent cache, recompute boost
  ids by binary search.

### 1.5 Index format parsing (`git::read_index(d, sha_len, prefix, out) -> Option<()>`)

Supported: versions 2, 3, 4; SHA-1 (20) and SHA-256 (32) layouts.

| Step | Rule |
|---|---|
| Trailer | `d = d[..len - sha_len]`; underflow -> `None` |
| Header | `DIRC`, `be32 version` in 2..=4, `be32 count` |
| Entry stat | 40 bytes; `mode = be32 @ start+24` |
| Hash | `sha_len` bytes; `flags = be16 @ start + 40 + sha_len` |
| Extended | if `version >= 3 && flags & 0x4000`: extra `be16`; `skip = ext & 0x4000` (skip-worktree). Intent-to-add (0x2000) is kept |
| v2/v3 name | NUL-terminated (12-bit length field ignored, so >4095-byte names still parse); entry padded with 1..8 NULs so `(pos + len - start + 8) & !7` |
| v4 name | git offset varint `strip` (each continuation byte: `v = ((v+1) << 7) \| (c & 0x7f)`, checked arithmetic), then NUL-terminated suffix; `path.truncate(path.len() - strip)` (checked) then append; no padding |
| Skip (not fatal) | skip-worktree; `mode & 0o170000 == 0o040000` (sparse-index directory entry); name > 4096 bytes; not under `prefix`; non-UTF-8 after prefix strip |
| Duplicates | equal to last kept path -> skipped (unmerged stages 1-3 appear once) |
| Ordering | path less than last kept -> malformed `None` (consumers binary-search) |
| Output budget | `out.len() + rel.len() + 1 > min(d.len() * 16, u32::MAX)` -> `None` (caps v4 quadratic blow-up; keeps offsets in `u32`) |
| Extensions | loop while `pos < d.len()`: 4-byte sig, `be32 size`, skip. `sig[0]` in `A..Z` = optional, skipped (e.g. `TREE`, `REUC`, `UNTR`, `EOIE`, `IEOT`). `sdir` accepted. Any other (lowercase first byte, notably `link` = split index) -> `None` |
| Framing | must end exactly at `d.len()`; overrun or leftover -> `None` |

Every read is bounds-checked (`d.get(..)?`); no panics on arbitrary input. Split index
(`core.splitIndex`) is rejected rather than half-read. A `None` keeps the previous listing.

### 1.6 Candidate list construction (`index_entries`)

```text
prev = ""
for (start, path) in paths split on '\0':
    if path empty or path.len() > u16::MAX: continue
    for each '/' at i in path:
        dir = path[..=i]
        if !prev.starts_with(dir): push Entry(start, dir)    // folder, first time entered
    push Entry(start, path)
    prev = path
Entry.base = offset of last segment of path-without-trailing-'/'  (folder name for folders)
mask = score::mask(bytes)
```

Folders precede their first file; entries stay sorted in byte order, which `id_of` relies on
(binary search by path). Sorted input makes each folder appear exactly once.

### 1.7 Search pipeline (`Files::search` / `rank`)

Constants: `RECENT_FOR = 5 s`, `RECENT_MAX = 32`, `BOOST_MAX = 32`, `BONUS_BOOST = 48`,
`RESCORE_PER_HIT = 8`.

1. Empty query: the first `limit` entries with `base == 0` (top-level files and folders) in
   index order, score 0.
2. Recent cache: drop entries older than 5 s; exact `(query, limit)` hit -> reuse results.
3. `under = query.ends_with('/')`: folder browse; only entries equal to or starting with
   `query` are considered (no fuzzy hits outside the folder).
4. Narrowing: if `last` non-empty and `query.starts_with(last)` and
   (`under` or `!last.ends_with('/')`), visit only `matched` (every id the previous screen
   accepted). Otherwise full scan via mask prefilter.
5. Screen: each visited id scored with `Query::screen` (greedy window only); matches go to
   `next` (becomes `matched`) and into a bounded best-first pool of `limit * 8`.
6. Rescore: pool entries rescored with precise `Query::new` (DP); `+48` if boosted; kept in
   `top` (size `limit`).
7. Save `last = query`, `matched`, and push `(query, limit, top, now)` into recent (FIFO 32).

`keep()` ordering (tie-breaks): key `(Reverse(score), entry.len, id)`, i.e. higher score, then
shorter path, then index (path) order. Inserted by `partition_point`.

`boost(path)`: ignored if unknown; move-to-back MRU list of at most 32 (oldest dropped); clears
the recent cache. `update()` carries boosts to the new listing (re-resolved ids).

`marked()`: rescoring each hit with DP and `pos` capture; returns byte offsets of the start of
each matched character (empty vec if somehow no match).

### 1.8 Mask prefilter (`score::mask`)

32-bit set: bits 0..25 = ASCII letters case-folded; 26 digit; 27 `.`; 28 `/`; 29 `_`; 30 `-`;
31 any byte >= 0x80. Other bytes contribute nothing. Candidate passes iff
`qmask & !mask == 0`. Case-folded even under exact-case queries (it is only a necessary condition).

`for_each_mask_match`: aarch64+NEON uses `vdupq_n_u32 / vld1q_u32 / vbicq_u32 / vminvq_u32`
over 4 masks at a time, skipping quads with no match; scalar loop elsewhere and under
kani/miri. SSE2 equivalent measured 4% slower on x86_64 (broad first key, 117k entries: nearly
every quad matches); a portable `as_chunks` loop stays scalar at opt-level `"s"` and measured
10-50% slower (100k masks: 22-236 us plain vs 30-262 us chunked).

### 1.9 Fuzzy scoring (`score.rs`): fzf v2 DP with v1 fallback

Matching semantics:
- Query matches iff its characters occur in order (subsequence).
- Smart case: any ASCII uppercase in query -> exact case; else ASCII case-insensitive. Only ASCII
  letters fold (`É` never matches `é`).
- Non-ASCII query character matches only its whole UTF-8 sequence at a char start (lead byte
  compare + `starts_with(rest)`). Two monomorphized instances: `ASCII=true` (bytes are chars) and
  `false` (unit table). One-instance-for-both measured 11-35% slower; ASCII instance costs 2-3%
  vs byte-only scorer.
- Empty query never matches (handled earlier as listing).

Constants:

| Name | Value | Meaning |
|---|---:|---|
| `MATCH` | 16 | per matched character |
| `GAP_START` | -3 | first unmatched position in a gap |
| `GAP_EXTEND` | -1 | each further gap position |
| `BONUS_SEGMENT` | 10 | at string start or after `/` or `\` |
| `BONUS_WORD` | 8 | after `_ - .` or space |
| `BONUS_CAMEL` | 7 | lower->Upper, or non-digit->digit |
| `BONUS_CONSECUTIVE` | 4 | minimum bonus inside a consecutive run |
| `BONUS_NAME` | 24 | whole match inside last segment |
| `BONUS_PREFIX` | 16 | last segment starts with query |
| `BONUS_EXACT` | 64 | last segment (trailing `/` trimmed) or its stem (before first `.`) equals query (same byte length, case per smart case) |
| `DP_CELLS` | 4096 | max `chars * region_len` for DP, else greedy window |

`boundary(h, i)` uses the previous byte only (after a multi-byte char: 0).

Score of a path:
```text
score(path, base):
  if q empty or q.mask & !mask != 0: None
  s = align(h, from=base) + BONUS_NAME   if the query aligns within the last segment
      else align(h, from=0)?             (whole path)
  bonus = EXACT if name==q or stem==q; else PREFIX if name.starts_with(q); else 0
  return s + bonus
```

`bounds(h, from)`: `start` = first occurrence of char 0 at/after `from` (memchr / memchr2 for
both letter cases); greedy forward find of each next char gives `end` (start of last char of
the first complete match); `stop` = last occurrence of the last char at/after `end` (memrchr).
Region `n = stop - start + 1`.

`align`: if `precise && chars * n <= 4096` -> DP; else window.

DP (fzf v2) over `head = h[start..start+n]`, rows = query chars `j`, columns = region `r`:
```text
row 0: if char0 at r: score[r] = MATCH + 2*b(r); chunk[r] = b(r)      // first-char bonus doubled
row j: w = byte length of char j-1
  gap tracking across r: when r > w: open = prev[r-w-1] + GAP_START
         if open >= gap + GAP_EXTEND: gap = open, gap_at = r-w-1 else gap += GAP_EXTEND
  if char j at r (r >= w):
     consecutive (prev[r-w] valid): carry = max(b(r), prev_chunk[r-w], 4)
         score = prev[r-w] + MATCH + carry; chunk = carry; from = r-w
     via gap: if gap + MATCH + b(r) > score: score = that; chunk = b(r); from = gap_at
best = max over last row; ties -> earliest end (smallest r)
positions: backtrack through from[j*n + r] (u16, hence the 4096 cap)
```

Window (fzf v1) fallback and the screening pass: scan `h[start..=end]` backwards matching the
query reversed to find `lo` (shortest window ending at the first complete match); score forward
from `lo` to `end`: on a match `MATCH + bonus` where `bonus = boundary`, `max(bonus, 4)` if
previous position matched, and doubled for the first char; non-match costs `-3` then `-1` per
further position; bytes inside a matched multi-byte char are neither.

Ranking examples pinned by tests: `main` -> `src/main.rs` before `src/mainframe/` before
`crates/input/src/main_view.rs`; `srcmain` -> `src/main.rs`; `src/` -> `src/` first; DP picks
`reg` at `registry` in `src/sources/registry/index.rs` (positions 12,13,14), `srcidx` in
`src/index.rs` -> [0,1,2,4,6,8], `main` in `main/src/main.rs` -> [9..12]; `nmd` on `c/notes.md`
-> [2,8,9]; `README` exact-case matches only `README.md`; empty query lists `README.md`, `src/`.

### 1.10 Performance (measured, Windows, x86_64 unless noted)

| Measurement | Number |
|---|---|
| Keystroke search over 117k entries | 7-13 ms |
| Match positions for 50 results | 16 us (<1% of a search; lazy positions rejected) |
| Idle interactive console with index loaded | 4.2 MB working set / 0.9 MB private |
| Shrink-to-fit on 93k-file index | -2.4 MB committed |
| opt-level `"z"` vs `"s"` | 51% slower typing |
| PGO | find typing -12% to -20% |

`examples/bench.rs <dir> [query]`: times open, then each prefix typed char by char ("typed"),
then retyped (cache), plus `marked` cost; `--check` compares with
`git ls-files -z --cached -t` (excluding `S ` skip-worktree lines, deduped) for same set and order.

---

## 2. `rt`: OS-native async runtime

### 2.1 Public API

```rust
pub fn run<F: Future>(f: F) -> F::Output;             // park current thread; enters no runtime
pub fn spawn<F: Future+Send+'static>(f: F) -> JoinHandle<F::Output>;   // current runtime
pub fn spawn_blocking<F: FnOnce()->R+Send+'static, R: Send+'static>(f: F) -> JoinHandle<R>;
pub fn os_callback<R>(f: impl FnOnce()->R) -> Option<R>; // FFI callback body: catch panic, batch wakes
pub struct Runtime;  impl Runtime { new, block_on, spawn, spawn_blocking, qos } // Drop = shutdown
pub struct Builder;  impl Builder { new, qos(Qos), worker_ceiling(NonZeroUsize),
                                    #[cfg(not(apple))] blocking_concurrency(NonZeroUsize), build }
pub struct JoinHandle<T>: Future<Output=T> + Unpin + Send + Sync;  // abort(), is_finished()
pub fn sleep(Duration) -> Sleep; pub fn sleep_until(Instant) -> Sleep;
pub struct Sleep { deadline(), is_elapsed(), reset(Instant) }
pub fn timeout<F>(limit: impl Into<Option<Duration>>, f: F) -> Timeout<F>; // Output = Result<_, Elapsed>
pub struct Elapsed;  // Error, "deadline has elapsed"
pub struct Interest(u8) { READABLE=1, WRITABLE=2, READ_WRITE=3; contains, bits }
pub struct ReadyEvent { is_readable, is_writable }       // bound to one registration
pub struct Registration { new(io: impl Into<OwnedIo>, Interest) -> io::Result<Self>,
    poll_ready(&self, cx, Interest) -> Poll<io::Result<ReadyEvent>>,
    clear_ready(&self, ReadyEvent), poll_io(&self, cx, Interest, op) }  // AsFd/AsRawFd | AsSocket/AsRawSocket
pub type OwnedIo = OwnedFd (POSIX) | OwnedSocket (Windows);
pub mod sync::oneshot { channel, Sender{complete(&self,T)->Result<(),T>, is_completed, is_closed}, Receiver: Future<Output=Result<T,Cancelled>>, Cancelled }
#[cfg(windows)] pub mod windows { pub struct HandleWait { new(BorrowedHandle<'static>), poll_signaled(&self, cx) } }
```

Current-runtime rule for `spawn`/`spawn_blocking`: the running task's runtime (tasks enter
their runtime's handle while polled), else the runtime whose `block_on` is on this thread, else
one lazily built process-default runtime (`OnceLock`, workers start on demand). `run` itself
enters no runtime.

### 2.2 Backend matrix

| OS | Async lane | Blocking lane | I/O readiness | Timer alarm |
|---|---|---|---|---|
| Windows | `LaneState` + one `PTP_WORK` on a private `CreateThreadpool` pool (no thread max) | `LaneState` + `PTP_WORK` on the default pool, or a private pool if qos is Utility/Background or `blocking_concurrency` set (`SetThreadpoolThreadMaximum`); callbacks call `CallbackMayRunLong` | `ProcessSocketNotifications` on one process IOCP, drained by own `rt-iocp` threads (Win11 / Server 2022 build 20348+, resolved at runtime) | `CreateThreadpoolTimer` (coarse) + high-res waitable timer + `CreateThreadpoolWait` (precise) |
| Apple | `LaneState` + `dispatch_async_f` onto the QoS global concurrent queue | `dispatch_async_f` of each job directly on the QoS global queue (GCD autoscales; no knob) | `DispatchSource` read/write per direction (level-triggered, self-suspending) | one GCD timer `DispatchSource` per driver with leeway |
| Linux / Android | `LaneState` + own threads `rt-worker` parked on a `Condvar` (lazy, exit after 10 s idle) | same, `rt-blocking`, default cap 512 | one process `rt-epoll` thread, edge-triggered epoll | one `timerfd` (CLOCK_MONOTONIC) per driver in the same epoll set |

No work stealing anywhere (rationale: wake coalescing + LIFO slot + batched pops; I/O-bound).
Unsupported targets: `compile_error!`.

### 2.3 Backend contract (`platform/mod.rs`)

```rust
trait Scheduler: Send+Sync+'static { type Work: Submit; fn new(&Builder)->Self; fn work(&self)->&Arc<Self::Work>;
    fn schedule(&self, Runnable)        // default: LaneState::push(Woken)
    fn spawn(&self, Runnable)           // default: LaneState::push(Spawned)
    fn schedule_batch(&self, impl Iterator<Item=Runnable>)  // Woken, one lock
    fn schedule_blocking(&self, Runnable); fn shutdown(&self); /* never blocks; drops queued */ }
trait Timer: Send+Sync+'static { fn new(&'static Driver<Self>, Qos)->Self; fn arm(&self, Arm{delay, leeway}); fn disarm(&self); }
trait IoSource: Send+Sync { fn new(OwnedIo, Interest, &Arc<RegReady>, Qos)->io::Result<Self>; fn raw(&self)->RawIo; fn arm(&self, Interest)->io::Result<()>; }
```
Rules: scheduler queues a task at most once; dropping a `Runnable` cancels; async jobs run via
`task::run_turn`, blocking via `Runnable::run`; drop of an I/O source must never wait; the
backend closes the fd only after the OS stops using it.

### 2.4 Task representation (`task.rs`)

One `Arc` allocation per task: `#[repr(C)] Cell<F, S> { header: Header, sched: S, stage: UnsafeCell<Stage<F>> }`
with `Header { state: AtomicU32, join: AtomicWaker, vtable: &'static VTable }` first, so
`*const Cell == *const Header`. The `Arc` is simultaneously the `Waker` (`impl Wake`), the queue
entry (`Runnable(NonNull<Header>)`, one thin pointer) and the `JoinHandle` target. `S` is the
`Handle` (Arc to `RuntimeInner { qos, closed: AtomicBool, sched }`).
`Stage = Running(F) | Done(Result<T, Option<Panic>>) | Taken` (`Err(None)` = cancelled).
VTable: `run, cancel, take, requeue, wake, drop_ref`.

State word:

| Bits | Meaning |
|---|---|
| 0..2 phase | `IDLE=0, SCHEDULED=1, RUNNING=2, NOTIFIED=3, COMPLETE=4` |
| `JOIN=0x08` | a `JoinHandle` is alive |
| `ABORT=0x10` | abort requested (sticky) |
| `WAITER=0x20` | the handle registered a waker (set once, by the handle) |

Transitions (pure `const fn`s, shared with Kani):

| Op | From -> To |
|---|---|
| `wake` | IDLE->SCHEDULED (caller must queue); RUNNING->NOTIFIED; SCHEDULED/NOTIFIED -> same but still written (release RMW so the next claim acquires the waker's writes); COMPLETE -> no write |
| `claim` | SCHEDULED->RUNNING only |
| `claim_cancel` | SCHEDULED or IDLE -> RUNNING |
| `pending(s, n)` | RUNNING->IDLE; NOTIFIED->`n` (RUNNING to re-poll in place, SCHEDULED to requeue) |
| `complete` | ->COMPLETE |

New task starts `SCHEDULED | JOIN`; `task::new` returns `(Runnable, JoinHandle)`; queue it once.

`run` algorithm:
1. If `sched.is_closed()` -> `cancel` (claim_cancel + complete(Err(None))).
2. `claim`; failure -> return (drop ref). If ABORT already set -> complete cancelled.
3. Enter runtime handle (TLS), borrow own ref as waker (`ManuallyDrop`), budget = `POLL_BUDGET = 64`.
4. Loop: `catch_unwind(poll)`. Pending -> `budget -= 1`, CAS `pending(s, budget>0 ? RUNNING : SCHEDULED)`;
   prev RUNNING -> done (IDLE); prev NOTIFIED and budget>0 and ABORT -> cancel; NOTIFIED and budget>0 -> re-poll in place;
   budget spent -> `sched.requeue` (never the LIFO slot). Ready -> `Ok(v)`; panic -> `Err(Some(p))`.
5. `complete(out)`: drop the future in place via `Pin::set(Stage::Taken)` inside `catch_unwind`;
   a destructor panic replaces a ready value (value dropped, contained) or a cancel, but a poll panic stays the
   one reported. Store `Done`, CAS to COMPLETE; if no JOIN -> drop output now (contained); else wake join waker (contained).

`JoinHandle`:
- `poll`: if not COMPLETE: set WAITER once, `join.register`, re-check; then `take`: `Ok(v)` ->
  Ready; `Err(Some(p))` -> `resume_unwind(p)`; `Err(None)` -> panic "task was cancelled before completion";
  polled again -> panic.
- `drop`: `fetch_and(!JOIN)`; if COMPLETE take & drop output; else if WAITER take the registered waker
  out now (don't retain a whole other task). Releases its ref first so panicking destructors can't leak it.
- `abort`: `fetch_or(ABORT)`; if not COMPLETE call vtable `wake` -> the task's own scheduler polls
  it, so the future is always dropped on a worker (or inline when the runtime is closed).
- `is_finished`: phase == COMPLETE.

Panic containment: `contain(f) = catch_unwind(f).map_err(discard).ok()`; `discard` drops the
payload inside another `catch_unwind` and `mem::forget`s a second payload. With
`panic=abort` (release) panics abort the process; containment only matters in unwind builds/tests.

### 2.5 Worker turns and the LIFO slot

- TLS `SLOT: Off | Empty | Full(ptr, owner)` and `POOL: Option<NonNull<dyn WorkerPool>>`.
- `run_turn(task, pool)`: inside `defer_disarm`; set slot Empty and POOL; run task, then up to
  `TURN_BUDGET = 256` slot handoffs; leftover is `requeue`d; `EndTurn` guard clears POOL and turns
  slot Off (requeuing a slotted task) also on unwind. The `&dyn WorkerPool` is lifetime-transmuted
  to `'static` for TLS and cleared before the borrow ends.
- `offer(task, owner)`: outside a turn -> caller queues it; slot holds another runtime's task ->
  caller queues; else put it in the slot and return the displaced older task (to queue). Only when
  the spawning/waking context's entered runtime is the task's runtime (`Handle::offer`).
- `Handle::schedule` (wake path): slot offer, else defer into an open wake batch, else
  `sched.schedule`. `requeue` always goes to the OS queue.
- `off_turn(f)` (used by `run`/`block_on`): requeue the slot task, slot Off while `f` runs, then
  restore Empty. POOL remains so parking calls `pool.block()`/`unblock()`.
- `ThreadWaker` (for `run`): `{ thread, woken: AtomicBool }`; wake = `swap(true)` then `unpark` if
  it was false; `wait` consumes a pending wake, else `block_turn()` (tell the pool so it can start
  a stand-in past the ceiling) and `park()` until `take()` is true.

### 2.6 Wake batches (`runtime::batch_wakes`, `os_callback`)

- TLS `BATCH: *mut WakeBatch { handle: Option<Handle>, tasks: [Option<Runnable>; 64], len }`.
- Inside an OS callback, `Handle::schedule` appends to the batch; flush (one `schedule_batch` =
  one lane lock) when full (64) or when a different runtime's task arrives; flush on scope exit
  and on unwind. Nested scopes join the outer one. Also wraps `defer_disarm`.
- `os_callback(f) = batch_wakes(|| contain(f))`; returns `None` on panic so FFI can return its
  failure value.
- Windows only, `run_first(waiters, f)`: like `batch_wakes` but the first task of the last open
  batch is run on this (IOCP drainer) thread as a worker turn if `waiters.admit()` and the
  runtime's qos is `Default`; otherwise queued. On unwind every task is queued and none runs.

### 2.7 Lanes and run queue (`queue.rs`, `queue/lane.rs`)

`RunQueue<T>`: two FIFOs `woken` and `fresh` (`VecDeque`). `pop`: woken first, except every
61st pop (`FRESH_INTERVAL`) prefers fresh. Batch max `BATCH = 32`. `KEEP = 1024`: an emptied
queue whose capacity exceeds this gives its storage back (freed outside the lock).

`fair_share(len, consumers) = min(len / max(consumers,1) + 1, 32)` (tokio inject-pull style, but
divided by consumers actually draining, not the pool ceiling).

`Pace` (per consumer): take 1 task per pop until a batch proves cheap (`elapsed < 2 us * n`),
then fair-share batches; verdict stored in the queue (`cheap`, `took`) so a fresh consumer
inherits it. Parked thread consumers reset Pace on wake (park time is not task cost).

`wants_consumer(coming, draining, kind)`:
- `Async`: `coming == 0 && !empty && !(cheap && woken.is_empty() && fresh.len() <= draining*32 && took within 64 us)`.
  One consumer on its way at a time; woken tasks always ask (holding timer bursts tripled lateness).
- `Blocking`: `coming < len` (one consumer per queued job, one job per pop).

`Queue` (under the lane `Mutex`): `tasks, starting, live, parked, unparking, blocked, closed`.

`claim(kind, parallel, yield_after)`:
```text
if !tasks.wants_consumer(starting, live - parked - blocked, kind): None
elif thread-lane && unparking < parked: unparking++, starting++ -> Unpark
elif live - blocked < parallel: starting++, live++ -> Submit
else None
```
Every decision is made under the lock; the submit/unpark runs after releasing it.

`LaneState` operations: `push(origin, tasks)` (closed -> drop/cancel outside lock; else push +
`ask`); `close()` (set closed, take tasks, drop outside lock); `block()` (blocked++ and ask: stand-in);
`unblock()`; `unstart()` (a thread that failed to start: undo; if `live == blocked` the backlog is
cancelled rather than stranded); `arrive()` -> `Live` guard (starting--; its Drop retires on unwind).
`consume`: loop pace.take -> if empty return lock; `ask` for the next consumer; run batch
(`Async`: `run_turn`, `Blocking`: `run`); relock; callback lanes with `YIELD_AFTER = 1 ms` slice
spent and backlog left -> `starting++`, return `None` -> caller resubmits itself (hands the OS
thread back so timers/I/O callbacks interleave).
`drain` (callback consumer): arrive, consume, retire or hand off + resubmit.
`run_thread` (thread consumer): arrive; loop consume; closed -> break; spare storage -> free and
retry; `parked++`; `wait_timeout(idle)`; `unparked()` (reconcile unparking/starting); timed out and
empty -> break; retire.

Measured (Windows, fanout before the cheap-backlog rule): consumer relock 62% contended, 3.6
consumers over 6.6-task batches, one consumer start per 43 tasks; the rule gave fanout 0.77-0.82x
cycles/op and ~0.5x context switches/op.

### 2.8 Per-OS scheduler details

Linux / Android (`pool.rs`):
- `IDLE = 10 s`; `WORKER_STACK = 1 MiB`; async ceiling `available_parallelism()` (fallback 4);
  blocking default 512.
- Worker start: `thread::Builder` named `rt-worker`/`rt-blocking`; if qos != Default call
  `qos::set_current(qos)` at thread start. Spawn failure -> `LaneState::unstart`.
- Class inheritance problem: threads inherit nice/policy/timer slack and unprivileged threads
  can't raise them back. So for non-Default lanes the epoll reactor is started first (neutral
  class), and if the submitting thread is in a different non-Default class (as recorded by
  `qos::current()`) the thread creation is delegated to the epoll thread via `launch()` (eventfd
  + job queue), so new workers start neutral.
- `unpark` = `Condvar::notify_one` (same lock as the queue check: no lost wakeups). Shutdown:
  close both lanes + `notify_all`.

Windows (`tpool.rs`):
- `TP_CALLBACK_ENVIRON_V3` filled by hand (Version 3, Pool, CallbackPriority: LOW for
  Background/Utility, NORMAL for Default, HIGH for UserInitiated/UserInteractive).
- Async lane always on a private pool: the default pool hosts OS work items (WinHTTP proxy
  resolution, RPC); a task blocked in `WinHttpSendRequest` sat on threads its own work item
  needed (64 concurrent first requests stalled 1-2 s). Private pool: 64-way concurrent 7.5x faster
  (WinHTTP 10.5k -> 78k req/s).
- Each submit leaks one `Arc<Lane>` strong count via `Arc::into_raw` as the work context; the
  callback `run_lane` reclaims it. `Lane::new` uses `Arc::new_cyclic` so the work context is the
  Arc address.
- In `run_lane`: blocking -> `CallbackMayRunLong(instance)`; Background -> `qos::scoped(Background)`
  per callback (returning in background mode fails fast, 0xC0000720); other non-Default qos on
  private pools -> `qos::set_current` (sticky, TLS-cached).
- Known cost: pool workers lack the wake priority boost; under load submit->callback p50 3 ms,
  38% of socket wakes >5 ms, vs Condvar-parked thread p50 7 us. Own-thread async lane was
  measured and rejected (fanout 2.9x cycles, 3.3x peak RSS, timers 1.9x, Winsock seq 1.2x).

Apple (`gcd.rs`):
- Async `Lane { queue_obj: global_queue(qos), state }`; submit = `exec_async_f(arc_into_ctx(Arc::clone(lane)), run_lane)`;
  `run_lane` reclaims the Arc, `contain(drain)`. Bounding concurrency to `worker_ceiling` avoids GCD's 64-thread burst fan-out.
- Blocking: `exec_async_f(task.into_raw(), run_blocking)` on the same QoS global queue; closed flag
  checked first. The main queue is never touched (UI hops there itself).

### 2.9 Timers (`time.rs`): sharded ordered maps, one OS alarm per QoS class

Not a wheel, not a heap: per class a `Driver` with `SHARDS = 16` `Mutex<Shard { timers: BTreeMap<(Instant, u64 id), (Waker, leeway)>, next_id }>`.
Threads pick a shard round-robin at first use (TLS). `DRIVERS: [Driver; 5]` statics (all-zero
init, `.bss`): `occupied: AtomicU16` (bit per non-empty shard), `armed: Bound(AtomicU64)` (stored
complemented so 0 = disarmed = `u64::MAX` logical; ns since a process epoch), `arming: Mutex<()>`
(serializes alarm calls), `alarm` (once-initialized `UnsafeCell<MaybeUninit<A>>` + `made` flag).

Resolution: `Instant` (ns) in core; OS alarm granularity per backend (timerfd ns; GCD ns with
leeway; Windows coarse 15.625 ms tick or precise ~1 ms). Durations capped at ~30 years
(`FAR_FUTURE`); overflow -> `now` fallback (`Duration::MAX` never elapses in practice).

Leeway (`Slack::of(qos).leeway(delay)`): zero below 1 ms, else `min(delay >> shift, cap)`:

| Qos | share | cap |
|---|---|---|
| Background | 1/4 | 100 ms |
| Utility | 1/8 | 50 ms |
| Default, UserInitiated | 1/16 | 15 ms |
| UserInteractive | 1/32 | 1 ms |

Sleep lifecycle:
- `sleep(d)`/`sleep_until(t)` create a `Sleep { deadline, entry: None }`; no OS object.
- First pending poll: `qos = current_qos()` (entered runtime's, else Default), insert into
  `DRIVERS[qos]` at this thread's shard; `insert` computes leeway from `deadline - now`, sets the
  occupied bit (SeqCst) then `arm_by(deadline, leeway)`.
- `arm_by`: `latest = nanos(deadline+leeway)`; if `latest >= armed` no syscall; else under
  `arming` re-check, store, create alarm lazily, read clock last, `arm(Arm{ delay: max(deadline,now)-now, leeway: by - start })`
  (a late arm gets only the remaining window).
- Poll when `now >= deadline` -> Ready, entry forgotten (left for the driver to fire; saves a lock).
- Re-poll with a different waker: `set_waker` swap; if the entry is gone (fired between clock read
  and swap) -> Ready unless pushed back by reset, then re-insert.
- `reset(t)`: earlier than entry key -> re-key now; later -> store only; the old entry fires, and
  that poll re-inserts at the new deadline (cheap idle-timeout pushes).
- Drop: `remove`; if that emptied the last shard: disarm now, or (inside a `defer_disarm` scope:
  worker turn, `run` poll, OS callback) record bit `1 << qos` in TLS `EMPTIED` and disarm at scope
  end only if still idle (a replacement sleep in the same turn reuses the alarm).
- `disarm` race handling: under `arming`, store MAX; if any occupied bit, restore the old bound
  (alarm stays pending for that insert); else OS disarm.
- `fire()` (OS callback): under `arming` set armed=MAX; `now`; for each occupied shard pop all
  `deadline <= now` wakers, clear bit if empty, fold remaining into `next_alarm` with `SCAN = 16`
  per shard; re-arm (before waking, so the next expiry can run concurrently); then wake all in a
  `batch_wakes` scope, each contained. Early OS fire = nothing due + re-arm.
- `next_alarm`: window `(start, by)` where `by` <= every entry's `deadline+leeway`, `start` is the
  deadline of the entry setting `by`; stops at the first deadline >= `by`; after the budget, takes
  the next deadline as `by` (dense clusters fire slightly early instead of a long scan).
- `timeout(limit, f)`: `Timeout { future, delay: Option<Sleep> }`; polls the future first; on
  Ready drops the sleep immediately; `None` limit = never times out (same type).

OS alarms:

| OS | arm | disarm | callback |
|---|---|---|---|
| Linux/Android | `timerfd_create(CLOCK_MONOTONIC, CLOEXEC\|NONBLOCK)`, added to epoll `IN\|ET` with token `u64::MAX - qos`; `timerfd_settime(delay + leeway, min 1 ns)` one-shot | `timerfd_settime(0)` | epoll thread reads 8-byte counter, `driver.fire()` |
| Apple | `DispatchSource` timer on the QoS global queue, context = static driver; `set_timer(start, FOREVER interval, leeway ns)` | `set_timer(FOREVER, FOREVER, 0)` (never cancelled) | `fired` -> `contain(fire)` |
| Windows coarse | `CreateThreadpoolTimer` (env: default pool, HIGH priority); `SetThreadpoolTimerEx(due = -ceil(delay/100ns), period 0, window_ms = leeway)` | `SetThreadpoolTimerEx(null)` | `on_timer` |
| Windows precise | if qos not Utility/Background: `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS)` + `CreateThreadpoolWait`; used when qos == UserInteractive or delay < 15.625 ms: `SetWaitableTimerEx(due, no tolerable delay)` + `SetThreadpoolWait` | `SetThreadpoolWait(null)` + `CancelWaitableTimer` | `on_wait` |

Windows switches cancel the other source on path change; precise set failure falls back to coarse.
CLOCK_MONOTONIC (not BOOTTIME) deliberately matches `Instant`: suspend time does not count.

### 2.10 I/O (`io.rs`): readiness model with sticky readiness

Readiness-based (not completion) on every OS; only sockets on Windows, any pollable fd on POSIX.

`RegReady { read: AtomicWaker, write: AtomicWaker, state: AtomicU64 }`, state layout:
bits 0-1 ready (R=1, W=2); bits 2-3 armed; bits 4..33 read tick (30 bits); bits 34..63 write tick.

| Function | Behaviour |
|---|---|
| `mark(ready, disarmed)` (backend) | clear `disarmed` armed bits; bump tick of each ready direction; set ready bits; wake each direction in `ready \| disarmed` (separately contained) |
| `snapshot(interest)` | ready bits masked by interest, else None; event carries cell address + state |
| `poll` | snapshot; else register wakers for interested directions; snapshot again |
| `arm(interest)` | CAS set armed bits; returns all armed if any was new, else None (no syscall) |
| `clear(ev)` | only if `ev.cell == self`; clears a direction's ready bit only if its tick is unchanged since the snapshot |

`Registration::poll_ready`: interest not subset of creation interest -> `InvalidInput`; ready ->
`Ready(ev)`; else if `arm()` yields a new mask call `source.arm(mask)`, on error disarm and return
the error; else Pending. `poll_io` loops: ready -> op; `WouldBlock` -> `clear_ready(ev)` and retry.
One waiter per direction (second replaces first). Errors/hangups mark both directions.

Backends:
- Linux epoll: `epoll_create1(CLOEXEC)`; registration = slab token
  `(generation << 32) | index` in `epoll_event.u64`; flags `ET | RDHUP | IN? | OUT?`; `arm` is a
  no-op (ET never disarms). Event map: `IN|RDHUP` -> R, `OUT` -> W, `ERR|HUP` -> both. Drop:
  `EPOLL_CTL_DEL`, remove slab entry (cell dropped outside the slab lock), then fd closes.
  Slab generations retire at `u32::MAX - 1`; reserved tokens above `MAX_TOKEN`
  (`LAUNCH_TOKEN = u64::MAX - 8`, timers `u64::MAX - 0..4`). Reactor loop: `epoll_wait` (64
  events, infinite timeout, retry on EINTR, panic on other errors), collect under slab lock, wake
  outside it in one `batch_wakes` (timers first). `rt-epoll` thread stack 64 KiB, started lazily
  (CAS `started`; failure resets for the next caller).
- Apple: per direction a `DispatchSource` (`_dispatch_source_type_read`/`_write`) on the QoS global
  queue. Level-triggered: the event handler `suspend()`s its source (ACTIVE->SUSPENDED) and calls
  `mark(bit, bit)` (ready + disarmed); `arm` resumes SUSPENDED sources. `Shared { ready, dirs, fd }`
  is owned via one Arc count per source context, reclaimed in the cancel handler; the fd closes with
  the last count (Apple requires the fd open until every cancel handler ran). Drop: mark DROPPED,
  resume if suspended (suspended sources never run cancel), `cancel()`.
- Windows: `ProcessSocketNotifications` loaded with `LoadLibraryExW(ws2_32.dll, SEARCH_SYSTEM32)` +
  `GetProcAddress` (absent -> `Unsupported`). IOCP via `CreateIoCompletionPort(INVALID_HANDLE_VALUE, 0, 0, cpus)`.
  Registration: `SOCK_NOTIFY_REGISTRATION { socket, completionKey = token, eventFilter = HANGUP | IN? | OUT?, operation = ENABLE, triggerFlags = LEVEL | ONESHOT }`.
  Every notification disables both directions (`mark(bits, READ_WRITE)`); `arm` re-ENABLEs with the
  currently armed mask read under a per-key mutex (so a narrower stale mask cannot land last).
  Events: IN->R, OUT->W, ERR|HANGUP|REMOVE->both. Drop: `OP_REMOVE`; the drainer that dequeues the
  `REMOVE` removes the slab slot and the socket closes with the key's last Arc; if REMOVE fails, free
  the slot immediately. Slab: chunked (64, 128, ... doubling, 15 chunks, ~2M slots), per-slot mutex,
  generation starting at 1 (token 0 never used), slots retired on generation overflow.
- Windows drainers (`rt-iocp`, 1 MiB stack): state word packs `(threads, waiting, running)` in
  21-bit fields. Rules: `start` (t < cpus), `first` (t == 0), `wait`, `dequeue`,
  `admit` (needs w > 0: a task runs only with another waiter on the port), `release`,
  `retire` (t > 1 && (w > 1 || r == 0)). The last drainer waits `INFINITE`; spares wait 10 s and exit
  on timeout unless `needed` was set by an admitted run. `GetQueuedCompletionStatusEx` 64 entries;
  non-timeout error -> panic. If no one is left waiting after a dequeue, start a spare.
  Measured: under load readiness->poll >5 ms dropped from 23-35% to 0.1-0.4%; Winsock seq -10%
  cycles, +17% req/s.
- Windows `HandleWait` (non-socket kernel objects, e.g. console input): `CreateThreadpoolWait`
  with `Arc<Shared{fired, armed, waker}>` context; `poll_signaled` consumes `fired`, registers waker,
  `SetThreadpoolWait` if not armed, re-checks. Callback takes its own Arc count then
  `DisassociateCurrentThreadFromCallback` before waking (so Drop never waits on user code); order:
  `armed=false` then `fired=true` then wake. Drop: `SetThreadpoolWait(null)`,
  `WaitForThreadpoolWaitCallbacks(cancel=1)`, `CloseThreadpoolWait`, release context Arc. Handle
  must live for the process (`BorrowedHandle<'static>`).

### 2.11 Sync primitive: `rt::sync::oneshot`

One `Arc<Inner { state: AtomicU8, value: UnsafeCell<MaybeUninit<T>>, waker: AtomicWaker }>`.
States `EMPTY -> WRITING -> FULL -> TAKEN`, `EMPTY -> CANCELLED`.
- `Sender::complete(&self, v)`: CAS EMPTY->WRITING (Acquire) else `Err(v)`; write; store FULL
  (Release); wake. `&self` so it can sit in an FFI callback context, first finisher wins.
- `Sender::drop`: CAS EMPTY->CANCELLED, wake. `is_completed` = state != EMPTY. `is_closed` =
  `Arc::strong_count == 1` (receiver gone; neither half is Clone).
- `Receiver::poll`: try_take (FULL -> TAKEN + read; CANCELLED -> `Err(Cancelled)`; TAKEN -> panic),
  register, try again. `Receiver::drop` takes the waker out. `Inner::drop` drops a FULL value.
No other sync primitives (no mutex/channel/notify): `net` uses `atomic-waker` etc. directly.

### 2.12 Shutdown and cancellation semantics

- `Runtime::drop`: `closed.store(true)`, `sched.shutdown()`: lanes closed, queued Runnables dropped
  (cancelled, outside locks), later pushes cancel immediately. Never blocks, never joins threads.
- A task woken after close: `run` sees `is_closed` and cancels (future dropped on that thread,
  possibly the reactor thread: hence registration drop must not block).
- A task pending with no wake to come keeps its future until its wakers drop, and its JoinHandle
  stays pending. Use `JoinHandle::abort` (deliberate: tracking all tasks would cost a shared lock).
- Spawn on a closed runtime returns an already-finished (cancelled) handle.
- Awaiting a cancelled task panics; dropping the handle detaches.
- Worker ceiling excludes workers blocked in `run`/`block_on` inside a task (they call
  `WorkerPool::block` while parked), so a task blocking on its own child cannot deadlock even at
  ceiling 1 (tested).

### 2.13 Thread counts (idle and busy)

| OS | Idle | Busy |
|---|---|---|
| Linux | 0 workers (exit after 10 s), 1 `rt-epoll` once any I/O/timer was used | <= ceiling async + <= 512 blocking (+ stand-ins for blocked workers) |
| Windows | private pool threads managed by OS; 1 `rt-iocp` waiter once a socket registered (spare exits after 10 s) | drainers <= cpus; idle REPL 4 threads total, 0 ms CPU over 5 s |
| Apple | GCD-managed | async lane bounded by ceiling; blocking by GCD |

### 2.14 Unsafe usage and the invariants it relies on

| Location | Unsafe | Invariant |
|---|---|---|
| `task.rs` Cell/Header | `Arc::into_raw/from_raw` through `NonNull<Header>`; header first field of `repr(C)` | each `Runnable`/`JoinHandle`/borrowed waker owns or borrows exactly one strong count; vtable matches `F,S` |
| `task.rs` stage | `UnsafeCell<Stage>` `&mut` from `&self`; manual `Send`/`Sync` | only the RUNNING owner touches it; after COMPLETE only the single JoinHandle (JOIN bit protocol) |
| `task.rs` poll | `Pin::new_unchecked` on future in Arc | future never moves; dropped in place via `Pin::set` |
| `task.rs` run_turn | `transmute<&dyn WorkerPool, &'static>` stored in TLS | cleared by `EndTurn` (also on unwind) before borrow ends |
| `task.rs` take | `*mut ()` cast to `Option<Outcome<T>>` | caller's T matches task output |
| `runtime.rs` CURRENT | TLS raw `*const Handle` | non-null only while an `EnterGuard` lives on this thread |
| `runtime.rs` BATCH | TLS `*mut WakeBatch` to a stack value | batch outlives the `Close` guard; all access via that pointer; BATCH nulled during flush |
| `time.rs` Alarm | `UnsafeCell<MaybeUninit<A>>`, manual `Sync` | written once under `arming` before `made` (Release) |
| `time.rs` Timeout::project | pin projection | `future` structurally pinned; `Sleep` is Unpin |
| `sync.rs` oneshot | `UnsafeCell<MaybeUninit<T>>` | written only by EMPTY->WRITING winner; read once after FULL (Acquire), TAKEN prevents double read |
| `io.rs` | `BorrowedFd/BorrowedSocket::borrow_raw` | source owns handle while `Registration` lives |
| Apple ctx | `arc_into_ctx`/`arc_from_ctx`/`ctx_ref` | each context reclaimed exactly once (cancel handler / trampoline) |
| Windows FFI | TP/IOCP/PSN calls, `transmute` of `GetProcAddress` | signature from winsock2.h; work context = leaked Arc count per submit; TP objects closed after last callback |
| `find` NEON | `vld1q_u32` etc. | `cfg(target_feature="neon")`; chunk has 4 readable elements |
| `qos` | `syscall(SYS_sched_setattr)`, `pthread_set_qos_class_self_np`, `SetThreadInformation` | calling thread only; struct sizes correct |

---

## 3. `qos`: per-thread scheduling intent

### 3.1 API

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Qos { Background, Utility, #[default] Default, UserInitiated, UserInteractive } // lowest..highest
pub fn set_current(qos: Qos) -> io::Result<()>;
pub fn current() -> Option<Qos>;          // last class this crate applied successfully
pub fn scoped(qos: Qos) -> QosGuard;      // best-effort apply; restore on drop
pub struct QosGuard; impl QosGuard { pub fn restore(self) -> io::Result<()>; }  // !Send
#[cfg(apple)] impl From<Qos> for dispatch2::DispatchQoS;
#[cfg(apple)] impl Qos { pub fn to_ns_quality_of_service(self) -> isize } // 0x09,0x11,-1,0x19,0x21
```

Per-thread state machine (TLS): `Inherited` (never set here) | `Applied(q)` | `Dirty` (last change
failed, maybe half-applied).

| State, request | Action |
|---|---|
| `Applied(q)`, same q | no syscall, Ok |
| `Inherited`, `Default` | no syscall, stays Inherited |
| anything else | `apply(state.known(), q)`: Ok -> `Applied(q)`; Err -> `Dirty` (+ error) |

`current()` = `Some(q)` only for `Applied`. Restore: if state unchanged since guard creation, nothing;
else `set_current(previous.known().unwrap_or(Default))`. Drop ignores errors (state left Dirty).
Unsupported targets: `apply` is a no-op Ok.

### 3.2 Mapping per OS

Apple: `pthread_set_qos_class_self_np(DispatchQoS::from(q).0, 0)` (QOS_CLASS_BACKGROUND / UTILITY /
DEFAULT / USER_INITIATED / USER_INTERACTIVE); drives CPU priority, timer coalescing, I/O throttling
and P/E-core placement. On a GCD worker the change lasts until the block returns. rt picks GCD
global queues by the same class.

Linux (one raw `syscall(SYS_sched_setattr, 0, &attr, 0)` with a VER1-sized struct incl. uclamp, then
`prctl(PR_SET_TIMERSLACK)` via `rustix::thread::set_current_timer_slack`):

| Qos | policy | nice | uclamp max | timer slack |
|---|---|---:|---:|---|
| Background | `SCHED_IDLE` | 19 (ignored under IDLE) | 256 | 10 ms |
| Utility | `SCHED_BATCH` | 10 | 1024 | 1 ms |
| Default | `SCHED_OTHER` | 0 | 1024 | 0 (= restore inherited default) |
| UserInitiated | `SCHED_OTHER` | -4 | 1024 | 0 |
| UserInteractive | `SCHED_OTHER` | -8 | 1024 | 0 |

uclamp fallback: flag `SCHED_FLAG_UTIL_CLAMP_MAX`; on `E2BIG | EINVAL | EOPNOTSUPP` set a global
`NO_UCLAMP` and retry with `size = offsetof(util_min)` (VER0) and flags 0. Raising priority / leaving
`SCHED_IDLE` may fail `EPERM` without `CAP_SYS_NICE`/`RLIMIT_NICE`.

Android: `setpriority(PRIO_PROCESS, gettid(), nice)` with the same nice values (THREAD_PRIORITY bands)
+ timer slack; no policy, no uclamp (framework owns cgroups).

Windows (`SetThreadInformation(ThreadPowerThrottling)` + `SetThreadPriority` on `GetCurrentThread()`):

| Qos | priority | power throttling (execution speed) |
|---|---|---|
| Background | `THREAD_MODE_BACKGROUND_BEGIN` (CPU+I/O+memory priority low; `ERROR_THREAD_MODE_ALREADY_BACKGROUND` benign) | EcoQoS (control=state=EXECUTION_SPEED) |
| Utility | `THREAD_PRIORITY_BELOW_NORMAL` | EcoQoS |
| Default | `THREAD_PRIORITY_NORMAL` | OS decides (masks 0,0) |
| UserInitiated | `THREAD_PRIORITY_ABOVE_NORMAL` | HighQoS (control=EXECUTION_SPEED, state=0) |
| UserInteractive | `THREAD_PRIORITY_HIGHEST` | HighQoS |

Details: leave background mode (`THREAD_MODE_BACKGROUND_END`, `ERROR_THREAD_MODE_NOT_BACKGROUND` benign)
only if prev is unknown or Background. Throttling `ERROR_INVALID_PARAMETER` -> global
`NO_THROTTLING` (pre-1709). HighQoS hint not re-sent when switching between the two high classes
if TLS `HIGH_QOS_SET` says it succeeded. rt's TP callback priority mapping: LOW/NORMAL/HIGH as in 2.8.

---

## 4. OS APIs used (exact names)

| Platform | Crate | APIs |
|---|---|---|
| Linux | rt | `epoll_create1(EPOLL_CLOEXEC)`, `epoll_ctl(ADD/DEL)` with `EPOLLIN/OUT/ET/RDHUP`, `epoll_wait`, `eventfd(0, CLOEXEC\|NONBLOCK)`, `read/write` (8-byte counters), `timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC\|TFD_NONBLOCK)`, `timerfd_settime`; std `thread::Builder` (`clone`), `Condvar` / `thread::park` (futex) |
| Linux | qos | `sched_setattr` (raw syscall), `prctl(PR_SET_TIMERSLACK)`; Android `setpriority(PRIO_PROCESS, tid)`, `gettid` |
| Linux | find | `open`, `fstat`, `read`, `stat` (via std) |
| Apple | rt | `dispatch_get_global_queue(qos)`, `dispatch_async_f`, `dispatch_source_create` (timer/read/write), `dispatch_set_context`, `dispatch_source_set_event_handler_f`, `dispatch_source_set_cancel_handler_f`, `dispatch_source_set_timer`, `dispatch_resume/suspend`, `dispatch_source_cancel`; std park = `__ulock_wait/wake` |
| Apple | qos | `pthread_set_qos_class_self_np` |
| Windows | rt | `CreateThreadpool`, `SetThreadpoolThreadMaximum`, `CloseThreadpool`, `CreateThreadpoolWork`, `SubmitThreadpoolWork`, `CloseThreadpoolWork`, `CallbackMayRunLong`, `CreateThreadpoolTimer`, `SetThreadpoolTimerEx`, `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)`, `SetWaitableTimerEx`, `CancelWaitableTimer`, `CreateThreadpoolWait`, `SetThreadpoolWait`, `WaitForThreadpoolWaitCallbacks`, `CloseThreadpoolWait`, `DisassociateCurrentThreadFromCallback`, `CreateIoCompletionPort`, `GetQueuedCompletionStatusEx`, `GetLastError`, `LoadLibraryExW`, `GetProcAddress`, `ProcessSocketNotifications`; std park = `WaitOnAddress` |
| Windows | qos | `GetCurrentThread`, `SetThreadPriority`, `SetThreadInformation(ThreadPowerThrottling)` |

---

## 5. Invariants worth proving, fuzzing or simulating

Already covered (keep and extend):
- Task state machine: any 8-op sequence (Kani) / exhaustive 6-op (test) of wake/claim/claim_cancel/
  pending/pending-spent/complete/abort: wake writes iff not COMPLETE; IDLE->SCHEDULED is the only
  queue-requiring wake; claim never succeeds on an owned task; JOIN preserved; ABORT sticky;
  COMPLETE terminal (except late ABORT bit).
- RunQueue: a fresh task pops within 61 pops under any wake stream (Kani, any `pops` start);
  `fair_share` in `1..=32`, `<= len + 1`, `<= len/2 + 1` for >1 consumers (Kani).
- Readiness word: sticky until clear; a clear never drops a same-direction mark after the snapshot;
  other-direction marks don't block a clear; bit model (Kani + exhaustive test).
- Timers: leeway <= cap, <= delay/4, 0 below 1 ms, monotone non-increasing in class (Kani);
  `next_alarm` over two shards never later than any entry's latest, exact within budget (Kani);
  `deadline_after >= now` (Kani); explicit-state model of insert/remove/disarm/fire interleavings:
  every remaining sleep has an alarm pending by its latest instant; `armed` never promises a
  non-pending alarm.
- Lane accounting model (all interleavings, cap 2, park/timeout/spurious wake/block-inside-task):
  counts match consumers each step, no task waits for an idle timeout, end state all-zero, all ran.
- IOCP drainer model (3 drainers): a running task always has a waiter; last thread never exits;
  `running < threads`.
- oneshot: any 4-op sequence of complete/poll then sender drop (Kani).
- find: `varint` total and bounded (Kani, 6 bytes); `read_index` never panics for 1 entry of any
  bytes (Kani, 92 bytes); libFuzzer target over the parser + searches; 20k-round xorshift mutation test.

Add in the rewrite:
- find parser: accepted output is sorted strictly ascending, all UTF-8, `\0`-terminated, each
  path <= 4096, total <= 16x input; idempotence vs a reference parser (differential fuzz against
  `git ls-files` / gitoxide on generated indexes); v4 round-trip of an encoder.
- find search: narrowing equivalence (typed prefixes == fresh search; already a unit test, make it a
  property over random trees/queries); recent cache equivalence; `marked` positions strictly
  increasing, each a char start, chars equal under smart case; DP score >= window score (property);
  result set subset of mask-prefilter set; `under` results all within the folder; ties ordered by
  (score desc, len asc, id asc); `for_each_mask_match` SIMD == scalar.
- Task: no double poll (single RUNNING owner), N wakes -> <= 1 queued job, output dropped exactly
  once (by joiner or completer), JoinHandle waker released on detach; under DST with a seeded
  scheduler, `abort` always drops the future on a worker and resolves the handle.
- LIFO slot: at most one task per slot; slot tasks never cross runtimes; budget 256 respected;
  slot Off outside a turn and after unwind.
- Wake batch: every deferred wake queued exactly once, including overflow, runtime switch, unwind.
- Timers (DST with virtual clock): never early (`now >= deadline` at Ready); fire by
  `deadline + leeway + OS latency`; a reset-later fires at the new deadline; no stray OS alarm once
  idle (after scope end); `Duration::MAX` never fires.
- Lane: `live - blocked <= parallel` except stand-ins; no stranded backlog (a queued task always
  has a consumer starting/live, or is cancelled); closed lane accepts nothing.
- Slab tokens: stale token never resolves to a reused slot; retired generations never reissued;
  tokens never collide with reserved epoll tokens.
- qos transition: Default on Inherited is free; failure -> Dirty -> next request runs in full.

## 6. Existing tests, proofs, benchmarks

Test counts: find lib 8, score 6, git 11; rt lib 8, runtime 7, task 17, queue 8, lane 8, time 18,
io 8, sync 6, linux epoll 4, linux pool 4, windows tests 9, reactor 3, slab 4, wait 2,
`tests/runtime.rs` 11; qos thread 4. Kani proofs: 13 (git 2, queue 2, task 1, time 3, io 4, sync 1).
Miri: `mise run miri` over qos/find/rt lib (OS FFI tests `#[cfg_attr(miri, ignore)]`); NEON path is
compiled out under miri/kani. Fuzz: `fuzz/fuzz_targets/git_index.rs`. CI aggregate task: clippy +
tests + miri + kani.

Notable runtime tests (`tests/runtime.rs`): spawn_join_many, spawn_blocking_bounded,
worker_ceiling_applies, nested_spawn_keeps_runtime_qos, shutdown_cancels_queued,
abort_cancels_idle_task_after_shutdown, abort_cancels_task_being_polled,
nested_block_on_at_ceiling_one, sleep_never_early_on_runtime, socket_readiness (partial read keeps
readiness), registration_dropped_on_reactor_thread. Linux: workers_do_not_inherit_a_lowered_creator
(reads `/proc/thread-self/stat` fields nice/policy).

Examples: `rt/examples/sleep_spawn.rs` (smoke), `rt/examples/wake_latency.rs` (Windows histogram
probe: modes task/block/tp/condvar/wait/load), `find/examples/bench.rs`.

Benchmarks (`bench/RESULTS.md`, Windows x86_64 16 logical, 2026-11-18, medians of 5; scenarios
spawn = spawn->await sequential, fanout = one task spawns n then awaits, pingpong = two tasks
alternating, timers = n sleeps measuring lateness, blocking = n tiny spawn_blocking, cpu, idle):

| Scenario | rt | tokio-mt | tokio-ct | note |
|---|---|---|---|---|
| spawn cycles/op, p50/p99 join | 3101, 800/1100 ns | 8731 | 3374 | rt 1.09x best |
| fanout cycles/op, ops/s, threads | 4030, 1.08M, 12 | 6009 | 3205 | compio 1725 best |
| pingpong cycles/op, p50 rtt | 2753, 700 ns | 5969 | 2583 | |
| timers ops/s, p50/p99 late | 727k, 4.1/10.9 ms | 488k, 8.3/16.6 ms | | rt 1.49x ops |
| blocking cycles/op, threads | 4476, 8 | 76506, 455 | 84723, 366 | |

Bench noise (A/A): spawn +-1.2%, pingpong +-3.4%, blocking +-10%, timers +-14%, fanout +-23%;
timers bimodal per process (p50 ~0.58 or ~1.4 ms) due to Thread Pool callback dispatch delay.

## 7. Known limitations and open items (from code and docs)

- find: split index rejected (no listing); untracked files never listed; checksum not verified;
  git config parsing minimal (no includes, no subsections); non-UTF-8 paths skipped; paths > 4096
  or > 65535 bytes skipped; `.git` file with no `gitdir:` stops discovery.
- rt: tasks pending with no wake survive shutdown until `abort`; JoinHandle on a cancelled task
  panics on await; Windows I/O is sockets only and needs Win11/Server 2022 (else `Unsupported`);
  Windows TP workers lack wake boost (late wakes under load; `timers` lateness bimodality "not
  resolved in this round"); epoll_wait error panics the reactor; timerfd/TP timer creation failure
  panics; no work stealing; no generic mutex/channel; one waiter per I/O direction; `os_callback`
  required at every FFI boundary that may wake tasks.
- Linux class inheritance: threads the application itself lowered still pass their class to
  threads they create; raising priority may `EPERM`.
- Open decision: rt/qos/net at opt-level `"s"` (DECISIONS.md section 1).
- Rejected experiments (do not repeat without new data): async lane on own parked threads on
  Windows; separate readiness lane; at most two IOCP drainers; deferring displaced spawns into wake
  batches (spawn +13%, pingpong +11%); `SetThreadpoolThreadMinimum(1)`; running WinHTTP-woken tasks
  inline in its callback; SSE2 mask scan; lazy match positions.
