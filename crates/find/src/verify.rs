//! Properties of the index reader and the ranking. Each `prop_*` is the
//! single source of truth; the harnesses below only choose inputs.

use crate::index::{self, MAX_EXPANSION, MAX_PATH};
use crate::score::{self, Query};
use crate::{Files, Hash};

/// Smart-case equality of one query character and one path character.
fn char_eq(q: char, p: char, exact_case: bool) -> bool {
    if exact_case {
        q == p
    } else {
        q.eq_ignore_ascii_case(&p)
    }
}

/// The reference matcher: `query`'s characters occur in order in `path`.
pub(crate) fn naive_subsequence(query: &str, path: &str) -> bool {
    let exact = query.bytes().any(|b| b.is_ascii_uppercase());
    let mut it = path.chars();
    query.chars().all(|q| it.any(|p| char_eq(q, p, exact)))
}

/// The reference matcher on ASCII bytes (where bytes are characters).
fn naive_subsequence_ascii(query: &[u8], path: &[u8]) -> bool {
    let exact = query.iter().any(u8::is_ascii_uppercase);
    let mut it = path.iter();
    query.iter().all(|&q| {
        it.any(|&p| {
            if exact {
                p == q
            } else {
                p.eq_ignore_ascii_case(&q)
            }
        })
    })
}

/// Mask prefilter soundness byte-wise (exact for ASCII, where bytes are
/// characters; for other bytes a byte subsequence is implied by a char one).
pub(crate) fn prop_mask_sound_ascii(query: &[u8], path: &[u8]) {
    if score::mask(query) & !score::mask(path) != 0 {
        assert!(
            !naive_subsequence_ascii(query, path),
            "mask rejected an ASCII match"
        );
    }
}

/// Mask prefilter soundness: when the masks say no, there is no match.
pub(crate) fn prop_mask_sound(query: &[u8], path: &[u8]) {
    if score::mask(query) & !score::mask(path) == 0 {
        return;
    }
    prop_mask_sound_ascii(query, path);
    if let (Ok(q), Ok(p)) = (core::str::from_utf8(query), core::str::from_utf8(path)) {
        assert!(
            !naive_subsequence(q, p),
            "mask rejected a match: {q:?} in {p:?}"
        );
    }
}

/// Any bytes: the reader returns a listing or an error, never panics, and an
/// accepted listing is sorted strictly ascending, `\0`-terminated paths of at
/// most `MAX_PATH` bytes, at most `MAX_EXPANSION` times the input.
pub(crate) fn prop_parse_total(data: &[u8], prefix: &str) {
    for hash in [Hash::Sha1, Hash::Sha256] {
        let mut out = String::new();
        if index::read_index(data, hash, prefix, &mut out).is_err() {
            continue;
        }
        assert!(out.is_empty() || out.ends_with('\0'), "terminated: {out:?}");
        assert!(out.len() <= data.len() * MAX_EXPANSION, "expansion bounded");
        let mut prev: Option<&str> = None;
        for p in out.split_terminator('\0') {
            assert!(p.len() <= MAX_PATH, "path length");
            if let Some(q) = prev {
                assert!(q < p, "ascending: {q:?} then {p:?}");
            }
            prev = Some(p);
        }
        let files = Files::parse(data, hash, prefix).expect("same reader");
        files.check();
    }
}

/// Paths written by [`testing::Writer`](crate::testing::Writer) (any version,
/// hash, mix of flags) read back as git would list them.
#[cfg(test)]
pub(crate) fn prop_round_trip(w: &crate::testing::Writer, prefix: &str) {
    let data = w.write();
    let mut out = String::new();
    index::read_index(&data, w.hash, prefix, &mut out).expect("a written index reads back");
    let mut want: Vec<&str> = Vec::new();
    for e in &w.entries {
        let skip = (w.version >= 3 && e.skip_worktree)
            || e.mode & 0o170_000 == index::MODE_DIR
            || e.path.len() > MAX_PATH;
        let Some(rel) = e.path.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        let Ok(rel) = core::str::from_utf8(rel) else {
            continue;
        };
        if !skip && want.last() != Some(&rel) {
            want.push(rel);
        }
    }
    let got: Vec<&str> = out.split_terminator('\0').collect();
    assert_eq!(got, want, "round trip of v{} {:?}", w.version, w.hash);
    prop_parse_total(&data, prefix);
}

