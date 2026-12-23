//! `.git/index` reading (format versions 2–4, SHA-1 and SHA-256 layouts).
//!
//! Layout (git `Documentation/gitformat-index.txt`): `DIRC`, version, entry
//! count, then entries sorted by path. Each entry is 40 bytes of stat data,
//! the object hash, 16-bit flags, an extra 16-bit word when the extended flag
//! is set (v3+), then the path: NUL-padded to 8 bytes in v2/v3,
//! prefix-compressed against the previous path in v4. Extensions follow, then
//! the trailing checksum (stripped, not verified).
//!
//! Every read is bounds-checked; arbitrary bytes give a listing or an
//! [`IndexError`], never a panic.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Object hash of a repository: decides the index entry layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Hash {
    /// SHA-1, 20 bytes (git's default).
    #[default]
    Sha1,
    /// SHA-256, 32 bytes (`extensions.objectFormat = sha256`).
    Sha256,
}

impl Hash {
    /// Bytes of one object id.
    pub const fn id_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }
}

/// Extended flag (bit 14 of the entry flags).
pub(crate) const EXTENDED: u16 = 0x4000;
/// Extended flag word (v3+): sparse checkout left the file out of the work tree.
pub(crate) const SKIP_WORKTREE: u16 = 0x4000;
/// Extended flag word (v3+): `git add -N` (kept: the file is in the work tree).
#[cfg(any(test, feature = "testing"))]
pub(crate) const INTENT_TO_ADD: u16 = 0x2000;
/// Longest path kept (git itself refuses longer ones on most systems).
pub const MAX_PATH: usize = 4096;
/// Largest index accepted (git's own indexes stay far below this). The
/// caller should check the file size before reading it.
pub const MAX_INDEX_BYTES: usize = 256 << 20;
/// Bound on listed bytes per index byte: v4 prefix compression shrinks real
/// paths a few times, never this much, so a hostile index cannot blow up memory.
pub(crate) const MAX_EXPANSION: usize = 16;
/// Sparse-index directory entry (`S_IFDIR`): folders are derived instead.
pub(crate) const MODE_DIR: u32 = 0o040_000;
const MODE_TYPE: u32 = 0o170_000;

/// Why an index was refused. A refused reload should keep the previous listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexError {
    /// Larger than [`MAX_INDEX_BYTES`].
    TooLarge,
    /// Shorter than its header and checksum.
    Truncated,
    /// Does not start with `DIRC`.
    Signature,
    /// A version other than 2, 3 or 4.
    Version(u32),
    /// An entry runs past the end of the data.
    Entry {
        /// Zero-based entry number.
        at: u32,
    },
    /// Paths not in ascending byte order (consumers binary-search them).
    Unsorted {
        /// Zero-based entry number.
        at: u32,
    },
    /// More listed bytes than `MAX_EXPANSION` per input byte (hostile v4).
    Expansion,
    /// A split index (`link` extension, `core.splitIndex`): most entries are
    /// in a shared file this does not read.
    SplitIndex,
    /// A required extension (lowercase first letter) not known here.
    Extension([u8; 4]),
    /// Extensions do not end exactly at the checksum.
    Framing,
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "index larger than {MAX_INDEX_BYTES} bytes"),
            Self::Truncated => f.write_str("index shorter than its header"),
            Self::Signature => f.write_str("not a git index (no DIRC signature)"),
            Self::Version(v) => write!(f, "unsupported index version {v}"),
            Self::Entry { at } => write!(f, "index entry {at} is truncated"),
            Self::Unsorted { at } => write!(f, "index entry {at} is out of order"),
            Self::Expansion => f.write_str("index paths expand past the size bound"),
            Self::SplitIndex => f.write_str("split index (core.splitIndex) is not supported"),
            Self::Extension(sig) => {
                write!(
                    f,
                    "unknown required index extension {:?}",
                    String::from_utf8_lossy(sig)
                )
            }
            Self::Framing => f.write_str("index extensions do not end at the checksum"),
        }
    }
}

impl core::error::Error for IndexError {}

fn be16(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..)?.first_chunk().copied().map(u16::from_be_bytes)
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..)?.first_chunk().copied().map(u32::from_be_bytes)
}

fn nul(d: &[u8]) -> Option<usize> {
    let name = core::ffi::CStr::from_bytes_until_nul(d).ok()?;
    Some(name.count_bytes())
}

/// v4 path-strip count: git's offset varint (each continuation adds one
/// before shifting, so encodings are unique). `(value, bytes used)`.
pub(crate) fn varint(d: &[u8]) -> Option<(usize, usize)> {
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

/// One parsed entry header: what decides whether its path is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) mode: u32,
    pub(crate) skip_worktree: bool,
    /// Where the name (v4: the strip varint) starts.
    pub(crate) name_at: usize,
}

/// The fixed part of the entry at `start`: stat data, hash, flags and the
/// optional extended flag word.
pub(crate) fn head(d: &[u8], start: usize, version: u32, sha_len: usize) -> Option<Head> {
    let flags_at = start.checked_add(40 + sha_len)?;
    let mode = be32(d, start.checked_add(24)?)?;
    let flags = be16(d, flags_at)?;
    let mut name_at = flags_at + 2;
    let mut skip_worktree = false;
    if version >= 3 && flags & EXTENDED != 0 {
        skip_worktree = be16(d, name_at)? & SKIP_WORKTREE != 0;
        name_at += 2;
    }
    Some(Head {
        mode,
        skip_worktree,
        name_at,
    })
}

