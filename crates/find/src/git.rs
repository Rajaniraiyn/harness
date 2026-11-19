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
    let Ok(config) = std::fs::read_to_string(common.join("config")) else {
        return false;
    };
    config.lines().any(|l| {
        let l: String = l.chars().filter(|c| !c.is_whitespace()).collect();
        l.eq_ignore_ascii_case("objectformat=sha256")
    })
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
        v = (v.checked_add(1)? << 7) | usize::from(c & 0x7f);
    }
    Some((v, i + 1))
}

/// Append each indexed path under `prefix` (with the prefix removed) to `out`,
/// `\0`-terminated, in index order. Unmerged entries (stages 1–3 of one path)
/// appear once; non-UTF-8 paths and files sparse checkout left out are skipped.
/// `None` for a malformed index and for a split index (`core.splitIndex`),
/// whose entries are mostly in a shared file this does not read.
pub(crate) fn read_index(d: &[u8], sha_len: usize, prefix: &str, out: &mut String) -> Option<()> {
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
            path.extend_from_slice(&d[pos..pos + len]);
            if path.len() > MAX_PATH {
                return None;
            }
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
        if last_kept.as_ref().is_some_and(|r| out[r.clone()] == *rel) {
            continue;
        }
        if out.len() + rel.len() > d.len().saturating_mul(MAX_EXPANSION) {
            return None;
        }
        let at = out.len();
        out.push_str(rel);
        last_kept = Some(at..out.len());
        out.push('\0');
    }
    // Extensions follow the entries (signature, size, body) up to the trailing
    // checksum; a `link` extension makes this a split index.
    let end = d.len().saturating_sub(sha_len);
    while pos + 8 <= end {
        if &d[pos..pos + 4] == b"link" {
            return None;
        }
        pos += 8 + be32(d, pos + 4)? as usize;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGE_SHIFT: u16 = 12;

    fn header(version: u32, n: u32) -> Vec<u8> {
        let mut d = b"DIRC".to_vec();
        d.extend(version.to_be_bytes());
        d.extend(n.to_be_bytes());
        d
    }

    fn stat(mode: u32, stage: u16, name_len: usize) -> Vec<u8> {
        let mut e = vec![0u8; 24];
        e.extend(mode.to_be_bytes());
        e.extend([0u8; 12]);
        e.extend([0u8; 20]);
        e.extend(((stage << STAGE_SHIFT) | name_len.min(0xfff) as u16).to_be_bytes());
        e
    }

    fn v2_entry(path: &str, mode: u32, stage: u16) -> Vec<u8> {
        let mut e = stat(mode, stage, path.len());
        e.extend(path.as_bytes());
        let padded = (e.len() + 8) & !7;
        e.resize(padded, 0);
        e
    }

    fn read(d: &[u8], prefix: &str) -> Vec<String> {
        let mut out = String::new();
        read_index(d, 20, prefix, &mut out).expect("valid index");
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
            d.extend(entry("intent.rs", 0x2000, sha_len));
            let mut out = String::new();
            read_index(&d, sha_len, "", &mut out).expect("valid");
            assert_eq!(out, "kept.rs\0intent.rs\0", "sha {sha_len}");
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
        plain.extend([0u8; 20]);
        assert_eq!(read(&plain, ""), ["a.rs"], "over MAX_PATH skipped");
        let mut split = d;
        split.extend(b"link");
        split.extend(20u32.to_be_bytes());
        split.extend([0u8; 20]);
        split.extend([0u8; 20]);
        let mut out = String::new();
        assert!(
            read_index(&split, 20, "", &mut out).is_none(),
            "split index"
        );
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
        let mut v4 = header(4, 2);
        for (strip, suffix) in [(0u8, "src/a.rs"), (4, "b.rs")] {
            v4.extend(stat(0o100_644, 0, 0));
            v4.push(strip);
            v4.extend(suffix.as_bytes());
            v4.push(0);
        }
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
    fn varint_matches_git() {
        assert_eq!(varint(&[0x05]), Some((5, 1)));
        // 0x80 0x00 encodes 128 (continuation adds one before shifting).
        assert_eq!(varint(&[0x80, 0x00]), Some((128, 2)));
        assert_eq!(varint(&[0x80]), None, "truncated");
    }

    #[test]
    fn rejects_garbage() {
        let mut out = String::new();
        assert!(read_index(b"nope", 20, "", &mut out).is_none());
        assert!(read_index(&header(9, 0), 20, "", &mut out).is_none());
        let mut d = header(2, 1);
        d.extend([0u8; 10]);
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
