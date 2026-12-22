# find: notes for callers

* Discovery: `find::Discover` (sans-IO) — answer `Step::Stat` with
  `os::Fs::metadata` (`Kind::Dir` / `Kind::File` / `None`) and `Step::Read`
  with `os::Fs::read`; start from an absolute path. `find::discover` drives it
  over a sync `Probe` (sim, tests).
* Loading: read `Repo::index` (check `Meta::len <= MAX_INDEX_BYTES` first),
  `Files::parse(&bytes, repo.hash, &repo.prefix)`. Keep the `os::Meta` you
  read with; when a mention starts, stat once and reload + `Files::update` if
  `(len, modified_ns)` changed. An `Err` keeps the old listing.
* Search: `files.search(query, limit) -> Vec<Match>` (path, folder flag,
  score, byte positions for bold). Tab-descend: either set the query to the
  folder (`"src/"`, reference behaviour: browse within it) or call
  `files.search_in("src/", rest, limit)` (query matched relative to the folder;
  empty query = direct children).
* `files.boost(path)` after a mention is accepted.
* Sim: `find::testing::{index, index_of, Writer}` (feature `testing`) writes
  v2/v3/v4 indexes for in-memory repos.

Deliberate changes from the reference: the recent-results cache has no 5 s
expiry (pure crate, no clock; results are a function of listing + boosts,
and boost/update clear it; FIFO 32 bounds it); no NEON mask scan (needs
`unsafe`); no stamp/`is_stale` inside the crate (the app owns I/O); results are
owned `Match` values with positions computed eagerly (~16 µs for 50).
