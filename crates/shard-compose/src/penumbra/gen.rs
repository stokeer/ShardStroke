//! Penumbra generators, second set: noises (fractal sum, Voronoi, anisotropic, directional, gaussian, spots,
//! crystal, moisture, fur, plasma, waveform, scratches), patterns (polygon, star, stripes, weave, gradients, mesh),
//! scattering (tile sampler, shape splatter, circular splatter: a pattern input or a built-in shape) and flood fill
//! (each separate piece of a mask gets its own grey, colour or gradient). All of them tile.

use rayon::prelude::*;

use super::nodes::{choice, generate, int, kind, shape, SHAPES};
use super::{float, grey, Kind};
use crate::native::{hash01, perlin};
use crate::Image;

const VORONOI: &[&str] = &["Distance", "Edges", "Cell value", "Distance 2"];
const AXIS: &[&str] = &["Horizontal", "Vertical"];
const GRADIENTS: &[&str] = &["Linear", "Axial", "Circular"];

pub(super) fn noises() -> Vec<Kind> {
    let seed = || int("seed", "Seed", 0.0, 0.0, 1000.0);
    vec![
        kind("fractal_sum", "Fractal sum", "noises", vec![], vec![int("scale", "Scale", 4.0, 1.0, 64.0), int("octaves", "Octaves", 6.0, 1.0, 10.0), float("roughness", "Roughness", 0.5, 0.0, 1.0), seed()]),
        kind(
            "voronoi",
            "Voronoi",
            "noises",
            vec![],
            vec![int("scale", "Scale", 8.0, 1.0, 128.0), float("jitter", "Jitter", 1.0, 0.0, 1.0), choice("mode", "Mode", VORONOI, 0), seed()],
        ),
        kind("voronoi_fractal", "Voronoi fractal", "noises", vec![], vec![int("scale", "Scale", 4.0, 1.0, 64.0), int("octaves", "Octaves", 4.0, 1.0, 8.0), float("roughness", "Roughness", 0.5, 0.0, 1.0), seed()]),
        kind(
            "anisotropic_noise",
            "Anisotropic noise",
            "noises",
            vec![],
            vec![int("x_scale", "X amount", 4.0, 1.0, 256.0), int("y_scale", "Y amount", 128.0, 1.0, 512.0), float("smoothness", "Smoothness", 1.0, 0.0, 1.0), seed()],
        ),
        kind(
            "directional_noise",
            "Directional noise",
            "noises",
            vec![],
            vec![int("scale", "Scale", 16.0, 1.0, 128.0), int("stretch", "Stretch", 8.0, 1.0, 64.0), choice("axis", "Direction", AXIS, 0), seed()],
        ),
        kind("gaussian_noise", "Gaussian noise", "noises", vec![], vec![float("scale", "Grain", 4.0, 0.5, 64.0), seed()]),
        kind("bnw_spots", "Black and white spots", "noises", vec![], vec![int("scale", "Scale", 6.0, 1.0, 64.0), float("roughness", "Roughness", 0.6, 0.0, 1.0), seed()]),
        kind("crystal", "Crystal", "noises", vec![], vec![int("scale", "Scale", 8.0, 1.0, 64.0), seed()]),
        kind("moisture", "Moisture", "noises", vec![], vec![int("scale", "Scale", 4.0, 1.0, 32.0), float("warp", "Warp", 0.5, 0.0, 2.0), seed()]),
        kind("fur", "Fur", "noises", vec![], vec![int("density", "Density", 256.0, 16.0, 1024.0), int("length", "Length", 24.0, 1.0, 128.0), seed()]),
        kind("plasma", "Plasma", "noises", vec![], vec![int("scale", "Scale", 3.0, 1.0, 16.0), seed()]),
        kind(
            "waveform",
            "Waveform",
            "noises",
            vec![],
            vec![int("count", "Waves", 8.0, 1.0, 64.0), float("amplitude", "Amplitude", 0.3, 0.0, 1.0), int("frequency", "Frequency", 2.0, 1.0, 16.0), float("width", "Width", 0.15, 0.01, 1.0), seed()],
        ),
        kind(
            "scratches",
            "Scratches",
            "noises",
            vec![],
            vec![int("count", "Count", 60.0, 1.0, 1000.0), float("length", "Length", 0.25, 0.01, 1.0), float("width", "Width", 1.5, 0.5, 16.0), float("angle", "Angle", 0.0, -180.0, 180.0), float("angle_random", "Angle random", 1.0, 0.0, 1.0), seed()],
        ),
    ]
}