/// Match positions are strictly increasing character starts inside the
/// path, each the query's character under smart case; a score exists iff the
/// query is a subsequence; the DP placement scores at least the window's.
pub(crate) fn prop_positions(query: &str, path: &str) {
    if query.is_empty() {
        return;
    }
    let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
    let mask = score::mask(path.as_bytes());
    let q = Query::new(query);
    let mut pos = Vec::new();
    let mut scratch = score::Scratch::default();
    let s = q.score(path, base, mask, &mut scratch, Some(&mut pos));
    let screened = Query::screen(query).score(path, base, mask, &mut scratch, None);
    assert_eq!(
        s.is_some(),
        naive_subsequence(query, path),
        "{query:?} in {path:?}"
    );
    assert_eq!(
        s.is_some(),
        screened.is_some(),
        "screen agrees: {query:?} in {path:?}"
    );
    if s.is_some() {
        assert_eq!(
            pos.len(),
            query.chars().count(),
            "{query:?} in {path:?}: {pos:?}"
        );
        assert!(
            pos.windows(2).all(|w| w[0] < w[1]),
            "{query:?} in {path:?}: {pos:?}"
        );
        for (&p, c) in pos.iter().zip(query.chars()) {
            assert!(
                path.is_char_boundary(p) && p < path.len(),
                "{p} inside {path:?}"
            );
            let at = path[p..].chars().next().expect("inside");
            assert!(
                char_eq(c, at, q.exact_case()),
                "{query:?} in {path:?}: {pos:?}"
            );
        }
    }
    if let Some((dp, dpos, window)) = q.dp_and_window(path.as_bytes()) {
        assert!(
            dp >= window,
            "{query:?} in {path:?}: dp {dp} < window {window}"
        );
        assert_eq!(dpos.len(), query.chars().count());
        assert!(
            dpos.windows(2).all(|w| w[0] < w[1]),
            "dp positions {dpos:?}"
        );
    }
}

/// Searching a typed sequence of queries (narrowing, the recent cache,
/// folder browse) gives the same results as a fresh listing, and each result
/// list is ordered, inside its scope, and passes the prefilter.
pub(crate) fn prop_search(paths: &[String], queries: &[String], limit: usize) {
    let refs = || paths.iter().map(String::as_str);
    let mut typed = Files::from_paths(refs());
    typed.check();
    for scope in ["", "a/"] {
        for q in queries {
            let got = typed.search_in(scope, q, limit);
            let fresh = Files::from_paths(refs()).search_in(scope, q, limit);
            assert_eq!(got, fresh, "typing {q:?} in {scope:?}");
            assert_eq!(typed.search_in(scope, q, limit), got, "cached {q:?}");
            check_results(&typed, scope, q, limit, &got);
        }
    }
}

fn check_results(files: &Files, scope: &str, q: &str, limit: usize, got: &[crate::Match]) {
    assert!(got.len() <= limit, "at most limit");
    for m in got {
        assert_eq!(files.path(m.id), Some(m.path.as_str()), "id and path agree");
        assert_eq!(m.folder, m.path.ends_with('/'));
        assert!(
            m.path.starts_with(scope) && m.path.len() > scope.len(),
            "inside {scope:?}"
        );
        let rel = &m.path[scope.len()..];
        if q.ends_with('/') {
            assert!(
                rel.starts_with(q),
                "browse {q:?} stays in the folder: {}",
                m.path
            );
        }
        if !q.is_empty() {
            assert_eq!(
                score::mask(q.as_bytes()) & !score::mask(rel.as_bytes()),
                0,
                "prefilter"
            );
            assert!(naive_subsequence(q, rel), "{q:?} matches {rel:?}");
            assert!(
                m.positions
                    .iter()
                    .all(|&p| p >= scope.len() && p < m.path.len())
            );
        }
    }
    for w in got.windows(2).filter(|_| !q.is_empty()) {
        let key = |m: &crate::Match| (core::cmp::Reverse(m.score), m.path.len(), m.id);
        assert!(key(&w[0]) < key(&w[1]), "ordered by (score desc, len, id)");
    }
    if q.is_empty() {
        let want: Vec<&str> = files
            .iter()
            .filter(|p| p.starts_with(scope) && p.len() > scope.len())
            .filter(|p| !p[scope.len()..].trim_end_matches('/').contains('/'))
            .take(limit)
            .collect();
        let have: Vec<&str> = got.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(have, want, "empty query lists the top level in path order");
    }
}

