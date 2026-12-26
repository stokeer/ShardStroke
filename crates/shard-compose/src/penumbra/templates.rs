//! Materials a new graph can start from, made with the library's own nodes.

use std::collections::HashMap;

use shard_model::penumbra::MaterialGraph;
use shard_model::Tweak;

use super::OUTPUTS;

pub const NAMES: &[&str] = &["Bricks", "Stone pavement", "Wood planks", "Concrete", "Rusted metal", "Brushed metal", "Woven fabric", "Leather"];

struct Builder {
    g: MaterialGraph,
    ids: HashMap<&'static str, u32>,
    rows: HashMap<u32, u32>,
}

impl Builder {
    /// Node `name` in column `col` (below the others there), fed by the nodes named in `from` ("" leaves an input free).
    fn node(&mut self, name: &'static str, kind: &str, col: u32, params: &[(&str, f32)], from: &[&str]) {
        let row = self.rows.entry(col).or_insert(0);
        let id = self.g.add(kind, [col as f32 * 216.0, *row as f32 * 120.0]);
        *row += 1;
        self.ids.insert(name, id);
        if let Some(n) = self.g.node_mut(id) {
            n.params.extend(params.iter().map(|(k, v)| (k.to_string(), Tweak::Float(*v))));
        }
        for (k, src) in from.iter().enumerate().filter(|f| !f.1.is_empty()) {
            self.g.connect(self.ids[src], id, k as u8);
        }
    }

    /// Colours over the values of `from`: `(position, 0xrrggbb)`.
    fn ramp(&mut self, name: &'static str, col: u32, from: &str, keys: &[(f32, u32)]) {
        self.node(name, "gradient_map", col, &[], &[from]);
        let list = keys.iter().flat_map(|(p, c)| [*p, (c >> 16 & 255) as f32 / 255.0, (c >> 8 & 255) as f32 / 255.0, (c & 255) as f32 / 255.0]).collect();
        if let Some(n) = self.g.node_mut(self.ids[name]) {
            n.params.insert("gradient".into(), Tweak::List(list));
        }
    }

    /// The five outputs: the nodes named, a height that also makes the normal, and a base colour darkened in the
    /// hollows by `shade`.
    fn finish(mut self, base: &str, rough: &str, metal: &str, height: &str, normal: f32, shade: f32) -> MaterialGraph {
        let col = self.rows.keys().copied().max().unwrap_or(0) + 1;
        self.node("normal", "height_to_normal", col, &[("intensity", normal)], &[height]);
        self.node("ao", "ambient_occlusion", col, &[("radius", 16.0), ("depth", 0.08)], &[height]);
        self.node("shaded", "blend", col + 1, &[("mode", 3.0), ("opacity", shade)], &["ao", base]);
        for ((kind, ..), src) in OUTPUTS.iter().zip(["shaded", rough, metal, "normal", height]) {
            self.node(kind, kind, col + 2, &[], &[src]);
        }
        self.g
    }
}