pub(super) fn patterns() -> Vec<Kind> {
    vec![
        kind("polygon", "Polygon", "patterns", vec![], vec![int("sides", "Sides", 6.0, 3.0, 32.0), float("scale", "Scale", 0.8, 0.0, 1.0), float("rotation", "Rotation", 0.0, -180.0, 180.0), choice("fill", "Fill", &["Solid", "Gradient"], 0)]),
        kind("star", "Star", "patterns", vec![], vec![int("points", "Points", 5.0, 3.0, 32.0), float("inner", "Inner radius", 0.45, 0.05, 1.0), float("scale", "Scale", 0.8, 0.0, 1.0), float("rotation", "Rotation", 0.0, -180.0, 180.0)]),
        kind(
            "stripes",
            "Stripes",
            "patterns",
            vec![],
            vec![int("count", "Count", 8.0, 1.0, 128.0), float("width", "Width", 0.5, 0.0, 1.0), float("softness", "Softness", 0.0, 0.0, 1.0), int("shift", "Diagonal shift", 0.0, -16.0, 16.0), choice("axis", "Direction", AXIS, 0)],
        ),
        kind("weave", "Weave", "patterns", vec![], vec![int("count", "Count", 8.0, 1.0, 64.0), float("width", "Thread width", 0.8, 0.1, 1.0), float("roundness", "Roundness", 0.7, 0.0, 1.0)]),
        kind("gradient_shape", "Gradient (axial, circular)", "patterns", vec![], vec![choice("mode", "Mode", GRADIENTS, 1), float("angle", "Angle", 0.0, -180.0, 180.0)]),
        kind("mesh", "Mesh", "patterns", vec![], vec![int("count", "Count", 8.0, 1.0, 128.0), float("width", "Line width", 0.1, 0.0, 1.0), float("softness", "Softness", 0.0, 0.0, 1.0)]),
    ]
}

pub(super) fn scatter() -> Vec<Kind> {
    let common = |v: &mut Vec<super::ParamSpec>| {
        v.extend([
            choice("pattern", "Shape (no pattern input)", SHAPES, 1),
            float("scale", "Scale", 0.8, 0.0, 4.0),
            float("rand_scale", "Random scale", 0.0, 0.0, 1.0),
            float("rand_angle", "Random rotation", 0.0, 0.0, 180.0),
            float("rand_lum", "Random luminance", 0.0, 0.0, 1.0),
            choice("blend", "Blend", &["Max", "Add"], 0),
            int("seed", "Seed", 0.0, 0.0, 1000.0),
        ])
    };
    let mut ts = vec![int("x_amount", "X amount", 8.0, 1.0, 128.0), int("y_amount", "Y amount", 8.0, 1.0, 128.0), float("offset", "Row offset", 0.0, 0.0, 1.0), float("rand_pos", "Random position", 0.0, 0.0, 1.0), float("mask_threshold", "Mask threshold", 0.5, 0.0, 1.0)];
    common(&mut ts);
    let mut sp = vec![int("count", "Count", 64.0, 1.0, 4096.0)];
    common(&mut sp);
    let mut cs = vec![int("count", "Count per ring", 12.0, 1.0, 128.0), int("rings", "Rings", 1.0, 1.0, 8.0), float("radius", "Radius", 0.35, 0.0, 0.5), float("spacing", "Ring spacing", 0.08, 0.0, 0.5), choice("follow", "Turn with the circle", &["No", "Yes"], 1)];
    common(&mut cs);
    vec![
        kind("tile_sampler", "Tile sampler", "patterns", vec!["pattern", "mask", "scale map"], ts),
        kind("shape_splatter", "Shape splatter", "patterns", vec!["pattern", "mask"], sp),
        kind("splatter_circular", "Splatter circular", "patterns", vec!["pattern"], cs),
    ]
}

pub(super) fn flood() -> Vec<Kind> {
    vec![
        kind("flood_fill_grey", "Flood fill to random grey", "filters", vec!["mask"], vec![float("min", "Min", 0.0, 0.0, 1.0), float("max", "Max", 1.0, 0.0, 1.0), int("seed", "Seed", 0.0, 0.0, 1000.0)]),
        kind("flood_fill_color", "Flood fill to random color", "filters", vec!["mask"], vec![int("seed", "Seed", 0.0, 0.0, 1000.0)]),
        kind(
            "flood_fill_gradient",
            "Flood fill to gradient",
            "filters",
            vec!["mask"],
            vec![float("angle", "Angle", 0.0, -180.0, 180.0), float("angle_random", "Angle random", 0.0, 0.0, 1.0), int("seed", "Seed", 0.0, 0.0, 1000.0)],
        ),
        kind("flood_fill_position", "Flood fill to position", "filters", vec!["mask"], vec![choice("axis", "Axis", FLOOD_AXES, 0)]),
        kind("flood_fill_size", "Flood fill to size", "filters", vec!["mask"], vec![choice("measure", "Measure", FLOOD_SIZES, 0), float("range", "Size shown as white", 0.25, 0.01, 1.0)]),
        kind("flood_fill_index", "Flood fill to index", "filters", vec!["mask"], vec![]),
    ]
}

const FLOOD_AXES: &[&str] = &["X and Y (color)", "X", "Y"];
const FLOOD_SIZES: &[&str] = &["Longest side", "Width", "Height", "Area"];

const IDS: &[&str] = &[
    "fractal_sum", "voronoi", "voronoi_fractal", "anisotropic_noise", "directional_noise", "gaussian_noise", "bnw_spots", "crystal", "moisture", "fur", "plasma",
    "waveform", "scratches", "polygon", "star", "stripes", "weave", "gradient_shape", "mesh", "tile_sampler", "shape_splatter", "splatter_circular",
    "flood_fill_grey", "flood_fill_color", "flood_fill_gradient", "flood_fill_position", "flood_fill_size", "flood_fill_index",
];

