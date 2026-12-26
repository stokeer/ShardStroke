//! Penumbra's own node kinds: transforms and warps, distance, slope blur, emboss, channels, histogram adjustments and
//! the shape / tile / checker patterns. Lengths are in texels of a 1024 image (a preview at a lower size looks the
//! same), positions in image units; borders wrap.

use rayon::prelude::*;

use super::{float, grey, Kind, ParamKind, ParamSpec};
use crate::native::hash01;
use crate::Image;

pub const SHAPES: &[&str] = &["Square", "Disc", "Paraboloid", "Bell", "Gaussian", "Pyramid", "Thorn", "Gradation", "Ring", "Hexagon"];
const SLOPE_MODES: &[&str] = &["Blur", "Min", "Max"];
const CHANNELS: &[&str] = &["Red", "Green", "Blue"];
const TILING: &[&str] = &["Tile", "No tile"];

pub(super) fn int(id: &str, label: &str, default: f32, min: f32, max: f32) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![default], kind: ParamKind::Float { min, max, int: true } }
}

pub(super) fn choice(id: &str, label: &str, items: &'static [&'static str], default: usize) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![default as f32], kind: ParamKind::Choice(items) }
}

pub(super) fn kind(id: &str, label: &str, category: &'static str, inputs: Vec<&'static str>, params: Vec<ParamSpec>) -> Kind {
    Kind { id: id.into(), label: label.into(), category, inputs, params, channel: None }
}

pub(super) fn patterns() -> Vec<Kind> {
    vec![
        kind(
            "shape",
            "Shape",
            "patterns",
            vec![],
            vec![
                choice("pattern", "Pattern", SHAPES, 1),
                int("tiling", "Tiling", 1.0, 1.0, 16.0),
                float("scale", "Scale", 1.0, 0.0, 2.0),
                float("size_x", "Size X", 1.0, 0.0, 1.0),
                float("size_y", "Size Y", 1.0, 0.0, 1.0),
                float("angle", "Angle", 0.0, -180.0, 180.0),
                float("variant", "Pattern specific", 0.5, 0.0, 1.0),
            ],
        ),
        kind("checker", "Checker", "patterns", vec![], vec![int("tiling", "Tiling", 2.0, 1.0, 64.0)]),
        kind(
            "tile_generator",
            "Tile generator",
            "patterns",
            vec![],
            vec![
                int("x_amount", "X amount", 4.0, 1.0, 64.0),
                int("y_amount", "Y amount", 8.0, 1.0, 64.0),
                choice("pattern", "Pattern", SHAPES, 0),
                float("scale", "Scale", 1.0, 0.0, 2.0),
                float("size_x", "Size X", 0.92, 0.0, 1.0),
                float("size_y", "Size Y", 0.85, 0.0, 1.0),
                float("offset", "Row offset", 0.5, 0.0, 1.0),
                float("rand_scale", "Random scale", 0.0, 0.0, 1.0),
                float("rand_lum", "Random luminance", 0.3, 0.0, 1.0),
                float("rand_angle", "Random rotation", 0.0, 0.0, 180.0),
                float("rand_offset", "Random position", 0.0, 0.0, 1.0),
                int("seed", "Seed", 0.0, 0.0, 1000.0),
            ],
        ),
    ]
}

pub(super) fn filters() -> Vec<Kind> {
    vec![
        kind(
            "slope_blur",
            "Slope blur",
            "filters",
            vec!["input", "slope"],
            vec![choice("mode", "Mode", SLOPE_MODES, 0), int("samples", "Samples", 8.0, 1.0, 32.0), float("intensity", "Intensity", 8.0, 0.0, 128.0)],
        ),
        kind("distance", "Distance", "filters", vec!["mask"], vec![float("distance", "Distance", 32.0, 1.0, 512.0)]),
        kind(
            "emboss",
            "Emboss",
            "filters",
            vec!["input", "height"],
            vec![float("intensity", "Intensity", 1.0, 0.0, 10.0), float("angle", "Light angle", 135.0, 0.0, 360.0)],
        ),
    ]
}

pub(super) fn adjust() -> Vec<Kind> {
    vec![
        kind("histogram_scan", "Histogram scan", "adjust", vec!["input"], vec![float("position", "Position", 0.5, 0.0, 1.0), float("contrast", "Contrast", 0.0, 0.0, 1.0)]),
        kind("histogram_range", "Histogram range", "adjust", vec!["input"], vec![float("range", "Range", 0.5, 0.0, 1.0), float("position", "Position", 0.5, 0.0, 1.0)]),
        kind("quantize", "Quantize", "adjust", vec!["input"], vec![int("steps", "Steps", 4.0, 2.0, 64.0)]),
    ]
}

