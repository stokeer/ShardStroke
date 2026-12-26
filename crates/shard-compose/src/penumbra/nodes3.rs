//! Penumbra node kinds, third set: blurs along a direction or around a point, height from a normal map, warp along a
//! map of angles, tile-safe transform, colour match, hue range, noises (fluid, messy fibres), patterns (fibres, arc
//! pavement) and text. Lengths are in texels of a 1024 image; borders wrap.

use rayon::prelude::*;
use shard_model::Tweak;

use super::nodes::{choice, generate, int, kind, remap, sample};
use super::{colour, float, grey, Kind, ParamKind, ParamSpec, NORMAL_FORMATS};
use crate::native::{hash01, perlin};
use crate::Image;

const TURNS: &[&str] = &["0", "45", "90", "135", "180", "225", "270", "315"];
const ALIGN: &[&str] = &["Left", "Center", "Right"];

fn colour_param(id: &str, label: &str, c: [f32; 3]) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: c.to_vec(), kind: ParamKind::Color }
}

pub(super) fn noises() -> Vec<Kind> {
    vec![
        kind(
            "fluid",
            "Fluid",
            "noises",
            vec![],
            vec![int("scale", "Scale", 4.0, 1.0, 32.0), float("flow", "Flow", 0.6, 0.0, 2.0), int("folds", "Folds", 3.0, 1.0, 5.0), float("detail", "Detail", 0.5, 0.0, 1.0), int("seed", "Seed", 0.0, 0.0, 1000.0)],
        ),
        kind(
            "messy_fibers",
            "Messy fibers",
            "noises",
            vec![],
            vec![
                int("amount", "Amount", 600.0, 1.0, 4000.0),
                float("length", "Length", 0.25, 0.01, 1.0),
                float("width", "Width", 2.0, 0.5, 16.0),
                float("curl", "Curl", 0.6, 0.0, 2.0),
                float("direction", "Follow one direction", 0.0, 0.0, 1.0),
                float("angle", "Angle", 0.0, -180.0, 180.0),
                int("seed", "Seed", 0.0, 0.0, 1000.0),
            ],
        ),
    ]
}

pub(super) fn patterns() -> Vec<Kind> {
    vec![
        kind(
            "fibers",
            "Fibers",
            "patterns",
            vec![],
            vec![int("count", "Count", 48.0, 2.0, 512.0), float("waves", "Waviness", 0.3, 0.0, 2.0), float("variation", "Brightness variation", 0.5, 0.0, 1.0), float("roundness", "Roundness", 1.0, 0.0, 1.0), int("seed", "Seed", 0.0, 0.0, 1000.0)],
        ),
        kind(
            "arc_pavement",
            "Arc pavement",
            "patterns",
            vec![],
            vec![
                int("arcs", "Arcs across", 3.0, 1.0, 16.0),
                int("rows", "Rows", 18.0, 2.0, 64.0),
                int("stones", "Stones per arc", 6.0, 2.0, 32.0),
                float("bend", "Bend", 0.9, 0.0, 1.0),
                float("gap", "Gap", 0.12, 0.0, 0.6),
                float("bevel", "Bevel", 0.25, 0.01, 1.0),
                float("lum_random", "Luminance random", 0.0, 0.0, 1.0),
                int("seed", "Seed", 0.0, 0.0, 1000.0),
            ],
        ),
        kind(
            "text",
            "Text",
            "patterns",
            vec![],
            vec![
                ParamSpec { id: "text".into(), label: "Text".into(), default: vec![], kind: ParamKind::Text("TEXT".into()) },
                float("size", "Letter size", 0.2, 0.01, 1.0),
                float("weight", "Stroke width", 0.09, 0.01, 0.4),
                float("spacing", "Letter spacing", 0.0, -2.0, 8.0),
                float("offset_x", "Offset X", 0.0, -0.5, 0.5),
                float("offset_y", "Offset Y", 0.0, -0.5, 0.5),
                float("rotation", "Rotation", 0.0, -180.0, 180.0),
                choice("align", "Alignment", ALIGN, 1),
            ],
        ),
    ]
}