pub(super) fn run(id: &str, p: &dyn Fn(&str) -> f32, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Option<Result<Image, String>> {
    IDS.contains(&id).then(|| compute(id, p, graph_seed, side, inputs))
}

/// Fractal sum of gradient noise, `scale` cells at the first octave, each octave twice as fine and `roughness` as strong.
fn fbm(x: f32, y: f32, scale: u32, octaves: u32, roughness: f32, seed: u32) -> f32 {
    let (mut sum, mut amp, mut norm) = (0.0, 1.0, 0.0);
    for o in 0..octaves {
        let f = scale << o;
        sum += perlin(x * f as f32, y * f as f32, f, seed.wrapping_add(o * 7919)) * amp;
        norm += amp;
        amp *= roughness;
    }
    (sum / norm.max(1e-6) * 0.707 * 1.4 + 0.5).clamp(0.0, 1.0)
}

/// Value noise on a `px` x `py` lattice (wrapping), smooth between lattice points.
fn value_noise(x: f32, y: f32, px: u32, py: u32, smooth: f32, seed: u32) -> f32 {
    let (fx, fy) = (x * px as f32, y * py as f32);
    let (ix, iy) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - ix, fy - iy);
    let s = |t: f32| t + (t * t * (3.0 - 2.0 * t) - t) * smooth;
    let (tx, ty) = (s(tx), s(ty));
    let at = |a: f32, b: f32| hash01((a as i64).rem_euclid(px as i64) as u32, (b as i64).rem_euclid(py as i64) as u32, seed);
    let a = at(ix, iy) + (at(ix + 1.0, iy) - at(ix, iy)) * tx;
    let b = at(ix, iy + 1.0) + (at(ix + 1.0, iy + 1.0) - at(ix, iy + 1.0)) * tx;
    a + (b - a) * ty
}

/// Distances to the nearest and second nearest feature point, and the nearest one's cell.
fn voronoi(x: f32, y: f32, period: u32, jitter: f32, seed: u32) -> (f32, f32, (u32, u32)) {
    let (fx, fy) = (x * period as f32, y * period as f32);
    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
    let p = period as i64;
    let (mut d1, mut d2, mut cell) = (f32::MAX, f32::MAX, (0, 0));
    for dy in -2..=2 {
        for dx in -2..=2 {
            let (gx, gy) = (cx + dx, cy + dy);
            let (hx, hy) = (gx.rem_euclid(p) as u32, gy.rem_euclid(p) as u32);
            let ox = 0.5 + (hash01(hx, hy, seed) - 0.5) * jitter;
            let oy = 0.5 + (hash01(hx, hy, seed ^ 0x9e37_79b9) - 0.5) * jitter;
            let d = ((gx as f32 + ox - fx).powi(2) + (gy as f32 + oy - fy).powi(2)).sqrt();
            if d < d1 {
                d2 = d1;
                d1 = d;
                cell = (hx, hy);
            } else if d < d2 {
                d2 = d;
            }
        }
    }
    (d1, d2, cell)
}