pub(super) fn transforms() -> Vec<Kind> {
    vec![
        kind(
            "transform_2d",
            "Transform 2D",
            "transform",
            vec!["input"],
            vec![
                float("offset_x", "Offset X", 0.0, -1.0, 1.0),
                float("offset_y", "Offset Y", 0.0, -1.0, 1.0),
                float("rotation", "Rotation", 0.0, -180.0, 180.0),
                float("scale_x", "Scale X", 1.0, 0.01, 8.0),
                float("scale_y", "Scale Y", 1.0, 0.01, 8.0),
                choice("tiling", "Tiling", TILING, 0),
            ],
        ),
        kind("warp", "Warp", "transform", vec!["input", "intensity"], vec![float("intensity", "Intensity", 8.0, 0.0, 256.0)]),
        kind(
            "directional_warp",
            "Directional warp",
            "transform",
            vec!["input", "intensity"],
            vec![float("intensity", "Intensity", 16.0, 0.0, 256.0), float("angle", "Angle", 0.0, -180.0, 180.0)],
        ),
    ]
}

pub(super) fn channels() -> Vec<Kind> {
    vec![
        kind(
            "grayscale",
            "Grayscale conversion",
            "channels",
            vec!["input"],
            vec![float("red", "Red", 0.2126, 0.0, 1.0), float("green", "Green", 0.7152, 0.0, 1.0), float("blue", "Blue", 0.0722, 0.0, 1.0)],
        ),
        kind("channel_extract", "Extract channel", "channels", vec!["input"], vec![choice("channel", "Channel", CHANNELS, 0)]),
        kind("rgb_merge", "RGB merge", "channels", vec!["red", "green", "blue"], vec![]),
    ]
}

const IDS: &[&str] = &[
    "shape", "checker", "tile_generator", "slope_blur", "distance", "emboss", "histogram_scan", "histogram_range", "quantize", "transform_2d", "warp",
    "directional_warp", "grayscale", "channel_extract", "rgb_merge",
];