pub(super) fn filters() -> Vec<Kind> {
    vec![
        kind(
            "anisotropic_blur",
            "Anisotropic blur",
            "filters",
            vec!["input"],
            vec![float("radius", "Radius", 32.0, 0.0, 128.0), float("anisotropy", "Anisotropy", 0.9, 0.0, 1.0), float("angle", "Angle", 0.0, -180.0, 180.0)],
        ),
        kind("radial_blur", "Radial blur", "filters", vec!["input"], vec![float("amount", "Amount", 30.0, 0.0, 180.0), float("center_x", "Center X", 0.5, 0.0, 1.0), float("center_y", "Center Y", 0.5, 0.0, 1.0)]),
        kind("normal_to_height", "Normal to height", "filters", vec!["normal"], vec![float("relief", "Large shapes", 1.0, 0.0, 1.0), choice("format", "Format", NORMAL_FORMATS, 1)]),
    ]
}

pub(super) fn transforms() -> Vec<Kind> {
    vec![
        kind(
            "non_uniform_directional_warp",
            "Non-uniform directional warp",
            "transform",
            vec!["input", "intensity", "angle"],
            vec![float("intensity", "Intensity", 16.0, 0.0, 256.0), float("angle", "Angle", 0.0, -180.0, 180.0), float("angle_map", "Turn by the angle map", 360.0, -720.0, 720.0)],
        ),
        kind(
            "safe_transform",
            "Tile-safe transform",
            "transform",
            vec!["input"],
            vec![int("tiling", "Tiling", 1.0, 1.0, 16.0), choice("turn", "Rotation", TURNS, 0), float("offset_x", "Offset X", 0.0, -1.0, 1.0), float("offset_y", "Offset Y", 0.0, -1.0, 1.0)],
        ),
    ]
}

pub(super) fn adjust() -> Vec<Kind> {
    vec![
        kind("color_match", "Color match", "adjust", vec!["input"], vec![colour_param("target", "Color", [0.5, 0.35, 0.25]), float("variation", "Variation kept", 1.0, 0.0, 2.0)]),
        kind(
            "hue_range",
            "HSL of a hue range",
            "adjust",
            vec!["input"],
            vec![
                float("hue", "Hue to change", 0.0, 0.0, 360.0),
                float("range", "Range", 60.0, 0.0, 360.0),
                float("softness", "Softness", 30.0, 0.0, 180.0),
                float("shift", "Hue shift", 0.0, -180.0, 180.0),
                float("saturation", "Saturation", 0.0, -1.0, 1.0),
                float("lightness", "Lightness", 0.0, -1.0, 1.0),
            ],
        ),
    ]
}

const IDS: &[&str] = &[
    "fluid", "messy_fibers", "fibers", "arc_pavement", "text", "anisotropic_blur", "radial_blur", "normal_to_height", "non_uniform_directional_warp", "safe_transform", "color_match",
    "hue_range",
];

