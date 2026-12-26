//! Matrices from the chromaticities of a color space.

use crate::ops::{invert, mul, M33};

pub const D65: [f64; 2] = [0.3127, 0.3290];
pub const D60: [f64; 2] = [0.32168, 0.33767];
pub const DCI: [f64; 2] = [0.314, 0.351];
pub const D50: [f64; 2] = [0.3457, 0.3585];

/// Red, green, blue and white, `xy` each.
pub type Primaries = [[f64; 2]; 4];
pub const REC709: Primaries = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06], D65];
pub const P3: Primaries = [[0.68, 0.32], [0.265, 0.69], [0.15, 0.06], D65];
pub const REC2020: Primaries = [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046], D65];
pub const ADOBE: Primaries = [[0.64, 0.33], [0.21, 0.71], [0.15, 0.06], D65];
pub const PROPHOTO: Primaries = [[0.7347, 0.2653], [0.1596, 0.8404], [0.0366, 0.0001], D50];
pub const AP0: Primaries = [[0.7347, 0.2653], [0.0, 1.0], [0.0001, -0.077], D60];
pub const AP1: Primaries = [[0.713, 0.293], [0.165, 0.830], [0.128, 0.044], D60];

/// The published primaries of the space `to_rec709` comes from: adapting its white back gives other numbers.
pub fn known(to_rec709: &M33) -> Option<Primaries> {
    [REC709, P3, REC2020, ADOBE, PROPHOTO, AP0, AP1].into_iter().find(|p| {
        let m = between(p, &REC709);
        (0..9).all(|i| (m[i / 3][i % 3] - to_rec709[i / 3][i % 3]).abs() < 3e-3)
    })
}

fn xyz(p: [f64; 2]) -> [f64; 3] {
    [p[0] / p[1], 1.0, (1.0 - p[0] - p[1]) / p[1]]
}

fn times(m: &M33, v: [f64; 3]) -> [f64; 3] {
    m.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2])
}

/// RGB to XYZ, for its own white.
pub fn to_xyz(p: &Primaries) -> M33 {
    let c = [xyz(p[0]), xyz(p[1]), xyz(p[2])];
    let m: M33 = std::array::from_fn(|r| std::array::from_fn(|k| c[k][r]));
    let s = times(&invert(&m).unwrap_or(m), xyz(p[3]));
    std::array::from_fn(|r| std::array::from_fn(|k| m[r][k] * s[k]))
}

/// Bradford adaptation from one white to another.
pub fn adapt(from: [f64; 2], to: [f64; 2]) -> M33 {
    const B: M33 = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    let (a, b) = (times(&B, xyz(from)), times(&B, xyz(to)));
    let k: M33 = std::array::from_fn(|r| std::array::from_fn(|c| if r == c { b[r] / a[r] } else { 0.0 }));
    mul(&invert(&B).unwrap_or(B), &mul(&k, &B))
}

/// Linear RGB of `from` to linear RGB of `to`.
pub fn between(from: &Primaries, to: &Primaries) -> M33 {
    let m = mul(&adapt(from[3], to[3]), &to_xyz(from));
    mul(&invert(&to_xyz(to)).unwrap_or(m), &m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_published_matrices_come_out() {
        let want = [[0.613_097_4, 0.339_523_1, 0.047_379_5], [0.070_193_7, 0.916_353_9, 0.013_452_4], [0.020_615_6, 0.109_569_8, 0.869_814_6]];
        let m = between(&REC709, &AP1);
        assert!((0..9).all(|i| (m[i / 3][i % 3] - want[i / 3][i % 3]).abs() < 1e-5), "{m:?}");
        let white: Vec<f64> = between(&ADOBE, &PROPHOTO).iter().map(|r| r.iter().sum()).collect();
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-9));
    }
}