/// Runs node `id` when it is one of these kinds; `p` reads a parameter's (first) value.
pub(super) fn run(id: &str, p: &dyn Fn(&str) -> f32, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Option<Result<Image, String>> {
    IDS.contains(&id).then(|| compute(id, p, graph_seed, side, inputs))
}

fn compute(id: &str, p: &dyn Fn(&str) -> f32, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let input = |k: usize, name: &str| inputs.get(k).copied().flatten().ok_or_else(|| format!("{name} not connected"));
    let texels = |v: f32| v * side as f32 / 1024.0;
    let choice = |name: &str| p(name).round().max(0.0) as usize;
    let seed = || p("seed").round() as u32 ^ graph_seed.wrapping_mul(0x9e37_79b9);
    let s = side as usize;
    match id {
        "shape" => {
            let (t, pat, var) = (p("tiling").round().max(1.0), choice("pattern"), p("variant"));
            let (hx, hy) = ((p("scale") * p("size_x")).max(1e-4), (p("scale") * p("size_y")).max(1e-4));
            let (sn, cs) = p("angle").to_radians().sin_cos();
            Ok(generate(s, |u, v| {
                let (lu, lv) = ((u * t).fract() * 2.0 - 1.0, (v * t).fract() * 2.0 - 1.0);
                shape(pat, (cs * lu + sn * lv) / hx, (-sn * lu + cs * lv) / hy, var)
            }))
        }
        "checker" => {
            let t = p("tiling").round().max(1.0);
            Ok(generate(s, |u, v| (((u * t).floor() + (v * t).floor()) as i64 & 1) as f32))
        }
        "tile_generator" => Ok(tiles(s, p, seed())),
        "slope_blur" => slope_blur(input(0, "input")?, &grey(input(1, "slope")?), choice("mode"), p("samples").round().max(1.0) as usize, texels(p("intensity"))),
        "distance" => distance(&grey(input(0, "mask")?), texels(p("distance")).max(1e-3)),
        "emboss" => Ok(emboss(input(0, "input")?, &grey(input(1, "height")?), p("intensity"), p("angle"))),
        "histogram_scan" => {
            let width = (1.0 - p("contrast")).max(1e-4);
            let lo = (1.0 - p("position")) * (1.0 + width) - width;
            Ok(per_value(input(0, "input")?, |x| ((x - lo) / width).clamp(0.0, 1.0)))
        }
        "histogram_range" => {
            let (range, lo) = (p("range"), p("position") * (1.0 - p("range")));
            Ok(per_value(input(0, "input")?, |x| lo + x.clamp(0.0, 1.0) * range))
        }
        "quantize" => {
            let k = p("steps").round().max(2.0) - 1.0;
            Ok(per_value(input(0, "input")?, |x| (x.clamp(0.0, 1.0) * k).round() / k))
        }
        "transform_2d" => Ok(transform(input(0, "input")?, [p("offset_x"), p("offset_y")], p("rotation"), [p("scale_x"), p("scale_y")], choice("tiling") == 0)),
        "warp" => {
            let (src, m, k) = (input(0, "input")?, grey(input(1, "intensity")?), texels(p("intensity")));
            Ok(remap(src, |x, y| {
                let (gx, gy) = gradient(&m, x, y);
                (x as f32 + gx * k, y as f32 + gy * k)
            }))
        }
        "directional_warp" => {
            let (src, m, k) = (input(0, "input")?, grey(input(1, "intensity")?), texels(p("intensity")));
            let (dy, dx) = p("angle").to_radians().sin_cos();
            Ok(remap(src, |x, y| {
                let d = m.data[y * m.w as usize + x] * k;
                (x as f32 + dx * d, y as f32 + dy * d)
            }))
        }
        "grayscale" => {
            let src = input(0, "input")?;
            let wts = [p("red"), p("green"), p("blue")];
            Ok(if src.n == 1 {
                per_value(src, |x| x * (wts[0] + wts[1] + wts[2]))
            } else {
                let n = src.n;
                Image { w: src.w, h: src.h, n: 1, data: src.data.par_chunks(n).map(|c| (0..3).map(|i| c[i.min(n - 1)] * wts[i]).sum::<f32>().clamp(0.0, 1.0)).collect() }
            })
        }
        "channel_extract" => {
            let src = input(0, "input")?;
            let c = choice("channel").min(src.n - 1);
            Ok(Image { w: src.w, h: src.h, n: 1, data: src.data.par_chunks(src.n).map(|px| px[c]).collect() })
        }
        "rgb_merge" => {
            let planes: Vec<Option<Image>> = (0..3).map(|k| inputs.get(k).copied().flatten().map(grey)).collect();
            if planes.iter().all(Option::is_none) {
                return Err("red, green or blue not connected".into());
            }
            let at = |k: usize, i: usize| planes[k].as_ref().map_or(0.0, |m| m.data[i]);
            Ok(Image { w: side, h: side, n: 3, data: (0..s * s).into_par_iter().flat_map_iter(|i| [at(0, i), at(1, i), at(2, i)]).collect() })
        }
        _ => Err(format!("unknown node kind {id}")),
    }
}

/// One value per texel from its position in image units (texel centres).
pub(super) fn generate(s: usize, f: impl Fn(f32, f32) -> f32 + Sync) -> Image {
    let mut data = vec![0.0; s * s];
    data.par_chunks_mut(s).enumerate().for_each(|(y, row)| {
        let v = (y as f32 + 0.5) / s as f32;
        for (x, o) in row.iter_mut().enumerate() {
            *o = f((x as f32 + 0.5) / s as f32, v).clamp(0.0, 1.0);
        }
    });
    Image { w: s as u32, h: s as u32, n: 1, data }
}

pub(super) fn per_value(src: &Image, f: impl Fn(f32) -> f32 + Sync) -> Image {
    let mut out = src.clone();
    out.data.par_iter_mut().for_each(|x| *x = f(*x));
    out
}

/// Shape value at local coordinates (-1..1 spans the shape).
pub(super) fn shape(pattern: usize, u: f32, v: f32, variant: f32) -> f32 {
    let (au, av) = (u.abs(), v.abs());
    if au > 1.0 || av > 1.0 {
        return 0.0;
    }
    let r = (u * u + v * v).sqrt();
    let inside = |b: bool| if b { 1.0 } else { 0.0 };
    match SHAPES.get(pattern).copied().unwrap_or("Square") {
        "Square" => 1.0,
        "Disc" => inside(r <= 1.0),
        "Paraboloid" => (1.0 - r * r).max(0.0),
        "Bell" => {
            let t = (1.0 - r).max(0.0);
            t * t * (3.0 - 2.0 * t)
        }
        "Gaussian" => (-r * r / (0.05 + 0.5 * variant * variant)).exp() * inside(r <= 1.0),
        "Pyramid" => 1.0 - au.max(av),
        "Thorn" => (1.0 - r).max(0.0).powf(1.0 + 7.0 * variant),
        "Gradation" => (u + 1.0) * 0.5,
        "Ring" => {
            let half = 0.02 + 0.48 * variant;
            inside((r - (1.0 - half)).abs() <= half)
        }
        _ => inside(au * 0.866_025_4 + av * 0.5 <= 0.866_025_4 && av <= 1.0),
    }
}

fn tiles(s: usize, p: &dyn Fn(&str) -> f32, seed: u32) -> Image {
    let (nx, ny) = (p("x_amount").round().max(1.0), p("y_amount").round().max(1.0));
    let pat = p("pattern").round().max(0.0) as usize;
    let (scale, sx, sy, row_off) = (p("scale"), p("size_x"), p("size_y"), p("offset"));
    let (r_scale, r_lum, r_angle, r_pos) = (p("rand_scale"), p("rand_lum"), p("rand_angle").to_radians(), p("rand_offset"));
    let (hx, hy) = (0.5 * scale * sx, 0.5 * scale * sy);
    let (ex, ey) = if r_angle > 0.0 {
        let r = (hx * hx / (nx * nx) + hy * hy / (ny * ny)).sqrt();
        (r * nx, r * ny)
    } else {
        (hx, hy)
    };
    let (rx, ry) = ((ex + 0.5 + r_pos * 0.5).floor() as i64, (ey + 0.5 + r_pos * 0.5).floor() as i64);
    generate(s, |u, v| {
        let (pv, cy) = (v * ny, (v * ny).floor() as i64);
        let mut best = 0.0f32;
        for j in cy - ry..=cy + ry {
            let pu = u * nx - row_off * j as f32;
            let cx = pu.floor() as i64;
            for i in cx - rx..=cx + rx {
                let (hi, hj) = (i.rem_euclid(nx as i64) as u32, j.rem_euclid(ny as i64) as u32);
                let rnd = |k: u32| hash01(hi, hj, seed ^ k.wrapping_mul(0x85eb_ca6b));
                let (cu, cv) = (i as f32 + 0.5 + (rnd(1) - 0.5) * r_pos, j as f32 + 0.5 + (rnd(2) - 0.5) * r_pos);
                let (du, dv) = ((pu - cu) / nx, (pv - cv) / ny);
                let k = scale * (1.0 - r_scale * rnd(3));
                let (hx, hy) = ((0.5 * k * sx / nx).max(1e-6), (0.5 * k * sy / ny).max(1e-6));
                let (sn, cs) = ((rnd(4) * 2.0 - 1.0) * r_angle).sin_cos();
                let (lu, lv) = ((cs * du + sn * dv) / hx, (-sn * du + cs * dv) / hy);
                let lum = 1.0 - r_lum * rnd(5);
                best = best.max(shape(pat, lu, lv, 0.5) * lum);
            }
        }
        best
    })
}

/// Bilinear, wrapping, at texel coordinates (texel centres at integers).
pub(super) fn sample(img: &Image, x: f32, y: f32, out: &mut [f32]) {
    let (w, h, n) = (img.w as i64, img.h as i64, img.n);
    let (fx, fy) = (x.floor(), y.floor());
    let (tx, ty) = (x - fx, y - fy);
    let (x0, y0) = ((fx as i64).rem_euclid(w) as usize, (fy as i64).rem_euclid(h) as usize);
    let (x1, y1) = ((x0 + 1) % w as usize, (y0 + 1) % h as usize);
    let at = |xx: usize, yy: usize, c: usize| img.data[(yy * w as usize + xx) * n + c];
    for (c, o) in out.iter_mut().enumerate().take(n) {
        let a = at(x0, y0, c) + (at(x1, y0, c) - at(x0, y0, c)) * tx;
        let b = at(x0, y1, c) + (at(x1, y1, c) - at(x0, y1, c)) * tx;
        *o = a + (b - a) * ty;
    }
}

/// Each texel of the result reads `src` where `at` sends it.
pub(super) fn remap(src: &Image, at: impl Fn(usize, usize) -> (f32, f32) + Sync) -> Image {
    let (w, n) = (src.w as usize, src.n);
    let mut out = src.clone();
    out.data.par_chunks_mut(w * n).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let (sx, sy) = at(x, y);
            sample(src, sx, sy, &mut row[x * n..x * n + n]);
        }
    });
    out
}

