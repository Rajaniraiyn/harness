# store — implementation notes

Files: `<state dir>/sessions/<end of the cwd>-<FNV-1a of all of it>/<ms>-<random>.jsonl`.
The first line is about the session, every further one is an entry:

```
{"type":"session","version":1,"id":"019b4aa6bd10-00000008","cwd":"/home/u/a/b","at":1766484000016,"from":{"session":"019b4aa6bd10-00000007","entry":3}}
{"type":"title","id":1,"parent":0,"at":…,"title":"fix the build"}
{"type":"model","id":2,"parent":1,"at":…,"model":"anthropic/claude-opus-5-6","effort":"high"}
{"type":"message","id":3,"parent":2,"at":…,"message":{"role":"user","content":[{"type":"text","text":"hi"}]}}
{"type":"summary","id":4,"parent":3,"at":…,"message":{…}}
{"type":"head","id":5,"parent":3,"at":…}
```

* **The last line is where it stands.** The conversation is the way from there
  up the parents. `head` says nothing and only has another parent: that is a
  rewind. Parent 0 is the first line, and so what the session came `from`; no
  parent at all is a fresh start.
* **Read from the end.** Numbers only grow, so one pass up the file finds the
  whole way without an index, and a reader that stops at a `summary` never
  touches what is before it. A damaged line is passed over, and what followed
  it follows the line above.
* **Not mapped.** Finding all line ends (best of many, file cached, NVMe,
  btrfs):

  | file | `mmap` | `read`, 64 KB pieces |
  |---|---|---|
  | 50 KB | 11 µs | 7 µs, +128 KB |
  | 5 MB | 0.25 ms, +5 MB | 0.30 ms, +128 KB |
  | 100 MB | 8.9 ms, +102 MB | 11.6 ms, +256 KB |
  | 100 MB, not cached | 38 ms, +102 MB | 36 ms |

  (+: peak RSS.) Parsing takes six times as long as that, so mapping gains 3%
  at best, and a file cut short under a mapping kills the hub with every
  session in it (SIGBUS). The whole thing, 100 MB: `open` 15 µs, the last 1 MB
  back to a summary 2.2 ms, all of it decoded 230 ms, each with 0.4 MB.
  `recent(20)` of 1000 sessions: 0.6 ms.
* **A title is said again** once 16 KB follow it, in the same write as the
  entry: so a list finds it in the last 16 KB of any file.
* **One write an entry** (4 µs). It is in the kernel then and survives us. What
  fails half way is cut off again, now or before the next; what a crash left,
  by the next `open`.
* **`sync` at a turn's end**, on a thread that can wait:

  | OS | call | |
  |---|---|---|
  | Linux | `fdatasync` | here: 0.9 ms, 1.5 ms at p95 |
  | macOS | `F_BARRIERFSYNC` | the order is kept, the last moments may go. std's `sync_data` is `F_FULLFSYNC`, for "a strong expectation of data persistence" (Apple) |
  | Windows | `FlushFileBuffers` | |

  The first one of a new file also syncs its folder and the one above (Unix;
  0.4 ms each here): `fsync(2)` promises nothing about a file's name.
* **One writer.** Unix: `flock` on the file itself, which goes with the process.
  Windows: the file is opened to share it with readers only; `LockFileEx`,
  which std's `try_lock` is there, would keep the readers out too. On Unix the
  lock binds only those who ask: `echo >>` still works.
* **For the user alone.** 0700 and 0600; `sessions` must be ours and not
  writable by others, or it is refused. Then nobody else can put a link
  anywhere below, and paths do; the file itself is opened with `O_NOFOLLOW`.
  On Windows the folder's access list is inherited.
* **What may be in it.** The first line has the directory and nothing else of
  the environment. Messages have whatever was said, and what commands printed.
* **Provider JSON is a string** in a message, not JSON inside JSON: line breaks,
  mistakes and depth survive. `jq '.message.content[]?.input | fromjson'`.
* **Pictures are inline**, in Base64. A request carries them the same way, no
  second file can go missing, and one is read only if the way leads past it.
  Should they become too many: `{"type":"image","media_type":…,"file":…}`,
  beside the session's file.
* **Versions.** New kinds and members are no new version: they are passed over.
  A message with a part, block or role this version lacks fails to decode; the
  reader decides. A higher `version` is refused, and untouched.

Open: Windows and macOS code is type-checked only from Linux. A session open on
Windows may show an old time in lists (NTFS updates the folder's when the file
is closed).
