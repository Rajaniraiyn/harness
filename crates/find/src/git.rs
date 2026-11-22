//! Repository discovery and `.git/index` reading (format versions 2–4).
//!
//! Index layout (git `Documentation/gitformat-index.txt`): `DIRC`, version,
//! entry count, then entries sorted by path. Each entry is 40 bytes of stat
//! data, the object hash (20 bytes SHA-1, 32 SHA-256), 16-bit flags, an extra
//! 16-bit word when the extended flag is set (v3+), then the path: NUL-padded
//! to 8 bytes in v2/v3, prefix-compressed against the previous path in v4.

use std::path::{Path, PathBuf};

use memchr::memchr;

const EXTENDED: u16 = 0x4000;
/// Extended flag (v3+): sparse checkout left the file out of the work tree.
const SKIP_WORKTREE: u16 = 0x4000;
/// Longest path kept (git itself refuses longer ones on most systems).
const MAX_PATH: usize = 4096;
/// Bound on listed bytes per index byte: v4 prefix compression shrinks real
/// paths a few times, never this much, so a hostile index cannot blow up memory.
const MAX_EXPANSION: usize = 16;
/// Sparse-index directory entry (`S_IFDIR`): folders are derived instead.
const MODE_DIR: u32 = 0o040_000;

/// Where a work tree's index is, and how its paths relate to the caller.
#[derive(Clone, Debug)]
pub(crate) struct Repo {
    pub(crate) index: PathBuf,
    /// Caller directory relative to the work-tree root, `/`-separated with a
    /// trailing `/` (empty at the root).
    pub(crate) prefix: String,
    pub(crate) sha_len: usize,
}

/// The work tree containing `dir`: the nearest ancestor with a `.git` folder,
/// or a `.git` file (`gitdir: …`, worktrees and submodules).
pub(crate) fn discover(dir: &Path) -> Option<Repo> {
    let dir = std::path::absolute(dir).ok()?;
    for root in dir.ancestors() {
        let dot = root.join(".git");
        let Ok(meta) = std::fs::metadata(&dot) else {
            continue;
        };
        let git_dir = if meta.is_dir() {
            dot
        } else {
            let link = std::fs::read_to_string(&dot).ok()?;
            root.join(link.strip_prefix("gitdir:")?.trim())
        };
        let mut prefix = String::new();
        for part in dir.strip_prefix(root).ok()?.components() {
            prefix.push_str(part.as_os_str().to_str()?);
            prefix.push('/');
        }
        return Some(Repo {
            sha_len: if sha256(&git_dir) { 32 } else { 20 },
            index: git_dir.join("index"),
            prefix,
        });
    }
    None
}

/// `extensions.objectFormat = sha256` in the repository config (the shared
/// one for a linked worktree).
fn sha256(git_dir: &Path) -> bool {
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .map_or_else(|_| git_dir.to_path_buf(), |c| git_dir.join(c.trim()));
    std::fs::read_to_string(common.join("config")).is_ok_and(|c| object_format_sha256(&c))
}

/// `objectFormat` under `[extensions]` is `sha256` in git config text (the
/// last setting wins; section and key names are case-insensitive, values may
/// be quoted and followed by a `#` / `;` comment).
fn object_format_sha256(config: &str) -> bool {
    let mut in_extensions = false;
    let mut sha256 = false;
    for line in config.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let name = section.split(']').next().unwrap_or("").trim();
            in_extensions = name.eq_ignore_ascii_case("extensions");
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if in_extensions && key.trim().eq_ignore_ascii_case("objectformat") {
            let value = value.split(['#', ';']).next().unwrap_or("").trim();
            sha256 = value.trim_matches('"').eq_ignore_ascii_case("sha256");
        }
    }
    sha256
}

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// v4 path-strip count: git's offset varint (each continuation adds one before
/// shifting, so encodings are unique).
fn varint(d: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut c = *d.first()?;
    let mut v = usize::from(c & 0x7f);
    while c & 0x80 != 0 {
        i += 1;
        c = *d.get(i)?;
        v = v.checked_add(1)?.checked_mul(128)? | usize::from(c & 0x7f);
    }
    Some((v, i + 1))
}