/// Slope of a grey image in image units per image width (a ramp over the whole image is 1).
pub(super) fn gradient(m: &Image, x: usize, y: usize) -> (f32, f32) {
    let (w, h) = (m.w as usize, m.h as usize);
    let at = |xx: usize, yy: usize| m.data[yy * w + xx];
    let gx = (at((x + 1) % w, y) - at((x + w - 1) % w, y)) * 0.5 * w as f32;
    let gy = (at(x, (y + 1) % h) - at(x, (y + h - 1) % h)) * 0.5 * h as f32;
    (gx, gy)
}

pub(super) fn transform(src: &Image, offset: [f32; 2], rotation: f32, scale: [f32; 2], tile: bool) -> Image {
    let (w, h) = (src.w as f32, src.h as f32);
    let (sn, cs) = rotation.to_radians().sin_cos();
    let sc = scale.map(|k| if k.abs() < 1e-3 { 1e-3f32.copysign(k) } else { k });
    let mut out = src.clone();
    let n = src.n;
    out.data.par_chunks_mut(src.w as usize * n).enumerate().for_each(|(y, row)| {
        for x in 0..src.w as usize {
            let (u, v) = ((x as f32 + 0.5) / w - 0.5 - offset[0], (y as f32 + 0.5) / h - 0.5 - offset[1]);
            let (su, sv) = ((cs * u + sn * v) / sc[0] + 0.5, (-sn * u + cs * v) / sc[1] + 0.5);
            let px = &mut row[x * n..x * n + n];
            if !tile && !((0.0..1.0).contains(&su) && (0.0..1.0).contains(&sv)) {
                px.fill(0.0);
            } else {
                sample(src, su * w - 0.5, sv * h - 0.5, px);
            }
        }
    });
    out
}

