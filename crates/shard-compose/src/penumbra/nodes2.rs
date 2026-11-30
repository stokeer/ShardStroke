//! Penumbra node kinds, second set: gradient map, curve and the other value adjustments, height blend, channel
//! shuffle, switch, blurs and effects (non-uniform blur, glow, bevel, edge detect, curvature, ambient occlusion),
//! normal map operations and warps (vector warp, swirl, polar, mirror, make it tile). Lengths are in texels of a
//! 1024 image; borders wrap.

use rayon::prelude::*;

use super::nodes::{choice, kind, per_value, remap, sample, sq_distance};
use super::{colour, float, gradient_at, curve_at, grey, Kind, ParamKind, ParamSpec};
use crate::Image;

const CURVE_CHANNELS: &[&str] = &["All", "Red", "Green", "Blue"];
const SHUFFLE: &[&str] = &["A red", "A green", "A blue", "B red", "B green", "B blue", "Black", "White"];
const MIRROR: &[&str] = &["Left to right", "Top to bottom", "Both", "Right to left", "Bottom to top"];
const SWITCH: &[&str] = &["A", "B"];

fn gradient_param(id: &str, label: &str) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0], kind: ParamKind::Gradient }
}

fn curve_param(id: &str, label: &str) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![0.0, 0.0, 1.0, 1.0], kind: ParamKind::Curve }
}

fn colour_param(id: &str, label: &str, c: [f32; 3]) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: c.to_vec(), kind: ParamKind::Color }
}

pub(super) fn adjust() -> Vec<Kind> {
    vec![
        kind("gradient_map", "Gradient map", "adjust", vec!["input"], vec![gradient_param("gradient", "Gradient")]),
        kind("gradient_dynamic", "Gradient (dynamic)", "adjust", vec!["input", "gradient"], vec![float("position", "Row of the gradient", 0.5, 0.0, 1.0)]),
        kind("curve", "Curve", "adjust", vec!["input"], vec![curve_param("curve", "Curve"), choice("channel", "Channel", CURVE_CHANNELS, 0)]),
        kind("clamp", "Clamp", "adjust", vec!["input"], vec![float("min", "Min", 0.0, 0.0, 1.0), float("max", "Max", 1.0, 0.0, 1.0)]),
        kind("pow", "Pow", "adjust", vec!["input"], vec![float("exponent", "Exponent", 2.0, 0.05, 8.0)]),
        kind("auto_levels", "Auto levels", "adjust", vec!["input"], vec![]),
        kind("histogram_shift", "Histogram shift", "adjust", vec!["input"], vec![float("position", "Position", 0.5, 0.0, 1.0)]),
        kind(
            "replace_color",
            "Replace color",
            "adjust",
            vec!["input"],
            vec![colour_param("source", "Source", [1.0, 0.0, 0.0]), colour_param("target", "Target", [0.0, 0.0, 1.0]), float("tolerance", "Tolerance", 0.2, 0.0, 1.0), float("softness", "Softness", 0.1, 0.0, 1.0)],
        ),
    ]
}

pub(super) fn blends() -> Vec<Kind> {
    let hb = || vec![float("offset", "Height offset", 0.0, -1.0, 1.0), float("contrast", "Contrast", 0.9, 0.0, 1.0), float("opacity", "Opacity", 1.0, 0.0, 1.0)];
    vec![
        kind("height_blend", "Height blend", "blend", vec!["top", "bottom", "mask"], hb()),
        kind("height_blend_mask", "Height blend mask", "blend", vec!["top", "bottom", "mask"], hb()),
        kind("normal_blend", "Normal blend", "blend", vec!["foreground", "background", "mask"], vec![float("opacity", "Opacity", 1.0, 0.0, 1.0)]),
        kind("normal_combine", "Normal combine", "blend", vec!["base", "detail"], vec![]),
    ]
}

pub(super) fn channels() -> Vec<Kind> {
    vec![kind(
        "channel_shuffle",
        "Channel shuffle",
        "channels",
        vec!["a", "b"],
        vec![choice("red", "Red from", SHUFFLE, 0), choice("green", "Green from", SHUFFLE, 1), choice("blue", "Blue from", SHUFFLE, 2)],
    )]
}

