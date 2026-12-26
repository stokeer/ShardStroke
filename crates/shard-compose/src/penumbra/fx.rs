//! FX-map: patterns stamped on a quadtree. Octave `d` divides the image in `2^d x 2^d` cells; each cell stamps the
//! pattern `iterations` times. The function inside the node gives each stamp its colour, offset, size, rotation and
//! opacity from the cell's position, the octave and the iteration number.
//!
//! The profiles of the built-in patterns ([`profile`]) are adapted from MaterialCraft (`crates/nodes/src/pattern/
//! shape.rs`), Copyright (c) 2026 ArtCraft Team and the MaterialCraft contributors, MIT OR Apache-2.0
//! (https://github.com/storytold/materialcraft).

use rayon::prelude::*;
use shard_model::penumbra::MaterialGraph;

use super::func::{Program, Samples, BLOCK};
use super::nodes::{choice, int, kind, sample};
use super::{float, Kind};
use crate::Image;

const PATTERNS: &[&str] =
    &["Pattern input", "Square", "Disc", "Paraboloid", "Bell", "Gaussian", "Thorn", "Pyramid", "Brick", "Gradient", "Waves", "Half bell", "Ridged bell", "Capsule", "Cone", "Hemisphere"];
const BLENDS: &[&str] = &["Add", "Max", "Over", "Subtract"];
/// Most patterns one node stamps.
const MAX_STAMPS: usize = 1 << 21;
/// Rows of the image stamped together.
const BAND: usize = 32;

pub(super) fn kinds() -> Vec<Kind> {
    vec![kind(
        "fx_map",
        "FX-map",
        "patterns",
        vec!["background", "pattern", "map 1", "map 2"],
        vec![
            choice("pattern", "Pattern", PATTERNS, 4),
            float("variation", "Pattern variation", 0.25, 0.0, 1.0),
            int("octave_min", "First octave", 3.0, 0.0, 9.0),
            int("octave_max", "Last octave", 3.0, 0.0, 9.0),
            int("iterations", "Patterns per cell", 1.0, 1.0, 64.0),
            float("roughness", "Strength of the next octave", 0.5, 0.0, 1.0),
            float("size", "Pattern size", 1.0, 0.0, 4.0),
            choice("blend", "Blending", BLENDS, 0),
            int("seed", "Seed", 0.0, 0.0, 1000.0),
        ],
    )]
}

struct Stamp {
    centre: [f32; 2],
    half: [f32; 2],
    turn: [f32; 2],
    color: [f32; 3],
    opacity: f32,
}

/// Value of a pattern at local coordinates (-1..1 spans it); nothing outside a round one.
fn profile(pattern: usize, x: f32, y: f32, variation: f32) -> f32 {
    let r2 = x * x + y * y;
    let round = matches!(PATTERNS[pattern], "Disc" | "Paraboloid" | "Bell" | "Gaussian" | "Thorn" | "Waves" | "Half bell" | "Ridged bell" | "Cone" | "Hemisphere");
    if x.abs() > 1.0 || y.abs() > 1.0 || (round && r2 > 1.0) {
        return 0.0;
    }
    let bell = |t: f32| (1.0 - t.min(1.0)).powi(4);
    let falling = |at: f32| {
        let width = 1.0 - variation;
        let t = if width <= 0.0 { f32::from(at > 0.0) } else { (at / width).clamp(0.0, 1.0) };
        t * t * (2.0 * t - 3.0) + 1.0
    };
    match PATTERNS[pattern] {
        "Square" | "Disc" => 1.0,
        "Paraboloid" => 1.0 - r2,
        "Bell" => bell(r2),
        "Gaussian" => ((-11.1 * r2).exp() - 0.000_015_1).max(0.0),
        "Thorn" => (1.0 - r2.sqrt()).max(0.0).powi(4),
        "Pyramid" => 1.0 - x.abs().max(y.abs()),
        "Brick" if variation <= 0.0 => 1.0,
        "Brick" => {
            let fade = |c: f32| {
                let t = ((1.0 - c.abs()) / variation).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            };
            fade(x) * fade(y)
        }
        "Gradient" => (x + 1.0) * 0.5 * (1.0 - variation),
        "Waves" => (1.0 - r2) * (0.5 * (x * (6.0 * variation + 1.5) * std::f32::consts::TAU).cos() + 0.5),
        "Half bell" => bell(r2) * falling(x),
        "Ridged bell" => bell(r2) * (1.0 - x.abs()).powi(2),
        "Capsule" => {
            let tip = (x.abs() - 0.77 * variation).max(0.0);
            (1.0 - 20.0 * (y * y + tip * tip)).max(0.0)
        }
        "Cone" => (1.0 - r2.sqrt()).max(0.0),
        "Hemisphere" => (1.0 - r2).max(0.0).sqrt(),
        _ => 0.0,
    }
}

