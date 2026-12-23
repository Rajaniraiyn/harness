//! gzip where the OS has no library for it: Windows. (`WinHTTP` unpacks
//! replies but packs no requests, and what else is in the system speaks
//! other formats.)

/// The remainders of all bytes: CRC-32, lowest bit first.
const CRC: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mut c, mut bit) = (i as u32, 0);
        while bit < 8 {
            c = c >> 1 ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let step = |c: u32, b: &u8| c >> 8 ^ CRC[usize::from(c as u8 ^ b)];
    !bytes.iter().fold(!0, step)
}

/// `body` as one gzip member.
pub(crate) fn gzip(body: &[u8]) -> Vec<u8> {
    /// The fastest: more of it takes several times as long to save a sixth.
    const LEVEL: u8 = 1;
    /// Deflate; no name, no time, made on whatever.
    const HEADER: [u8; 10] = [0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
    let mut packed = miniz_oxide::deflate::compress_to_vec(body, LEVEL);
    // (The length is counted modulo 2³².)
    let end = [crc32(body), body.len() as u32].map(u32::to_le_bytes);
    packed.splice(..0, HEADER);
    packed.extend(end.as_flattened());
    packed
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
        for body in [&b""[..], b"{}", &include_bytes!("gzip.rs").repeat(40)] {
            let packed = super::gzip(body);
            let deflated = &packed[10..packed.len() - 8];
            let out = miniz_oxide::inflate::decompress_to_vec(deflated);
            assert_eq!(out.unwrap(), body);
        }
    }
}