pub(super) fn filters() -> Vec<Kind> {
    vec![
        kind("non_uniform_blur", "Non-uniform blur", "filters", vec!["input", "blur map"], vec![float("radius", "Radius", 16.0, 0.0, 64.0)]),
        kind("glow", "Glow", "filters", vec!["input"], vec![float("threshold", "Threshold", 0.6, 0.0, 1.0), float("radius", "Radius", 16.0, 0.5, 128.0), float("amount", "Amount", 1.0, 0.0, 4.0)]),
        kind("bevel", "Bevel", "filters", vec!["mask"], vec![float("distance", "Distance", 24.0, 0.5, 256.0), float("smoothing", "Smoothing", 0.5, 0.0, 1.0), curve_param("profile", "Profile")]),
        kind("edge_detect", "Edge detect", "filters", vec!["input"], vec![float("width", "Width", 2.0, 0.5, 32.0), float("softness", "Softness", 1.0, 0.0, 16.0)]),
        kind("curvature", "Curvature", "filters", vec!["normal"], vec![float("intensity", "Intensity", 1.0, 0.0, 16.0)]),
        kind(
            "ambient_occlusion",
            "Ambient occlusion",
            "filters",
            vec!["height"],
            vec![float("radius", "Radius", 24.0, 1.0, 128.0), float("depth", "Height depth", 0.15, 0.0, 1.0), float("intensity", "Intensity", 1.0, 0.0, 2.0)],
        ),
        kind("normal_normalize", "Normal normalize", "filters", vec!["normal"], vec![]),
        kind("normal_invert", "Normal invert", "filters", vec!["normal"], vec![choice("flip_x", "Flip X", &["No", "Yes"], 0), choice("flip_y", "Flip Y (OpenGL / DirectX)", &["No", "Yes"], 1)]),
    ]
}

pub(super) fn transforms() -> Vec<Kind> {
    vec![
        kind("vector_warp", "Vector warp", "transform", vec!["input", "vector"], vec![float("intensity", "Intensity", 32.0, 0.0, 512.0)]),
        kind("swirl", "Swirl", "transform", vec!["input"], vec![float("amount", "Amount", 180.0, -1080.0, 1080.0), float("radius", "Radius", 0.5, 0.01, 1.0)]),
        kind("cartesian_to_polar", "Cartesian to polar", "transform", vec!["input"], vec![]),
        kind("polar_to_cartesian", "Polar to cartesian", "transform", vec!["input"], vec![]),
        kind("mirror", "Mirror", "transform", vec!["input"], vec![choice("mode", "Mode", MIRROR, 0)]),
        kind("make_it_tile", "Make it tile", "transform", vec!["input"], vec![float("size", "Border size", 0.25, 0.01, 0.5), float("softness", "Softness", 1.0, 0.0, 1.0)]),
    ]
}

pub(super) fn utility() -> Vec<Kind> {
    vec![kind("switch", "Switch", "utility", vec!["a", "b"], vec![choice("pick", "Pick", SWITCH, 0)])]
}

const IDS: &[&str] = &[
    "gradient_map", "gradient_dynamic", "curve", "clamp", "pow", "auto_levels", "histogram_shift", "replace_color", "height_blend", "height_blend_mask",
    "normal_blend", "normal_combine", "channel_shuffle", "non_uniform_blur", "glow", "bevel", "edge_detect", "curvature", "ambient_occlusion",
    "normal_normalize", "normal_invert", "vector_warp", "swirl", "cartesian_to_polar", "polar_to_cartesian", "mirror", "make_it_tile", "switch",
];

/// Runs node `id` when it is one of these kinds; `p` reads a parameter's first value, `pl` all of them.
pub(super) fn run(id: &str, p: &dyn Fn(&str) -> f32, pl: &dyn Fn(&str) -> Vec<f32>, side: u32, inputs: &[Option<&Image>]) -> Option<Result<Image, String>> {
    IDS.contains(&id).then(|| compute(id, p, pl, side, inputs))
}

fn texels(v: f32, side: u32) -> f32 {
    v * side as f32 / 1024.0
}

fn blurred(src: &Image, sigma: f32) -> Image {
    let mut out = src.clone();
    if sigma > 0.05 {
        crate::native::gaussian_planes(&mut out.data, out.n, out.w as usize, out.h as usize, sigma);
    }
    out
}

/// Unit normal from an encoded normal texel (0..1 per component).
fn decode(c: &[f32]) -> [f32; 3] {
    let v = [c[0] * 2.0 - 1.0, c[1.min(c.len() - 1)] * 2.0 - 1.0, c.get(2).map_or(1.0, |z| z * 2.0 - 1.0)];
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / l, v[1] / l, v[2] / l]
}