/// Runs node `id` when it is one of these kinds.
pub(super) fn run(id: &str, p: &dyn Fn(&str) -> f32, pl: &dyn Fn(&str) -> Vec<f32>, text: Option<&Tweak>, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Option<Result<Image, String>> {
    IDS.contains(&id).then(|| compute(id, p, pl, text, graph_seed, side, inputs))
}

fn compute(id: &str, p: &dyn Fn(&str) -> f32, pl: &dyn Fn(&str) -> Vec<f32>, text: Option<&Tweak>, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let input = |k: usize, name: &str| inputs.get(k).copied().flatten().ok_or_else(|| format!("{name} not connected"));
    let texels = |v: f32| v * side as f32 / 1024.0;
    let seed = || p("seed").round() as u32 ^ graph_seed.wrapping_mul(0x9e37_79b9);
    let s = side as usize;
    match id {
        "fluid" => {
            let (f, flow, folds, detail, sd) = (p("scale").round().max(1.0) as u32, p("flow"), p("folds").round() as u32, p("detail"), seed());
            let at = |x: f32, y: f32, k: u32| perlin(x * f as f32, y * f as f32, f, sd.wrapping_add(k * 7919));
            Ok(generate(s, |u, v| {
                let (mut x, mut y) = (u, v);
                for k in 0..folds {
                    let step = flow / f as f32;
                    (x, y) = (u + at(x, y, k * 2 + 1) * step, v + at(x, y, k * 2 + 2) * step);
                }
                let fine = perlin(x * (f * 4) as f32, y * (f * 4) as f32, f * 4, sd ^ 0x51);
                (at(x, y, 0) + fine * 0.25 * detail + 0.5).clamp(0.0, 1.0)
            }))
        }
        "messy_fibers" => Ok(messy_fibers(p, seed(), s)),
        "fibers" => {
            let (n, waves, var, round, sd) = (p("count").round().max(1.0) as u32, p("waves"), p("variation"), p("roundness"), seed());
            Ok(generate(s, |u, v| {
                let bend = perlin(u * 3.0, v * 3.0, 3, sd) + 0.4 * perlin(u * 9.0, v * 9.0, 9, sd ^ 7);
                let x = (u * n as f32 + bend * waves * n as f32 * 0.05).rem_euclid(n as f32);
                let k = x as u32 % n;
                let c = x.fract() * 2.0 - 1.0;
                (1.0 - c * c * round) * (1.0 - var * hash01(k, 3, sd))
            }))
        }
        "arc_pavement" => {
            let (arcs, rows, stones) = (p("arcs").round().max(1.0), p("rows").round().max(1.0), p("stones").round().max(1.0));
            let (bend, gap, bevel, lum, sd) = (p("bend"), p("gap"), p("bevel").max(0.01), p("lum_random"), seed());
            Ok(generate(s, |u, v| {
                let a = u * arcs;
                let (col, x) = (a.floor(), a.fract() * 2.0 - 1.0);
                // rows climb towards the middle of the arc, along a circle
                let rise = (1.0 - (x * bend).powi(2)).sqrt() - (1.0 - bend * bend).max(0.0).sqrt();
                let y = (v + rise / arcs * 0.5) * rows + if col as i64 % 2 == 0 { 0.0 } else { 0.5 };
                let row = y.floor().rem_euclid(rows);
                let shift = if row as i64 % 2 == 0 { 0.0 } else { 0.5 };
                let t = (x * 0.5 + 0.5) * stones + shift;
                let k = t.floor();
                let aspect = stones * arcs / rows;
                // distance to the stone's border in rows; the outer stones end at the arc
                let (lo, hi) = (k.max(shift), (k + 1.0).min(stones + shift));
                let dx = (t - lo).min(hi - t) / aspect;
                let dy = y.fract().min(1.0 - y.fract());
                let d = dx.min(dy) - gap * 0.5;
                let id = (row as u32).wrapping_mul(4096).wrapping_add(k as u32);
                (d / (bevel * 0.5)).clamp(0.0, 1.0) * (1.0 - lum * hash01(id, col as u32, sd))
            }))
        }
        "text" => {
            let t = match text {
                Some(Tweak::Text(t)) => t.as_str(),
                _ => "TEXT",
            };
            let style = super::text::Style {
                size: p("size"),
                weight: p("weight"),
                spacing: p("spacing"),
                offset: [p("offset_x"), p("offset_y")],
                rotation: p("rotation"),
                align: p("align").round().max(0.0) as usize,
            };
            Ok(super::text::draw(t, &style, side))
        }
        "anisotropic_blur" => {
            let src = input(0, "input")?;
            let (r, a) = (texels(p("radius")), p("angle").to_radians());
            let along = line_blur(src, [a.cos(), a.sin()], r);
            Ok(line_blur(&along, [-a.sin(), a.cos()], r * (1.0 - p("anisotropy"))))
        }
        "radial_blur" => {
            let src = input(0, "input")?;
            let (reach, cx, cy) = (p("amount").to_radians() * 0.5, p("center_x") * side as f32 - 0.5, p("center_y") * side as f32 - 0.5);
            let n = src.n;
            let mut out = src.clone();
            out.data.par_chunks_mut(s * n).enumerate().for_each(|(y, row)| {
                let mut px = [0.0f32; 4];
                for x in 0..s {
                    let (dx, dy) = (x as f32 - cx, y as f32 - cy);
                    let k = ((dx.hypot(dy) * reach) / 2.0).ceil().clamp(0.0, 20.0) as i32;
                    let mut sum = [0.0f32; 4];
                    for i in -k..=k {
                        let (sn, cs) = (reach * i as f32 / k.max(1) as f32).sin_cos();
                        sample(src, cx + cs * dx - sn * dy, cy + sn * dx + cs * dy, &mut px[..n]);
                        (0..n).for_each(|c| sum[c] += px[c]);
                    }
                    (0..n).for_each(|c| row[x * n + c] = sum[c] / (2 * k + 1) as f32);
                }
            });
            Ok(out)
        }
        "normal_to_height" => {
            let src = colour(input(0, "normal")?);
            Ok(height_from_normal(&src, p("relief"), p("format").round() as usize == 0))
        }
        "non_uniform_directional_warp" => {
            let (src, m, turn) = (input(0, "input")?, grey(input(1, "intensity")?), grey(input(2, "angle")?));
            let (k, a, am) = (texels(p("intensity")), p("angle").to_radians(), p("angle_map").to_radians());
            Ok(remap(src, |x, y| {
                let i = y * s + x;
                let (sn, cs) = (a + turn.data[i] * am).sin_cos();
                (x as f32 + cs * m.data[i] * k, y as f32 + sn * m.data[i] * k)
            }))
        }
        "safe_transform" => {
            let src = input(0, "input")?;
            // whole-number matrices keep the borders joined; the diagonal ones also shrink the picture by √2
            const M: [[i32; 4]; 8] = [[1, 0, 0, 1], [1, 1, -1, 1], [0, 1, -1, 0], [-1, 1, -1, -1], [-1, 0, 0, -1], [-1, -1, 1, -1], [0, -1, 1, 0], [1, -1, 1, 1]];
            let m = M[(p("turn").round().max(0.0) as usize).min(7)].map(|v| v as f32 * p("tiling").round().max(1.0));
            let (ox, oy) = ((p("offset_x") * side as f32).round(), (p("offset_y") * side as f32).round());
            let half = side as f32 * 0.5;
            Ok(remap(src, |x, y| {
                let (dx, dy) = (x as f32 + 0.5 - half - ox, y as f32 + 0.5 - half - oy);
                (m[0] * dx + m[1] * dy + half - 0.5, m[2] * dx + m[3] * dy + half - 0.5)
            }))
        }
        "color_match" => {
            let mut out = colour(input(0, "input")?);
            let (t, k) = (pl("target"), p("variation"));
            let px = (out.data.len() / 3) as f64;
            let mean = [0, 1, 2].map(|c| (out.data.par_iter().skip(c).step_by(3).map(|v| *v as f64).sum::<f64>() / px) as f32);
            out.data.par_chunks_mut(3).for_each(|o| (0..3).for_each(|c| o[c] = (t[c] + (o[c] - mean[c]) * k).clamp(0.0, 1.0)));
            Ok(out)
        }
        _ => {
            let mut out = colour(input(0, "input")?);
            let (hue, half, soft) = (p("hue"), p("range") * 0.5, p("softness").max(1e-3));
            let (shift, sat, light) = (p("shift"), p("saturation"), p("lightness"));
            out.data.par_chunks_mut(3).for_each(|c| {
                let (h, sa, l) = to_hsl([c[0], c[1], c[2]]);
                let far = ((h - hue + 180.0).rem_euclid(360.0) - 180.0).abs();
                // greys have no hue: they stay
                let k = (1.0 - (far - half) / soft).clamp(0.0, 1.0) * (sa * 8.0).min(1.0);
                if k > 0.0 {
                    let new = from_hsl((h + shift * k).rem_euclid(360.0), (sa * (1.0 + sat * k)).clamp(0.0, 1.0), (l + light * k * 0.5).clamp(0.0, 1.0));
                    c.copy_from_slice(&new);
                }
            });
            Ok(out)
        }
    }
}

fn to_hsl(c: [f32; 3]) -> (f32, f32, f32) {
    let (hi, lo) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
    let (l, d) = ((hi + lo) * 0.5, hi - lo);
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let h = if hi == c[0] { ((c[1] - c[2]) / d).rem_euclid(6.0) } else if hi == c[1] { (c[2] - c[0]) / d + 2.0 } else { (c[0] - c[1]) / d + 4.0 };
    (h * 60.0, d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-6), l)
}