/// Append each indexed path under `prefix` (with the prefix removed) to `out`,
/// `\0`-terminated, in index order. Unmerged entries (stages 1–3 of one path)
/// appear once; non-UTF-8 paths and files sparse checkout left out are skipped.
/// `None` for a malformed index (so a reload keeps the previous listing), for
/// a split index (`core.splitIndex`), whose entries are mostly in a shared
/// file this does not read, and for any other required extension it does
/// not know.
pub(crate) fn read_index(d: &[u8], sha_len: usize, prefix: &str, out: &mut String) -> Option<()> {
    // Entries and extensions fill exactly what precedes the trailing checksum.
    let d = d.get(..d.len().checked_sub(sha_len)?)?;
    if d.get(..4)? != b"DIRC" {
        return None;
    }
    let version = be32(d, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = be32(d, 8)?;
    let flags_at = 40 + sha_len;
    let mut pos = 12;
    // v4 paths are deltas against the previous one.
    let mut path: Vec<u8> = Vec::new();
    let mut last_kept: Option<std::ops::Range<usize>> = None;
    // Listed bytes: a bounded multiple of the input, and offsets that fit the
    // `u32` in each `Entry`.
    let budget = d.len().saturating_mul(MAX_EXPANSION).min(u32::MAX as usize);
    for _ in 0..count {
        let start = pos;
        let mode = be32(d, start + 24)?;
        let flags = be16(d, start + flags_at)?;
        pos = start + flags_at + 2;
        let mut skip = false;
        if version >= 3 && flags & EXTENDED != 0 {
            skip = be16(d, pos)? & SKIP_WORKTREE != 0;
            pos += 2;
        }
        let name: &[u8] = if version == 4 {
            let (strip, n) = varint(d.get(pos..)?)?;
            pos += n;
            let len = memchr(0, d.get(pos..)?)?;
            path.truncate(path.len().checked_sub(strip)?);
            // At most the input's own bytes; one over `MAX_PATH` is skipped
            // below like in v2/v3, the deltas after it still apply.
            path.extend_from_slice(&d[pos..pos + len]);
            pos += len + 1;
            &path
        } else {
            let len = memchr(0, d.get(pos..)?)?;
            let name = &d[pos..pos + len];
            // 1–8 NULs pad the entry to a multiple of 8 bytes.
            pos = start + ((pos + len - start + 8) & !7);
            name
        };
        if skip || mode & 0o170_000 == MODE_DIR || name.len() > MAX_PATH {
            continue;
        }
        let Some(rel) = name.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        let Ok(rel) = std::str::from_utf8(rel) else {
            continue;
        };
        if let Some(r) = &last_kept {
            match rel.cmp(&out[r.clone()]) {
                std::cmp::Ordering::Greater => {}
                // Unmerged stages of one path.
                std::cmp::Ordering::Equal => continue,
                // Git keeps entries sorted, and lookups binary-search them.
                std::cmp::Ordering::Less => return None,
            }
        }
        if out.len() + rel.len() + 1 > budget {
            return None;
        }
        let at = out.len();
        out.push_str(rel);
        last_kept = Some(at..out.len());
        out.push('\0');
    }
    // Extensions (signature, size, body) follow the entries. One whose
    // signature does not start with `A`–`Z` is required: `link` (a split
    // index) or one unknown here changes what the entries mean; `sdir` only
    // marks the sparse directory entries skipped above.
    while pos < d.len() {
        let sig = d.get(pos..pos + 4)?;
        if !sig[0].is_ascii_uppercase() && sig != b"sdir" {
            return None;
        }
        let size = be32(d, pos + 4)? as usize;
        pos = pos.checked_add(8)?.checked_add(size)?;
    }
    (pos == d.len()).then_some(())
}

/// A v2 index of `paths` (sorted) with a zero SHA-1 trailer.
#[cfg(test)]
pub(crate) fn test_index(paths: &[&str]) -> Vec<u8> {
    let mut d = tests::header(2, paths.len() as u32);
    for p in paths {
        d.extend(tests::v2_entry(p, 0o100_644, 0));
    }
    tests::sealed(&d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGE_SHIFT: u16 = 12;

    pub(super) fn header(version: u32, n: u32) -> Vec<u8> {
        let mut d = b"DIRC".to_vec();
        d.extend(version.to_be_bytes());
        d.extend(n.to_be_bytes());
        d
    }

    pub(super) fn stat(mode: u32, stage: u16, name_len: usize) -> Vec<u8> {
        let mut e = vec![0u8; 24];
        e.extend(mode.to_be_bytes());
        e.extend([0u8; 12]);
        e.extend([0u8; 20]);
        e.extend(((stage << STAGE_SHIFT) | name_len.min(0xfff) as u16).to_be_bytes());
        e
    }

    pub(super) fn v2_entry(path: &str, mode: u32, stage: u16) -> Vec<u8> {
        let mut e = stat(mode, stage, path.len());
        e.extend(path.as_bytes());
        let padded = (e.len() + 8) & !7;
        e.resize(padded, 0);
        e
    }

    /// `d` with its (unchecked) SHA-1 trailer.
    pub(super) fn sealed(d: &[u8]) -> Vec<u8> {
        [d, &[0u8; 20]].concat()
    }

    fn read(d: &[u8], prefix: &str) -> Vec<String> {
        let mut out = String::new();
        read_index(&sealed(d), 20, prefix, &mut out).expect("valid index");
        out.split_terminator('\0').map(str::to_owned).collect()
    }

    #[test]
    fn v2_paths_padding_stages_and_sparse_dirs() {
        let mut d = header(2, 5);
        for (p, mode, stage) in [
            ("a.rs", 0o100_644, 0),
            ("conflict", 0o100_644, 1),
            ("conflict", 0o100_644, 2),
            ("sparse/", MODE_DIR, 0),
            ("src/lib.rs", 0o100_644, 0),
        ] {
            d.extend(v2_entry(p, mode, stage));
        }
        assert_eq!(read(&d, ""), ["a.rs", "conflict", "src/lib.rs"]);
        assert_eq!(read(&d, "src/"), ["lib.rs"], "prefix filters and strips");
    }

    #[test]
    fn v4_prefix_compression() {
        let mut d = header(4, 3);
        for (strip, suffix) in [(0u8, "src/a.rs"), (4, "b.rs"), (8, "tests/c.rs")] {
            d.extend(stat(0o100_644, 0, 0));
            d.push(strip);
            d.extend(suffix.as_bytes());
            d.push(0);
        }
        assert_eq!(read(&d, ""), ["src/a.rs", "src/b.rs", "tests/c.rs"]);
    }

    #[test]
    fn v3_extended_flags_skip_worktree_and_sha256() {
        let entry = |path: &str, ext: u16, sha_len: usize| {
            let mut e = vec![0u8; 24];
            e.extend(0o100_644u32.to_be_bytes());
            e.extend(vec![0u8; 12 + sha_len]);
            e.extend((EXTENDED | path.len() as u16).to_be_bytes());
            e.extend(ext.to_be_bytes());
            e.extend(path.as_bytes());
            let padded = (e.len() + 8) & !7;
            e.resize(padded, 0);
            e
        };
        for sha_len in [20, 32] {
            let mut d = header(3, 3);
            d.extend(entry("kept.rs", 0, sha_len));
            d.extend(entry("sparse.rs", SKIP_WORKTREE, sha_len));
            d.extend(entry("t-intent.rs", 0x2000, sha_len));
            d.extend(vec![0u8; sha_len]);
            let mut out = String::new();
            read_index(&d, sha_len, "", &mut out).expect("valid");
            assert_eq!(out, "kept.rs\0t-intent.rs\0", "sha {sha_len}");
        }
    }

    #[test]
    fn split_index_and_long_names_and_extensions() {
        let mut d = header(2, 2);
        d.extend(v2_entry("a.rs", 0o100_644, 0));
        // A name longer than the 12-bit length field still ends at its NUL.
        let long = "d/".repeat(2100);
        d.extend(v2_entry(&long, 0o100_644, 0));
        let mut plain = d.clone();
        // An unrelated extension (cache tree) is skipped over.
        plain.extend(b"TREE");
        plain.extend(3u32.to_be_bytes());
        plain.extend([1, 2, 3]);
        assert_eq!(read(&plain, ""), ["a.rs"], "over MAX_PATH skipped");
        let mut out = String::new();
        for (sig, what) in [(b"link", "split index"), (b"zzzz", "unknown required")] {
            let mut ext = d.clone();
            ext.extend(sig);
            ext.extend(20u32.to_be_bytes());
            ext.extend([0u8; 20]);
            assert!(
                read_index(&sealed(&ext), 20, "", &mut out).is_none(),
                "{what}"
            );
        }
        // Framing: an extension past the checksum, or bytes left over.
        let mut long = d.clone();
        long.extend(b"TREE");
        long.extend(30u32.to_be_bytes());
        long.extend([0u8; 20]);
        assert!(
            read_index(&sealed(&long), 20, "", &mut out).is_none(),
            "overlong"
        );
        let mut tail = d;
        tail.extend([0u8; 3]);
        assert!(
            read_index(&sealed(&tail), 20, "", &mut out).is_none(),
            "trailing bytes"
        );
    }

    #[test]
    fn v4_long_path_is_skipped_not_fatal() {
        let long = "d/".repeat(2100);
        let mut d = header(4, 3);
        for (strip, suffix) in [(0usize, long.as_str()), (long.len(), "a.rs"), (4, "b.rs")] {
            d.extend(stat(0o100_644, 0, 0));
            // Single-byte varints cover 0..=127 only.
            if strip < 0x80 {
                d.push(strip as u8);
            } else {
                let hi = (strip >> 7) - 1;
                assert!(hi < 0x80);
                d.extend([0x80 | hi as u8, (strip & 0x7f) as u8]);
            }
            d.extend(suffix.as_bytes());
            d.push(0);
        }
        assert_eq!(read(&d, ""), ["a.rs", "b.rs"]);
    }

    #[test]
    fn unsorted_entries_are_malformed() {
        let mut d = header(2, 2);
        d.extend(v2_entry("b.rs", 0o100_644, 0));
        d.extend(v2_entry("a.rs", 0o100_644, 0));
        let mut out = String::new();
        assert!(read_index(&sealed(&d), 20, "", &mut out).is_none());
    }

    #[test]
    fn v4_expansion_is_bounded() {
        // Each entry keeps the previous path and adds one byte: quadratic
        // output from linear input, refused past MAX_PATH.
        let n = 5000u32;
        let mut d = header(4, n);
        for _ in 0..n {
            d.extend(stat(0o100_644, 0, 0));
            d.push(0);
            d.extend(b"a");
            d.push(0);
        }
        let mut out = String::new();
        assert!(read_index(&d, 20, "", &mut out).is_none());
        assert!(out.len() <= d.len() * MAX_EXPANSION, "{}", out.len());
    }

    /// Random bytes, and valid indexes with random bytes changed, never panic
    /// and only ever list `\0`-terminated paths.
    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut valid = header(2, 3);
        for p in ["a/b.rs", "a/c.rs", "zz"] {
            valid.extend(v2_entry(p, 0o100_644, 0));
        }
        valid.extend([0u8; 20]);
        let mut v4 = header(4, 2);
        for (strip, suffix) in [(0u8, "src/a.rs"), (4, "b.rs")] {
            v4.extend(stat(0o100_644, 0, 0));
            v4.push(strip);
            v4.extend(suffix.as_bytes());
            v4.push(0);
        }
        v4.extend([0u8; 20]);
        for round in 0..20_000 {
            let mut d: Vec<u8> = match round % 3 {
                0 => (0..next() % 160).map(|_| next() as u8).collect(),
                1 => valid.clone(),
                _ => v4.clone(),
            };
            for _ in 0..(next() % 4) {
                if !d.is_empty() {
                    let i = (next() as usize) % d.len();
                    d[i] = next() as u8;
                }
            }
            if round % 3 == 0 && next() % 2 == 0 && d.len() >= 12 {
                d[..4].copy_from_slice(b"DIRC");
                d[4..8].copy_from_slice(&(2 + (next() % 3) as u32).to_be_bytes());
            }
            let mut out = String::new();
            for sha_len in [20, 32] {
                out.clear();
                if read_index(&d, sha_len, "", &mut out).is_some() {
                    assert!(out.is_empty() || out.ends_with('\0'), "{out:?}");
                }
            }
        }
    }

    #[test]
    fn object_format_is_read_from_extensions_only() {
        let sha256 = object_format_sha256;
        assert!(sha256(
            "[core]\n\tbare = false\n[extensions]\n\tobjectFormat = sha256\n"
        ));
        assert!(sha256(
            "[Extensions]\nobjectformat = \"sha256\" ; set by init\n"
        ));
        assert!(!sha256("[core]\nobjectFormat = sha256\n"), "other section");
        assert!(!sha256("[extensions]\nobjectFormat = sha1\n"));
        assert!(
            !sha256("[extensions]\nobjectFormat = sha256\nobjectFormat = sha1\n"),
            "last wins"
        );
        assert!(
            !sha256("[extensions]\n# objectFormat = sha256\n"),
            "comment"
        );
    }

    #[test]
    fn varint_matches_git() {
        assert_eq!(varint(&[0x05]), Some((5, 1)));
        // 0x80 0x00 encodes 128 (continuation adds one before shifting).
        assert_eq!(varint(&[0x80, 0x00]), Some((128, 2)));
        assert_eq!(varint(&[0x80]), None, "truncated");
        // Overflow is caught at the shift too, not only at the `+ 1`.
        let wide = [[0xff; 9].as_slice(), &[0x7f]].concat();
        assert_eq!(varint(&wide), None, "past usize");
    }

    #[test]
    fn rejects_garbage() {
        let mut out = String::new();
        assert!(read_index(b"nope", 20, "", &mut out).is_none());
        assert!(read_index(&header(9, 0), 20, "", &mut out).is_none());
        assert!(
            read_index(&header(2, 0), 20, "", &mut out).is_none(),
            "no checksum"
        );
        assert!(read_index(&sealed(&header(2, 0)), 20, "", &mut out).is_some());
        let mut d = header(2, 1);
        d.extend([0u8; 30]);
        assert!(
            read_index(&d, 20, "", &mut out).is_none(),
            "truncated entry"
        );
    }
}

#[cfg(kani)]
mod verify {
    use super::{read_index, varint};

    /// Any 6 bytes: the varint decoder never panics or overflows.
    #[kani::proof]
    #[kani::unwind(7)]
    fn varint_total() {
        let d: [u8; 6] = kani::any();
        if let Some((_, n)) = varint(&d) {
            assert!(n <= d.len(), "consumed past the input");
        }
    }

    /// One entry of arbitrary bytes after a valid header: the reader never
    /// panics.
    #[kani::proof]
    #[kani::unwind(4)]
    fn read_index_total() {
        let mut d: [u8; 92] = kani::any();
        d[..4].copy_from_slice(b"DIRC");
        let version: u32 = kani::any();
        kani::assume((2..=4).contains(&version));
        d[4..8].copy_from_slice(&version.to_be_bytes());
        d[8..12].copy_from_slice(&1u32.to_be_bytes());
        let mut out = String::new();
        let _ = read_index(&d, 20, "", &mut out);
    }
}
