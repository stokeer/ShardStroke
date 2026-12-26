//! Value by value comparison of a run of `tools/painter_probe/colour` with our composition of the project it saved.
//!
//! The reference keeps its normal channel green up, ours is green down.
//!
//! usage: colour_cases RUN_DIR [LIMIT] (prints the cases whose worst patch differs by more than LIMIT)

use shard_color::Depth;
use shard_engine::{bitmaps::read_image_file, project::Project};
use std::path::Path;

fn patches(w: u32, n: usize, data: &[f32]) -> Vec<[f32; 3]> {
    let step = w as usize / 8;
    (0..64)
        .map(|k| {
            let at = ((k / 8 * step + step / 2) * w as usize + k % 8 * step + step / 2) * n;
            std::array::from_fn(|c| data[at + c.min(n - 1)])
        })
        .collect()
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: colour_cases RUN_DIR [LIMIT]");
    let limit: f32 = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(1.0 / 255.0);
    let dir = Path::new(&dir);
    let cases: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("cases.json")).expect("cases.json")).expect("json");
    let file = dir.join("probe.spp");
    let project = Project::open(&file).expect("project");
    let colour = shard_engine::bitmaps::ProjectBitmaps::open(&file, 1024).expect("bitmaps").colour();
    let spaces = [Depth::Float, Depth::Int8, Depth::Int16].map(|d| colour.export_space(d));
    println!("engine {:?}, exports to {spaces:?}", colour.settings.engine);
    let mut worst = std::collections::BTreeMap::<&str, f32>::new();
    for case in cases.as_array().expect("list") {
        let text = |k: &str| case[k].as_str().unwrap_or("auto").to_string();
        let name = text("set");
        let set = project.sets.iter().position(|s| s.name == name).expect("set");
        let comp = project.compose(set, &[0, 1, 7, 22], 128);
        let maps: &[(&str, u32, Option<usize>)] = match text("channel").as_str() {
            "BaseColor" => &[("base_exr32f.exr", 0, Some(0)), ("base_png8.png", 0, Some(1)), ("base_png16.png", 0, Some(2))],
            "Normal" => &[("normal.exr", 22, None)],
            "Height" => &[("height.exr", 1, None)],
            _ => &[("rough.exr", 7, None)],
        };
        for &(map, bit, space) in maps {
            let Some(truth) = read_image_file(&dir.join("export").join(format!("{name}_{map}"))) else {
                println!("{name} {map}: not exported");
                continue;
            };
            let Some(img) = comp.channels.get(&bit) else {
                println!("{name} {map}: no channel");
                continue;
            };
            let mut data = img.data.clone();
            if let Some(k) = space {
                colour.encode(&spaces[k]).apply(&mut data, img.n);
            }
            if bit == 22 {
                data.chunks_exact_mut(3).for_each(|p| p[1] = 1.0 - p[1]);
            }
            let whole = map.ends_with("png");
            let ours = patches(img.w, img.n, &data);
            let theirs = patches(truth.w, truth.n, &truth.data);
            let mut max = (0.0f32, 0, 0);
            for (k, (a, b)) in ours.iter().zip(&theirs).enumerate() {
                for c in 0..3 {
                    let a = if whole { a[c].clamp(0.0, 1.0) } else { a[c] };
                    let d = (a - b[c]).abs() / b[c].abs().max(1.0);
                    if d > max.0 || d.is_nan() {
                        max = (d, k, c);
                    }
                }
            }
            let kind = worst.entry(map).or_default();
            *kind = kind.max(max.0);
            if std::env::var("SHARD_CASE").is_ok_and(|v| v == name) {
                ours.iter().zip(&theirs).enumerate().for_each(|(k, (a, b))| println!("  {map} {k:2} ours {a:.4?} theirs {b:.4?}"));
            }
            if max.0 > limit || max.0.is_nan() {
                let (d, k, _) = max;
                println!("{name} {} {} as {} -> {map}: {d:.5} at patch {k}: ours {:?} theirs {:?}", text("channel"), text("picture"), text("reads"), ours[k], theirs[k]);
            }
        }
    }
    println!("{} cases, worst difference per map: {worst:?}", cases.as_array().map_or(0, Vec::len));
}
