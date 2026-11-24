//! Git index parsing (format versions 2–4).
//!
//! Index layout (git `Documentation/gitformat-index.txt`): `DIRC`, version,
//! entry count, then entries sorted by path. Each entry is 40 bytes of stat
//! data, the object hash (20 bytes SHA-1, 32 SHA-256), 16-bit flags, an extra
//! 16-bit word when the extended flag is set (v3+), then the path: NUL-padded
//! to 8 bytes in v2/v3, prefix-compressed against the previous path in v4.

use super::Error;
use memchr::memchr;

const EXTENDED: u16 = 0x4000;
/// Extended flag (v3+): sparse checkout left the file out of the work tree.
const SKIP_WORKTREE: u16 = 0x4000;
/// Longest path kept (git itself refuses longer ones on most systems).
pub(super) const MAX_PATH: usize = 4096;
/// Bound on listed bytes per index byte: v4 prefix compression shrinks real
/// paths a few times, never this much, so a hostile index cannot blow up memory.
const MAX_EXPANSION: usize = 16;
/// Sparse-index directory entry (`S_IFDIR`): folders are derived instead.
const MODE_DIR: u32 = 0o040_000;
/// Submodule entry (`S_IFGITLINK`): a commit, not a file. Nothing inside it is
/// in this index, so it is not listed (listing `sub/` would also break the
/// path order the folder derivation relies on).
const MODE_GITLINK: u32 = 0o160_000;

/// Code points HFS+ ignores when comparing names (git's `next_hfs_char`).
fn hfs_ignorable(c: char) -> bool {
    matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
}

/// Whether one path component names the repository directory on any file
/// system git protects (`core.protectNTFS` and `core.protectHFS` are on by
/// default): `.git` in any case; with NTFS trailing dots and spaces or a
/// `:stream` suffix, or its short name `git~1`; with HFS+ ignorable code points.
fn is_dotgit(c: &[u8]) -> bool {
    let ntfs = |name: &[u8]| {
        let (head, rest) = c.split_at_checked(name.len()).unwrap_or((&[], c));
        head.eq_ignore_ascii_case(name)
            && rest
                .iter()
                .find(|&&b| b != b' ' && b != b'.')
                .is_none_or(|&b| b == b':')
    };
    ntfs(b".git")
        || ntfs(b"git~1")
        || (!c.is_ascii()
            && std::str::from_utf8(c).is_ok_and(|s| {
                s.chars()
                    .filter(|&c| !hfs_ignorable(c))
                    .map(|c| c.to_ascii_lowercase())
                    .eq(".git".chars())
            }))
}

/// Whether git would accept `path` as an index entry (`verify_path` in
/// `read-cache.c`): no empty, `.`, `..` or `.git` component, so no absolute
/// path and no trailing `/`. The separator is the target's: `/` everywhere, and
/// also `\` on Windows, where a DOS drive prefix (`C:x`) is refused too. Elsewhere a
/// backslash is an ordinary name byte, except that `core.protectNTFS` (on by default)
/// still refuses a `.git` after one. (A NUL cannot occur: it ends the name in the index.)
fn is_safe(path: &[u8]) -> bool {
    let windows = cfg!(windows);
    if windows && path.first().is_some_and(u8::is_ascii_alphabetic) && path.get(1) == Some(&b':') {
        return false;
    }
    path.split(|&b| b == b'/').all(is_safe_component)
}

/// Whether one `/`-separated component of an index path is acceptable: not empty, not `.`
/// or `..`, and no piece of it (split at `\`) names the repository directory; on Windows,
/// where `\` separates too, no piece is empty, `.` or `..` either.
fn is_safe_component(component: &[u8]) -> bool {
    let windows = cfg!(windows);
    !component.is_empty()
        && component != b"."
        && component != b".."
        && component.split(|&b| b == b'\\').all(|piece| {
            !is_dotgit(piece)
                && (!windows || !(piece.is_empty() || piece == b"." || piece == b".."))
        })
}

