//! Byte search: arch SIMD when available, else SWAR, else scalar.

/// Find the first `needle` in `hay`, or `None`.
#[inline]
pub(crate) fn find_byte(hay: &[u8], needle: u8) -> Option<usize> {
    if hay.is_empty() {
        return None;
    }
    // Short inputs: scalar wins (setup cost dominates).
    if hay.len() < 16 {
        return hay.iter().position(|&b| b == needle);
    }

    // SIMD is unsupported under Kani and slow under MIRI — use portable SWAR.
    #[cfg(any(kani, miri))]
    {
        return find_byte_swar(hay, needle);
    }

    #[cfg(all(
        not(any(kani, miri)),
        target_arch = "aarch64",
        target_feature = "neon"
    ))]
    {
        // SAFETY: neon enabled for this target (`target_feature = "neon"`).
        unsafe { find_byte_neon(hay, needle) }
    }

    #[cfg(all(
        not(any(kani, miri)),
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ))]
    {
        // SAFETY: sse2 enabled for this target.
        unsafe { find_byte_sse2(hay, needle) }
    }

    #[cfg(all(
        not(any(kani, miri)),
        not(any(
            all(target_arch = "aarch64", target_feature = "neon"),
            all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            )
        ))
    ))]
    {
        find_byte_swar(hay, needle)
    }
}

/// `true` if every byte is ASCII whitespace (`\t` `\n` `\r` space).
#[inline]
pub(crate) fn is_ascii_whitespace_bytes(hay: &[u8]) -> bool {
    hay.iter()
        .all(|&b| matches!(b, b'\t' | b'\n' | b'\r' | b' '))
}

// —— SWAR ————————————————————————————————————————————————————————————

#[inline]
#[cfg(any(
    test,
    kani,
    miri,
    not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        )
    ))
))]
fn splat_usize(byte: u8) -> usize {
    usize::from_ne_bytes([byte; std::mem::size_of::<usize>()])
}

/// Portable parallel byte search (fallback + harness oracle).
#[inline]
#[cfg(any(
    test,
    kani,
    miri,
    not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        )
    ))
))]
fn find_byte_swar(hay: &[u8], needle: u8) -> Option<usize> {
    const USIZE_BYTES: usize = std::mem::size_of::<usize>();
    // SAFETY: `align_to::<usize>` on a `&[u8]` is always sound.
    let (head, body, tail) = unsafe { hay.align_to::<usize>() };
    if let Some(i) = head.iter().position(|&b| b == needle) {
        return Some(i);
    }
    let n = splat_usize(needle);
    let ones = splat_usize(0x01);
    let highs = splat_usize(0x80);
    for (word_i, &word) in body.iter().enumerate() {
        let v = word ^ n;
        let has = v.wrapping_sub(ones) & !v & highs;
        if has != 0 {
            let base = head.len() + word_i * USIZE_BYTES;
            let bytes = word.to_ne_bytes();
            for (off, &b) in bytes.iter().enumerate() {
                if b == needle {
                    return Some(base + off);
                }
            }
        }
    }
    tail.iter()
        .position(|&b| b == needle)
        .map(|i| head.len() + body.len() * USIZE_BYTES + i)
}

// —— aarch64 NEON ————————————————————————————————————————————————————

/// # Safety
/// Caller must ensure the `neon` target feature is available (gated by `cfg`).
#[cfg(all(
    not(any(kani, miri)),
    target_arch = "aarch64",
    target_feature = "neon"
))]
#[target_feature(enable = "neon")]
unsafe fn find_byte_neon(hay: &[u8], needle: u8) -> Option<usize> {
    use std::arch::aarch64::{
        vceqq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vreinterpret_u64_u8, vreinterpretq_u16_u8,
        vshrn_n_u16,
    };

    let n = hay.len();
    let needle_v = vdupq_n_u8(needle);
    let mut i = 0usize;

    while i + 16 <= n {
        // SAFETY: `i + 16 <= n`; unaligned load is valid on aarch64.
        let ptr = unsafe { hay.as_ptr().add(i) };
        // SAFETY: `ptr` points at ≥16 readable bytes in `hay`.
        let chunk = unsafe { vld1q_u8(ptr) };
        let eq = vceqq_u8(chunk, needle_v);
        let mask = vshrn_n_u16(vreinterpretq_u16_u8(eq), 4);
        let m = vget_lane_u64(vreinterpret_u64_u8(mask), 0);
        if m != 0 {
            let lane = (m.trailing_zeros() as usize) / 4;
            return Some(i + lane);
        }
        i += 16;
    }

    hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
}

// —— x86 / x86_64 SSE2 ——————————————————————————————————————————————

/// # Safety
/// Caller must ensure the `sse2` target feature is available (gated by `cfg`).
#[cfg(all(
    not(any(kani, miri)),
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
#[target_feature(enable = "sse2")]
unsafe fn find_byte_sse2(hay: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };

    let n = hay.len();
    let needle_v = _mm_set1_epi8(needle as i8);
    let mut i = 0usize;

    while i + 16 <= n {
        // SAFETY: `i + 16 <= n`; pointer arithmetic within `hay`.
        let ptr = unsafe { hay.as_ptr().add(i) } as *const __m128i;
        // SAFETY: `loadu` allows unaligned addresses; ≥16 bytes readable.
        let chunk = unsafe { _mm_loadu_si128(ptr) };
        let eq = _mm_cmpeq_epi8(chunk, needle_v);
        let mask = _mm_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 16;
    }

    hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_first() {
        assert_eq!(find_byte(b"", b'a'), None);
        assert_eq!(find_byte(b"abc", b'b'), Some(1));
        assert_eq!(find_byte(b"abc", b'z'), None);
    }

    #[test]
    fn finds_across_vector_lanes() {
        let mut buf = vec![b'x'; 64];
        buf[0] = b'a';
        buf[17] = b'\n';
        buf[40] = b'\n';
        assert_eq!(find_byte(&buf, b'\n'), Some(17));
        assert_eq!(find_byte(&buf, b'a'), Some(0));
    }

    #[test]
    fn swar_matches_scalar() {
        let samples: &[&[u8]] = &[b"", b"\n", b"abc\ndef", b"0123456789abcdef\n", &[b'z'; 100]];
        for s in samples {
            for needle in [b'\n', b'a', b'z', 0u8] {
                let mut owned = s.to_vec();
                if needle == 0 {
                    owned.push(0);
                }
                assert_eq!(
                    find_byte_swar(&owned, needle),
                    owned.iter().position(|&b| b == needle),
                    "swar mismatch needle={needle} len={}",
                    owned.len()
                );
            }
        }
    }

    #[test]
    fn whitespace_probe() {
        assert!(is_ascii_whitespace_bytes(b" \t\r\n"));
        assert!(!is_ascii_whitespace_bytes(b" \tx"));
    }
}

#[cfg(kani)]
mod verify {
    use super::find_byte_swar;

    #[kani::proof]
    #[kani::unwind(16)]
    fn swar_eq_scalar_bounded() {
        // Keep ≤12 bytes: larger buffers explode CBMC on align_to/position.
        let mut buf = [0u8; 12];
        for b in &mut buf {
            *b = kani::any();
        }
        let needle: u8 = kani::any();
        assert!(find_byte_swar(&buf, needle) == buf.iter().position(|&b| b == needle));
    }
}
