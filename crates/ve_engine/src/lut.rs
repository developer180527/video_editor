//! `.cube` files: the colour tables every grading application writes.

use half::f16;
use thiserror::Error;
use ve_model::Lut;

#[derive(Debug, Error, PartialEq)]
pub enum LutError {
    #[error("no colour table found in it")]
    Empty,
    #[error("line {0} is not three numbers")]
    BadLine(usize),
    #[error("it says it has {0} colours but has {1}")]
    Count(usize, usize),
    #[error("a table of size {0} is more than this app takes")]
    TooLarge(usize),
    #[error("it holds a curve and a cube together, which this app does not read yet")]
    Both,
    #[error("its range is empty")]
    Range,
    #[error("too large to be a colour table")]
    File,
}

/// A 129-cube is about 60 MB of text; nothing real is longer.
pub const MAX_BYTES: u64 = 128 << 20;

/// Read a `.cube` file's `text`; `name` is what to call the table.
pub fn parse(text: &str, name: &str) -> Result<Lut, LutError> {
    let (mut cube, mut curve) = (None, None);
    let mut domain = [[0.0f32; 3], [1.0; 3]];
    let mut data: Vec<[f32; 3]> = Vec::new();
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else { continue };
        let numbers = |w: std::str::SplitWhitespace| -> Option<Vec<f32>> { w.map(|x| x.parse::<f32>().ok().filter(|v| v.is_finite())).collect() };
        if first.starts_with(|c: char| c.is_ascii_alphabetic()) {
            let bad = LutError::BadLine(i + 1);
            match first.to_ascii_uppercase().as_str() {
                "LUT_3D_SIZE" => cube = Some(words.next().and_then(|n| n.parse::<usize>().ok()).ok_or(bad)?),
                "LUT_1D_SIZE" => curve = Some(words.next().and_then(|n| n.parse::<usize>().ok()).ok_or(bad)?),
                key @ ("DOMAIN_MIN" | "DOMAIN_MAX") => {
                    let v = numbers(words).and_then(|v| <[f32; 3]>::try_from(v).ok()).ok_or(bad)?;
                    domain[(key == "DOMAIN_MAX") as usize] = v;
                }
                "LUT_3D_INPUT_RANGE" | "LUT_1D_INPUT_RANGE" => {
                    let v = numbers(words).filter(|v| v.len() == 2).ok_or(bad)?;
                    domain = [[v[0]; 3], [v[1]; 3]];
                }
                _ => {} // TITLE, and what other applications note down
            }
            continue;
        }
        data.push(numbers(line.split_whitespace()).and_then(|v| <[f32; 3]>::try_from(v).ok()).ok_or(LutError::BadLine(i + 1))?);
    }
    let (size, curves) = match (cube, curve) {
        (Some(_), Some(_)) => return Err(LutError::Both),
        (Some(n), None) => (n, false),
        (None, Some(n)) => (n, true),
        (None, None) => return Err(LutError::Empty),
    };
    if size < 2 {
        return Err(LutError::Empty);
    }
    if size > if curves { 65_536 } else { 256 } {
        return Err(LutError::TooLarge(size));
    }
    let want = if curves { size } else { size.pow(3) };
    if data.len() != want {
        return Err(LutError::Count(want, data.len()));
    }
    if (0..3).any(|k| domain[0][k] >= domain[1][k]) {
        return Err(LutError::Range);
    }
    let max = if curves { Lut::MAX_CURVE } else { Lut::MAX_CUBE } as usize;
    let (size, data) = if size > max { (max, reduce(&data, size, max, curves)) } else { (size, data) };
    let table = data.iter().flatten().map(|v| f16::from_f32(v.clamp(-1000.0, 1000.0))).collect();
    Ok(Lut { name: name.into(), size: size as u32, curves, domain, table })
}

/// `data`, `from` entries a side, read at `to` a side.
fn reduce(data: &[[f32; 3]], from: usize, to: usize, curves: bool) -> Vec<[f32; 3]> {
    let at = |i: usize| {
        let x = i as f32 * (from - 1) as f32 / (to - 1) as f32;
        let i0 = (x as usize).min(from - 2);
        (i0, x - i0 as f32)
    };
    let mix = |a: [f32; 3], b: [f32; 3], f: f32| [0, 1, 2].map(|k| a[k] + (b[k] - a[k]) * f);
    if curves {
        return (0..to).map(at).map(|(i, f)| mix(data[i], data[i + 1], f)).collect();
    }
    let mut out = Vec::with_capacity(to.pow(3));
    for (b, fb) in (0..to).map(at) {
        for (g, fg) in (0..to).map(at) {
            for (r, fr) in (0..to).map(at) {
                let row = |b: usize, g: usize| mix(data[(b * from + g) * from + r], data[(b * from + g) * from + r + 1], fr);
                out.push(mix(mix(row(b, g), row(b, g + 1), fg), mix(row(b + 1, g), row(b + 1, g + 1), fg), fb));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(n: usize) -> String {
        let mut s = format!("# made here\r\nTITLE \"Mine\"\r\nLUT_3D_SIZE {n}\r\nDOMAIN_MIN 0 0 0\r\nDOMAIN_MAX 1.0 1.0 1.0\r\n\r\n");
        let v = |i: usize| i as f32 / (n - 1) as f32;
        for i in 0..n.pow(3) {
            s.push_str(&format!("{} {:e}\t{}\r\n", v(i % n), v(i / n % n), v(i / n / n)));
        }
        s
    }

    #[test]
    fn cubes_and_curves_read() {
        let l = parse(&identity(3), "Look").unwrap();
        assert!(l.is_whole() && !l.curves);
        assert_eq!((l.name.as_str(), l.size, l.entry(1), l.entry(3), l.entry(9)), ("Look", 3, [0.5, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 0.5]));
        let c = parse("LUT_1D_SIZE 2\nLUT_1D_INPUT_RANGE -0.5 1.5\n1 1 1\n0 0 0 # flipped\n", "Flip").unwrap();
        assert!(c.is_whole() && c.curves && c.domain == [[-0.5; 3], [1.5; 3]]);
    }

    #[test]
    fn large_cubes_are_brought_down_and_mean_the_same() {
        let l = parse(&identity(129), "Big").unwrap();
        assert!(l.is_whole() && l.size == 65);
        let e = l.entry(65 * 65 * 32 + 65 * 64 + 16);
        assert!((e[0] - 0.25).abs() < 1e-3 && (e[1] - 1.0).abs() < 1e-3 && (e[2] - 0.5).abs() < 1e-3, "{e:?}");
    }

    #[test]
    fn broken_files_say_what_is_wrong() {
        let e = |t: &str| parse(t, "x").unwrap_err();
        assert_eq!(e("hello"), LutError::Empty);
        assert_eq!(e("LUT_3D_SIZE 2\n0 0 0\n"), LutError::Count(8, 1));
        assert_eq!(e("LUT_3D_SIZE 2\n0 0\n"), LutError::BadLine(2));
        assert_eq!(e("LUT_3D_SIZE 2\n0 0 nan\n"), LutError::BadLine(2));
        assert_eq!(e("LUT_3D_SIZE 9999\n"), LutError::TooLarge(9999));
        assert_eq!(e("LUT_3D_SIZE 2\nLUT_1D_SIZE 2\n"), LutError::Both);
        assert_eq!(e("LUT_1D_SIZE 2\nDOMAIN_MAX 0 0 0\n0 0 0\n1 1 1\n"), LutError::Range);
    }
}