fn from_hsl(h: f32, s: f32, l: f32) -> [f32; 3] {
    let a = s * l.min(1.0 - l);
    [0.0, 8.0, 4.0].map(|n: f32| {
        let k = (n + h / 30.0) % 12.0;
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    })
}

/// Gaussian of deviation `r / 2` along `dir`, sampled about every texel and a half.
fn line_blur(src: &Image, dir: [f32; 2], r: f32) -> Image {
    if r < 0.25 {
        return src.clone();
    }
    let k = (r / 1.5).ceil().clamp(1.0, 48.0) as i32;
    let taps: Vec<(f32, f32)> = (-k..=k).map(|i| i as f32 / k as f32).map(|t| (t * r, (-2.0 * t * t).exp())).collect();
    let total: f32 = taps.iter().map(|t| t.1).sum();
    let (w, n) = (src.w as usize, src.n);
    let mut out = src.clone();
    out.data.par_chunks_mut(w * n).enumerate().for_each(|(y, row)| {
        let mut px = [0.0f32; 4];
        for x in 0..w {
            let mut sum = [0.0f32; 4];
            for (d, wt) in &taps {
                sample(src, x as f32 + dir[0] * d, y as f32 + dir[1] * d, &mut px[..n]);
                (0..n).for_each(|c| sum[c] += px[c] * wt);
            }
            (0..n).for_each(|c| row[x * n + c] = sum[c] / total);
        }
    });
    out
}