fn slope_blur(src: &Image, slope: &Image, mode: usize, samples: usize, intensity: f32) -> Result<Image, String> {
    let (w, n) = (src.w as usize, src.n);
    let step = intensity / samples as f32;
    let mut out = src.clone();
    out.data.par_chunks_mut(w * n).enumerate().for_each(|(y, row)| {
        let mut px = vec![0.0; n];
        for x in 0..w {
            let acc = &mut row[x * n..x * n + n];
            let (mut sx, mut sy) = (x as f32, y as f32);
            for _ in 0..samples {
                let (xi, yi) = ((sx.round() as i64).rem_euclid(w as i64) as usize, (sy.round() as i64).rem_euclid(src.h as i64) as usize);
                let (gx, gy) = gradient(slope, xi, yi);
                sx += gx * step;
                sy += gy * step;
                sample(src, sx, sy, &mut px);
                for c in 0..n {
                    acc[c] = match mode {
                        1 => acc[c].min(px[c]),
                        2 => acc[c].max(px[c]),
                        _ => acc[c] + px[c],
                    };
                }
            }
            if mode == 0 {
                acc.iter_mut().for_each(|a| *a /= (samples + 1) as f32);
            }
        }
    });
    Ok(out)
}

/// 1 on the mask (grey above one half), falling to 0 at `reach` texels from it. Exact distance by two passes of
/// the lower envelope of parabolas (Felzenszwalb-Huttenlocher), each line laid out three times so the nearest point
/// can be across the wrapping border.
fn distance(mask: &Image, reach: f32) -> Result<Image, String> {
    let seeds: Vec<bool> = mask.data.par_iter().map(|v| *v > 0.5).collect();
    let cols = sq_distance(&seeds, mask.w as usize, mask.h as usize);
    let (w, h) = (mask.w as usize, mask.h as usize);
    let data = (0..w * h).into_par_iter().map(|i| (1.0 - cols[(i % w) * h + i / w].sqrt() / reach).clamp(0.0, 1.0)).collect();
    Ok(Image { w: mask.w, h: mask.h, n: 1, data })
}