/// The material `NAMES[i]`.
pub fn make(i: usize) -> Option<MaterialGraph> {
    let name = NAMES.get(i)?;
    let mut b = Builder { g: MaterialGraph::new(1, name), ids: HashMap::new(), rows: HashMap::new() };
    let no_metal: &[(&str, f32)] = &[("value", 0.0)];
    Some(match *name {
        "Bricks" => {
            b.node("tiles", "tile_generator", 0, &[("x_amount", 4.0), ("y_amount", 12.0), ("size_x", 0.955), ("size_y", 0.86), ("rand_lum", 0.0)], &[]);
            b.node("grain", "fractal_sum", 0, &[("scale", 8.0), ("octaves", 7.0), ("roughness", 0.6)], &[]);
            b.node("spots", "bnw_spots", 0, &[("scale", 12.0)], &[]);
            b.node("wobble", "fractal_sum", 0, &[("scale", 24.0), ("octaves", 3.0)], &[]);
            b.node("chipped", "warp", 1, &[("intensity", 0.5)], &["tiles", "wobble"]);
            b.node("pieces", "flood_fill_grey", 1, &[], &["tiles"]);
            b.node("bevel", "bevel", 2, &[("distance", 9.0), ("smoothing", 0.6)], &["chipped"]);
            b.node("tint", "blend", 2, &[("opacity", 0.35)], &["spots", "pieces"]);
            b.ramp("clay", 3, "tint", &[(0.0, 0x5a2a1e), (0.35, 0x8a4330), (0.7, 0xa85a40), (1.0, 0xc07a58)]);
            b.ramp("mortar", 3, "grain", &[(0.2, 0x77716a), (0.8, 0xa8a198)]);
            b.node("rough_face", "blend", 3, &[("mode", 3.0), ("opacity", 0.12)], &["grain", "bevel"]);
            b.node("color", "blend", 4, &[], &["clay", "mortar", "chipped"]);
            b.node("depth", "levels", 4, &[("out_low", 0.1), ("out_high", 0.9)], &["rough_face"]);
            b.node("rough", "levels", 4, &[("out_low", 0.7), ("out_high", 0.95)], &["spots"]);
            b.node("metal", "uniform_grey", 4, no_metal, &[]);
            b.finish("color", "rough", "metal", "depth", 3.0, 0.8)
        }
        "Stone pavement" => {
            b.node("stones", "arc_pavement", 0, &[("arcs", 3.0), ("rows", 18.0), ("stones", 6.0), ("bend", 0.9), ("gap", 0.14), ("bevel", 0.3)], &[]);
            b.node("lumps", "fractal_sum", 0, &[("scale", 16.0), ("octaves", 5.0), ("roughness", 0.45)], &[]);
            b.node("worn", "slope_blur", 1, &[("mode", 1.0), ("samples", 8.0), ("intensity", 0.8)], &["stones", "lumps"]);
            b.node("mask", "histogram_scan", 1, &[("position", 0.75), ("contrast", 0.85)], &["stones"]);
            b.node("pieces", "flood_fill_grey", 2, &[("min", 0.15), ("max", 0.9)], &["mask"]);
            b.node("surface", "blend", 2, &[("mode", 3.0), ("opacity", 0.12)], &["lumps", "worn"]);
            b.node("tint", "blend", 3, &[("opacity", 0.3)], &["lumps", "pieces"]);
            b.ramp("stone", 4, "tint", &[(0.1, 0x4c4a48), (0.5, 0x7d7a75), (0.9, 0xa9a49a)]);
            b.ramp("sand", 4, "lumps", &[(0.2, 0x3b3126), (0.8, 0x6b5a45)]);
            b.node("color", "blend", 5, &[], &["stone", "sand", "mask"]);
            b.node("rough", "levels", 5, &[("out_low", 0.55), ("out_high", 0.9)], &["lumps"]);
            b.node("metal", "uniform_grey", 5, no_metal, &[]);
            b.finish("color", "rough", "metal", "surface", 1.5, 0.6)
        }
        "Wood planks" => {
            b.node("planks", "tile_generator", 0, &[("x_amount", 5.0), ("y_amount", 2.0), ("size_x", 0.975), ("size_y", 0.994), ("offset", 0.37), ("rand_lum", 0.0)], &[]);
            b.node("grain", "anisotropic_noise", 0, &[("x_scale", 160.0), ("y_scale", 3.0)], &[]);
            b.node("rings", "fluid", 0, &[("scale", 3.0), ("flow", 0.5)], &[]);
            b.node("pieces", "flood_fill_grey", 1, &[], &["planks"]);
            b.node("flowing", "directional_warp", 1, &[("intensity", 60.0)], &["grain", "rings"]);
            b.node("figure", "blend", 2, &[("opacity", 0.45)], &["rings", "flowing"]);
            b.node("bevel", "bevel", 2, &[("distance", 4.0)], &["planks"]);
            b.node("tint", "blend", 3, &[("opacity", 0.45)], &["pieces", "figure"]);
            b.node("relief", "blend", 3, &[("mode", 3.0), ("opacity", 0.12)], &["flowing", "bevel"]);
            b.ramp("wood", 4, "tint", &[(0.1, 0x3d2413), (0.4, 0x6e4526), (0.65, 0x94643a), (0.95, 0xbd8d59)]);
            b.node("rough", "levels", 4, &[("out_low", 0.45), ("out_high", 0.75)], &["figure"]);
            b.node("metal", "uniform_grey", 4, no_metal, &[]);
            b.finish("wood", "rough", "metal", "relief", 2.0, 0.8)
        }
        "Concrete" => {
            b.node("stains", "fractal_sum", 0, &[("scale", 3.0), ("octaves", 8.0), ("roughness", 0.55)], &[]);
            b.node("sand", "gaussian_noise", 0, &[("scale", 1.5)], &[]);
            b.node("holes", "fx_map", 0, &[("pattern", 5.0), ("octave_min", 5.0), ("octave_max", 6.0), ("size", 0.35), ("blend", 1.0)], &[]);
            b.node("pores", "histogram_scan", 1, &[("position", 0.35), ("contrast", 0.6)], &["holes"]);
            b.node("skin", "blend", 1, &[("opacity", 0.07)], &["sand", "stains"]);
            b.node("surface", "blend", 2, &[("mode", 2.0), ("opacity", 0.5)], &["pores", "skin"]);
            b.ramp("color", 3, "surface", &[(0.0, 0x4d4b48), (0.35, 0x86837d), (0.8, 0xa9a59d)]);
            b.node("rough", "levels", 3, &[("out_low", 0.65), ("out_high", 0.95)], &["skin"]);
            b.node("metal", "uniform_grey", 3, no_metal, &[]);
            b.finish("color", "rough", "metal", "surface", 0.8, 0.6)
        }
        "Rusted metal" => {
            b.node("patches", "fractal_sum", 0, &[("scale", 3.0), ("octaves", 8.0), ("roughness", 0.6)], &[]);
            b.node("scale", "moisture", 0, &[("scale", 24.0), ("warp", 0.8)], &[]);
            b.node("lines", "scratches", 0, &[("count", 150.0), ("length", 0.3), ("width", 1.0)], &[]);
            b.node("rust_mask", "histogram_scan", 1, &[("position", 0.5), ("contrast", 0.75)], &["patches"]);
            b.node("crust", "blend", 1, &[("opacity", 0.45)], &["scale", "patches"]);
            b.ramp("rust", 2, "crust", &[(0.15, 0x2e140b), (0.45, 0x6d3216), (0.7, 0xa35524), (0.95, 0xc98445)]);
            b.ramp("steel", 2, "lines", &[(0.0, 0x6f7376), (1.0, 0xa3a7aa)]);
            b.node("lift", "blend", 2, &[("mode", 3.0)], &["crust", "rust_mask"]);
            b.node("color", "blend", 3, &[], &["rust", "steel", "rust_mask"]);
            b.node("rough", "levels", 3, &[("out_low", 0.35), ("out_high", 0.9)], &["rust_mask"]);
            b.node("metal", "levels", 3, &[("out_low", 1.0), ("out_high", 0.0)], &["rust_mask"]);
            b.node("height", "levels", 3, &[("out_low", 0.4), ("out_high", 0.8)], &["lift"]);
            b.finish("color", "rough", "metal", "height", 1.5, 0.5)
        }
        "Brushed metal" => {
            b.node("brush", "anisotropic_noise", 0, &[("x_scale", 3.0), ("y_scale", 400.0)], &[]);
            b.node("smudges", "moisture", 0, &[("scale", 3.0)], &[]);
            b.node("lines", "scratches", 0, &[("count", 60.0), ("length", 0.5), ("width", 1.0), ("angle_random", 0.05)], &[]);
            b.node("marks", "blend", 1, &[("mode", 6.0), ("opacity", 0.5)], &["lines", "brush"]);
            b.node("wear", "blend", 1, &[("opacity", 0.35)], &["smudges", "brush"]);
            b.ramp("color", 2, "marks", &[(0.0, 0x8d8f91), (1.0, 0xb9bbbd)]);
            b.node("rough", "levels", 2, &[("out_low", 0.22), ("out_high", 0.48)], &["wear"]);
            b.node("metal", "uniform_grey", 2, &[("value", 1.0)], &[]);
            b.node("height", "levels", 2, &[("out_low", 0.48), ("out_high", 0.52)], &["marks"]);
            b.finish("color", "rough", "metal", "height", 1.0, 0.0)
        }
        "Woven fabric" => {
            b.node("threads", "weave", 0, &[("count", 32.0), ("width", 0.9), ("roundness", 0.9)], &[]);
            b.node("lint", "messy_fibers", 0, &[("amount", 1500.0), ("length", 0.05), ("width", 1.0)], &[]);
            b.node("wash", "fractal_sum", 0, &[("scale", 4.0), ("octaves", 5.0)], &[]);
            b.node("loose", "warp", 1, &[("intensity", 0.2)], &["threads", "wash"]);
            b.node("fuzzy", "blend", 2, &[("mode", 1.0), ("opacity", 0.12)], &["lint", "loose"]);
            b.node("tint", "blend", 2, &[("opacity", 0.35)], &["loose", "wash"]);
            b.ramp("color", 3, "tint", &[(0.1, 0x1c2a3f), (0.5, 0x34507a), (0.95, 0x6d8bb5)]);
            b.node("rough", "levels", 3, &[("out_low", 0.8), ("out_high", 0.98)], &["fuzzy"]);
            b.node("metal", "uniform_grey", 3, no_metal, &[]);
            b.finish("color", "rough", "metal", "fuzzy", 1.0, 0.7)
        }
        _ => {
            b.node("cells", "voronoi", 0, &[("scale", 28.0), ("mode", 1.0)], &[]);
            b.node("wide", "fractal_sum", 0, &[("scale", 3.0), ("octaves", 3.0)], &[]);
            b.node("pores", "gaussian_noise", 0, &[("scale", 2.0)], &[]);
            b.node("creases", "warp", 1, &[("intensity", 2.0)], &["cells", "wide"]);
            b.node("round", "levels", 2, &[("in_high", 0.35), ("gamma", 1.8)], &["creases"]);
            b.node("skin", "blend", 3, &[("opacity", 0.12)], &["pores", "round"]);
            b.node("tint", "blend", 3, &[("opacity", 0.55)], &["wide", "round"]);
            b.ramp("color", 4, "tint", &[(0.05, 0x1d0f09), (0.45, 0x4a2615), (0.9, 0x7a4527)]);
            b.node("rough", "levels", 4, &[("out_low", 0.62), ("out_high", 0.38)], &["round"]);
            b.node("metal", "uniform_grey", 4, no_metal, &[]);
            b.node("height", "levels", 4, &[("out_low", 0.3), ("out_high", 0.7)], &["skin"]);
            b.finish("color", "rough", "metal", "height", 1.2, 0.5)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::penumbra::{input_count, kind, specs, Evaluator};

    #[test]
    fn every_template_makes_its_five_channels() {
        for (i, name) in NAMES.iter().enumerate() {
            let g = make(i).unwrap();
            for n in &g.nodes {
                assert!(kind(&n.kind).is_some(), "{name}: {}", n.kind);
                assert!(n.params.keys().all(|k| specs(n).iter().any(|s| s.id == *k)), "{name}: {} {:?}", n.kind, n.params.keys());
                assert!(g.links.iter().all(|l| l.to != n.id || (l.input as usize) < input_count(n)));
            }
            for (k, r) in Evaluator::new(1 << 28).outputs(&g, 128, &[0, 1, 2, 3, 4]).into_iter().enumerate() {
                let img = r.unwrap().unwrap_or_else(|e| panic!("{name} {k}: {e}"));
                assert!(img.data.iter().all(|v| (0.0..=1.0).contains(v)), "{name} {k}");
            }
        }
        assert!(make(NAMES.len()).is_none());
    }

    /// `SHARD_OUT=<folder> cargo test --release -p shard-compose template_sheet -- --ignored`: their channels as PPM.
    #[test]
    #[ignore]
    fn template_sheet() {
        let dir = std::path::PathBuf::from(std::env::var("SHARD_OUT").unwrap());
        for (i, name) in NAMES.iter().enumerate() {
            let g = make(i).unwrap();
            let t = std::time::Instant::now();
            let r = Evaluator::new(1 << 30).outputs(&g, 1024, &[0, 1, 2, 3, 4]);
            eprintln!("{name}: {:?} at 1024², {} nodes", t.elapsed(), g.nodes.len());
            for (k, img) in r.into_iter().enumerate() {
                let img = crate::penumbra::colour(&img.unwrap().unwrap());
                let mut out = format!("P6 {} {} 255\n", img.w, img.h).into_bytes();
                out.extend(img.data.iter().map(|v| (v * 255.0) as u8));
                std::fs::write(dir.join(format!("t{i}_{k}.ppm")), out).unwrap();
            }
        }
    }
}