/// Curved strokes of random length and brightness, the brighter ones on top.
fn messy_fibers(p: &dyn Fn(&str) -> f32, seed: u32, s: usize) -> Image {
    const STEPS: usize = 12;
    let (count, length, curl) = (p("amount").round().max(1.0) as u32, p("length"), p("curl"));
    let (follow, base) = (p("direction"), p("angle").to_radians());
    let r = (p("width") * s as f32 / 1024.0 * 0.5).max(0.35);
    let rnd = |i: u32, k: u32| hash01(i, k, seed);
    const BAND: usize = 32;
    let mut lists: Vec<Vec<([f32; 4], f32)>> = vec![Vec::new(); s.div_ceil(BAND)];
    for i in 0..count {
        let (mut x, mut y) = (rnd(i, 1) * s as f32, rnd(i, 2) * s as f32);
        let mut a = base + (rnd(i, 3) * 2.0 - 1.0) * std::f32::consts::PI * (1.0 - follow);
        let step = length * (0.4 + 0.6 * rnd(i, 4)) * s as f32 / STEPS as f32;
        let bend = (rnd(i, 5) * 2.0 - 1.0) * curl * std::f32::consts::PI / STEPS as f32;
        let lum = 0.25 + 0.75 * rnd(i, 6);
        for k in 0..STEPS as u32 {
            a += bend + (rnd(i, 10 + k) - 0.5) * curl * 0.3;
            let (nx, ny) = (x + a.cos() * step, y + a.sin() * step);
            // copies across the borders
            for oy in [-1.0f32, 0.0, 1.0] {
                for ox in [-1.0f32, 0.0, 1.0] {
                    let g = [x + ox * s as f32, y + oy * s as f32, nx + ox * s as f32, ny + oy * s as f32];
                    let (lo, hi) = (g[1].min(g[3]) - r - 1.0, g[1].max(g[3]) + r + 1.0);
                    if hi < 0.0 || lo > s as f32 - 1.0 || g[0].max(g[2]) + r + 1.0 < 0.0 || g[0].min(g[2]) - r - 1.0 > s as f32 - 1.0 {
                        continue;
                    }
                    for b in lo.max(0.0) as usize / BAND..=hi.min(s as f32 - 1.0) as usize / BAND {
                        lists[b].push((g, lum));
                    }
                }
            }
            (x, y) = (nx, ny);
        }
    }
    let mut out = Image::filled(s as u32, s as u32, &[0.0]);
    out.data.par_chunks_mut(BAND * s).zip(lists).enumerate().for_each(|(b, (rows, list))| {
        for ([ax, ay, bx, by], lum) in list {
            let (dx, dy) = (bx - ax, by - ay);
            let len = (dx * dx + dy * dy).max(1e-9);
            let (x0, x1) = ((ax.min(bx) - r - 1.0).max(0.0) as usize, (ax.max(bx) + r + 1.0).clamp(0.0, s as f32 - 1.0) as usize);
            let top = b * BAND;
            let y0 = ((ay.min(by) - r - 1.0).max(top as f32)) as usize - top;
            let y1 = ((ay.max(by) + r + 1.0).max(0.0) as usize + 1).saturating_sub(top).min(rows.len() / s);
            for y in y0..y1 {
                let py = (top + y) as f32 + 0.5;
                for x in x0..=x1 {
                    let px = x as f32 + 0.5;
                    let t = (((px - ax) * dx + (py - ay) * dy) / len).clamp(0.0, 1.0);
                    let d = (px - ax - dx * t).hypot(py - ay - dy * t) / r;
                    if d < 1.0 {
                        let o = &mut rows[y * s + x];
                        *o = o.max((1.0 - d * d) * lum);
                    }
                }
            }
        }
    });
    out
}

