# find: notes for callers

* Discovery is the app's, as it is about paths: `hub::discover` over any
  `os::Fs`, from an absolute path (the simulator's tests use it too).
* Loading: read `Repo::index` (check `Meta::len <= MAX_INDEX_BYTES` first),
  `Files::parse(&bytes, repo.hash, &repo.prefix)`. Keep the `os::Meta` you
  read with; when a mention starts, stat once and reload + `Files::update` if
  `(len, modified_ns)` changed. An `Err` keeps the old listing.
* Search: `files.search(query, limit) -> Vec<Match>` (path, a folder's
  ending in `/`; score, byte positions for bold). Tab-descend: set the query to
  the folder (`"src/"`: browse within it).
* `files.boost(path)` after a mention is accepted.
* Sim: `find::testing::{index, index_of, Writer}` (feature `testing`) writes
  v2/v3/v4 indexes for in-memory repos.

Deliberate changes from the reference: no cache of recent results (a
longer query only looks at what the last one matched); no NEON mask scan (needs
`unsafe`); no stamp/`is_stale` inside the crate (the app owns I/O); results are
owned `Match` values with positions computed eagerly (~16 µs for 50).