fn compute(id: &str, p: &dyn Fn(&str) -> f32, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let s = side as usize;
    let seed = p("seed").round() as u32 ^ graph_seed.wrapping_mul(0x9e37_79b9);
    let iv = |name: &str| p(name).round().max(1.0) as u32;
    let texel = 1.0 / side as f32;
    let k1024 = side as f32 / 1024.0;
    match id {
        "fractal_sum" => {
            let (sc, oc, r) = (iv("scale"), iv("octaves"), p("roughness"));
            Ok(generate(s, |u, v| fbm(u, v, sc, oc, r, seed)))
        }
        "voronoi" => {
            let (sc, j, mode) = (iv("scale"), p("jitter"), p("mode").round() as usize);
            Ok(generate(s, |u, v| {
                let (d1, d2, c) = voronoi(u, v, sc, j, seed);
                match mode {
                    1 => ((d2 - d1) * 2.0).min(1.0),
                    2 => hash01(c.0, c.1, seed ^ 0x51ed),
                    3 => d2 * 0.7,
                    _ => d1,
                }
            }))
        }
        "voronoi_fractal" => {
            let (sc, oc, r) = (iv("scale"), iv("octaves"), p("roughness"));
            Ok(generate(s, |u, v| {
                let (mut sum, mut amp, mut norm) = (0.0, 1.0, 0.0);
                for o in 0..oc {
                    sum += voronoi(u, v, sc << o, 1.0, seed.wrapping_add(o * 131)).0 * amp;
                    norm += amp;
                    amp *= r;
                }
                sum / norm
            }))
        }
        "anisotropic_noise" => {
            let (px, py, sm) = (iv("x_scale"), iv("y_scale"), p("smoothness"));
            Ok(generate(s, |u, v| value_noise(u, v, px, py, sm, seed)))
        }
        "directional_noise" => {
            let (sc, st, axis) = (iv("scale"), iv("stretch"), p("axis").round() as usize);
            Ok(generate(s, |u, v| {
                let (a, b) = if axis == 0 { (u, v) } else { (v, u) };
                let (mut sum, mut amp, mut norm) = (0.0, 1.0, 0.0);
                for o in 0..4 {
                    sum += value_noise(a, b, (sc << o).max(1) / st.max(1) + 1, sc << o, 1.0, seed.wrapping_add(o)) * amp;
                    norm += amp;
                    amp *= 0.5;
                }
                sum / norm
            }))
        }
        "gaussian_noise" => {
            let mut img = generate(s, |u, v| hash01((u * side as f32) as u32, (v * side as f32) as u32, seed));
            crate::native::gaussian_planes(&mut img.data, 1, s, s, p("scale") * k1024 * 0.5);
            let (lo, hi) = img.data.iter().fold((f32::MAX, f32::MIN), |a, v| (a.0.min(*v), a.1.max(*v)));
            img.data.iter_mut().for_each(|x| *x = (*x - lo) / (hi - lo).max(1e-6));
            Ok(img)
        }
        "bnw_spots" => {
            let (sc, r) = (iv("scale"), p("roughness"));
            Ok(generate(s, |u, v| {
                let n = fbm(u, v, sc, 5, r, seed);
                ((n - 0.5) * 6.0 + 0.5).clamp(0.0, 1.0)
            }))
        }
        "crystal" => {
            let sc = iv("scale");
            Ok(generate(s, |u, v| {
                let (d1, d2, c) = voronoi(u, v, sc, 1.0, seed);
                let base = hash01(c.0, c.1, seed ^ 0xc0ff);
                (base * 0.7 + (1.0 - d1 / d2.max(1e-6)) * 0.3).clamp(0.0, 1.0)
            }))
        }
        "moisture" => {
            let (sc, wv) = (iv("scale"), p("warp"));
            Ok(generate(s, |u, v| {
                let (wx, wy) = (fbm(u, v, sc, 4, 0.5, seed ^ 1) - 0.5, fbm(u, v, sc, 4, 0.5, seed ^ 2) - 0.5);
                let n = fbm((u + wx * wv).rem_euclid(1.0), (v + wy * wv).rem_euclid(1.0), sc, 6, 0.55, seed);
                ((n - 0.5) * 1.6 + 0.5).clamp(0.0, 1.0)
            }))
        }
        "fur" => {
            let (d, len) = (iv("density"), p("length").max(1.0) * k1024);
            let mut img = generate(s, |u, v| {
                let h = hash01((u * d as f32) as u32 % d, (v * d as f32) as u32 % d, seed);
                ((h - 0.75) * 4.0).clamp(0.0, 1.0)
            });
            let taps = crate::native::taps(s, s, len, std::f32::consts::FRAC_PI_2);
            if let Some(t) = taps {
                img.data = crate::native::directional(&img.data, s, s, &t);
            }
            let hi = img.data.iter().fold(0.0f32, |a, v| a.max(*v)).max(1e-6);
            img.data.iter_mut().for_each(|x| *x /= hi);
            Ok(img)
        }
        "plasma" => {
            let sc = iv("scale") as f32;
            let tau = std::f32::consts::TAU;
            let ph: Vec<f32> = (0..6).map(|k| hash01(k, 0, seed) * tau).collect();
            let fr: Vec<f32> = (0..6).map(|k| (1.0 + (hash01(k, 1, seed) * sc).floor()).max(1.0)).collect();
            Ok(generate(s, |u, v| {
                let a = (u * fr[0] * tau + ph[0]).sin() + (v * fr[1] * tau + ph[1]).sin();
                let b = ((u + v) * fr[2] * tau + ph[2]).sin() + ((u - v) * fr[3] * tau + ph[3]).sin();
                let c = ((u * fr[4] + v * fr[5]) * tau + ph[4]).sin();
                ((a + b + c) / 5.0 * 0.5 + 0.5).clamp(0.0, 1.0)
            }))
        }
        "waveform" => {
            let (n, amp, fq, wd) = (iv("count") as f32, p("amplitude"), iv("frequency") as f32, p("width").max(1e-3));
            let tau = std::f32::consts::TAU;
            Ok(generate(s, |u, v| {
                let row = (v * n).floor();
                let ph = hash01(row as u32, 0, seed) * tau;
                let center = row + 0.5 + (u * fq * tau + ph).sin() * amp * 0.5;
                let d = (v * n - center).abs();
                (1.0 - d / (wd * 0.5)).clamp(0.0, 1.0)
            }))
        }
        "scratches" => {
            let count = iv("count") as usize;
            let (len, width) = (p("length"), p("width") * k1024 * texel);
            let (ang, ar) = (p("angle").to_radians(), p("angle_random"));
            // each scratch is listed in the grid cells it crosses
            let g = 16usize;
            let mut cells: Vec<Vec<usize>> = vec![Vec::new(); g * g];
            let segs: Vec<([f32; 2], [f32; 2], f32)> = (0..count as u32)
                .map(|i| {
                    let (cx, cy) = (hash01(i, 1, seed), hash01(i, 2, seed));
                    let a = ang + (hash01(i, 3, seed) - 0.5) * std::f32::consts::PI * ar;
                    let l = len * (0.5 + hash01(i, 4, seed) * 0.5) * 0.5;
                    ([cx - a.cos() * l, cy - a.sin() * l], [cx + a.cos() * l, cy + a.sin() * l], 0.4 + 0.6 * hash01(i, 5, seed))
                })
                .collect();
            for (k, (a, b, _)) in segs.iter().enumerate() {
                let steps = (((b[0] - a[0]).abs().max((b[1] - a[1]).abs()) * g as f32).ceil() as usize + 1) * 2;
                for t in 0..=steps {
                    let f = t as f32 / steps as f32;
                    let (x, y) = (a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f);
                    for (ox, oy) in [(0i64, 0i64), (1, 0), (-1, 0), (0, 1), (0, -1)] {
                        let c = ((y * g as f32).floor() as i64 + oy).rem_euclid(g as i64) as usize * g + ((x * g as f32).floor() as i64 + ox).rem_euclid(g as i64) as usize;
                        if cells[c].last() != Some(&k) {
                            cells[c].push(k);
                        }
                    }
                }
            }
            Ok(generate(s, |u, v| {
                let c = (v * g as f32) as usize % g * g + (u * g as f32) as usize % g;
                let mut best = 0.0f32;
                for k in &cells[c] {
                    let (a, b, lum) = segs[*k];
                    for (sx, sy) in [(0.0, 0.0), (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                        let q = [u + sx, v + sy];
                        let d = seg_dist(q, a, b);
                        best = best.max((1.0 - d / width.max(1e-6)).clamp(0.0, 1.0) * lum);
                    }
                }
                best
            }))
        }
        "polygon" | "star" => {
            let sc = p("scale").max(1e-4);
            let rot = p("rotation").to_radians();
            let (n, inner) = if id == "polygon" { (iv("sides") as f32, 1.0) } else { (iv("points") as f32, p("inner")) };
            let grad = id == "polygon" && p("fill").round() as usize == 1;
            let tau = std::f32::consts::TAU;
            Ok(generate(s, |u, v| {
                let (x, y) = ((u - 0.5) * 2.0 / sc, (v - 0.5) * 2.0 / sc);
                let r = (x * x + y * y).sqrt();
                let a = (y.atan2(x) - rot).rem_euclid(tau);
                let seg = tau / n;
                let t = (a % seg) / seg;
                let edge = if id == "polygon" {
                    (std::f32::consts::PI / n).cos() / ((t - 0.5) * seg).cos()
                } else {
                    // star: the edge goes from the tip (1) to the inner radius and back
                    let f = (t - 0.5).abs() * 2.0;
                    inner + (1.0 - inner) * f
                };
                if grad {
                    (1.0 - r / edge).clamp(0.0, 1.0)
                } else if r <= edge {
                    1.0
                } else {
                    0.0
                }
            }))
        }
        "stripes" => {
            let (n, wdt, soft, shift, axis) = (iv("count") as f32, p("width"), p("softness"), p("shift").round(), p("axis").round() as usize);
            Ok(generate(s, |u, v| {
                let (a, b) = if axis == 0 { (v, u) } else { (u, v) };
                let t = ((a + b * shift / n) * n).rem_euclid(1.0);
                let d = (t - 0.5).abs() * 2.0;
                let edge = wdt;
                let sw = soft.max(1e-4);
                ((edge - d) / sw + 0.5).clamp(0.0, 1.0)
            }))
        }
        "weave" => {
            let (n, wdt, round) = (iv("count") as f32, p("width"), p("roundness"));
            Ok(generate(s, |u, v| {
                let (cx, cy) = ((u * n).floor() as i64, (v * n).floor() as i64);
                let (fx, fy) = ((u * n).fract(), (v * n).fract());
                let over_h = (cx + cy) % 2 == 0;
                let profile = |d: f32| {
                    let x = (d / wdt).clamp(0.0, 1.0);
                    if x >= 1.0 {
                        0.0
                    } else {
                        (1.0 - x * x).sqrt() * round + (1.0 - round)
                    }
                };
                let horiz = profile(((fy - 0.5) * 2.0).abs()) * (0.55 + 0.45 * (fx * std::f32::consts::PI).sin());
                let vert = profile(((fx - 0.5) * 2.0).abs()) * (0.55 + 0.45 * (fy * std::f32::consts::PI).sin());
                if over_h {
                    horiz.max(vert * 0.6)
                } else {
                    vert.max(horiz * 0.6)
                }
            }))
        }
        "gradient_shape" => {
            let mode = p("mode").round() as usize;
            let (sn, cs) = p("angle").to_radians().sin_cos();
            Ok(generate(s, |u, v| {
                let (x, y) = (u - 0.5, v - 0.5);
                match mode {
                    0 => (cs * x + sn * y + 0.5).clamp(0.0, 1.0),
                    1 => 1.0 - ((cs * x + sn * y).abs() * 2.0).min(1.0),
                    _ => 1.0 - ((x * x + y * y).sqrt() * 2.0).min(1.0),
                }
            }))
        }
        "mesh" => {
            let (n, wdt, soft) = (iv("count") as f32, p("width") * 0.5, p("softness").max(1e-4));
            Ok(generate(s, |u, v| {
                let d = |t: f32| ((t * n).rem_euclid(1.0) - 0.5).abs();
                let e = (0.5 - d(u)).min(0.5 - d(v));
                ((wdt - e) / (soft * 0.5) + 0.5).clamp(0.0, 1.0)
            }))
        }
        "tile_sampler" | "shape_splatter" | "splatter_circular" => Ok(scatter_image(id, p, seed, s, inputs)),
        _ if id.starts_with("flood_fill") => {
            let m = grey(inputs.first().copied().flatten().ok_or("mask not connected")?);
            Ok(flood_fill(id, &m, p, seed))
        }
        _ => Err(format!("unknown node kind {id}")),
    }
}

fn seg_dist(q: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (abx, aby) = (b[0] - a[0], b[1] - a[1]);
    let t = (((q[0] - a[0]) * abx + (q[1] - a[1]) * aby) / (abx * abx + aby * aby).max(1e-12)).clamp(0.0, 1.0);
    ((q[0] - a[0] - abx * t).powi(2) + (q[1] - a[1] - aby * t).powi(2)).sqrt()
}

/// Bilinear sample of a pattern at `(u, v)` in 0..1, nothing outside.
fn pattern_at(img: &Image, u: f32, v: f32) -> f32 {
    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
        return 0.0;
    }
    let (w, h) = (img.w as usize, img.h as usize);
    let (x, y) = (u * w as f32 - 0.5, v * h as f32 - 0.5);
    let (x0, y0) = (x.floor().max(0.0) as usize, y.floor().max(0.0) as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = ((x - x0 as f32).clamp(0.0, 1.0), (y - y0 as f32).clamp(0.0, 1.0));
    let at = |xx: usize, yy: usize| img.data[yy * w + xx];
    let a = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
    let b = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
    a + (b - a) * ty
}

struct Item {
    centre: [f32; 2],
    half: f32,
    angle: f32,
    lum: f32,
}

/// Copies of a pattern (or a built-in shape) placed on a grid, at random or around circles.
fn scatter_image(id: &str, p: &dyn Fn(&str) -> f32, seed: u32, s: usize, inputs: &[Option<&Image>]) -> Image {
    let pattern = inputs.first().copied().flatten().map(grey);
    let mask = inputs.get(1).copied().flatten().map(grey);
    let scale_map = inputs.get(2).copied().flatten().map(grey);
    let shape_kind = p("pattern").round().max(0.0) as usize;
    let (scale, rs, ra, rl) = (p("scale"), p("rand_scale"), p("rand_angle").to_radians(), p("rand_lum"));
    let add = p("blend").round() as usize == 1;
    let rnd = |i: u32, k: u32| hash01(i, k, seed);
    let lookup = |m: &Image, x: f32, y: f32| m.data[((y.rem_euclid(1.0) * m.h as f32) as usize).min(m.h as usize - 1) * m.w as usize + ((x.rem_euclid(1.0) * m.w as f32) as usize).min(m.w as usize - 1)];
    let mut items: Vec<Item> = Vec::new();
    match id {
        "tile_sampler" => {
            let (nx, ny) = (p("x_amount").round().max(1.0) as u32, p("y_amount").round().max(1.0) as u32);
            let (off, rp, th) = (p("offset"), p("rand_pos"), p("mask_threshold"));
            for j in 0..ny {
                for i in 0..nx {
                    let k = j * nx + i;
                    let cx = (i as f32 + 0.5 + off * j as f32 + (rnd(k, 1) - 0.5) * rp) / nx as f32;
                    let cy = (j as f32 + 0.5 + (rnd(k, 2) - 0.5) * rp) / ny as f32;
                    if mask.as_ref().is_some_and(|m| lookup(m, cx, cy) < th) {
                        continue;
                    }
                    let sm = scale_map.as_ref().map_or(1.0, |m| lookup(m, cx, cy));
                    items.push(Item { centre: [cx, cy], half: 0.5 * scale * sm * (1.0 - rs * rnd(k, 3)) / nx.min(ny) as f32, angle: (rnd(k, 4) * 2.0 - 1.0) * ra, lum: 1.0 - rl * rnd(k, 5) });
                }
            }
        }
        "shape_splatter" => {
            let count = p("count").round().max(1.0) as u32;
            let cell = (count as f32).sqrt();
            for k in 0..count {
                let c = [rnd(k, 1), rnd(k, 2)];
                if mask.as_ref().is_some_and(|m| lookup(m, c[0], c[1]) < 0.5) {
                    continue;
                }
                items.push(Item { centre: c, half: 0.5 * scale * (1.0 - rs * rnd(k, 3)) / cell, angle: (rnd(k, 4) * 2.0 - 1.0) * ra, lum: 1.0 - rl * rnd(k, 5) });
            }
        }
        _ => {
            let (count, rings) = (p("count").round().max(1.0) as u32, p("rings").round().max(1.0) as u32);
            let (radius, spacing, follow) = (p("radius"), p("spacing"), p("follow").round() as usize == 1);
            for r in 0..rings {
                let rad = radius - spacing * r as f32;
                for i in 0..count {
                    let k = r * count + i;
                    let a = i as f32 / count as f32 * std::f32::consts::TAU;
                    let c = [0.5 + rad * a.cos(), 0.5 + rad * a.sin()];
                    let turn = if follow { a + std::f32::consts::FRAC_PI_2 } else { 0.0 };
                    let size = std::f32::consts::PI * rad.max(0.02) / count as f32;
                    items.push(Item { centre: c, half: scale * size * (1.0 - rs * rnd(k, 3)), angle: turn + (rnd(k, 4) * 2.0 - 1.0) * ra, lum: 1.0 - rl * rnd(k, 5) });
                }
            }
        }
    }
    // items listed in the grid cells their (rotated) square reaches, copies across the borders included
    let g = 32usize;
    let mut cells: Vec<Vec<u32>> = vec![Vec::new(); g * g];
    for (n, it) in items.iter().enumerate() {
        let r = it.half * std::f32::consts::SQRT_2;
        let (x0, x1) = (((it.centre[0] - r) * g as f32).floor() as i64, ((it.centre[0] + r) * g as f32).floor() as i64);
        let (y0, y1) = (((it.centre[1] - r) * g as f32).floor() as i64, ((it.centre[1] + r) * g as f32).floor() as i64);
        if (x1 - x0) as usize >= g || (y1 - y0) as usize >= g {
            cells.iter_mut().for_each(|c| c.push(n as u32));
            continue;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                cells[y.rem_euclid(g as i64) as usize * g + x.rem_euclid(g as i64) as usize].push(n as u32);
            }
        }
    }
    generate(s, |u, v| {
        let c = ((v * g as f32) as usize).min(g - 1) * g + ((u * g as f32) as usize).min(g - 1);
        let mut acc = 0.0f32;
        for n in &cells[c] {
            let it = &items[*n as usize];
            // nearest copy of the item across the wrapping borders
            let dx = (u - it.centre[0] + 0.5).rem_euclid(1.0) - 0.5;
            let dy = (v - it.centre[1] + 0.5).rem_euclid(1.0) - 0.5;
            let (sn, cs) = it.angle.sin_cos();
            let (lu, lv) = ((cs * dx + sn * dy) / it.half.max(1e-6), (-sn * dx + cs * dy) / it.half.max(1e-6));
            let val = match &pattern {
                Some(img) => pattern_at(img, (lu + 1.0) * 0.5, (lv + 1.0) * 0.5),
                None => shape(shape_kind, lu, lv, 0.5),
            } * it.lum;
            acc = if add { acc + val } else { acc.max(val) };
        }
        acc
    })
}