/// In-place radix-2 transform of `(re, im)` pairs; `back`: the inverse, not divided by the length.
fn fft(line: &mut [(f32, f32)], back: bool) {
    let n = line.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            line.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let a = std::f32::consts::TAU / len as f32 * if back { 1.0 } else { -1.0 };
        let tw: Vec<(f32, f32)> = (0..len / 2).map(|k| (a * k as f32).sin_cos()).map(|(s, c)| (c, s)).collect();
        for part in line.chunks_mut(len) {
            let (lo, hi) = part.split_at_mut(len / 2);
            for ((a, b), w) in lo.iter_mut().zip(hi).zip(&tw) {
                let t = (b.0 * w.0 - b.1 * w.1, b.0 * w.1 + b.1 * w.0);
                *b = (a.0 - t.0, a.1 - t.1);
                *a = (a.0 + t.0, a.1 + t.1);
            }
        }
        len *= 2;
    }
}

fn fft2(d: &mut Vec<(f32, f32)>, s: usize, back: bool) {
    for _ in 0..2 {
        d.par_chunks_mut(s).for_each(|row| fft(row, back));
        let src = &*d;
        *d = (0..s * s).into_par_iter().map(|i| src[(i % s) * s + i / s]).collect();
    }
}

/// The surface whose slopes are nearest to the normal map's (least squares, in frequencies), from 0 to 1. `relief`:
/// how much of the wide shapes is kept.
fn height_from_normal(n: &Image, relief: f32, green_up: bool) -> Image {
    let s = n.w as usize;
    let flip = if green_up { -1.0 } else { 1.0 };
    // one complex image holds both slopes
    let mut d: Vec<(f32, f32)> = n
        .data
        .par_chunks(3)
        .map(|c| {
            let z = (c[2] * 2.0 - 1.0).max(0.05);
            (-(c[0] * 2.0 - 1.0) / z, -(c[1] * 2.0 - 1.0) * flip / z)
        })
        .collect();
    fft2(&mut d, s, false);
    let freq = |k: usize| if k <= s / 2 { k as f32 } else { k as f32 - s as f32 } * std::f32::consts::TAU / s as f32;
    let mut h: Vec<(f32, f32)> = (0..s * s)
        .into_par_iter()
        .map(|i| {
            let (x, y) = (i % s, i / s);
            let (wx, wy) = (freq(x), freq(y));
            let q = wx * wx + wy * wy;
            if q < 1e-9 {
                return (0.0, 0.0);
            }
            let (a, b) = (d[i], d[(s - y) % s * s + (s - x) % s]);
            // the two real slopes back from their sum: P = (A + conj B) / 2, Q = (A - conj B) / 2i
            let p = ((a.0 + b.0) * 0.5, (a.1 - b.1) * 0.5);
            let q_ = ((a.1 + b.1) * 0.5, -(a.0 - b.0) * 0.5);
            let v = ((p.0 * wx + q_.0 * wy) / q, (p.1 * wx + q_.1 * wy) / q);
            let wide = freq(x).hypot(freq(y)) * s as f32 / std::f32::consts::TAU;
            let k = relief + (1.0 - relief) * (wide / 16.0).min(1.0);
            (v.1 * k, -v.0 * k)
        })
        .collect();
    fft2(&mut h, s, true);
    let (lo, hi) = h.par_iter().map(|v| (v.0, v.0)).reduce(|| (f32::MAX, f32::MIN), |a, b| (a.0.min(b.0), a.1.max(b.1)));
    let span = (hi - lo).max(1e-6);
    let flat = hi - lo < 1e-3;
    Image { w: n.w, h: n.h, n: 1, data: h.par_iter().map(|v| if flat { 0.5 } else { (v.0 - lo) / span }).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(k: &Kind) -> impl Fn(&str) -> f32 + '_ {
        |id| k.params.iter().find(|p| p.id == id).and_then(|p| p.default.first().copied()).unwrap_or(0.0)
    }

    #[test]
    fn generators_tile_and_vary() {
        for k in noises().iter().chain(patterns().iter()).filter(|k| k.id != "text") {
            let img = run(&k.id, &value(k), &|_| vec![], None, 0, 256, &[]).unwrap().unwrap();
            let (lo, hi) = img.data.iter().fold((f32::MAX, f32::MIN), |a, v| (a.0.min(*v), a.1.max(*v)));
            assert!(lo >= 0.0 && hi <= 1.0 && hi - lo > 0.3, "{}: {lo}..{hi}", k.id);
            // across the border the image changes as much as between inner rows
            let row = |a: usize, b: usize| (0..256).map(|x| (img.data[a * 256 + x] - img.data[b * 256 + x]).abs()).sum::<f32>() / 256.0;
            let col = |a: usize, b: usize| (0..256).map(|y| (img.data[y * 256 + a] - img.data[y * 256 + b]).abs()).sum::<f32>() / 256.0;
            let (ir, ic) = ((0..255).map(|y| row(y, y + 1)).fold(0.0, f32::max), (0..255).map(|x| col(x, x + 1)).fold(0.0, f32::max));
            assert!(row(255, 0) <= ir * 1.3 + 1e-3 && col(255, 0) <= ic * 1.3 + 1e-3, "{}: rows {} / {ir}, columns {} / {ic}", k.id, row(255, 0), col(255, 0));
        }
    }

    #[test]
    fn height_comes_back_from_its_normals() {
        let s = 128usize;
        let t = std::f32::consts::TAU / s as f32;
        let h = Image { w: 128, h: 128, n: 1, data: (0..s * s).map(|i| 0.5 + 0.25 * ((i % s) as f32 * t * 2.0).sin() + 0.25 * ((i / s) as f32 * t * 3.0).cos()).collect() };
        for up in [false, true] {
            let n = crate::normal_from_height(&h, 0.05, up);
            let back = height_from_normal(&n, 1.0, up);
            let err = back.data.iter().zip(&h.data).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(err < 0.02, "{err}");
        }
    }

    #[test]
    fn hue_range_changes_only_its_hues() {
        let src = Image { w: 3, h: 1, n: 3, data: vec![1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.5, 0.5, 0.5] };
        let p = |k: &str| match k { "range" => 60.0, "softness" => 10.0, "shift" => 120.0, _ => 0.0 };
        let r = compute("hue_range", &p, &|_| vec![], None, 0, 3, &[Some(&src)]).unwrap();
        let near = |a: &[f32], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-4);
        assert!(near(&r.data[..3], [0.0, 1.0, 0.0]) && near(&r.data[3..6], [0.0, 0.0, 1.0]) && near(&r.data[6..], [0.5; 3]), "{:?}", r.data);
    }

    #[test]
    fn safe_transform_keeps_the_borders_joined() {
        let k = noises().remove(0);
        let src = run("fluid", &value(&k), &|_| vec![], None, 0, 128, &[]).unwrap().unwrap();
        for turn in 0..8 {
            let r = compute("safe_transform", &|k| match k { "tiling" => 1.0, "turn" => turn as f32, _ => 0.0 }, &|_| vec![], None, 0, 128, &[Some(&src)]).unwrap();
            let row = |a: usize, b: usize| (0..128).map(|x| (r.data[a * 128 + x] - r.data[b * 128 + x]).abs()).sum::<f32>();
            let inner = (0..127).map(|y| row(y, y + 1)).fold(0.0, f32::max);
            assert!(row(127, 0) <= inner * 1.1, "{turn}");
        }
    }
}