pub(super) fn run(p: &dyn Fn(&str) -> f32, function: Option<&MaterialGraph>, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let s = side as usize;
    let pattern = (p("pattern").round().max(0.0) as usize).min(PATTERNS.len() - 1);
    let picture = inputs.get(1).copied().flatten();
    if pattern == 0 && picture.is_none() {
        return Err("pattern not connected".into());
    }
    let (first, last) = (p("octave_min").round().max(0.0) as u32, p("octave_max").round().max(0.0) as u32);
    let last = last.max(first);
    let iterations = p("iterations").round().max(1.0) as usize;
    let total: usize = (first..=last).map(|d| (1usize << (2 * d)) * iterations).sum();
    if total > MAX_STAMPS {
        return Err(format!("{total} patterns: at most {MAX_STAMPS}"));
    }
    let seed = p("seed").round() as u32 ^ graph_seed.wrapping_mul(0x9e37_79b9);
    let default = default_function();
    let (prog, regs) = Program::fx(function.unwrap_or(&default), inputs, side, seed)?;
    let (rough, size, variation) = (p("roughness"), p("size"), p("variation"));

    let mut coloured = picture.is_some_and(|i| pattern == 0 && i.n >= 3) || inputs[0].is_some_and(|i| i.n >= 3);
    {
        let mut st = prog.state();
        prog.block(&mut st, &Samples::new());
        coloured |= st.width(regs[0]) > 1;
    }
    let mut stamps: Vec<Stamp> = Vec::with_capacity(total);
    for d in first..=last {
        let cells = 1usize << d;
        let (count, cell) = (cells * cells * iterations, 1.0 / cells as f32);
        let strength = rough.powi((d - first) as i32);
        let made: Vec<Vec<Stamp>> = (0..count.div_ceil(BLOCK))
            .into_par_iter()
            .map_init(
                || (prog.state(), Samples::new()),
                |(st, at), b| {
                    let start = b * BLOCK;
                    for i in 0..BLOCK {
                        let k = (start + i) / iterations;
                        at.pos[0][i] = ((k % cells) as f32 + 0.5) * cell;
                        at.pos[1][i] = ((k / cells) as f32 + 0.5) * cell;
                        at.number[i] = ((start + i) % iterations) as f32;
                        at.depth[i] = d as f32;
                    }
                    prog.block(st, at);
                    let v = |r: usize, c: usize, i: usize| if st.width(regs[r]) == 1 { st.at(regs[r], 0, i) } else { st.at(regs[r], c, i) };
                    (0..BLOCK.min(count - start))
                        .filter_map(|i| {
                            let opacity = v(4, 0, i) * strength;
                            let half = [0, 1].map(|c| (v(2, c, i) * size * cell * 0.5).abs().min(1.0));
                            if opacity <= 0.0 || half[0] <= 1e-6 || half[1] <= 1e-6 {
                                return None;
                            }
                            // the offset is in cells, so a function keeps its look from an octave to the next
                            let centre = [0, 1].map(|c| (at.pos[c][i] + v(1, c, i) * cell).rem_euclid(1.0));
                            let (sn, cs) = v(3, 0, i).to_radians().sin_cos();
                            Some(Stamp { centre, half, turn: [cs, sn], color: [0, 1, 2].map(|c| v(0, c, i)), opacity })
                        })
                        .collect()
                },
            )
            .collect();
        stamps.extend(made.into_iter().flatten());
    }

    let n = if coloured { 3 } else { 1 };
    let mut out = match inputs[0] {
        Some(bg) if n == 3 => super::colour(bg),
        Some(bg) => super::grey(bg),
        None => Image::filled(side, side, &vec![0.0; n]),
    };
    let texel = 1.0 / side as f32;
    let reach = |st: &Stamp| {
        let h = st.half.map(|h| h.max(0.5 * texel));
        let [cs, sn] = st.turn.map(f32::abs);
        [(h[0] * cs + h[1] * sn + texel) * side as f32, (h[0] * sn + h[1] * cs + texel) * side as f32]
    };
    // the stamps of every band of rows, in drawing order, with how many images down their copy is
    let bands = s.div_ceil(BAND);
    let mut lists: Vec<Vec<(u32, i32)>> = vec![Vec::new(); bands];
    for (k, st) in stamps.iter().enumerate() {
        let (cy, ry) = (st.centre[1] * side as f32, reach(st)[1]);
        for wrap in -1..=1 {
            let y = cy + (wrap * side as i32) as f32;
            let (lo, hi) = ((y - ry).floor().max(0.0), (y + ry).ceil().min(side as f32 - 1.0));
            if lo <= hi {
                (lo as usize / BAND..=hi as usize / BAND).for_each(|b| lists[b].push((k as u32, wrap)));
            }
        }
    }
    let mode = p("blend").round().max(0.0) as usize;
    let hard = matches!(PATTERNS[pattern], "Square" | "Disc");
    out.data.par_chunks_mut(BAND * s * n).zip(lists).enumerate().for_each(|(b, (rows, list))| {
        let mut px = [0.0f32; 4];
        for (k, wrap) in list {
            let st = &stamps[k as usize];
            let [rx, ry] = reach(st);
            // a pattern thinner than a texel covers part of it
            let half = st.half.map(|h| (h * side as f32).max(0.5));
            let cover = (st.half[0] * side as f32 / half[0]) * (st.half[1] * side as f32 / half[1]) * st.opacity;
            let (cx, cy) = (st.centre[0] * side as f32, st.centre[1] * side as f32 + (wrap * side as i32) as f32);
            let top = b * BAND;
            let (y0, y1) = ((cy - ry).floor().max(top as f32) as usize, ((cy + ry).ceil() as i64).clamp(-1, (top + rows.len() / (s * n)) as i64 - 1));
            let (x0, x1) = ((cx - rx).floor() as i64, (cx + rx).ceil() as i64);
            for y in y0 as i64..=y1 {
                let dy = y as f32 + 0.5 - cy;
                let row = &mut rows[(y as usize - top) * s * n..][..s * n];
                for x in x0..=x1 {
                    let dx = x as f32 + 0.5 - cx;
                    let (u, v) = ((st.turn[0] * dx + st.turn[1] * dy) / half[0], (-st.turn[1] * dx + st.turn[0] * dy) / half[1]);
                    let mut a = cover;
                    let mut color = st.color;
                    if pattern == 0 {
                        if u.abs() >= 1.0 || v.abs() >= 1.0 {
                            continue;
                        }
                        let Some(img) = picture else { continue };
                        sample(img, (u * 0.5 + 0.5) * img.w as f32 - 0.5, (v * 0.5 + 0.5) * img.h as f32 - 0.5, &mut px[..img.n.min(4)]);
                        if img.n >= 3 {
                            (0..3).for_each(|c| color[c] *= px[c]);
                        } else {
                            color = color.map(|c| c * px[0]);
                        }
                    } else if hard {
                        let edge = if PATTERNS[pattern] == "Disc" { (1.0 - u.hypot(v)) * half[0].min(half[1]) } else { ((1.0 - u.abs()) * half[0]).min((1.0 - v.abs()) * half[1]) };
                        let k = (edge + 0.5).clamp(0.0, 1.0);
                        if k <= 0.0 {
                            continue;
                        }
                        a *= k;
                    } else {
                        let k = profile(pattern, u, v, variation);
                        if k <= 0.0 {
                            continue;
                        }
                        a *= k;
                    }
                    let o = &mut row[x.rem_euclid(s as i64) as usize * n..][..n];
                    for (o, c) in o.iter_mut().zip(color) {
                        *o = match mode {
                            1 => o.max(c * a),
                            2 => *o + (c - *o) * a.min(1.0),
                            3 => *o - c * a,
                            _ => *o + c * a,
                        };
                    }
                }
            }
        }
    });
    Ok(out)
}

