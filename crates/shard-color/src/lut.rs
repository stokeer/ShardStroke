//! Look-up table files: `.spi1d`, `.spi3d`, `.spimtx` and `.cube`.

use std::path::Path;

use crate::ops::{Op, M34};

#[derive(Debug, Clone)]
pub struct Lut1d {
    /// Input values of the first and the last entry.
    pub range: [f32; 2],
    /// One table per component (one table: the same for all).
    pub t: Vec<Vec<f32>>,
}

impl Lut1d {
    fn table(&self, c: usize) -> &[f32] {
        &self.t[c.min(self.t.len() - 1)]
    }

    pub fn at(&self, c: usize, x: f32) -> f32 {
        let t = self.table(c);
        let last = t.len() - 1;
        let k = ((x - self.range[0]) / (self.range[1] - self.range[0])).clamp(0.0, 1.0) * last as f32;
        let i = (k as usize).min(last);
        let (a, b) = (t[i], t[(i + 1).min(last)]);
        a + (b - a) * (k - i as f32)
    }

    /// The input that gives `y` (a table that does not decrease; past its ends: the end).
    pub fn inverse(&self, c: usize, y: f32) -> f32 {
        let t = self.table(c);
        let last = t.len() - 1;
        let y = if y.is_nan() { t[0] } else { y.clamp(t[0], t[last]) };
        let hi = t.partition_point(|v| *v < y).min(last);
        let k = if hi == 0 {
            // a flat start: the input where the table leaves it
            t.partition_point(|v| *v <= t[0]).saturating_sub(1) as f32
        } else {
            let (a, b) = (t[hi - 1], t[hi]);
            (hi - 1) as f32 + if b > a { (y - a) / (b - a) } else { 0.0 }
        };
        self.range[0] + k / last as f32 * (self.range[1] - self.range[0])
    }
}

#[derive(Debug, Clone)]
pub struct Lut3d {
    pub side: usize,
    pub lo: [f32; 3],
    pub hi: [f32; 3],
    /// Red changes fastest.
    pub t: Vec<[f32; 3]>,
}

impl Lut3d {
    pub fn at(&self, p: [f32; 3], tetrahedral: bool) -> [f32; 3] {
        let n = self.side;
        let mut i = [0usize; 3];
        let mut f = [0f32; 3];
        for c in 0..3 {
            let x = ((p[c] - self.lo[c]) / (self.hi[c] - self.lo[c])).clamp(0.0, 1.0) * (n - 1) as f32;
            let x = if x.is_nan() { 0.0 } else { x };
            i[c] = (x as usize).min(n.saturating_sub(2));
            f[c] = x - i[c] as f32;
        }
        let at = |r: usize, g: usize, b: usize| self.t[((i[2] + b).min(n - 1) * n + (i[1] + g).min(n - 1)) * n + (i[0] + r).min(n - 1)];
        let mix = |a: [f32; 3], b: [f32; 3], k: f32| [0, 1, 2].map(|c| a[c] + (b[c] - a[c]) * k);
        if !tetrahedral {
            let plane = |b: usize| mix(mix(at(0, 0, b), at(1, 0, b), f[0]), mix(at(0, 1, b), at(1, 1, b), f[0]), f[1]);
            return mix(plane(0), plane(1), f[2]);
        }
        // along the edges of the cube, the axis with the largest fraction first
        let mut order = [0usize, 1, 2];
        order.sort_by(|a, b| f[*b].total_cmp(&f[*a]));
        let mut corner = [0usize; 3];
        let mut last = at(0, 0, 0);
        let mut out = last;
        for axis in order {
            corner[axis] = 1;
            let next = at(corner[0], corner[1], corner[2]);
            for c in 0..3 {
                out[c] += (next[c] - last[c]) * f[axis];
            }
            last = next;
        }
        out
    }
}

fn floats(line: &str) -> Vec<f32> {
    line.split_whitespace().map_while(|t| t.parse().ok()).map(|v: f32| if v.is_nan() { 0.0 } else { v }).collect()
}

/// The operations of table file `path`.
pub fn load(path: &Path, tetrahedral: bool) -> Result<Vec<Op>, String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
    let text = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    let text = String::from_utf8_lossy(&text);
    let ops = match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("spi1d") => spi1d(&text),
        Some("spi3d") => spi3d(&text, tetrahedral),
        Some("spimtx") => spimtx(&text),
        Some("cube") => cube(&text, tetrahedral),
        _ => Err("this kind of table is not supported".into()),
    };
    ops.map_err(|e| format!("{name}: {e}"))
}

fn spi1d(text: &str) -> Result<Vec<Op>, String> {
    let (mut range, mut comps, mut rows) = ([0.0, 1.0], 1usize, Vec::new());
    let mut body = false;
    for l in text.lines().map(str::trim) {
        if body {
            if l == "}" {
                break;
            }
            let v = floats(l);
            if !v.is_empty() {
                rows.push(v);
            }
        } else if let Some(r) = l.strip_prefix("From") {
            let v = floats(r);
            if v.len() == 2 {
                range = [v[0], v[1]];
            }
        } else if let Some(r) = l.strip_prefix("Components") {
            comps = r.trim().parse().unwrap_or(1);
        } else if l == "{" {
            body = true;
        }
    }
    if rows.len() < 2 || rows.iter().any(|r| r.len() < comps) || comps == 0 {
        return Err("not a table".into());
    }
    let t = (0..if comps >= 3 { 3 } else { 1 }).map(|c| rows.iter().map(|r| r[c]).collect()).collect();
    Ok(vec![Op::Lut1d { lut: std::sync::Arc::new(Lut1d { range, t }), inverse: false }])
}

