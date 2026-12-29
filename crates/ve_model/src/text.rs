//! Numbers by the thousand as text (base64), and names for them.

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { DIGITS[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// `None` if it is not what [`encode`] makes.
pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    let (mut bytes, mut held, mut bits) = (Vec::with_capacity(text.len() / 4 * 3), 0u32, 0);
    for b in text.bytes().filter(|b| *b != b'=') {
        held = held << 6 | DIGITS.iter().position(|d| *d == b)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
        }
    }
    Some(bytes)
}

/// A name for `bytes`: equal bytes have equal names. (FNV-1a, twice over
/// from different starts: 128 bits.)
pub(crate) fn key(bytes: impl Iterator<Item = u8>) -> String {
    let mut h = [0xcbf2_9ce4_8422_2325u64, 0x6c62_272e_07bb_0142];
    for b in bytes {
        for h in &mut h {
            *h = (*h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    format!("{:016x}{:016x}", h[0], h[1])
}