/// The function a new FX-map starts with: every pattern somewhere in its cell, turned and lit at random.
pub(super) fn default_function() -> MaterialGraph {
    let mut g = MaterialGraph::new(0, "FX-map");
    let set = |g: &mut MaterialGraph, id: u32, k: &str, v: f32| {
        if let Some(n) = g.node_mut(id) {
            n.params.insert(k.into(), shard_model::Tweak::Float(v));
        }
    };
    let end = g.add(super::func::FX_OUTPUT, [648.0, 120.0]);
    let rnd: Vec<u32> = (0..4).map(|k| g.add("fn_instance_random", [0.0, k as f32 * 120.0])).collect();
    for (k, id) in rnd.iter().enumerate() {
        set(&mut g, *id, "salt", k as f32);
    }
    let vec = g.add("fn_combine2", [216.0, 60.0]);
    let shift = g.add("fn_sub", [432.0, 60.0]);
    set(&mut g, shift, "b", 0.5);
    let turn = g.add("fn_mul", [432.0, 240.0]);
    set(&mut g, turn, "b", 360.0);
    g.connect(rnd[0], vec, 0);
    g.connect(rnd[1], vec, 1);
    g.connect(vec, shift, 0);
    g.connect(shift, end, 1);
    g.connect(rnd[2], turn, 0);
    g.connect(turn, end, 3);
    g.connect(rnd[3], end, 0);
    g
}