/// Adding a file whose name is exactly the query (no boosts): it is listed,
/// and nothing that is not an exact-name match ranks above it.
pub(crate) fn prop_exact_name_wins(paths: &[String], dir: &str, query: &str) {
    if query.is_empty() || query.contains('/') || query.chars().count() > 16 {
        return;
    }
    let added = format!("{dir}{query}");
    let mut files = Files::from_paths(paths.iter().map(String::as_str).chain([added.as_str()]));
    let hits = files.search(query, 10);
    let at = hits.iter().position(|m| m.path == added);
    let exact = |p: &str| {
        let exact_case = query.bytes().any(|b| b.is_ascii_uppercase());
        let name = p.trim_end_matches('/');
        let name = &name[name.rfind('/').map_or(0, |i| i + 1)..];
        let stem = name.split('.').next().unwrap_or(name);
        let same = |n: &str| {
            n.len() == query.len()
                && n.bytes().zip(query.bytes()).all(|(a, b)| {
                    if exact_case {
                        a == b
                    } else {
                        a.eq_ignore_ascii_case(&b)
                    }
                })
        };
        same(name) || same(stem)
    };
    match at {
        Some(i) => {
            for m in &hits[..i] {
                assert!(exact(&m.path), "{} ranked above exact {added:?}", m.path);
            }
        }
        None => {
            assert!(
                hits.len() == 10 && hits.iter().all(|m| exact(&m.path)),
                "{added:?} missing"
            );
        }
    }
}

/// A small tree from generated choices: shared folders, mixed case, digits,
/// separators and non-ASCII names.
#[cfg(test)]
pub(crate) fn tree(choices: &[(u8, u8, u8)]) -> Vec<String> {
    const SEG: [&str; 16] = [
        "src",
        "a",
        "main.rs",
        "lib.rs",
        "Foo_bar",
        "b-c",
        "x.md",
        "tests",
        "é",
        "日本",
        "README.md",
        "main",
        "mod1",
        "registry",
        "index.rs",
        "a.b",
    ];
    choices
        .iter()
        .map(|&(x, y, z)| {
            let mut p = String::new();
            for (i, c) in [x, y, z].into_iter().enumerate() {
                if i > 0 && c & 0x30 == 0 {
                    break;
                }
                if i > 0 {
                    p.push('/');
                }
                p.push_str(SEG[usize::from(c & 15)]);
            }
            p
        })
        .collect()
}