/// The checksum-stripped data, version and entry count.
pub(crate) fn header(data: &[u8], sha_len: usize) -> Result<(&[u8], u32, u32), IndexError> {
    if data.len() > MAX_INDEX_BYTES {
        return Err(IndexError::TooLarge);
    }
    // Entries and extensions fill exactly what precedes the trailing checksum.
    let d = data
        .len()
        .checked_sub(sha_len)
        .map_or(&[][..], |n| &data[..n]);
    if d.len() < 12 {
        return Err(IndexError::Truncated);
    }
    if &d[..4] != b"DIRC" {
        return Err(IndexError::Signature);
    }
    let version = be32(d, 4).ok_or(IndexError::Truncated)?;
    if !(2..=4).contains(&version) {
        return Err(IndexError::Version(version));
    }
    let count = be32(d, 8).ok_or(IndexError::Truncated)?;
    Ok((d, version, count))
}

/// Append each indexed path under `prefix` (with the prefix removed) to `out`,
/// `\0`-terminated, in index order. Unmerged entries (stages 1–3 of one path)
/// appear once; non-UTF-8 paths, paths over [`MAX_PATH`], sparse-index
/// directories and files sparse checkout left out are skipped.
///
/// On error `out` may hold a partial listing; callers discard it.
pub(crate) fn read_index(
    data: &[u8],
    hash: Hash,
    prefix: &str,
    out: &mut String,
) -> Result<(), IndexError> {
    let (d, version, count) = header(data, hash.id_len())?;
    let sha_len = hash.id_len();
    let mut pos = 12;
    // v4 paths are deltas against the previous one.
    let mut path: Vec<u8> = Vec::new();
    let mut last_kept: Option<(usize, usize)> = None;
    // Listed bytes: a bounded multiple of the input, and offsets that fit the
    // `u32` in each entry.
    let budget = d.len().saturating_mul(MAX_EXPANSION).min(u32::MAX as usize);
    for at in 0..count {
        let bad = IndexError::Entry { at };
        let start = pos;
        let h = head(d, start, version, sha_len).ok_or(bad)?;
        pos = h.name_at;
        let name: &[u8] = if version == 4 {
            pos = v4_name(d, pos, &mut path).ok_or(bad)?;
            &path
        } else {
            let (len, next) = v2_name(d, start, pos).ok_or(bad)?;
            let name = &d[pos..pos + len];
            pos = next;
            name
        };
        if h.skip_worktree || h.mode & MODE_TYPE == MODE_DIR || name.len() > MAX_PATH {
            continue;
        }
        let Some(rel) = name.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        let Ok(rel) = core::str::from_utf8(rel) else {
            continue;
        };
        if let Some((s, e)) = last_kept {
            match rel.cmp(&out[s..e]) {
                core::cmp::Ordering::Greater => {}
                // Unmerged stages of one path.
                core::cmp::Ordering::Equal => continue,
                core::cmp::Ordering::Less => return Err(IndexError::Unsorted { at }),
            }
        }
        if out.len() + rel.len() + 1 > budget {
            return Err(IndexError::Expansion);
        }
        let s = out.len();
        out.push_str(rel);
        last_kept = Some((s, out.len()));
        out.push('\0');
    }
    extensions(d, pos)
}

/// A v2/v3 name at `pos` in the entry at `start`: its length and where the
/// next entry starts. The 12-bit length field is ignored (longer names end at
/// their NUL); 1–8 NULs pad the entry to a multiple of 8 bytes.
pub(crate) fn v2_name(d: &[u8], start: usize, pos: usize) -> Option<(usize, usize)> {
    let len = nul(d.get(pos..)?)?;
    let used = pos.checked_sub(start)?.checked_add(len)?.checked_add(8)? & !7;
    Some((len, start.checked_add(used)?))
}

/// A v4 name at `pos`: strip that many bytes off `path`, append the
/// NUL-terminated suffix; where the next entry starts. At most the input's
/// own bytes are added; a path over `MAX_PATH` is skipped by the caller like
/// in v2/v3, and the deltas after it still apply.
pub(crate) fn v4_name(d: &[u8], pos: usize, path: &mut Vec<u8>) -> Option<usize> {
    let (strip, n) = varint(d.get(pos..)?)?;
    let at = pos + n;
    let rest = d.get(at..)?;
    let len = nul(rest)?;
    path.truncate(path.len().checked_sub(strip)?);
    path.extend_from_slice(&rest[..len]);
    Some(at + len + 1)
}

/// Extensions (signature, size, body) from `pos` to the end of `d`. One whose
/// signature does not start with `A`–`Z` is required: `link` (a split index)
/// or one unknown here changes what the entries mean; `sdir` only marks the
/// sparse directory entries the reader skips.
pub(crate) fn extensions(d: &[u8], mut pos: usize) -> Result<(), IndexError> {
    while pos < d.len() {
        let sig = d.get(pos..pos + 4).ok_or(IndexError::Framing)?;
        let sig = [sig[0], sig[1], sig[2], sig[3]];
        if &sig == b"link" {
            return Err(IndexError::SplitIndex);
        }
        if !sig[0].is_ascii_uppercase() && &sig != b"sdir" {
            return Err(IndexError::Extension(sig));
        }
        let size = be32(d, pos + 4).ok_or(IndexError::Framing)? as usize;
        pos = pos
            .checked_add(8)
            .and_then(|p| p.checked_add(size))
            .ok_or(IndexError::Framing)?;
    }
    if pos == d.len() {
        Ok(())
    } else {
        Err(IndexError::Framing)
    }
}