/// Each separate piece (4-connected, across the borders) of the mask gets its own value.
fn flood_fill(id: &str, m: &Image, p: &dyn Fn(&str) -> f32, seed: u32) -> Image {
    let (w, h) = (m.w as usize, m.h as usize);
    let on: Vec<bool> = m.data.iter().map(|v| *v > 0.5).collect();
    let mut label = vec![u32::MAX; w * h];
    // unwrapped position of every texel inside its piece, for the pieces' bounds
    let mut pos = vec![(0i32, 0i32); w * h];
    let mut bounds: Vec<[i32; 4]> = Vec::new();
    let mut stack = Vec::new();
    for start in 0..w * h {
        if !on[start] || label[start] != u32::MAX {
            continue;
        }
        let l = bounds.len() as u32;
        let (sx, sy) = ((start % w) as i32, (start / w) as i32);
        label[start] = l;
        pos[start] = (sx, sy);
        let mut b = [sx, sy, sx, sy];
        stack.push(start);
        while let Some(i) = stack.pop() {
            let (px, py) = pos[i];
            for (dx, dy) in [(1i32, 0i32), (-1, 0), (0, 1), (0, -1)] {
                let (nx, ny) = (px + dx, py + dy);
                let j = ny.rem_euclid(h as i32) as usize * w + nx.rem_euclid(w as i32) as usize;
                if on[j] && label[j] == u32::MAX {
                    label[j] = l;
                    pos[j] = (nx, ny);
                    b = [b[0].min(nx), b[1].min(ny), b[2].max(nx), b[3].max(ny)];
                    stack.push(j);
                }
            }
        }
        bounds.push(b);
    }
    let rnd = |l: u32, k: u32| hash01(l, k, seed);
    match id {
        "flood_fill_color" => {
            let data = (0..w * h).into_par_iter().flat_map_iter(|i| if label[i] == u32::MAX { [0.0; 3] } else { [rnd(label[i], 1), rnd(label[i], 2), rnd(label[i], 3)] }).collect();
            Image { w: m.w, h: m.h, n: 3, data }
        }
        "flood_fill_gradient" => {
            let (ang, ar) = (p("angle").to_radians(), p("angle_random"));
            let data = (0..w * h)
                .into_par_iter()
                .map(|i| {
                    let l = label[i];
                    if l == u32::MAX {
                        return 0.0;
                    }
                    let b = bounds[l as usize];
                    let a = ang + (rnd(l, 4) * 2.0 - 1.0) * std::f32::consts::PI * ar;
                    let (sn, cs) = a.sin_cos();
                    let (cx, cy) = ((b[0] + b[2]) as f32 * 0.5, (b[1] + b[3]) as f32 * 0.5);
                    let (hw, hh) = ((b[2] - b[0]) as f32 * 0.5 + 0.5, (b[3] - b[1]) as f32 * 0.5 + 0.5);
                    let reach = (hw * cs).abs() + (hh * sn).abs();
                    let (x, y) = (pos[i].0 as f32 - cx, pos[i].1 as f32 - cy);
                    ((x * cs + y * sn) / reach.max(1e-3) * 0.5 + 0.5).clamp(0.0, 1.0)
                })
                .collect();
            Image { w: m.w, h: m.h, n: 1, data }
        }
        "flood_fill_position" => {
            let axis = p("axis").round() as usize;
            let centre = |l: u32| {
                let b = bounds[l as usize];
                [((b[0] + b[2] + 1) as f32 * 0.5 / w as f32).rem_euclid(1.0), ((b[1] + b[3] + 1) as f32 * 0.5 / h as f32).rem_euclid(1.0), 0.0]
            };
            let at = |i: usize| if label[i] == u32::MAX { [0.0; 3] } else { centre(label[i]) };
            match axis {
                0 => Image { w: m.w, h: m.h, n: 3, data: (0..w * h).into_par_iter().flat_map_iter(at).collect() },
                _ => Image { w: m.w, h: m.h, n: 1, data: (0..w * h).into_par_iter().map(|i| at(i)[(axis - 1).min(1)]).collect() },
            }
        }
        "flood_fill_size" => {
            let (measure, range) = (p("measure").round() as usize, p("range").max(1e-3));
            let mut texels = vec![0u32; bounds.len()];
            label.iter().filter(|l| **l != u32::MAX).for_each(|l| texels[*l as usize] += 1);
            let size: Vec<f32> = bounds
                .iter()
                .zip(&texels)
                .map(|(b, t)| {
                    let (bw, bh) = ((b[2] - b[0] + 1) as f32 / w as f32, (b[3] - b[1] + 1) as f32 / h as f32);
                    let v = match measure {
                        0 => bw.max(bh),
                        1 => bw,
                        2 => bh,
                        _ => (*t as f32 / (w * h) as f32).sqrt(),
                    };
                    (v / range).min(1.0)
                })
                .collect();
            Image { w: m.w, h: m.h, n: 1, data: label.par_iter().map(|l| if *l == u32::MAX { 0.0 } else { size[*l as usize] }).collect() }
        }
        "flood_fill_index" => {
            let k = 1.0 / bounds.len().max(1) as f32;
            Image { w: m.w, h: m.h, n: 1, data: label.par_iter().map(|l| if *l == u32::MAX { 0.0 } else { (*l + 1) as f32 * k }).collect() }
        }
        _ => {
            let (lo, hi) = (p("min"), p("max"));
            let data = (0..w * h).into_par_iter().map(|i| if label[i] == u32::MAX { 0.0 } else { lo + (hi - lo) * rnd(label[i], 1) }).collect();
            Image { w: m.w, h: m.h, n: 1, data }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults(k: &Kind) -> impl Fn(&str) -> f32 + '_ {
        move |id: &str| k.params.iter().find(|x| x.id == id).map_or(0.0, |x| x.default[0])
    }

    #[test]
    fn generators_tile_and_stay_in_range() {
        let mut all = noises();
        all.extend(patterns());
        all.extend(scatter());
        for k in &all {
            let p = defaults(k);
            let img = run(&k.id, &p, 0, 64, &[]).unwrap().unwrap_or_else(|e| panic!("{}: {e}", k.id));
            assert!(img.data.iter().all(|v| (0.0..=1.0).contains(v) || k.id.contains("splatter") || k.id == "tile_sampler"), "{} range", k.id);
            if matches!(k.id.as_str(), "polygon" | "star" | "gradient_shape" | "splatter_circular") {
                continue;
            }
            let (w, n) = (64usize, img.n);
            let edge = (0..64).map(|y| (img.data[y * w * n] - img.data[(y * w + w - 1) * n]).abs()).sum::<f32>();
            let inner = (0..64).map(|y| (img.data[(y * w + 20) * n] - img.data[(y * w + 21) * n]).abs()).sum::<f32>();
            assert!(edge <= inner * 4.0 + 2.0, "{} seam {edge} vs {inner}", k.id);
        }
    }

    #[test]
    fn flood_fill_gives_each_piece_its_value() {
        let s = 32u32;
        let mut m = Image::filled(s, s, &[0.0]);
        for (x0, x1) in [(2usize, 10usize), (16, 30)] {
            for y in 4..12 {
                for x in x0..x1 {
                    m.data[y * 32 + x] = 1.0;
                }
            }
        }
        let p = |id: &str| if id == "max" { 1.0 } else { 0.0 };
        let g = run("flood_fill_grey", &p, 0, s, &[Some(&m)]).unwrap().unwrap();
        let (a, b) = (g.data[5 * 32 + 3], g.data[5 * 32 + 20]);
        assert_ne!(a, b);
        assert_eq!(a, g.data[11 * 32 + 9], "one value per piece");
        let gr = run("flood_fill_gradient", &p, 0, s, &[Some(&m)]).unwrap().unwrap();
        assert!(gr.data[8 * 32 + 2] < 0.2 && gr.data[8 * 32 + 9] > 0.8, "gradient across the piece");
        assert_eq!(gr.data[0], 0.0);
        let on = |id: &str, k: &'static str, v: f32| run(id, &move |n| if n == k { v } else if n == "range" { 1.0 } else { 0.0 }, 0, s, &[Some(&m)]).unwrap().unwrap();
        let (x, w) = (on("flood_fill_position", "axis", 1.0), on("flood_fill_size", "measure", 1.0));
        assert_eq!((x.data[5 * 32 + 3], x.data[5 * 32 + 20]), (6.0 / 32.0, 23.0 / 32.0));
        assert_eq!((w.data[5 * 32 + 3], w.data[5 * 32 + 20], w.data[0]), (8.0 / 32.0, 14.0 / 32.0, 0.0));
        let k = on("flood_fill_index", "", 0.0);
        assert_eq!((k.data[5 * 32 + 3], k.data[5 * 32 + 20]), (0.5, 1.0));
    }

    #[test]
    fn tile_sampler_places_its_pattern() {
        let pat = Image::filled(16, 16, &[1.0]);
        let p = |id: &str| match id {
            "x_amount" | "y_amount" => 4.0,
            "scale" => 0.5,
            _ => 0.0,
        };
        let t = run("tile_sampler", &p, 0, 128, &[Some(&pat)]).unwrap().unwrap();
        let mass = t.data.iter().sum::<f32>() / t.data.len() as f32;
        assert!((mass - 0.25).abs() < 0.02, "16 squares of half a cell: {mass}");
    }
}