/// Squared distance (texels, across the wrapping borders) of every texel to the nearest seed, laid out by column:
/// texel `(x, y)` is at `x * h + y`.
pub(super) fn sq_distance(seed: &[bool], w: usize, h: usize) -> Vec<f32> {
    let far = ((w * w + h * h) * 4) as f32;
    let mut d2: Vec<f32> = seed.par_iter().map(|s| if *s { 0.0 } else { far }).collect();
    d2.par_chunks_mut(w).for_each(|row| wrapped_edt(row));
    let mut cols = vec![0.0f32; w * h];
    cols.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
        for (y, c) in col.iter_mut().enumerate() {
            *c = d2[y * w + x];
        }
        wrapped_edt(col);
    });
    cols
}

pub(super) fn wrapped_edt(line: &mut [f32]) {
    let n = line.len();
    let f: Vec<f32> = (0..3 * n).map(|i| line[i % n]).collect();
    let mut v = vec![0usize; 3 * n];
    let mut z = vec![0.0f32; 3 * n + 1];
    let mut k = 0;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;
    let cross = |q: usize, p: usize| ((f[q] + (q * q) as f32) - (f[p] + (p * p) as f32)) / (2.0 * (q as f32 - p as f32));
    for q in 1..3 * n {
        let mut s = cross(q, v[k]);
        while s <= z[k] {
            k -= 1;
            s = cross(q, v[k]);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f32::INFINITY;
    }
    k = 0;
    for q in 0..3 * n {
        while z[k + 1] < q as f32 {
            k += 1;
        }
        if (n..2 * n).contains(&q) {
            let d = q as f32 - v[k] as f32;
            line[q - n] = d * d + f[v[k]];
        }
    }
}

fn emboss(src: &Image, height: &Image, intensity: f32, angle: f32) -> Image {
    let (w, n) = (src.w as usize, src.n);
    let (ly, lx) = angle.to_radians().sin_cos();
    let e = std::f32::consts::FRAC_1_SQRT_2;
    let (lx, ly, lz) = (lx * e, -ly * e, e);
    let k = intensity * 0.02;
    let mut out = src.clone();
    out.data.par_chunks_mut(w * n).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let (gx, gy) = gradient(height, x, y);
            let (nx, ny) = (-gx * k, -gy * k);
            let shade = (nx * lx + ny * ly + lz) / (nx * nx + ny * ny + 1.0).sqrt() - lz;
            row[x * n..x * n + n].iter_mut().for_each(|c| *c = (*c + shade).clamp(0.0, 1.0));
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(list: &'static [(&'static str, f32)]) -> impl Fn(&str) -> f32 {
        move |id: &str| list.iter().find(|(k, _)| *k == id).map_or(0.0, |(_, v)| *v)
    }

    fn ramp(s: u32) -> Image {
        Image { w: s, h: s, n: 1, data: (0..s * s).map(|i| (i % s) as f32 / s as f32).collect() }
    }

    #[test]
    fn identity_transform_and_zero_warp_keep_the_input() {
        let src = ramp(64);
        let p = params(&[("scale_x", 1.0), ("scale_y", 1.0)]);
        let t = run("transform_2d", &p, 0, 64, &[Some(&src)]).unwrap().unwrap();
        assert!(t.data.iter().zip(&src.data).all(|(a, b)| (a - b).abs() < 1e-5));
        let w = run("warp", &params(&[]), 0, 64, &[Some(&src), Some(&src)]).unwrap().unwrap();
        assert_eq!(w.data, src.data);
        let half = run("transform_2d", &params(&[("scale_x", 1.0), ("scale_y", 1.0), ("offset_x", 0.5)]), 0, 64, &[Some(&src)]).unwrap().unwrap();
        assert!((half.data[0] - src.data[32]).abs() < 1e-5, "offset by half the image");
    }

    #[test]
    fn warp_moves_by_intensity_times_slope() {
        // an intensity map rising by 1 across the image moves the input by `intensity` texels (of a 1024 image)
        let s = 64u32;
        let src = ramp(s);
        let p = params(&[("intensity", 160.0)]);
        let w = run("warp", &p, 0, s, &[Some(&src), Some(&src)]).unwrap().unwrap();
        let x = 20usize;
        assert!((w.data[32 * 64 + x] - src.data[32 * 64 + x + 10]).abs() < 1e-3, "{} vs {}", w.data[32 * 64 + x], src.data[32 * 64 + x + 10]);
    }

    #[test]
    fn checker_and_shapes() {
        let c = run("checker", &params(&[("tiling", 2.0)]), 0, 64, &[]).unwrap().unwrap();
        assert_eq!((c.data[0], c.data[40], c.data[40 * 64 + 40]), (0.0, 1.0, 0.0));
        let disc = run("shape", &params(&[("pattern", 1.0), ("tiling", 1.0), ("scale", 1.0), ("size_x", 1.0), ("size_y", 1.0)]), 0, 256, &[]).unwrap().unwrap();
        let mass = disc.data.iter().sum::<f32>() / disc.data.len() as f32;
        assert!((mass - std::f32::consts::FRAC_PI_4).abs() < 0.01, "disc {mass}");
    }

    #[test]
    fn tiles_count_and_wrap() {
        let p = params(&[("x_amount", 4.0), ("y_amount", 4.0), ("scale", 1.0), ("size_x", 0.5), ("size_y", 0.5)]);
        let t = run("tile_generator", &p, 0, 128, &[]).unwrap().unwrap();
        let mass = t.data.iter().sum::<f32>() / t.data.len() as f32;
        assert!((mass - 0.25).abs() < 0.01, "16 squares of a quarter cell each: {mass}");
        let bricks = run("tile_generator", &params(&[("x_amount", 4.0), ("y_amount", 8.0), ("scale", 1.0), ("size_x", 0.9), ("size_y", 0.8), ("offset", 0.5), ("rand_lum", 0.5)]), 3, 128, &[]).unwrap().unwrap();
        let edge = (0..128).map(|y| (bricks.data[y * 128] - bricks.data[y * 128 + 127]).abs()).sum::<f32>();
        let inner = (0..128).map(|y| (bricks.data[y * 128 + 60] - bricks.data[y * 128 + 61]).abs()).sum::<f32>();
        assert!(edge <= inner * 3.0 + 1.0, "seam {edge} vs {inner}");
    }

    #[test]
    fn distance_falls_off_from_the_mask() {
        let s = 64u32;
        let mut m = Image::filled(s, s, &[0.0]);
        m.data[0] = 1.0;
        let d = run("distance", &params(&[("distance", 16.0 * 1024.0 / 64.0)]), 0, s, &[Some(&m)]).unwrap().unwrap();
        assert_eq!(d.data[0], 1.0);
        assert!((d.data[8] - 0.5).abs() < 1e-5);
        assert!((d.data[63] - (1.0 - 1.0 / 16.0)).abs() < 1e-5, "across the border");
        assert!((d.data[(3 * 64 + 4) as usize] - (1.0 - 5.0 / 16.0)).abs() < 1e-5);
        assert_eq!(d.data[32 * 64 + 32], 0.0);
    }

    #[test]
    fn histogram_and_channels() {
        let src = ramp(32);
        let black = run("histogram_scan", &params(&[("position", 0.0)]), 0, 32, &[Some(&src)]).unwrap().unwrap();
        let white = run("histogram_scan", &params(&[("position", 1.0)]), 0, 32, &[Some(&src)]).unwrap().unwrap();
        assert!(black.data.iter().all(|v| *v == 0.0) && white.data.iter().all(|v| *v == 1.0));
        let q = run("quantize", &params(&[("steps", 2.0)]), 0, 32, &[Some(&src)]).unwrap().unwrap();
        assert!(q.data.iter().all(|v| *v == 0.0 || *v == 1.0));
        let rgb = run("rgb_merge", &params(&[]), 0, 32, &[None, Some(&src), None]).unwrap().unwrap();
        assert_eq!(rgb.n, 3);
        let g = run("channel_extract", &params(&[("channel", 1.0)]), 0, 32, &[Some(&rgb)]).unwrap().unwrap();
        assert_eq!(g.data, src.data);
    }

    /// `cargo test --release -p shard-compose penumbra_nodes_1k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn penumbra_nodes_1k() {
        let s = 1024;
        let src = Image { w: s, h: s, n: 1, data: (0..s * s).map(|i| hash01(i % s, i / s, 1)).collect() };
        let mut all = patterns();
        all.extend(filters());
        all.extend(adjust());
        all.extend(transforms());
        all.extend(channels());
        for k in all {
            let p = |id: &str| k.params.iter().find(|x| x.id == id).map_or(0.0, |x| x.default[0]);
            let ins: Vec<Option<&Image>> = k.inputs.iter().map(|_| Some(&src)).collect();
            let t = std::time::Instant::now();
            run(&k.id, &p, 0, s, &ins).unwrap().unwrap();
            eprintln!("{:20} {:7.1} ms", k.id, t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