/// A query from generated bytes over an alphabet that hits the tree.
#[cfg(test)]
pub(crate) fn query(bytes: &[u8]) -> String {
    const ALPHA: [char; 16] = [
        'a', 's', 'r', 'c', 'm', 'i', 'n', '.', '/', '_', 'é', 'F', 'x', '1', 'b', 'R',
    ];
    bytes
        .iter()
        .take(8)
        .map(|&b| ALPHA[usize::from(b & 15)])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, Entry, Writer};

    fn writer(version: u8, sha256: bool, spec: &[(u8, u8, u8)], flags: &[u8]) -> Writer {
        let mut paths = tree(spec);
        paths.sort();
        let hash = if sha256 { Hash::Sha256 } else { Hash::Sha1 };
        let mut w = Writer::new(2 + u32::from(version % 3), hash);
        for (i, p) in paths.iter().enumerate() {
            let f = flags.get(i).copied().unwrap_or(0);
            let mut e = Entry::file(p);
            e.stage = f & 3;
            e.skip_worktree = f & 4 != 0;
            e.intent_to_add = f & 8 != 0;
            if f & 0x30 == 0x30 {
                e.mode = testing::MODE_SPARSE_DIR;
            }
            if f & 0xc0 == 0xc0 {
                e.path.push(0xff);
            }
            w.entries.push(e);
        }
        w.entries.sort_by(|a, b| a.path.cmp(&b.path));
        if flags.first().is_some_and(|f| f & 1 != 0) {
            w.extensions.push((*b"TREE", vec![1, 2, 3]));
        }
        if flags.first().is_some_and(|f| f & 2 != 0) {
            w.extensions.push((*b"sdir", Vec::new()));
        }
        w
    }

    // L1/L2 harnesses -----------------------------------------------------

    #[test]
    fn parse_arbitrary_bytes() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|d| prop_parse_total(d, ""));
    }

    #[test]
    fn parse_arbitrary_after_header() {
        bolero::check!()
            .with_type::<(u8, u32, Vec<u8>)>()
            .for_each(|(v, n, rest)| {
                let mut d = b"DIRC".to_vec();
                d.extend((2 + u32::from(v % 3)).to_be_bytes());
                d.extend((n % 8).to_be_bytes());
                d.extend(rest);
                prop_parse_total(&d, "");
            });
    }

    #[test]
    fn parse_mutated_valid_index() {
        bolero::check!()
            .with_type::<(u8, bool, Vec<(u8, u8, u8)>, Vec<u8>, Vec<(u16, u8)>, u16)>()
            .for_each(|(v, sha, spec, flags, edits, cut)| {
                let mut d = writer(*v, *sha, spec, flags).write();
                for &(at, b) in edits {
                    if !d.is_empty() {
                        let i = usize::from(at) % d.len();
                        d[i] = b;
                    }
                }
                if cut & 1 != 0 && !d.is_empty() {
                    d.truncate(usize::from(*cut) % d.len());
                }
                prop_parse_total(&d, "");
                prop_parse_total(&d, "src/");
            });
    }

    #[test]
    fn round_trip() {
        bolero::check!()
            .with_type::<(u8, bool, Vec<(u8, u8, u8)>, Vec<u8>, bool)>()
            .for_each(|(v, sha, spec, flags, sub)| {
                let w = writer(*v, *sha, spec, flags);
                prop_round_trip(&w, if *sub { "src/" } else { "" });
            });
    }

    #[test]
    fn mask_sound() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>)>()
            .for_each(|(q, p)| prop_mask_sound(q, p));
    }

    #[test]
    fn positions_arbitrary() {
        bolero::check!()
            .with_type::<(String, String)>()
            .for_each(|(q, p)| prop_positions(q, p));
    }

    #[test]
    fn positions_of_subsequences() {
        // Queries picked from the path itself, so most of them match.
        bolero::check!()
            .with_type::<(String, Vec<u8>, bool)>()
            .for_each(|(p, picks, upper)| {
                let chars: Vec<char> = p.chars().collect();
                if chars.is_empty() {
                    return;
                }
                let mut q: String = picks
                    .iter()
                    .map(|&i| chars[usize::from(i) % chars.len()])
                    .collect();
                if *upper {
                    q = q.to_ascii_uppercase();
                }
                prop_positions(&q, p);
                let path = tree(&[(picks.len() as u8, 0x11, 0x23)]).concat();
                prop_positions(&q, &path);
            });
    }

    #[test]
    fn search_sessions() {
        bolero::check!()
            .with_type::<(Vec<(u8, u8, u8)>, Vec<Vec<u8>>, u8)>()
            .for_each(|(spec, qs, limit)| {
                let paths = tree(spec);
                // Typing: each query grows the previous, with occasional edits.
                let mut typed = Vec::new();
                let mut cur = String::new();
                for q in qs.iter().take(12) {
                    let add = query(q);
                    if q.first().is_some_and(|b| b & 0x80 != 0) {
                        cur.pop();
                    } else {
                        cur.push_str(&add.chars().take(2).collect::<String>());
                    }
                    typed.push(cur.clone());
                }
                typed.push(String::new());
                prop_search(&paths, &typed, usize::from(limit % 12));
            });
    }

    #[test]
    fn exact_name_wins() {
        bolero::check!()
            .with_type::<(Vec<(u8, u8, u8)>, bool, Vec<u8>)>()
            .for_each(|(spec, nested, q)| {
                let paths = tree(spec);
                let q = query(q);
                prop_exact_name_wins(&paths, if *nested { "deep/er/" } else { "" }, &q);
            });
    }

    #[test]
    fn mask_scan_matches_the_scalar_test() {
        bolero::check!()
            .with_type::<(Vec<u32>, u32)>()
            .for_each(|(masks, q)| {
                let mut visited = Vec::new();
                crate::files::for_each_mask_match(masks, *q, &mut |id| visited.push(id));
                let want: Vec<u32> = (0..)
                    .zip(masks)
                    .filter(|&(_, &m)| q & !m == 0)
                    .map(|(i, _)| i)
                    .collect();
                assert_eq!(visited, want);
            });
    }

    // L0 examples (the reference's pinned cases) ------------------------

    fn s(q: &str, path: &str) -> Option<i32> {
        let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
        let m = score::mask(path.as_bytes());
        Query::new(q).score(path, base, m, &mut score::Scratch::default(), None)
    }

    fn at(q: &str, path: &str) -> Vec<usize> {
        let mut f = Files::from_paths([path]);
        let hits = f.search(q, 50);
        hits.into_iter()
            .find(|m| m.path == path)
            .map_or_else(Vec::new, |m| m.positions)
    }

    fn search(f: &mut Files, q: &str) -> Vec<String> {
        f.search(q, 5).into_iter().map(|m| m.path).collect()
    }

    #[test]
    fn subsequence_and_prefilter() {
        assert!(s("mr", "src/main.rs").is_some());
        assert!(s("rm", "src/xyz").is_none(), "prefilter: no `m`");
        assert!(s("sm", "src/xyz/m").is_some());
        assert!(s("zz", "src/z").is_none(), "one `z` only");
        assert!(s("", "x").is_none(), "empty query");
    }

    #[test]
    fn bonuses_order_candidates() {
        assert!(s("fb", "foo_bar") > s("fb", "fooxbar"));
        assert!(s("main", "a/main.rs") > s("main", "m/a/i/n.rs"));
        assert!(s("main", "a/main.rs") > s("main", "a/mainly.rs"));
        assert!(s("fb", "FooBar") > s("fb", "Foobar"), "camel hump");
        assert!(
            s("reg", "src/registry.rs") > s("reg", "src/re_gen.rs"),
            "prefix of the name"
        );
    }

    #[test]
    fn dp_finds_the_best_placement_not_the_first() {
        assert_eq!(at("reg", "src/sources/registry/index.rs"), [12, 13, 14]);
        assert_eq!(at("srcidx", "src/index.rs"), [0, 1, 2, 4, 6, 8]);
        assert_eq!(at("main", "main/src/main.rs"), [9, 10, 11, 12]);
    }

    #[test]
    fn long_region_falls_back_to_the_window() {
        let path = format!("{}/x.rs", "a".repeat(5000));
        assert!(s("ax", &path).is_some(), "over the DP budget still matches");
        assert_eq!(at("ax", &path).len(), 2);
    }

    #[test]
    fn non_ascii_matches_whole_characters() {
        assert_eq!(s("é", "docs/Ã©.md"), None, "no byte-level match");
        assert_eq!(at("é", "docs/café.md"), [8]);
        assert_eq!(at("cé", "café"), [0, 3], "marks start characters");
        assert_eq!(at("éa", "éa"), [0, 2], "a run after a 2-byte character");
        let long = format!("{}/é/x", "a".repeat(5000));
        assert_eq!(at("éx", &long).len(), 2, "the greedy window too");
        assert!(s("É", "é").is_none(), "only ASCII folds case");
        assert!(s("日本", "src/日/本.rs").is_some(), "3-byte characters");
        assert!(s("本日", "src/日/本.rs").is_none(), "in order");
    }

    #[test]
    fn folders_are_derived_once() {
        let f = Files::from_paths(["a-b/x", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "z.rs"]);
        f.check();
        let all: Vec<&str> = f.iter().collect();
        assert_eq!(
            all,
            [
                "a-b/", "a-b/x", "a/", "a/b/", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "z.rs"
            ]
        );
    }

    #[test]
    fn ranking_prefers_names_and_boundaries() {
        let mut f = Files::from_paths([
            "crates/input/src/main_view.rs",
            "src/main.rs",
            "src/mainframe/x.rs",
            "docs/domain.md",
        ]);
        let hits = search(&mut f, "main");
        assert_eq!(
            hits[..3],
            [
                "src/main.rs",
                "src/mainframe/",
                "crates/input/src/main_view.rs"
            ]
        );
        assert_eq!(search(&mut f, "srcmain")[0], "src/main.rs");
        assert_eq!(search(&mut f, "src/")[0], "src/");
    }

    #[test]
    fn narrowing_matches_a_fresh_search() {
        let tree = ["src/lib.rs", "crates/input/src/main_view.rs", "src/x/y.rs"];
        let mut typed = Files::from_paths(tree);
        for q in ["s", "src", "src/", "src/m", "src/", "src/x/", "src/x/y"] {
            assert_eq!(
                search(&mut typed, q),
                search(&mut Files::from_paths(tree), q),
                "{q}"
            );
        }
    }

    #[test]
    fn boost_and_marks() {
        let mut f = Files::from_paths(["a/notes.md", "b/notes.md", "c/notes.md"]);
        assert_eq!(
            search(&mut f, "notes")[0],
            "a/notes.md",
            "path order on ties"
        );
        f.boost("c/notes.md");
        assert_eq!(search(&mut f, "notes")[0], "c/notes.md", "boosted first");
        f.boost("missing.md");
        assert_eq!(f.boosted(), ["c/notes.md"], "unknown paths ignored");
        let hit = &f.search("nmd", 1)[0];
        assert_eq!(
            (hit.path.as_str(), hit.positions.as_slice()),
            ("c/notes.md", &[2, 8, 9][..])
        );
        // A reload keeps the boost.
        let newer = Files::from_paths(["a/notes.md", "b/", "c/notes.md", "d.rs"]);
        newer.check();
        f.update(newer);
        f.check();
        assert_eq!(
            search(&mut f, "notes")[0],
            "c/notes.md",
            "boost carried over"
        );
    }

    #[test]
    fn smart_case_and_empty_query() {
        let mut f = Files::from_paths(["README.md", "src/readme.rs"]);
        assert_eq!(
            search(&mut f, "README"),
            ["README.md"],
            "uppercase is exact"
        );
        assert_eq!(search(&mut f, "readme").len(), 2, "lowercase folds");
        assert_eq!(search(&mut f, ""), ["README.md", "src/"], "top level only");
    }

    #[test]
    fn trailing_slash_browses_that_folder() {
        let mut f = Files::from_paths([
            "src/lib.rs",
            "src/main.rs",
            "crates/input/src/paint.rs",
            "docs/src.md",
        ]);
        let hits = search(&mut f, "src/");
        assert!(hits.iter().all(|p| p.starts_with("src/")), "{hits:?}");
        assert_eq!(hits[0], "src/");
    }

    #[test]
    fn search_in_a_folder() {
        let mut f = Files::from_paths(["src/a/x.rs", "src/main.rs", "src/sub/main.rs", "main.rs"]);
        let kids: Vec<String> = f
            .search_in("src/", "", 10)
            .into_iter()
            .map(|m| m.path)
            .collect();
        assert_eq!(
            kids,
            ["src/a/", "src/main.rs", "src/sub/"],
            "direct children"
        );
        let hits = f.search_in("src/", "s", 10);
        assert_eq!(
            hits[0].path, "src/sub/",
            "the scope's own name is not matched"
        );
        assert_eq!(hits[0].positions, [4]);
        assert!(hits.iter().all(|m| m.path.starts_with("src/")));
        let hits = f.search_in("src/", "main", 10);
        assert_eq!(hits[0].path, "src/main.rs");
        assert_eq!(hits[0].positions, [4, 5, 6, 7]);
        assert_eq!(f.search_in("nope/", "m", 10), []);
        // A scope that is not a folder boundary is still total.
        let _ = f.search_in("sr", "a", 10);
    }

    #[test]
    fn index_formats() {
        for (v, hash) in [
            (2, Hash::Sha1),
            (3, Hash::Sha256),
            (4, Hash::Sha1),
            (4, Hash::Sha256),
        ] {
            let d = testing::index_of(v, hash, &["src/b.rs", "src/a.rs", "tests/c.rs", "z"]);
            let f = Files::parse(&d, hash, "").expect("valid");
            let all: Vec<&str> = f.iter().collect();
            assert_eq!(
                all,
                ["src/", "src/a.rs", "src/b.rs", "tests/", "tests/c.rs", "z"],
                "v{v}"
            );
            let sub = Files::parse(&d, hash, "src/").expect("valid");
            assert_eq!(
                sub.iter().collect::<Vec<_>>(),
                ["a.rs", "b.rs"],
                "prefix filters and strips"
            );
        }
    }

    #[test]
    fn index_entry_rules() {
        let mut w = Writer::new(3, Hash::Sha1);
        let mut conflict = Entry::file("conflict");
        conflict.stage = 1;
        let mut c2 = conflict.clone();
        c2.stage = 2;
        let mut sparse = Entry::file("sparse.rs");
        sparse.skip_worktree = true;
        let mut dir = Entry::file("sparsedir/");
        dir.mode = testing::MODE_SPARSE_DIR;
        let mut ita = Entry::file("t-intent.rs");
        ita.intent_to_add = true;
        let long = "d/".repeat(2100);
        w.entries = vec![
            Entry::file("a.rs"),
            conflict,
            c2,
            Entry::file(&long),
            sparse,
            dir,
            ita,
        ];
        w.extensions.push((*b"TREE", vec![1, 2, 3]));
        let f = Files::parse(&w.write(), Hash::Sha1, "").expect("valid");
        assert_eq!(
            f.iter().collect::<Vec<_>>(),
            ["a.rs", "conflict", "t-intent.rs"]
        );
    }

    #[test]
    fn index_rejections() {
        use crate::IndexError as E;
        let parse = |d: &[u8]| Files::parse(d, Hash::Sha1, "").map(|_| ());
        let mut w = Writer::new(2, Hash::Sha1);
        w.entries = vec![Entry::file("b.rs"), Entry::file("a.rs")];
        assert_eq!(parse(&w.write()), Err(E::Unsorted { at: 1 }));
        w.entries.reverse();
        for (sig, want) in [
            (*b"link", E::SplitIndex),
            (*b"zzzz", E::Extension(*b"zzzz")),
        ] {
            let mut x = w.clone();
            x.extensions.push((sig, vec![0; 20]));
            assert_eq!(parse(&x.write()), Err(want));
        }
        let mut d = w.write();
        d.splice(d.len() - 20..d.len() - 20, [0u8; 3]);
        assert_eq!(parse(&d), Err(E::Framing), "trailing bytes");
        assert_eq!(parse(b"nope"), Err(E::Truncated));
        assert_eq!(
            parse(&[b"DIRC".as_slice(), &[0; 8], &[0; 20]].concat()),
            Err(E::Version(0))
        );
        assert_eq!(
            parse(&Writer::new(2, Hash::Sha1).write()),
            Ok(()),
            "empty index"
        );
        assert_eq!(
            parse(&Writer::new(2, Hash::Sha1).write()[..12]),
            Err(E::Truncated)
        );
        let mut d = Writer::new(2, Hash::Sha1).write();
        d[11] = 1;
        assert_eq!(parse(&d), Err(E::Entry { at: 0 }));
    }

    #[test]
    fn v4_expansion_is_bounded() {
        // Each entry keeps the previous path and adds one byte: quadratic
        // output from linear input, refused past the bound.
        let n = 100u32;
        let mut d = b"DIRC".to_vec();
        d.extend(4u32.to_be_bytes());
        d.extend(n.to_be_bytes());
        for i in 0..n {
            d.extend([0u8; 63]);
            // The first is long, so that the bound is near.
            d.extend(std::iter::repeat_n(b'a', if i == 0 { 3000 } else { 1 }));
            d.push(0);
        }
        d.extend([0u8; 20]);
        assert_eq!(
            Files::parse(&d, Hash::Sha1, "").err(),
            Some(crate::IndexError::Expansion)
        );
    }

    #[test]
    fn varint_matches_git() {
        assert_eq!(index::varint(&[0x05]), Some((5, 1)));
        assert_eq!(index::varint(&[0x80, 0x00]), Some((128, 2)));
        assert_eq!(index::varint(&[0x80]), None, "truncated");
        let wide = [[0xff; 9].as_slice(), &[0x7f]].concat();
        assert_eq!(index::varint(&wide), None, "past usize");
        for v in [0, 1, 127, 128, 129, 16_511, 16_512, 1 << 20, usize::MAX] {
            let mut e = Vec::new();
            testing::varint(v, &mut e);
            assert_eq!(index::varint(&e), Some((v, e.len())), "{v}");
        }
    }

    #[test]
    fn mask_sound_exhaustive_small() {
        // Every query of 1-2 and path of up to 2 bytes over a class-covering alphabet.
        let alpha = b"aAz09._/-~ ";
        let mut strs: Vec<Vec<u8>> = vec![Vec::new()];
        for &a in alpha {
            strs.push(vec![a]);
            for &b in alpha {
                strs.push(vec![a, b]);
            }
        }
        // Miri samples; a normal run is exhaustive.
        let step = if cfg!(miri) { 7 } else { 1 };
        for (n, q) in strs.iter().enumerate() {
            for p in strs.iter().skip(n % step).step_by(step) {
                prop_mask_sound(q, p);
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::prop_mask_sound_ascii;
    use crate::Hash;
    use crate::index::{extensions, head, header, v2_name, v4_name, varint};

    /// Any 6 bytes: the varint decoder never panics or overflows, and never
    /// consumes past its input.
    #[kani::proof]
    #[kani::unwind(7)]
    fn varint_total() {
        let d: [u8; 6] = kani::any();
        if let Some((_, n)) = varint(&d) {
            assert!(n <= d.len(), "consumed past the input");
        }
    }

    /// Entry heads at any offset in any 72 bytes, any version and hash: in
    /// bounds, and the name starts after the fixed part.
    #[kani::proof]
    fn head_in_bounds() {
        let d: [u8; 72] = kani::any();
        let start: usize = kani::any();
        let version: u32 = kani::any();
        let sha = if kani::any() {
            Hash::Sha1
        } else {
            Hash::Sha256
        };
        if let Some(h) = head(&d, start, version, sha.id_len()) {
            assert!(h.name_at >= start + 42 + sha.id_len());
            assert!(h.name_at <= d.len() + 2);
        }
    }

    /// v2/v3 names: inside the data, NUL-terminated, and the next entry
    /// starts past the NUL at a multiple of 8 from the entry start.
    #[kani::proof]
    #[kani::unwind(18)]
    fn v2_name_in_bounds() {
        let d: [u8; 16] = kani::any();
        let (start, pos): (usize, usize) = (kani::any(), kani::any());
        if let Some((len, next)) = v2_name(&d, start, pos) {
            assert!(
                pos + len < d.len() && d[pos + len] == 0,
                "name ends at a NUL inside"
            );
            assert!(next > pos + len && (next - start) % 8 == 0, "padded to 8");
        }
    }

    /// v4 names: inside the data, and the rebuilt path grows by at most the
    /// suffix (never reads past the input, never underflows the strip).
    #[kani::proof]
    #[kani::unwind(10)]
    fn v4_name_in_bounds() {
        let d: [u8; 8] = kani::any();
        let prev: [u8; 3] = kani::any();
        let pos: usize = kani::any();
        let mut path = prev.to_vec();
        if let Some(next) = v4_name(&d, pos, &mut path) {
            assert!(next <= d.len() && next > pos, "consumed inside the data");
            assert!(
                path.len() <= prev.len() + (next - pos),
                "growth bounded by input"
            );
        }
    }

    /// The extension loop: never out of bounds; accepted framing ends exactly
    /// at the data's end.
    #[kani::proof]
    #[kani::unwind(6)]
    fn extensions_total() {
        let d: [u8; 32] = kani::any();
        let pos: usize = kani::any();
        kani::assume(pos <= d.len());
        if extensions(&d, pos).is_ok() {
            assert!(
                pos == d.len() || d.len() - pos >= 8,
                "a whole extension header"
            );
        }
    }

    /// The index header: any 40 bytes, either hash, never out of bounds;
    /// accepted only with `DIRC`, a version in 2..=4 and the checksum
    /// stripped. Entry parts are proved piecewise above (`head`, `v2_name`,
    /// `v4_name`, `extensions`); bolero covers their composition.
    #[kani::proof]
    fn header_total() {
        let d: [u8; 40] = kani::any();
        let sha = if kani::any() {
            Hash::Sha1
        } else {
            Hash::Sha256
        };
        if let Ok((body, version, _)) = header(&d, sha.id_len()) {
            assert_eq!(body.len(), d.len() - sha.id_len(), "checksum stripped");
            assert!(&body[..4] == b"DIRC" && (2..=4).contains(&version));
        }
    }

    /// Mask soundness on every ASCII query and path of 3 bytes.
    #[kani::proof]
    #[kani::unwind(6)]
    fn mask_prefilter_sound() {
        let q: [u8; 3] = kani::any();
        let p: [u8; 3] = kani::any();
        kani::assume(q.iter().chain(&p).all(|&b| b < 0x80));
        prop_mask_sound_ascii(&q, &p);
    }
}
