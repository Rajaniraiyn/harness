//! Windows VT-input probe (pure, compiled everywhere so it is tested on
//! every host): after `CSI ? 9001 $ p CSI c` the console host answers
//! DECRPM `CSI ? 9001 ; v $ y` (if it knows the mode) and DA1 `CSI ? … c`
//! (always). `v` = 1 or 3 confirms win32-input-mode; any other value, or DA1
//! first, refuses it.

/// What the bytes read so far say about the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// No answer yet.
    Pending,
    /// win32-input-mode is on: keep VT input.
    Confirmed,
    /// Not supported: back to plain console records.
    Refused,
}

/// Scan `bytes` (everything read since the probe was written) for the replies.
pub(crate) fn scan(bytes: &[u8]) -> Verdict {
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] != 0x1b || bytes[i + 1] != b'[' || bytes[i + 2] != b'?' {
            i += 1;
            continue;
        }
        let mut j = i + 3;
        // Up to two numeric parameters; saturating so huge numbers stay finite.
        let mut params = [0u32; 2];
        let mut n = 0usize;
        while j < bytes.len() {
            match bytes[j] {
                d @ b'0'..=b'9' => {
                    if n < params.len() {
                        params[n] = params[n]
                            .saturating_mul(10)
                            .saturating_add(u32::from(d - b'0'));
                    }
                }
                b';' => {
                    n += 1;
                }
                _ => break,
            }
            j += 1;
        }
        match bytes.get(j) {
            // Unfinished reply: wait for the rest.
            None => return Verdict::Pending,
            Some(b'c') => return Verdict::Refused,
            Some(b'$') => match bytes.get(j + 1) {
                None => return Verdict::Pending,
                Some(b'y') if n == 1 && params[0] == ansi::Mode::Win32Input as u32 => {
                    return if matches!(params[1], 1 | 3) {
                        Verdict::Confirmed
                    } else {
                        Verdict::Refused
                    };
                }
                Some(_) => {}
            },
            Some(_) => {}
        }
        i = j.max(i + 1);
    }
    Verdict::Pending
}

/// How many of `wide`'s units one console write of at most `max` units
/// takes, never splitting a surrogate pair (`max` ≥ 2).
pub(crate) fn chunk_end(wide: &[u16], max: usize) -> usize {
    let n = wide.len().min(max);
    if n < wide.len() && n > 1 && (0xD800..0xDC00).contains(&wide[n - 1]) {
        n - 1
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::{Verdict, chunk_end, scan};

    #[test]
    fn chunks_keep_pairs() {
        let s: Vec<u16> = "a😀b😀".encode_utf16().collect();
        assert_eq!(chunk_end(&s, 2), 1, "high half stays with its low half");
        assert_eq!(chunk_end(&s, 3), 3);
        assert_eq!(chunk_end(&s, 100), s.len());
        // Chunking reassembles the same text for every chunk size.
        for max in 2..8 {
            let mut rest = &s[..];
            let mut out = String::new();
            while !rest.is_empty() {
                let n = chunk_end(rest, max);
                assert!(n > 0, "progress");
                out.push_str(&String::from_utf16(&rest[..n]).expect("no split pair"));
                rest = &rest[n..];
            }
            assert_eq!(out, "a😀b😀");
        }
    }

    #[test]
    fn replies() {
        assert_eq!(scan(b""), Verdict::Pending);
        assert_eq!(scan(b"ab\x1b[?9001;1$y\x1b[?1;0c"), Verdict::Confirmed);
        assert_eq!(scan(b"\x1b[?9001;3$y"), Verdict::Confirmed);
        assert_eq!(scan(b"\x1b[?9001;2$y"), Verdict::Refused);
        assert_eq!(scan(b"\x1b[?9001;0$y"), Verdict::Refused);
        assert_eq!(scan(b"\x1b[?61;4c"), Verdict::Refused);
        assert_eq!(scan(b"\x1b[?9001;1"), Verdict::Pending);
        assert_eq!(scan(b"\x1b[?9001;1$"), Verdict::Pending);
        // Another mode's report is skipped.
        assert_eq!(scan(b"\x1b[?2004;1$y"), Verdict::Pending);
        assert_eq!(scan(b"\x1b[?2004;1$y\x1b[?9001;1$y"), Verdict::Confirmed);
        // Keys typed before the reply (win32-input-mode records) don't matter.
        assert_eq!(
            scan(b"\x1b[65;30;97;1;0;1_\x1b[?9001;1$y"),
            Verdict::Confirmed
        );
    }

    /// Every input up to 4 bytes over the structural alphabet, and every split
    /// of the confirm reply: no panic, and a prefix of a reply is `Pending`.
    #[test]
    fn total_and_prefix_pending() {
        let alphabet = b"\x1b[?9;1$yc";
        let mut buf = Vec::new();
        for len in 0..=4u32 {
            for mut k in 0..(alphabet.len() as u32).pow(len) {
                buf.clear();
                for _ in 0..len {
                    buf.push(alphabet[(k % alphabet.len() as u32) as usize]);
                    k /= alphabet.len() as u32;
                }
                let _ = scan(&buf);
            }
        }
        let reply = b"\x1b[?9001;1$y";
        for cut in 0..reply.len() {
            assert_eq!(scan(&reply[..cut]), Verdict::Pending, "prefix {cut}");
        }
    }
}