/// The offset of the first NUL in `d` (a seam: a proof replaces memchr's scan, which
/// CBMC cannot model).
fn nul_at(d: &[u8]) -> Option<usize> {
    memchr(0, d)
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

/// Decodes one index layout into NUL-terminated, sorted raw paths.
pub(super) fn decode(input: &[u8], hash_len: usize) -> Result<Vec<u8>, Error> {
    let corrupt = Error::Corrupt("index entry or extension framing");
    let data = input
        .get(..input.len().checked_sub(hash_len).ok_or(corrupt)?)
        .ok_or(corrupt)?;
    if data.get(..4) != Some(b"DIRC") {
        return Err(Error::Corrupt("index signature"));
    }
    let version = be32(data, 4).ok_or(corrupt)?;
    if !(2..=4).contains(&version) {
        return Err(Error::Unsupported("index version"));
    }
    let count = be32(data, 8).ok_or(corrupt)? as usize;
    let flags_at = 40 + hash_len;
    let mut pos = 12;
    if count > (data.len() - pos) / (flags_at + 2) {
        return Err(corrupt);
    }
    let mut path = Vec::new();
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut last = 0..0;
    let mut empty_name = false;
    let budget = data
        .len()
        .saturating_mul(MAX_EXPANSION)
        .min(u32::MAX as usize);

    for _ in 0..count {
        let start = pos;
        let mode = be32(data, start + 24).ok_or(corrupt)?;
        let flags = be16(data, start + flags_at).ok_or(corrupt)?;
        pos = start + flags_at + 2;
        let mut skip = false;
        if version >= 3 && flags & EXTENDED != 0 {
            skip = be16(data, pos).ok_or(corrupt)? & SKIP_WORKTREE != 0;
            pos += 2;
        }
        let name = if version == 4 {
            let (strip, width) = varint(data.get(pos..).ok_or(corrupt)?).ok_or(corrupt)?;
            pos += width;
            let len = nul_at(data.get(pos..).ok_or(corrupt)?).ok_or(corrupt)?;
            path.truncate(path.len().checked_sub(strip).ok_or(corrupt)?);
            path.extend_from_slice(&data[pos..pos + len]);
            pos += len + 1;
            path.as_slice()
        } else {
            let len = nul_at(data.get(pos..).ok_or(corrupt)?).ok_or(corrupt)?;
            let end = pos + len;
            let name = &data[pos..end];
            pos = start + ((end - start + 8) & !7);
            if data.get(end..pos).ok_or(corrupt)?.iter().any(|&b| b != 0) {
                return Err(corrupt);
            }
            name
        };
        // Split-index replacement entries can have empty names. Check the
        // extensions before deciding whether an empty name is corruption.
        if name.is_empty() {
            empty_name = true;
            continue;
        }
        // Git refuses to load an index holding such a path, so the whole index
        // is corrupt, not just the entry. A sparse directory's name ends in the
        // one slash it may have. Checked before any entry is skipped.
        let kind = mode & 0o170_000;
        let checked = if kind == MODE_DIR {
            name.strip_suffix(b"/").unwrap_or(name)
        } else {
            name
        };
        if !is_safe(checked) {
            return Err(Error::Corrupt("forbidden index path"));
        }
        if skip || kind == MODE_DIR || kind == MODE_GITLINK || name.len() > MAX_PATH {
            continue;
        }
        // Repeated paths represent stages of an unmerged entry.
        match name.cmp(&out[last.clone()]) {
            std::cmp::Ordering::Less => return Err(Error::Corrupt("unsorted index paths")),
            std::cmp::Ordering::Equal => continue,
            std::cmp::Ordering::Greater => {}
        }
        if name.len() + 1 > budget - out.len() {
            return Err(Error::Corrupt("index path expansion"));
        }
        last = out.len()..out.len() + name.len();
        out.extend_from_slice(name);
        out.push(0);
    }

    // Sparse directories were skipped above. Other required layouts are unknown.
    while pos < data.len() {
        let sig = data.get(pos..pos + 4).ok_or(corrupt)?;
        if !sig[0].is_ascii_uppercase() && sig != b"sdir" {
            return Err(Error::Unsupported("required index extension"));
        }
        let size = be32(data, pos + 4).ok_or(corrupt)? as usize;
        pos = pos
            .checked_add(8)
            .and_then(|pos| pos.checked_add(size))
            .ok_or(corrupt)?;
    }
    if pos != data.len() {
        return Err(corrupt);
    }
    if empty_name {
        return Err(Error::Corrupt("empty index path"));
    }
    Ok(out)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::repo::object_format_sha256;
    use super::{
        EXTENDED, MAX_EXPANSION, MODE_DIR, MODE_GITLINK, SKIP_WORKTREE, decode, is_safe, varint,
    };
    use crate::cli::find::Error;

    /// A v2 index of sorted paths with a zero SHA-1 trailer.
    pub(in super::super) fn test_index(paths: &[&str]) -> Vec<u8> {
        let mut data = header(2, paths.len() as u32);
        for path in paths {
            data.extend(v2_entry(path.as_bytes(), 0o100_644, 0));
        }
        sealed(&data)
    }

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

    fn v2_entry(path: &[u8], mode: u32, stage: u16) -> Vec<u8> {
        let mut e = stat(mode, stage, path.len());
        e.extend(path);
        let padded = (e.len() + 8) & !7;
        e.resize(padded, 0);
        e
    }

    /// `d` with its (unchecked) SHA-1 trailer.
    fn sealed(d: &[u8]) -> Vec<u8> {
        [d, &[0u8; 20]].concat()
    }

    fn read(d: &[u8]) -> Vec<String> {
        let out = String::from_utf8(decode(&sealed(d), 20).unwrap()).unwrap();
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
            d.extend(v2_entry(p.as_bytes(), mode, stage));
        }
        assert_eq!(read(&d), ["a.rs", "conflict", "src/lib.rs"]);
    }

    fn one(path: &[u8], mode: u32) -> Result<Vec<u8>, Error> {
        let mut d = header(2, 1);
        d.extend(v2_entry(path, mode, 0));
        decode(&sealed(&d), 20)
    }

    /// Every path git's `verify_path` refuses makes the whole index corrupt,
    /// wherever in the index it sits and whatever its mode.
    #[test]
    fn unsafe_paths_are_corrupt() {
        let unsafe_paths: [&[u8]; 23] = [
            b"/abs",
            b"dir/",
            b"a//b",
            b"./a",
            b"a/./b",
            b"a/.",
            b"..",
            b"a/../b",
            b".git",
            b".git/config",
            b"a/.GIT/hooks/x",
            b".Git",
            b".git ",
            b".git.",
            b".git. .",
            b"a/.git /x",
            b".git::$INDEX_ALLOCATION/x",
            b"git~1/x",
            b"GIT~1.",
            b".g\xe2\x80\x8cit/x",
            b"\xef\xbb\xbf.git",
            b".git\xe2\x80\xaa/x",
            b"sub\\.git\\hooks",
        ];
        // Separators and drives are the target's: these are only unsafe on Windows.
        let windows_only: &[&[u8]] = &[b"a\\..\\b", b"a\\\\b", b"a\\", b"C:notes", b"z:"];
        let unsafe_paths = unsafe_paths
            .into_iter()
            .chain(windows_only.iter().copied().filter(|_| cfg!(windows)));
        for path in unsafe_paths {
            for mode in [0o100_644, MODE_GITLINK, 0o120_000] {
                let corrupt = Err(Error::Corrupt("forbidden index path"));
                assert_eq!(
                    one(path, mode),
                    corrupt,
                    "{:?}",
                    String::from_utf8_lossy(path)
                );
            }
            // Behind good entries, and for a skipped sparse directory.
            let mut d = header(2, 2);
            d.extend(v2_entry(b"a", 0o100_644, 0));
            d.extend(v2_entry(path, 0o100_644, 0));
            assert!(decode(&sealed(&d), 20).is_err(), "{path:?} after a");
        }
        assert!(one(b".git/", MODE_DIR).is_err(), "sparse dir named .git");
        assert!(one(b"/", MODE_DIR).is_err(), "sparse dir without a name");
    }

    /// Names that only look like the dangerous ones are fine.
    #[test]
    fn lookalike_paths_are_kept() {
        for path in [
            ".gitignore",
            ".gitmodules",
            ".github/ci.yml",
            "a.git/b",
            "dot.git",
            "git~2",
            "git~10",
            "..a",
            "a..",
            "...",
            ".git-hooks/x",
            ".gi\u{307}t",
            "gits/.git x",
        ] {
            assert_eq!(
                one(path.as_bytes(), 0o100_644).unwrap(),
                [path.as_bytes(), b"\0"].concat(),
                "{path:?}"
            );
        }
        assert_eq!(one(b"sparse/", MODE_DIR).unwrap(), b"");
        if !cfg!(windows) {
            // Backslash is a name byte off Windows, and `C:` is no drive.
            for path in [&b"a\\b"[..], b"foo\\", b"a\\..\\b", b"C:notes"] {
                assert_eq!(
                    one(path, 0o100_644).unwrap(),
                    [path, b"\0"].concat(),
                    "{:?}",
                    String::from_utf8_lossy(path)
                );
            }
        }
        assert!(is_safe(b"a/b.rs") && !is_safe(b""));
    }

    /// A submodule is a commit: it is not listed, and the files around it are.
    #[test]
    fn submodules_are_not_files() {
        let mut d = header(2, 4);
        for (path, mode) in [
            ("a.rs", 0o100_644),
            ("sub", MODE_GITLINK),
            ("sub-x/f", 0o100_644),
            ("z", MODE_GITLINK),
        ] {
            d.extend(v2_entry(path.as_bytes(), mode, 0));
        }
        assert_eq!(read(&d), ["a.rs", "sub-x/f"]);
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
        assert_eq!(read(&d), ["src/a.rs", "src/b.rs", "tests/c.rs"]);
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

            let out = decode(&d, sha_len).expect("valid");
            assert_eq!(out, b"kept.rs\0t-intent.rs\0", "sha {sha_len}");
        }
    }

    #[test]
    fn split_index_and_long_names_and_extensions() {
        let mut d = header(2, 2);
        d.extend(v2_entry("a.rs".as_bytes(), 0o100_644, 0));
        // A name longer than the 12-bit length field still ends at its NUL.
        let long = format!("{}f", "d/".repeat(2100));
        d.extend(v2_entry(long.as_bytes(), 0o100_644, 0));
        let mut plain = d.clone();
        // An unrelated extension (cache tree) is skipped over.
        plain.extend(b"TREE");
        plain.extend(3u32.to_be_bytes());
        plain.extend([1, 2, 3]);
        assert_eq!(read(&plain), ["a.rs"], "over MAX_PATH skipped");

        for (sig, what) in [(b"link", "split index"), (b"zzzz", "unknown required")] {
            let mut ext = d.clone();
            ext.extend(sig);
            ext.extend(20u32.to_be_bytes());
            ext.extend([0u8; 20]);
            assert!(decode(&sealed(&ext), 20).is_err(), "{what}");
        }
        // Framing: an extension past the checksum, or bytes left over.
        let mut long = d.clone();
        long.extend(b"TREE");
        long.extend(30u32.to_be_bytes());
        long.extend([0u8; 20]);
        assert!(decode(&sealed(&long), 20).is_err(), "overlong");
        let mut tail = d;
        tail.extend([0u8; 3]);
        assert!(decode(&sealed(&tail), 20).is_err(), "trailing bytes");
    }

    #[test]
    fn v4_long_path_is_skipped_not_fatal() {
        let long = format!("{}f", "d/".repeat(2100));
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
        assert_eq!(read(&d), ["a.rs", "b.rs"]);
    }

    #[test]
    fn unsorted_entries_are_malformed() {
        let mut d = header(2, 2);
        d.extend(v2_entry("b.rs".as_bytes(), 0o100_644, 0));
        d.extend(v2_entry("a.rs".as_bytes(), 0o100_644, 0));

        assert!(decode(&sealed(&d), 20).is_err());
    }

    #[test]
    fn v4_expansion_is_bounded() {
        // Every entry keeps the previous path and adds a suffix. A wider
        // suffix reaches the same expansion limit in fewer Miri steps.
        let (n, width) = if cfg!(miri) { (80, 48) } else { (2500, 1) };
        let suffix = [b'a'; 48];
        let mut d = header(4, n);
        for _ in 0..n {
            d.extend(stat(0o100_644, 0, 0));
            d.push(0);
            d.extend_from_slice(&suffix[..width]);
            d.push(0);
        }

        assert!(decode(&d, 20).is_err());
        assert!(d.len() * MAX_EXPANSION < width * (1..=n as usize).sum::<usize>());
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
            valid.extend(v2_entry(p.as_bytes(), 0o100_644, 0));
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
        for round in 0..if cfg!(miri) { 9 } else { 20_000 } {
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

            for sha_len in [20, 32] {
                if let Ok(out) = decode(&d, sha_len) {
                    assert!(out.is_empty() || out.ends_with(&[0]), "{out:?}");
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
        assert!(decode(b"nope", 20).is_err());
        assert!(decode(&header(9, 0), 20).is_err());
        assert!(decode(&header(2, 0), 20).is_err(), "no checksum");
        assert!(decode(&sealed(&header(2, 0)), 20).is_ok());
        let mut d = header(2, 1);
        d.extend([0u8; 30]);
        assert!(decode(&d, 20).is_err(), "truncated entry");
    }
}

#[cfg(kani)]
mod verify {
    use super::{decode, is_dotgit, is_safe, is_safe_component, nul_at, varint};

    /// Any 6 bytes: the varint decoder never panics or overflows.
    #[kani::proof]
    #[kani::unwind(7)]
    fn varint_total() {
        let d: [u8; 6] = kani::any();
        if let Some((_, n)) = varint(&d) {
            assert!(n <= d.len(), "consumed past the input");
        }
    }

    /// `nul_at` without memchr's runtime CPU detection.
    fn nul_at_model(d: &[u8]) -> Option<usize> {
        d.iter().position(|&b| b == 0)
    }

    /// `is_safe` as any answer: its own proof below covers it, and the reader must be
    /// total whatever it says.
    fn is_safe_any(_: &[u8]) -> bool {
        kani::any()
    }

    /// One entry of arbitrary bytes after a valid header (no hash, so the entry's
    /// name has at most 5 bytes): the reader never panics.
    #[kani::proof]
    #[kani::unwind(8)]
    #[kani::solver(cadical)]
    #[kani::stub(nul_at, nul_at_model)]
    #[kani::stub(is_safe, is_safe_any)]
    fn read_index_total() {
        let mut d: [u8; 60] = kani::any();
        d[..4].copy_from_slice(b"DIRC");
        let version: u32 = kani::any();
        kani::assume((2..=4).contains(&version));
        d[4..8].copy_from_slice(&version.to_be_bytes());
        d[8..12].copy_from_slice(&1u32.to_be_bytes());

        let _ = decode(&d, 0);
    }

    /// `is_dotgit` as any answer: which names it refuses does not matter to the shape of
    /// the components `is_safe_component` accepts, and its UTF-8 and case folding are too
    /// much for CBMC to carry through the split.
    fn is_dotgit_any(_: &[u8]) -> bool {
        kani::any()
    }

    /// Any component of up to 4 bytes, whatever `is_dotgit` answers: one accepted is not
    /// empty, `.` or `..`, and (a path is accepted when every `/` component is) so an
    /// accepted path neither starts nor ends with a separator nor doubles one. On Windows
    /// a `\` separates too: no accepted component starts or ends with one or doubles one.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::solver(cadical)]
    #[kani::stub(is_dotgit, is_dotgit_any)]
    fn safe_paths_have_no_empty_component() {
        let d: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= d.len());
        let component = &d[..len];
        if is_safe_component(component) {
            assert!(!component.is_empty() && component != b"." && component != b"..");
            if cfg!(windows) {
                let sep = |b: &u8| *b == b'\\';
                assert!(!component.first().is_some_and(sep) && !component.last().is_some_and(sep));
                assert!(!component.windows(2).any(|w| sep(&w[0]) && sep(&w[1])));
            }
        }
    }
}