fn spi3d(text: &str, tetrahedral: bool) -> Result<Vec<Op>, String> {
    let mut lines = text.lines().skip(2);
    let dims = floats(lines.next().unwrap_or(""));
    let side = dims.first().copied().unwrap_or(0.0) as usize;
    if side < 2 || side > 256 || dims.iter().any(|d| *d as usize != side) {
        return Err("not a cubic table".into());
    }
    let mut t = vec![[0f32; 3]; side * side * side];
    let mut found = 0;
    for l in lines {
        let v = floats(l);
        if v.len() < 6 {
            continue;
        }
        let (r, g, b) = (v[0] as usize, v[1] as usize, v[2] as usize);
        if let Some(e) = t.get_mut((b * side + g) * side + r) {
            *e = [v[3], v[4], v[5]];
            found += 1;
        }
    }
    if found < t.len() {
        return Err("entries are missing".into());
    }
    Ok(vec![Op::Lut3d { lut: std::sync::Arc::new(Lut3d { side, lo: [0.0; 3], hi: [1.0; 3], t }), tetrahedral }])
}

fn spimtx(text: &str) -> Result<Vec<Op>, String> {
    let v: Vec<f64> = text.split_whitespace().filter_map(|t| t.parse().ok()).collect();
    if v.len() != 12 {
        return Err("not a matrix".into());
    }
    let mut m: M34 = [[0.0; 4]; 3];
    for r in 0..3 {
        for c in 0..4 {
            m[r][c] = v[r * 4 + c] / if c == 3 { 65535.0 } else { 1.0 };
        }
    }
    Ok(vec![Op::matrix(m)])
}

/// `.cube`: a 1D table, a 3D one, or a 1D one followed by a 3D one.
pub fn cube(text: &str, tetrahedral: bool) -> Result<Vec<Op>, String> {
    let (mut n1, mut n3) = (0usize, 0usize);
    let (mut lo, mut hi) = ([0.0f32; 3], [1.0f32; 3]);
    let (mut r1, mut r3) = (None, None);
    let mut rows: Vec<[f32; 3]> = Vec::new();
    for l in text.lines().map(str::trim) {
        let (word, rest) = l.split_once(char::is_whitespace).unwrap_or((l, ""));
        let v = floats(rest);
        let three = || v.get(..3).map(|v| [v[0], v[1], v[2]]);
        let two = || v.get(..2).map(|v| [v[0], v[1]]);
        match word {
            "LUT_1D_SIZE" => n1 = v.first().map_or(0, |v| *v as usize),
            "LUT_3D_SIZE" => n3 = v.first().map_or(0, |v| *v as usize),
            "DOMAIN_MIN" => lo = three().ok_or("bad DOMAIN_MIN")?,
            "DOMAIN_MAX" => hi = three().ok_or("bad DOMAIN_MAX")?,
            "LUT_1D_INPUT_RANGE" => r1 = two(),
            "LUT_3D_INPUT_RANGE" => r3 = two(),
            _ => {
                if let [r, g, b] = floats(l)[..] {
                    rows.push([r, g, b]);
                }
            }
        }
    }
    if n1 + n3 == 0 || n1 == 1 || n3 == 1 || n3 > 256 || rows.len() != n1 + n3 * n3 * n3 {
        return Err("the number of entries does not match the size".into());
    }
    let mut ops = Vec::new();
    if n1 > 0 {
        let range = r1.unwrap_or([lo[0], hi[0]]);
        let t = (0..3).map(|c| rows[..n1].iter().map(|r| r[c]).collect()).collect();
        ops.push(Op::Lut1d { lut: std::sync::Arc::new(Lut1d { range, t }), inverse: false });
    }
    if n3 > 0 {
        let (lo, hi) = r3.map_or((lo, hi), |r| ([r[0]; 3], [r[1]; 3]));
        ops.push(Op::Lut3d { lut: std::sync::Arc::new(Lut3d { side: n3, lo, hi, t: rows.split_off(n1) }), tetrahedral });
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_and_its_inverse_agree() {
        let l = Lut1d { range: [-1.0, 3.0], t: vec![(0..64).map(|i| (i as f32 / 63.0).powi(2) * 5.0).collect()] };
        for x in [-0.9f32, 0.0, 1.3, 2.99] {
            assert!((l.inverse(0, l.at(0, x)) - x).abs() < 2e-3, "{x}");
        }
        assert_eq!(l.at(0, 9.0), 5.0);
        assert_eq!(l.inverse(0, 9.0), 3.0);
    }

    #[test]
    fn a_cube_that_swaps_channels() {
        let mut s = String::from("TITLE \"x\"\nLUT_3D_SIZE 3\n");
        for b in 0..3 {
            for g in 0..3 {
                for r in 0..3 {
                    s += &format!("{} {} {}\n", b as f32 / 2.0, g as f32 / 2.0, r as f32 / 2.0);
                }
            }
        }
        for tetra in [false, true] {
            let ops = cube(&s, tetra).unwrap();
            let mut p = [0.1, 0.62, 0.93];
            ops[0].run(&mut p);
            assert!((p[0] - 0.93).abs() < 1e-6 && (p[1] - 0.62).abs() < 1e-6 && (p[2] - 0.1).abs() < 1e-6, "{p:?}");
        }
        assert!(cube("LUT_3D_SIZE 3\n0 0 0\n", false).is_err());
    }
}
