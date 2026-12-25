use alloc::string::String;

/// Builds one JSON document. Values place the comma before them themselves,
/// from what was written last.
#[derive(Clone, Debug, Default)]
pub struct Writer(String);

impl Writer {
    /// A writer with room for `n` bytes.
    pub fn with_capacity(n: usize) -> Self {
        Self(String::with_capacity(n))
    }

    /// The document.
    pub fn finish(self) -> String {
        self.0
    }

    /// How many bytes it has so far.
    pub fn written(&self) -> usize {
        self.0.len()
    }

    /// Text that goes in as it is: brackets, keys, commas (the derives merge
    /// all of these they can).
    pub fn lit(&mut self, text: &str) {
        self.0.push_str(text);
    }

    /// A comma, if a value or member came just before.
    pub fn comma(&mut self) {
        if !matches!(
            self.0.as_bytes().last(),
            None | Some(b'{' | b'[' | b':' | b',')
        ) {
            self.0.push(',');
        }
    }

    /// A value that is JSON already.
    pub fn raw(&mut self, json: &str) {
        self.comma();
        self.0.push_str(json);
    }

    /// A string value.
    pub fn string(&mut self, s: &str) {
        self.comma();
        self.0.push('"');
        let mut rest = s;
        loop {
            // Everything up to a byte that needs escaping goes in at once.
            let n = plain(rest.as_bytes());
            self.0.push_str(&rest[..n]);
            let Some(&b) = rest.as_bytes().get(n) else {
                break;
            };
            rest = &rest[n + 1..];
            self.0.push_str(match b {
                b'"' => "\\\"",
                b'\\' => "\\\\",
                b'\n' => "\\n",
                b'\r' => "\\r",
                b'\t' => "\\t",
                ..0x10 => "\\u000",
                _ => "\\u001",
            });
            if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') {
                self.0
                    .push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
            }
        }
        self.0.push('"');
    }

    /// A string value: `prefix` (nothing in it to escape), then `data` in
    /// Base64.
    pub fn base64(&mut self, prefix: &str, data: &[u8]) {
        self.comma();
        self.0
            .reserve(prefix.len() + data.len().div_ceil(3) * 4 + 2);
        self.0.push('"');
        self.0.push_str(prefix);
        for group in data.chunks(3) {
            for c in base64(group) {
                self.0.push(char::from(c));
            }
        }
        self.0.push('"');
    }
}

/// One to three bytes as four Base64 digits, padded.
pub(crate) fn base64(group: &[u8]) -> [u8; 4] {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let at = |i: usize| u32::from(group.get(i).copied().unwrap_or(0));
    let bits = at(0) << 16 | at(1) << 8 | at(2);
    core::array::from_fn(|i| {
        if i > group.len() {
            b'='
        } else {
            DIGITS[(bits >> (18 - 6 * i)) as usize & 63]
        }
    })
}

/// How many bytes at the start of `s` stand for themselves inside a string
/// literal: up to the first quote, backslash or control byte.
pub(crate) fn plain(s: &[u8]) -> usize {
    if cfg!(kani) {
        // Proven equal, and small enough to reason about inside other proofs.
        return s.iter().position(|&b| special(b)).unwrap_or(s.len());
    }
    plain_words(s)
}

pub(crate) fn special(b: u8) -> bool {
    b < 0x20 || b == b'"' || b == b'\\'
}

/// [`plain`], eight bytes at a time.
pub(crate) fn plain_words(s: &[u8]) -> usize {
    const ONES: u64 = u64::MAX / 255;
    const HIGH: u64 = ONES << 7;
    // The high bit of each byte below `n` (`n` ≤ 128); bytes above the first
    // such byte may be marked wrongly, the first never is.
    let below = |x: u64, n: u8| x.wrapping_sub(ONES * u64::from(n)) & !x & HIGH;
    let (words, tail) = s.as_chunks::<8>();
    for (i, w) in words.iter().enumerate() {
        let x = u64::from_le_bytes(*w);
        let hit = below(x, 0x20)
            | below(x ^ (ONES * u64::from(b'"')), 1)
            | below(x ^ (ONES * u64::from(b'\\')), 1);
        if hit != 0 {
            return i * 8 + hit.trailing_zeros() as usize / 8;
        }
    }
    s.len() - tail.len() + tail.iter().position(|&b| special(b)).unwrap_or(tail.len())
}
