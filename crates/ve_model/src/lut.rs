//! Colour look-up tables: what a `.cube` file holds, kept in the project so
//! that its looks go wherever it goes.

use half::f16;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A table from display colours to display colours.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lut {
    /// What the user knows it by: the file's name.
    pub name: String,
    /// Entries along each side.
    pub size: u32,
    /// A curve for each channel (`size` entries) rather than a cube of
    /// colours (`size`³, red fastest).
    pub curves: bool,
    /// The colours the first and last entries stand for.
    pub domain: [[f32; 3]; 2],
    /// Red, green, blue; half floats (a look needs no more, and a project
    /// file is the smaller for it).
    #[serde(serialize_with = "to_text", deserialize_with = "from_text")]
    pub table: Vec<f16>,
}

impl Lut {
    /// The largest cube kept; a larger file is brought down to it.
    pub const MAX_CUBE: u32 = 65;
    pub const MAX_CURVE: u32 = 4096;

    /// Whether it has the entries its size says, of a size that can be drawn.
    pub fn is_whole(&self) -> bool {
        let (n, max) = if self.curves { (self.size as usize, Self::MAX_CURVE) } else { ((self.size as usize).pow(3), Self::MAX_CUBE) };
        (2..=max).contains(&self.size) && self.table.len() == n * 3 && (0..3).all(|k| self.domain[0][k] < self.domain[1][k])
    }

    /// What it is, whatever it is called: equal tables have equal keys.
    pub fn key(&self) -> String {
        // FNV-1a, twice over from different starts: 128 bits.
        let mut h = [0xcbf2_9ce4_8422_2325u64, 0x6c62_272e_07bb_0142];
        let mut add = |b: u8| {
            for h in &mut h {
                *h = (*h ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        };
        self.size.to_le_bytes().into_iter().chain([self.curves as u8]).for_each(&mut add);
        self.domain.iter().flatten().flat_map(|v| v.to_le_bytes()).for_each(&mut add);
        self.table.iter().flat_map(|v| v.to_le_bytes()).for_each(&mut add);
        format!("{:016x}{:016x}", h[0], h[1])
    }

    pub fn entry(&self, i: usize) -> [f32; 3] {
        [0, 1, 2].map(|k| self.table[i * 3 + k].to_f32())
    }
}

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64, little-endian.
fn to_text<S: Serializer>(v: &[f16], s: S) -> Result<S::Ok, S::Error> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { DIGITS[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    s.serialize_str(&out)
}

fn from_text<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f16>, D::Error> {
    let text = String::deserialize(d)?;
    let (mut bytes, mut held, mut bits) = (Vec::with_capacity(text.len() / 4 * 3), 0u32, 0);
    for b in text.bytes().filter(|b| *b != b'=') {
        let v = DIGITS.iter().position(|d| *d == b).ok_or_else(|| serde::de::Error::custom("a damaged colour table"))?;
        held = held << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
        }
    }
    Ok(bytes.as_chunks::<2>().0.iter().map(|c| f16::from_le_bytes(*c)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_come_back_exactly() {
        for n in [2u32, 3, 4] {
            let table = (0..n * 3).map(|i| f16::from_f32(i as f32 / 7.0 - 0.3)).collect();
            let l = Lut { name: "x".into(), size: n, curves: true, domain: [[0.0; 3], [1.0; 3]], table };
            assert!(l.is_whole());
            let text = serde_json::to_string(&l).unwrap();
            let back: Lut = serde_json::from_str(&text).unwrap();
            assert_eq!((back.key(), &back), (l.key(), &l));
        }
    }
}
