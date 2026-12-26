//! The operations a color transform is made of, and chains of them.

use std::sync::Arc;

use rayon::prelude::*;

use crate::lut::{Lut1d, Lut3d};

/// Rows of a 3x3 matrix and an offset.
pub type M34 = [[f64; 4]; 3];
pub type M33 = [[f64; 3]; 3];

const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

pub fn mul(a: &M33, b: &M33) -> M33 {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

pub fn invert(m: &M33) -> Option<M33> {
    let c = |r: usize, k: usize| {
        let (a, b, x, y) = ((r + 1) % 3, (r + 2) % 3, (k + 1) % 3, (k + 2) % 3);
        m[a][x] * m[b][y] - m[a][y] * m[b][x]
    };
    let det: f64 = (0..3).map(|k| m[0][k] * c(0, k)).sum();
    (det.abs() > 1e-12).then(|| std::array::from_fn(|r| std::array::from_fn(|k| c(k, r) / det)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Curve {
    /// ST-2084; 1.0 is 100 nits.
    Pq,
    /// Hybrid log-gamma for a 1000 nits display; 1.0 is 100 nits.
    Hlg,
    AcesCc,
    AcesCct,
}

/// What a power does below zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Negative {
    Clamp,
    Mirror,
    Pass,
}

#[derive(Debug, Clone)]
pub enum Op {
    Matrix([[f32; 4]; 3]),
    Lut1d { lut: Arc<Lut1d>, inverse: bool },
    Lut3d { lut: Arc<Lut3d>, tetrahedral: bool },
    Power { e: [f32; 3], neg: Negative },
    /// The power with a linear start of the sRGB and Rec.709 curves, encoded to linear; `inverse`: to encoded.
    MonCurve { gamma: [f32; 3], offset: [f32; 3], inverse: bool, mirror: bool },
    /// `side * log(lin * x + off) + log_off`, with a linear part below `brk`.
    Log { base: f32, log_slope: [f32; 3], log_off: [f32; 3], lin_slope: [f32; 3], lin_off: [f32; 3], brk: Option<([f32; 3], Option<[f32; 3]>)>, inverse: bool },
    Cdl { slope: [f32; 3], offset: [f32; 3], power: [f32; 3], sat: f32, clamp: bool, inverse: bool },
    Range { scale: f32, offset: f32, lo: f32, hi: f32 },
    /// Linear to encoded; `inverse`: to linear.
    Curve { curve: Curve, inverse: bool },
    /// `(a x + b)^g + e` from `d` on, `c x + f` below it: `[g, a, b, c, d, e, f]` per component.
    Param { p: [[f32; 7]; 3], inverse: bool },
    /// The ACES 1 reference rendering before its tone curve, from ACES2065-1 to ACEScg.
    AcesRender,
    AcesTone(crate::aces::Knots),
    AcesDim,
    AcesRollWhite(f32),
    /// The reference gamut compression, in ACEScg.
    AcesGamut { inverse: bool },
    Aces2(Arc<crate::aces2::Output>),
    Icc(Arc<crate::icc::Profile>),
}

impl Op {
    pub fn matrix(m: M34) -> Op {
        Op::Matrix(m.map(|r| r.map(|v| v as f32)))
    }

    pub fn matrix3(m: &M33) -> Op {
        Op::matrix(m.map(|r| [r[0], r[1], r[2], 0.0]))
    }

    pub fn inverted(&self) -> Result<Op, String> {
        Ok(match self.clone() {
            Op::Matrix(m) => {
                let i = invert(&m.map(|r| [r[0] as f64, r[1] as f64, r[2] as f64])).ok_or("a matrix cannot be inverted")?;
                Op::matrix(i.map(|r| [r[0], r[1], r[2], -(0..3).map(|k| r[k] * m[k][3] as f64).sum::<f64>()]))
            }
            Op::Lut1d { lut, inverse } => Op::Lut1d { lut, inverse: !inverse },
            Op::Power { e, neg } => Op::Power { e: e.map(|e| 1.0 / e), neg },
            Op::MonCurve { gamma, offset, inverse, mirror } => Op::MonCurve { gamma, offset, inverse: !inverse, mirror },
            Op::Log { base, log_slope, log_off, lin_slope, lin_off, brk, inverse } => Op::Log { base, log_slope, log_off, lin_slope, lin_off, brk, inverse: !inverse },
            Op::Cdl { slope, offset, power, sat, clamp, inverse } => Op::Cdl { slope, offset, power, sat, clamp, inverse: !inverse },
            Op::Range { scale, offset, lo, hi } => {
                let ends = [lo * scale + offset, hi * scale + offset];
                Op::Range { scale: 1.0 / scale, offset: -offset / scale, lo: ends[0], hi: ends[1] }
            }
            Op::Curve { curve, inverse } => Op::Curve { curve, inverse: !inverse },
            Op::Param { p, inverse } => Op::Param { p, inverse: !inverse },
            Op::Lut3d { .. } => return Err("a 3D table cannot be inverted".into()),
            Op::AcesGamut { inverse } => Op::AcesGamut { inverse: !inverse },
            Op::AcesRender | Op::AcesTone(_) | Op::AcesDim | Op::AcesRollWhite(_) | Op::Aces2(_) => return Err("an output transform cannot be inverted".into()),
            Op::Icc(_) => return Err("a profile made of tables cannot be written to".into()),
        })
    }

    pub fn run(&self, p: &mut [f32; 3]) {
        match self {
            Op::Matrix(m) => {
                let q = *p;
                for (o, r) in p.iter_mut().zip(m) {
                    *o = r[0] * q[0] + r[1] * q[1] + r[2] * q[2] + r[3];
                }
            }
            Op::Lut1d { lut, inverse } => (0..3).for_each(|c| p[c] = if *inverse { lut.inverse(c, p[c]) } else { lut.at(c, p[c]) }),
            Op::Lut3d { lut, tetrahedral } => *p = lut.at(*p, *tetrahedral),
            Op::Power { e, neg } => {
                for c in 0..3 {
                    p[c] = match neg {
                        Negative::Clamp => p[c].max(0.0).powf(e[c]),
                        Negative::Mirror => p[c].abs().powf(e[c]).copysign(p[c]),
                        Negative::Pass if p[c] < 0.0 => p[c],
                        Negative::Pass => p[c].powf(e[c]),
                    };
                }
            }
            Op::MonCurve { gamma, offset, inverse, mirror } => {
                for c in 0..3 {
                    let (x, sign) = if *mirror { (p[c].abs(), 1f32.copysign(p[c])) } else { (p[c], 1.0) };
                    p[c] = sign * mon_curve(x, gamma[c], offset[c], *inverse);
                }
            }
            Op::Log { base, log_slope, log_off, lin_slope, lin_off, brk, inverse } => {
                let ln = base.ln();
                for c in 0..3 {
                    let log = |x: f32| log_slope[c] * (lin_slope[c] * x + lin_off[c]).max(f32::MIN_POSITIVE).ln() / ln + log_off[c];
                    let line = brk.map(|(b, s)| {
                        let k = s.map_or_else(|| log_slope[c] * lin_slope[c] / ((lin_slope[c] * b[c] + lin_off[c]) * ln), |s| s[c]);
                        (b[c], k, log(b[c]))
                    });
                    p[c] = match (inverse, line) {
                        (false, Some((b, k, y))) if p[c] <= b => (p[c] - b) * k + y,
                        (false, _) => log(p[c]),
                        (true, Some((b, k, y))) if p[c] <= y => (p[c] - y) / k + b,
                        (true, _) => (((p[c] - log_off[c]) / log_slope[c] * ln).exp() - lin_off[c]) / lin_slope[c],
                    };
                }
            }
            Op::Cdl { slope, offset, power, sat, clamp, inverse } => {
                let held = |v: f32| if *clamp { v.clamp(0.0, 1.0) } else { v };
                let raise = |v: f32, e: f32| if v < 0.0 { v } else { v.powf(e) };
                let saturated = |p: &mut [f32; 3], s: f32| {
                    let l: f32 = (0..3).map(|c| p[c] * LUMA[c]).sum();
                    p.iter_mut().for_each(|v| *v = l + (*v - l) * s);
                };
                if *inverse {
                    *p = p.map(held);
                    saturated(p, 1.0 / sat);
                    (0..3).for_each(|c| p[c] = held((raise(held(p[c]), 1.0 / power[c]) - offset[c]) / slope[c]));
                } else {
                    (0..3).for_each(|c| p[c] = raise(held(p[c] * slope[c] + offset[c]), power[c]));
                    saturated(p, *sat);
                    *p = p.map(held);
                }
            }
            Op::Range { scale, offset, lo, hi } => *p = p.map(|v| v.max(*lo).min(*hi) * scale + offset),
            Op::Curve { curve, inverse } => run_curve(*curve, *inverse, p),
            Op::Param { p: k, inverse } => {
                for c in 0..3 {
                    let [g, a, b, slope, d, e, f] = k[c];
                    p[c] = match inverse {
                        false if p[c] >= d => (a * p[c] + b).max(0.0).powf(g) + e,
                        false => slope * p[c] + f,
                        true if p[c] >= (a * d + b).max(0.0).powf(g) + e => ((p[c] - e).max(0.0).powf(1.0 / g) - b) / a,
                        true if slope != 0.0 => (p[c] - f) / slope,
                        true => d,
                    };
                }
            }
            Op::AcesRender => *p = crate::aces::render(*p),
            Op::AcesTone(knots) => *p = p.map(|v| crate::aces::tone(knots, v)),
            Op::AcesDim => *p = crate::aces::dim(*p),
            Op::AcesRollWhite(white) => *p = p.map(|v| crate::aces::roll_white(v, *white)),
            Op::AcesGamut { inverse } => *p = crate::aces::compress_gamut(*p, *inverse),
            Op::Aces2(output) => *p = output.run(*p),
            Op::Icc(profile) => profile.table_to_linear(p),
        }
    }
}

fn mon_curve(x: f32, g: f32, off: f32, inverse: bool) -> f32 {
    if g <= 1.0 {
        return x;
    }
    let brk = off / (g - 1.0);
    let slope = (g - 1.0) / off * (off * g / ((g - 1.0) * (1.0 + off))).powf(g);
    if inverse {
        if x <= brk * slope { x / slope } else { (1.0 + off) * x.powf(1.0 / g) - off }
    } else if x <= brk {
        x * slope
    } else {
        ((x + off) / (1.0 + off)).powf(g)
    }
}

/// The logarithmic part of the HLG curve: its slope and its offsets.
const HLG: [f32; 3] = [0.178_832_77, 0.071_167_23, 0.807_825_6];
/// Scene light of 1, on a display of 1000 nits: `3^1.2 / 10`.
const HLG_LIGHT: f32 = 0.373_719_28;

fn hlg_luminance(p: [f32; 3]) -> f32 {
    (0.2627 * p[0] + 0.678 * p[1] + 0.0593 * p[2]).abs().max(1e-4)
}

fn run_curve(curve: Curve, inverse: bool, p: &mut [f32; 3]) {
    let (m1, m2, c1, c2, c3) = (0.159_301_76f32, 78.843_75f32, 0.835_937_5f32, 18.851_563f32, 18.6875f32);
    match (curve, inverse) {
        (Curve::Pq, false) => {
            *p = p.map(|v| {
                let x = (v.abs() * 0.01).powf(m1);
                ((c1 + c2 * x) / (1.0 + c3 * x)).powf(m2).copysign(v)
            })
        }
        (Curve::Pq, true) => {
            *p = p.map(|v| {
                let x = v.abs().powf(1.0 / m2);
                (((x - c1).max(0.0) / (c2 - c3 * x).max(1e-6)).powf(1.0 / m1) * 100.0).min(65504.0).copysign(v)
            })
        }
        (Curve::Hlg, false) => {
            let x = p.map(|v| v * HLG_LIGHT);
            let k = hlg_luminance(x).powf(1.0 / 1.2 - 1.0);
            *p = x.map(|v| {
                let e = (v * k).abs();
                (if e < 0.25 { e.sqrt() } else { HLG[0] * (e - HLG[1]).ln() + HLG[2] }).copysign(v)
            });
        }
        (Curve::Hlg, true) => {
            let e = p.map(|v| {
                let x = v.abs();
                (if x < 0.5 { x * x } else { ((x - HLG[2]) / HLG[0]).exp() + HLG[1] }).copysign(v)
            });
            let k = hlg_luminance(e).powf(1.2 - 1.0);
            *p = e.map(|v| (v * k / HLG_LIGHT).clamp(-65504.0, 65504.0));
        }
        (Curve::AcesCc, false) => {
            *p = p.map(|v| {
                let x = if v < 2f32.powi(-15) { 2f32.powi(-16) + v.max(0.0) * 0.5 } else { v };
                (x.log2() + 9.72) / 17.52
            })
        }
        (Curve::AcesCc, true) => {
            *p = p.map(|v| {
                let x = (v * 17.52 - 9.72).exp2();
                if v <= (9.72 - 15.0) / 17.52 { (x - 2f32.powi(-16)) * 2.0 } else { x.min(65504.0) }
            })
        }
        (Curve::AcesCct, false) => *p = p.map(|v| if v <= 0.0078125 { 10.540_238 * v + 0.072_905_536 } else { (v.log2() + 9.72) / 17.52 }),
        (Curve::AcesCct, true) => *p = p.map(|v| if v <= 0.155_251_14 { (v - 0.072_905_536) / 10.540_238 } else { (v * 17.52 - 9.72).exp2() }),
    }
}

/// A chain of operations.
#[derive(Debug, Clone, Default)]
pub struct Transform {
    pub ops: Vec<Op>,
}

impl Transform {
    pub fn new(ops: Vec<Op>) -> Transform {
        let mut out: Vec<Op> = Vec::with_capacity(ops.len());
        for op in ops {
            match (out.last_mut(), &op) {
                (Some(Op::Matrix(a)), Op::Matrix(b)) => {
                    let (x, y) = (*a, b);
                    *a = std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| y[r][k] * x[k][c]).sum::<f32>() + if c == 3 { y[r][3] } else { 0.0 }));
                }
                _ => out.push(op),
            }
        }
        out.retain(|op| !matches!(op, Op::Matrix(m) if (0..3).all(|r| (0..4).all(|c| (m[r][c] - f32::from(r == c)).abs() < 2e-6))));
        Transform { ops: out }
    }

    pub fn inverted(&self) -> Result<Transform, String> {
        Ok(Transform::new(self.ops.iter().rev().map(|o| o.inverted()).collect::<Result<_, _>>()?))
    }

    pub fn then(mut self, more: Transform) -> Transform {
        self.ops.extend(more.ops);
        Transform::new(self.ops)
    }

    pub fn is_identity(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn color(&self, mut p: [f32; 3]) -> [f32; 3] {
        self.ops.iter().for_each(|o| o.run(&mut p));
        p
    }

    /// The first three components of every pixel of `n`.
    pub fn apply(&self, data: &mut [f32], n: usize) {
        if self.is_identity() || n < 3 {
            return;
        }
        // a curve at the start runs through a table within 0..1: `powf` for every texel is the slow part
        let curve = self.ops.first().filter(|o| matches!(o, Op::MonCurve { .. } | Op::Power { .. } | Op::Param { .. }));
        const CELLS: usize = 4096;
        let table: Vec<[f32; 3]> = curve.map_or(Vec::new(), |op| {
            (0..=CELLS + 1)
                .map(|i| {
                    let mut p = [i as f32 / CELLS as f32; 3];
                    op.run(&mut p);
                    p
                })
                .collect()
        });
        let run = |p: [f32; 3]| {
            if table.is_empty() || p.iter().any(|v| !(0.0..=1.0).contains(v)) {
                return self.color(p);
            }
            let mut q: [f32; 3] = std::array::from_fn(|c| {
                let x = p[c] * CELLS as f32;
                let i = x as usize;
                table[i][c] + (table[i + 1][c] - table[i][c]) * (x - i as f32)
            });
            self.ops[1..].iter().for_each(|o| o.run(&mut q));
            q
        };
        data.par_chunks_mut(n * 4096).for_each(|c| {
            for px in c.chunks_exact_mut(n) {
                let p = run([px[0], px[1], px[2]]);
                px[..3].copy_from_slice(&p);
            }
        });
    }

    /// The matrix this is, when it is one: a linear map without offset.
    pub fn as_matrix(&self) -> Option<M33> {
        let zero = self.color([0.0; 3]);
        let cols = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]].map(|e| self.color(e));
        let m: M33 = std::array::from_fn(|r| std::array::from_fn(|c| (cols[c][r] - zero[r]) as f64));
        let fits = [[0.18, 0.18, 0.18], [0.5, 0.02, 0.3], [0.7, 0.9, 0.05]].iter().all(|p| {
            let got = self.color(*p);
            (0..3).all(|r| (got[r] - (0..3).map(|c| m[r][c] as f32 * p[c]).sum::<f32>()).abs() < 2e-3)
        });
        (fits && zero.iter().all(|v| v.abs() < 1e-4)).then_some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_operation_undoes_itself() {
        let srgb = Op::MonCurve { gamma: [2.4; 3], offset: [0.055; 3], inverse: false, mirror: false };
        let ops = [
            Op::matrix([[0.7, 0.2, 0.1, 0.01], [0.1, 0.8, 0.1, 0.0], [0.0, 0.1, 0.9, -0.02]]),
            srgb,
            Op::Power { e: [2.2; 3], neg: Negative::Mirror },
            Op::Log { base: 10.0, log_slope: [0.25; 3], log_off: [0.38; 3], lin_slope: [5.5; 3], lin_off: [0.05; 3], brk: Some(([0.01; 3], None)), inverse: false },
            Op::Cdl { slope: [1.1, 0.9, 1.0], offset: [0.02, 0.0, 0.01], power: [1.1, 1.0, 0.9], sat: 1.2, clamp: false, inverse: false },
            Op::Param { p: [[2.2, 0.95, 0.05, 0.08, 0.04, 0.0, 0.0]; 3], inverse: false },
            Op::Curve { curve: Curve::Pq, inverse: false },
            Op::Curve { curve: Curve::Hlg, inverse: false },
            Op::Curve { curve: Curve::AcesCc, inverse: false },
            Op::Curve { curve: Curve::AcesCct, inverse: false },
        ];
        for op in ops {
            let back = op.inverted().unwrap();
            for p in [[0.18f32, 0.18, 0.18], [0.002, 0.4, 0.9], [0.7, 0.05, 0.33]] {
                let mut q = p;
                op.run(&mut q);
                back.run(&mut q);
                assert!((0..3).all(|c| (q[c] - p[c]).abs() < 2e-3), "{op:?}: {p:?} came back as {q:?}");
            }
        }
    }

    #[test]
    fn matrices_merge_and_vanish() {
        let m = Op::matrix([[0.5, 0.2, 0.0, 0.1], [0.0, 1.0, 0.3, 0.0], [0.1, 0.0, 2.0, 0.0]]);
        let t = Transform::new(vec![m.clone(), m.clone()]);
        assert_eq!(t.ops.len(), 1);
        let mut p = [0.3, 0.5, 0.7];
        let want = t.color(p);
        m.run(&mut p);
        m.run(&mut p);
        assert!((0..3).all(|c| (p[c] - want[c]).abs() < 1e-6));
        assert!(Transform::new(vec![m.clone(), m.inverted().unwrap()]).is_identity());
    }
}