fn encode(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / l * 0.5 + 0.5, v[1] / l * 0.5 + 0.5, v[2] / l * 0.5 + 0.5]
}

fn map_normals(src: &Image, f: impl Fn([f32; 3]) -> [f32; 3] + Sync) -> Image {
    let n = src.n;
    let data = src.data.par_chunks(n).flat_map_iter(|c| encode(f(decode(c)))).collect();
    Image { w: src.w, h: src.h, n: 3, data }
}

fn compute(id: &str, p: &dyn Fn(&str) -> f32, pl: &dyn Fn(&str) -> Vec<f32>, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let input = |k: usize, name: &str| inputs.get(k).copied().flatten().ok_or_else(|| format!("{name} not connected"));
    let opt = |k: usize| inputs.get(k).copied().flatten();
    let pick = |name: &str| p(name).round().max(0.0) as usize;
    match id {
        "gradient_map" => {
            let src = grey(input(0, "input")?);
            let keys = pl("gradient");
            let lut: Vec<[f32; 3]> = (0..1024).map(|i| gradient_at(&keys, i as f32 / 1023.0)).collect();
            let data = src.data.par_iter().flat_map_iter(|v| lut[(v.clamp(0.0, 1.0) * 1023.0).round() as usize]).collect();
            Ok(Image { w: src.w, h: src.h, n: 3, data })
        }
        "gradient_dynamic" => {
            let src = grey(input(0, "input")?);
            let g = colour(input(1, "gradient")?);
            let row = ((p("position").clamp(0.0, 1.0) * (g.h - 1) as f32).round() as usize) * g.w as usize * 3;
            let gw = g.w as usize;
            let data = src
                .data
                .par_iter()
                .flat_map_iter(|v| {
                    let x = (v.clamp(0.0, 1.0) * (gw - 1) as f32).round() as usize;
                    [g.data[row + x * 3], g.data[row + x * 3 + 1], g.data[row + x * 3 + 2]]
                })
                .collect();
            Ok(Image { w: src.w, h: src.h, n: 3, data })
        }
        "curve" => {
            let src = input(0, "input")?;
            let pts = pl("curve");
            let lut: Vec<f32> = (0..1024).map(|i| curve_at(&pts, i as f32 / 1023.0)).collect();
            let ch = pick("channel");
            let mut out = src.clone();
            let n = out.n;
            out.data.par_chunks_mut(n).for_each(|px| {
                for (c, v) in px.iter_mut().enumerate() {
                    if ch == 0 || ch - 1 == c || n == 1 {
                        *v = lut[(v.clamp(0.0, 1.0) * 1023.0).round() as usize];
                    }
                }
            });
            Ok(out)
        }
        "clamp" => {
            let (lo, hi) = (p("min"), p("max").max(p("min")));
            Ok(per_value(input(0, "input")?, |x| x.clamp(lo, hi)))
        }
        "pow" => {
            let e = p("exponent").max(0.01);
            Ok(per_value(input(0, "input")?, |x| x.clamp(0.0, 1.0).powf(e)))
        }
        "auto_levels" => {
            let src = input(0, "input")?;
            let (lo, hi) = src.data.par_iter().fold(|| (f32::MAX, f32::MIN), |a, v| (a.0.min(*v), a.1.max(*v))).reduce(|| (f32::MAX, f32::MIN), |a, b| (a.0.min(b.0), a.1.max(b.1)));
            let span = (hi - lo).max(1e-6);
            Ok(per_value(src, |x| ((x - lo) / span).clamp(0.0, 1.0)))
        }
        "histogram_shift" => {
            let s = p("position") - 0.5;
            Ok(per_value(input(0, "input")?, |x| (x + s).rem_euclid(1.0)))
        }
        "replace_color" => {
            let src = colour(input(0, "input")?);
            let (sc, tc) = (pl("source"), pl("target"));
            let (tol, soft) = (p("tolerance"), p("softness").max(1e-4));
            let mut out = src.clone();
            out.data.par_chunks_mut(3).for_each(|px| {
                let d = ((px[0] - sc[0]).powi(2) + (px[1] - sc[1]).powi(2) + (px[2] - sc[2]).powi(2)).sqrt() / 3f32.sqrt();
                let k = (1.0 - ((d - tol) / soft).clamp(0.0, 1.0)).clamp(0.0, 1.0);
                for c in 0..3 {
                    px[c] = (px[c] + (tc[c] - sc[c]) * k).clamp(0.0, 1.0);
                }
            });
            Ok(out)
        }
        "height_blend" | "height_blend_mask" => {
            let top = grey(input(0, "top")?);
            let bottom = opt(1).map(grey).unwrap_or_else(|| Image::filled(top.w, top.h, &[0.0]));
            let mask = opt(2).map(grey);
            let (off, op) = (p("offset"), p("opacity"));
            let width = (1.0 - p("contrast")).max(0.001) * 0.5;
            let want_mask = id == "height_blend_mask";
            let data = (0..top.data.len())
                .into_par_iter()
                .map(|i| {
                    let (t, b) = (top.data[i], bottom.data[i]);
                    let x = ((t + off - b) / width * 0.5 + 0.5).clamp(0.0, 1.0);
                    let m = x * x * (3.0 - 2.0 * x) * op * mask.as_ref().map_or(1.0, |k| k.data[i]);
                    if want_mask {
                        m
                    } else {
                        (b + (t - b) * m).clamp(0.0, 1.0)
                    }
                })
                .collect();
            Ok(Image { w: top.w, h: top.h, n: 1, data })
        }
        "normal_blend" => {
            let fg = colour(input(0, "foreground")?);
            let bg = opt(1).map(colour).unwrap_or_else(|| Image::filled(fg.w, fg.h, &[0.5, 0.5, 1.0]));
            let mask = opt(2).map(grey);
            let op = p("opacity");
            let data = (0..fg.data.len() / 3)
                .into_par_iter()
                .flat_map_iter(|i| {
                    let k = op * mask.as_ref().map_or(1.0, |m| m.data[i]);
                    let (a, b) = (decode(&fg.data[i * 3..i * 3 + 3]), decode(&bg.data[i * 3..i * 3 + 3]));
                    encode([b[0] + (a[0] - b[0]) * k, b[1] + (a[1] - b[1]) * k, b[2] + (a[2] - b[2]) * k])
                })
                .collect();
            Ok(Image { w: fg.w, h: fg.h, n: 3, data })
        }
        "normal_combine" => {
            // reoriented normal mapping: the detail follows the base's slope
            let base = colour(input(0, "base")?);
            let detail = opt(1).map(colour).unwrap_or_else(|| Image::filled(base.w, base.h, &[0.5, 0.5, 1.0]));
            let data = (0..base.data.len() / 3)
                .into_par_iter()
                .flat_map_iter(|i| {
                    let t = decode(&base.data[i * 3..i * 3 + 3]);
                    let u = decode(&detail.data[i * 3..i * 3 + 3]);
                    let t = [t[0], t[1], t[2] + 1.0];
                    let u = [-u[0], -u[1], u[2]];
                    let d = t[0] * u[0] + t[1] * u[1] + t[2] * u[2];
                    encode([t[0] * d / t[2] - u[0], t[1] * d / t[2] - u[1], t[2] * d / t[2] - u[2]])
                })
                .collect();
            Ok(Image { w: base.w, h: base.h, n: 3, data })
        }
        "channel_shuffle" => {
            let a = colour(input(0, "a")?);
            let b = opt(1).map(colour);
            let src = [pick("red"), pick("green"), pick("blue")];
            let data = (0..a.data.len() / 3)
                .into_par_iter()
                .flat_map_iter(|i| {
                    src.map(|s| match s {
                        0..=2 => a.data[i * 3 + s],
                        3..=5 => b.as_ref().map_or(0.0, |b| b.data[i * 3 + s - 3]),
                        7 => 1.0,
                        _ => 0.0,
                    })
                })
                .collect();
            Ok(Image { w: a.w, h: a.h, n: 3, data })
        }
        "switch" => {
            let k = pick("pick").min(1);
            opt(k).or(opt(1 - k)).cloned().ok_or_else(|| "a or b not connected".into())
        }
        "non_uniform_blur" => {
            let src = input(0, "input")?;
            let map = opt(1).map(grey).unwrap_or_else(|| Image::filled(src.w, src.h, &[1.0]));
            let r = texels(p("radius"), side);
            let levels: Vec<Image> = (0..5).map(|k| blurred(src, r * k as f32 / 4.0 * 0.5)).collect();
            let n = src.n;
            let mut out = src.clone();
            out.data.par_chunks_mut(n).enumerate().for_each(|(i, px)| {
                let t = map.data[i].clamp(0.0, 1.0) * 4.0;
                let (a, f) = ((t.floor() as usize).min(3), t - t.floor().min(3.0));
                for c in 0..n {
                    px[c] = levels[a].data[i * n + c] + (levels[a + 1].data[i * n + c] - levels[a].data[i * n + c]) * f;
                }
            });
            Ok(out)
        }
        "glow" => {
            let src = input(0, "input")?;
            let th = p("threshold");
            let bright = per_value(src, |x| ((x - th) / (1.0 - th).max(1e-4)).clamp(0.0, 1.0));
            let halo = blurred(&bright, texels(p("radius"), side) * 0.5);
            let k = p("amount");
            let mut out = src.clone();
            out.data.par_iter_mut().zip(halo.data.par_iter()).for_each(|(o, h)| *o = (*o + h * k).clamp(0.0, 1.0));
            Ok(out)
        }
        "bevel" => {
            let m = grey(input(0, "mask")?);
            let (w, h) = (m.w as usize, m.h as usize);
            let outside: Vec<bool> = m.data.par_iter().map(|v| *v <= 0.5).collect();
            let d = sq_distance(&outside, w, h);
            let reach = texels(p("distance"), side).max(0.5);
            let smooth = p("smoothing");
            let pts = pl("profile");
            let data = (0..w * h)
                .into_par_iter()
                .map(|i| {
                    if outside[i] {
                        return 0.0;
                    }
                    let t = (d[(i % w) * h + i / w].sqrt() / reach).clamp(0.0, 1.0);
                    let s = t + (t * t * (3.0 - 2.0 * t) - t) * smooth;
                    curve_at(&pts, s)
                })
                .collect();
            Ok(Image { w: m.w, h: m.h, n: 1, data })
        }
        "edge_detect" => {
            let m = grey(input(0, "input")?);
            let (w, h) = (m.w as usize, m.h as usize);
            let on = |x: usize, y: usize| m.data[y * w + x] > 0.5;
            let edge: Vec<bool> = (0..w * h)
                .into_par_iter()
                .map(|i| {
                    let (x, y) = (i % w, i / w);
                    let me = on(x, y);
                    on((x + 1) % w, y) != me || on((x + w - 1) % w, y) != me || on(x, (y + 1) % h) != me || on(x, (y + h - 1) % h) != me
                })
                .collect();
            let d = sq_distance(&edge, w, h);
            let (half, soft) = (texels(p("width"), side) * 0.5, texels(p("softness"), side).max(1e-3));
            let data = (0..w * h).into_par_iter().map(|i| (1.0 - (d[(i % w) * h + i / w].sqrt() - half) / soft).clamp(0.0, 1.0)).collect();
            Ok(Image { w: m.w, h: m.h, n: 1, data })
        }
        "curvature" => {
            let src = colour(input(0, "normal")?);
            let (w, h) = (src.w as usize, src.h as usize);
            let k = p("intensity") * side as f32 / 1024.0;
            let at = |x: usize, y: usize, c: usize| src.data[(y * w + x) * 3 + c] * 2.0 - 1.0;
            let data = (0..w * h)
                .into_par_iter()
                .map(|i| {
                    let (x, y) = (i % w, i / w);
                    let div = (at((x + 1) % w, y, 0) - at((x + w - 1) % w, y, 0)) * 0.5 - (at(x, (y + 1) % h, 1) - at(x, (y + h - 1) % h, 1)) * 0.5;
                    (0.5 + div * k).clamp(0.0, 1.0)
                })
                .collect();
            Ok(Image { w: src.w, h: src.h, n: 1, data })
        }
        "ambient_occlusion" => {
            let hm = grey(input(0, "height")?);
            let (w, h) = (hm.w as usize, hm.h as usize);
            let radius = texels(p("radius"), side).max(1.0);
            let depth = p("depth") * side as f32;
            let k = p("intensity");
            let dirs: Vec<(f32, f32)> = (0..8).map(|d| (d as f32 * std::f32::consts::TAU / 8.0).sin_cos()).collect();
            let steps = 8;
            let data = (0..w * h)
                .into_par_iter()
                .map(|i| {
                    let (x, y) = ((i % w) as f32, (i / w) as f32);
                    let h0 = hm.data[i];
                    let mut occ = 0.0;
                    for (sy, sx) in &dirs {
                        let mut best = 0.0f32;
                        for s in 1..=steps {
                            let dist = radius * s as f32 / steps as f32;
                            let (px, py) = ((x + sx * dist).round() as i64, (y + sy * dist).round() as i64);
                            let hv = hm.data[py.rem_euclid(h as i64) as usize * w + px.rem_euclid(w as i64) as usize];
                            best = best.max((hv - h0) * depth / dist);
                        }
                        occ += best / (1.0 + best * best).sqrt();
                    }
                    (1.0 - occ / dirs.len() as f32 * k).clamp(0.0, 1.0)
                })
                .collect();
            Ok(Image { w: hm.w, h: hm.h, n: 1, data })
        }
        "normal_normalize" => Ok(map_normals(&colour(input(0, "normal")?), |v| v)),
        "normal_invert" => {
            let (fx, fy) = (pick("flip_x") == 1, pick("flip_y") == 1);
            Ok(map_normals(&colour(input(0, "normal")?), |v| [if fx { -v[0] } else { v[0] }, if fy { -v[1] } else { v[1] }, v[2]]))
        }
        "vector_warp" => {
            let src = input(0, "input")?;
            let vec = colour(input(1, "vector")?);
            let k = texels(p("intensity"), side);
            let w = vec.w as usize;
            Ok(remap(src, |x, y| {
                let i = (y * w + x) * 3;
                (x as f32 + (vec.data[i] * 2.0 - 1.0) * k, y as f32 + (vec.data[i + 1] * 2.0 - 1.0) * k)
            }))
        }
        "swirl" => {
            let src = input(0, "input")?;
            let (amount, radius) = (p("amount").to_radians(), p("radius").max(1e-3));
            let s = src.w as f32;
            Ok(remap(src, |x, y| {
                let (u, v) = ((x as f32 + 0.5) / s - 0.5, (y as f32 + 0.5) / s - 0.5);
                let r = (u * u + v * v).sqrt();
                let t = (1.0 - r / radius).max(0.0);
                let (sn, cs) = (amount * t * t).sin_cos();
                ((cs * u - sn * v + 0.5) * s - 0.5, (sn * u + cs * v + 0.5) * s - 0.5)
            }))
        }
        "cartesian_to_polar" => {
            let src = input(0, "input")?;
            let s = src.w as f32;
            Ok(remap(src, |x, y| {
                let (a, r) = ((x as f32 + 0.5) / s * std::f32::consts::TAU, (y as f32 + 0.5) / s * 0.5);
                ((0.5 + r * a.cos()) * s - 0.5, (0.5 + r * a.sin()) * s - 0.5)
            }))
        }
        "polar_to_cartesian" => {
            let src = input(0, "input")?;
            let s = src.w as f32;
            Ok(remap(src, |x, y| {
                let (u, v) = ((x as f32 + 0.5) / s - 0.5, (y as f32 + 0.5) / s - 0.5);
                let a = v.atan2(u).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
                (a * s - 0.5, (u * u + v * v).sqrt() * 2.0 * s - 0.5)
            }))
        }
        "mirror" => {
            let src = input(0, "input")?;
            let s = src.w as f32;
            let mode = pick("mode");
            Ok(remap(src, |x, y| {
                let (mut u, mut v) = (x as f32 + 0.5, y as f32 + 0.5);
                let half = s * 0.5;
                match mode {
                    0 | 2 if u > half => u = s - u,
                    3 if u < half => u = s - u,
                    _ => {}
                }
                match mode {
                    1 | 2 if v > half => v = s - v,
                    4 if v < half => v = s - v,
                    _ => {}
                }
                (u - 0.5, v - 0.5)
            }))
        }
        "make_it_tile" => {
            // the picture blended, near its borders, with itself moved by half: what meets at a border then comes
            // from the middle of the picture
            let src = input(0, "input")?;
            let (size, soft) = (p("size"), p("softness"));
            let (w, n) = (src.w as usize, src.n);
            let s = w as f32;
            let mut out = src.clone();
            out.data.par_chunks_mut(w * n).enumerate().for_each(|(y, row)| {
                let mut px = vec![0.0; n];
                for x in 0..w {
                    let (u, v) = ((x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
                    let e = u.min(1.0 - u).min(v.min(1.0 - v));
                    let t = (1.0 - e / size).clamp(0.0, 1.0);
                    let m = if soft > 0.0 { t.powf(1.0 + (1.0 - soft) * 8.0) } else if t > 0.0 { 1.0 } else { 0.0 };
                    sample(src, x as f32 + s * 0.5, y as f32 + s * 0.5, &mut px);
                    for c in 0..n {
                        row[x * n + c] += (px[c] - row[x * n + c]) * m.clamp(0.0, 1.0);
                    }
                }
            });
            Ok(out)
        }
        _ => Err(format!("unknown node kind {id}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(s: u32) -> Image {
        Image { w: s, h: s, n: 1, data: (0..s * s).map(|i| (i % s) as f32 / (s - 1) as f32).collect() }
    }

    fn none(_: &str) -> f32 {
        0.0
    }

    #[test]
    fn gradient_map_and_curve() {
        let src = ramp(64);
        let keys = vec![0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0];
        let pl = |id: &str| if id == "gradient" { keys.clone() } else { vec![] };
        let g = run("gradient_map", &none, &pl, 64, &[Some(&src)]).unwrap().unwrap();
        assert_eq!(g.n, 3);
        assert!(g.data[0] > 0.99 && g.data[2] < 0.01, "black end is red");
        assert!(g.data[63 * 3 + 2] > 0.99, "white end is blue");
        let pts = vec![0.0, 1.0, 1.0, 0.0];
        let pl = |_: &str| pts.clone();
        let c = run("curve", &none, &pl, 64, &[Some(&src)]).unwrap().unwrap();
        assert!((c.data[0] - 1.0).abs() < 1e-3 && c.data[63] < 1e-3, "the curve inverts");
        let mid = curve_at(&[0.0, 0.0, 0.5, 0.8, 1.0, 1.0], 0.5);
        assert!((mid - 0.8).abs() < 1e-4, "passes through its points");
    }

    #[test]
    fn height_blend_picks_the_higher() {
        let s = 16;
        let top = Image::filled(s, s, &[0.7]);
        let bottom = Image::filled(s, s, &[0.3]);
        let p = |id: &str| match id {
            "contrast" => 1.0,
            "opacity" => 1.0,
            _ => 0.0,
        };
        let pl = |_: &str| vec![];
        let h = run("height_blend", &p, &pl, s, &[Some(&top), Some(&bottom), None]).unwrap().unwrap();
        assert!((h.data[0] - 0.7).abs() < 1e-4);
        let m = run("height_blend_mask", &p, &pl, s, &[Some(&bottom), Some(&top), None]).unwrap().unwrap();
        assert!(m.data[0] < 1e-4);
    }

    #[test]
    fn bevel_rises_inside_the_mask() {
        let s = 64u32;
        let mut m = Image::filled(s, s, &[0.0]);
        for y in 16..48 {
            for x in 16..48 {
                m.data[y * 64 + x] = 1.0;
            }
        }
        let p = |id: &str| if id == "distance" { 8.0 * 1024.0 / 64.0 } else { 0.0 };
        let pl = |_: &str| vec![0.0, 0.0, 1.0, 1.0];
        let b = run("bevel", &p, &pl, s, &[Some(&m)]).unwrap().unwrap();
        assert_eq!(b.data[0], 0.0);
        assert!((b.data[32 * 64 + 32] - 1.0).abs() < 1e-4, "flat top");
        assert!(b.data[32 * 64 + 17] > 0.0 && b.data[32 * 64 + 17] < 0.5, "slope at the edge");
    }

    #[test]
    fn normals_stay_unit() {
        let n = Image::filled(8, 8, &[0.7, 0.4, 0.9]);
        let pl = |_: &str| vec![];
        let p = |id: &str| if id == "flip_y" { 1.0 } else { 0.0 };
        for id in ["normal_normalize", "normal_invert"] {
            let o = run(id, &p, &pl, 8, &[Some(&n)]).unwrap().unwrap();
            let v = decode(&o.data[0..3]);
            assert!(((v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt() - 1.0).abs() < 1e-3, "{id}");
        }
        let flat = Image::filled(8, 8, &[0.5, 0.5, 1.0]);
        let c = run("normal_combine", &none, &pl, 8, &[Some(&flat), Some(&n)]).unwrap().unwrap();
        let (a, b) = (decode(&c.data[0..3]), decode(&n.data[0..3]));
        assert!((a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3, "detail on a flat base is the detail");
    }
}
