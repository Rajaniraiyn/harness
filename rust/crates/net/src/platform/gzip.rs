//! gzip where the OS has no library for it: Windows. (`WinHTTP` unpacks
//! replies but packs no requests, and what else is in the system speaks
//! other formats.)

/// The remainders of all half bytes: CRC-32, lowest bit first. (Those of
/// whole bytes are 1 KB, for what is little beside finding the repeats.)
const CRC: [u32; 16] = {
    let mut table = [0; 16];
    let mut i = 0;
    while i < 16 {
        let (mut c, mut bit) = (i as u32, 0);
        while bit < 4 {
            c = c >> 1 ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let half = |c: u32| c >> 4 ^ CRC[(c & 15) as usize];
    !bytes.iter().fold(!0, |c, &b| half(half(c ^ u32::from(b))))
}

/// `body` as one gzip member, in the codes the format has ready: what a
/// conversation is full of is repeats, and a table of codes for each body
/// would be five times the program.
pub(crate) fn gzip(body: &[u8]) -> Vec<u8> {
    /// Deflate; no name, no time, made on whatever.
    const HEADER: [u8; 10] = [0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
    let mut to = Bits::new(HEADER.to_vec());
    deflate(body, &mut to);
    let mut out = to.end();
    // (The length is counted modulo 2³².)
    let end = [crc32(body), body.len() as u32].map(u32::to_le_bytes);
    out.extend(end.as_flattened());
    out
}

/// The longest repeat there is a code for, and the farthest back.
const LONGEST: usize = 258;
const FARTHEST: usize = 1 << 15;

/// What is written, bit by bit: one block, in the codes there are.
struct Bits {
    out: Vec<u8>,
    /// Not written yet: `count` bits, fewer than 32.
    held: u64,
    count: u32,
}

impl Bits {
    /// After `out`.
    fn new(out: Vec<u8>) -> Self {
        let (held, count) = (0b011, 3);
        Self { out, held, count }
    }

    /// The low `count` bits of `bits` (16 at most), the lowest first.
    fn put(&mut self, bits: u32, count: u32) {
        self.held |= u64::from(bits) << self.count;
        self.count += count;
        if self.count >= 32 {
            self.out.extend((self.held as u32).to_le_bytes());
            self.held >>= 32;
            self.count -= 32;
        }
    }

    /// All of it, in whole bytes.
    fn end(mut self) -> Vec<u8> {
        self.symbol(256);
        let left = self.held.to_le_bytes();
        self.out.extend(&left[..self.count.div_ceil(8) as usize]);
        self.out
    }

    /// A code, which goes highest bit first.
    fn code(&mut self, code: u32, count: u32) {
        self.put(code.reverse_bits() >> (32 - count), count);
    }

    /// A byte, or from 256 on the end or what a length starts with.
    fn symbol(&mut self, symbol: u32) {
        match symbol {
            0..144 => self.code(0x30 + symbol, 8),
            144..256 => self.code(0x190 - 144 + symbol, 9),
            256..280 => self.code(symbol - 256, 7),
            _ => self.code(symbol - 280 + 0xC0, 8),
        }
    }

    /// `long` bytes of what was `far` back.
    fn repeat(&mut self, long: usize, far: usize) {
        // A code is for a range, and each power of two has 2^`per` of them;
        // where in the range follows.
        let range = |n: u32, per: u32| {
            let extra = (n | 1).ilog2().saturating_sub(per);
            let code = (extra << per) + (n >> extra);
            (code, n & ((1 << extra) - 1), extra)
        };
        if long == LONGEST {
            self.symbol(285);
        } else {
            let (code, rest, extra) = range(long as u32 - 3, 2);
            self.symbol(257 + code);
            self.put(rest, extra);
        }
        let (code, rest, extra) = range(far as u32 - 1, 1);
        self.code(code, 5);
        self.put(rest, extra);
    }
}

/// How many bytes both begin with.
fn alike(a: &[u8], b: &[u8]) -> usize {
    let eights = a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0);
    let n = 8 * eights.take_while(|(a, b)| a == b).count();
    let rest = a[n..].iter().zip(&b[n..]);
    n + rest.take_while(|(a, b)| a == b).count()
}

/// Write `body`, a repeat wherever there is one.
fn deflate(body: &[u8], to: &mut Bits) {
    /// Bits of a hash.
    const HASH: u32 = 14;
    // The last two places of the four bytes with a hash. (Zero is none.)
    let mut seen = vec![[0u32; 2]; 1 << HASH];
    let four = |at: usize| {
        let bytes = body.get(at..)?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*bytes))
    };
    let mut at = 0;
    while at < body.len() {
        let (mut long, mut far) = (1, 0);
        if let Some(next) = four(at) {
            let hash = next.wrapping_mul(0x9E37_79B1) >> (32 - HASH);
            let places = &mut seen[hash as usize];
            let ahead = &body[at..body.len().min(at + LONGEST)];
            for place in places.map(|p| p as usize) {
                if place > 0 && at - place <= FARTHEST && four(place) == Some(next) {
                    let same = alike(ahead, &body[place..]);
                    if same > long {
                        (long, far) = (same, at - place);
                    }
                }
            }
            *places = [at as u32, places[0]];
        }
        if far > 0 {
            to.repeat(long, far);
        } else {
            to.symbol(body[at].into());
        }
        at += long;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_checksum_is_the_known_one() {
        assert_eq!(super::crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(super::crc32(b""), 0);
    }

    #[test]
    fn what_is_packed_comes_out_again() {
        let any: Vec<u8> = (0..70_000u32)
            .map(|n| (n.wrapping_mul(n) >> 7) as u8)
            .collect();
        let text = include_bytes!("gzip.rs").repeat(40);
        for body in [&b""[..], b"{}", &any, &text, &[7; 1000]] {
            let packed = super::gzip(body);
            let deflated = &packed[10..packed.len() - 8];
            let out = miniz_oxide::inflate::decompress_to_vec(deflated);
            assert_eq!(out.unwrap(), body);
        }
    }

    /// Repeats of every length, and from both ends of every range of
    /// distances.
    #[test]
    fn any_repeat_has_its_code() {
        let far = (0..15).flat_map(|n| [1 << n, (1 << n) + 1, 3 << n >> 1, (3 << n >> 1) + 1]);
        let far = far.chain([super::FARTHEST]).map(|far| (3, far));
        for (long, far) in (3..=super::LONGEST).map(|long| (long, 1)).chain(far) {
            let mut body: Vec<u8> = (0..far).map(|n| (n % 251) as u8).collect();
            let mut to = super::Bits::new(Vec::new());
            for byte in &body {
                to.symbol((*byte).into());
            }
            to.repeat(long, far);
            body.extend_from_within(..far.min(long));
            body.resize(far + long, 0);
            let out = miniz_oxide::inflate::decompress_to_vec(&to.end());
            assert_eq!(out.unwrap(), body, "{long} from {far}");
        }
    }
}