#[cfg(test)]
mod tests {
    use super::*;
    use shard_model::Tweak;

    fn params<'a>(list: &'a [(&'a str, f32)]) -> impl Fn(&str) -> f32 + 'a {
        let all = kinds();
        move |k| list.iter().find(|x| x.0 == k).map_or_else(|| all[0].params.iter().find(|p| p.id == k).unwrap().default[0], |x| x.1)
    }

    /// A function that leaves every pattern in the middle of its cell, at `size` of it.
    fn still(size: f32) -> MaterialGraph {
        let mut g = MaterialGraph::new(0, "f");
        let end = g.add(super::super::func::FX_OUTPUT, [0.0; 2]);
        g.node_mut(end).unwrap().params.insert("size".into(), Tweak::Float(size));
        g
    }

    #[test]
    fn stamps_every_cell_once() {
        let p = params(&[("pattern", 1.0), ("octave_min", 2.0), ("octave_max", 2.0)]);
        let img = run(&p, Some(&still(0.5)), 0, 64, &[None, None, None, None]).unwrap();
        let mass = img.data.iter().sum::<f32>() / (64.0 * 64.0);
        assert!((mass - 0.25).abs() < 1e-4, "{mass}");
        assert_eq!((img.data[8 * 64 + 8], img.data[0]), (1.0, 0.0));
        assert!(run(&params(&[("octave_max", 9.0), ("iterations", 64.0)]), None, 0, 64, &[None; 4]).is_err(), "refused, not hours of work");
    }

    #[test]
    fn tiles_across_the_borders() {
        // moved by half a cell, the patterns of the borders continue on the other side
        let mut g = still(0.5);
        let end = g.nodes[0].id;
        g.node_mut(end).unwrap().params.insert("offset".into(), Tweak::Float(0.5));
        let p = params(&[("pattern", 1.0), ("octave_min", 1.0), ("octave_max", 1.0)]);
        let img = run(&p, Some(&g), 0, 64, &[None; 4]).unwrap();
        assert_eq!((img.data[0], img.data[63], img.data[63 * 64], img.data[63 * 64 + 63]), (1.0, 1.0, 1.0, 1.0));
        let mass = img.data.iter().sum::<f32>() / (64.0 * 64.0);
        assert!((mass - 0.25).abs() < 1e-4, "{mass}");
    }

    #[test]
    fn same_look_at_any_size() {
        let p = params(&[("octave_max", 5.0)]);
        let mean = |s: u32| run(&p, None, 5, s, &[None; 4]).unwrap().data.iter().sum::<f32>() / (s * s) as f32;
        assert!((mean(128) - mean(512)).abs() < 0.01, "{} {}", mean(128), mean(512));
    }
}
