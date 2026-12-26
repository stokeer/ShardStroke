//! Bitmaps that fill a colour channel (base colour, emissive) of a project: format, header colour space, profile.
//!
//! usage: colour_bitmaps PROJECT.spp

use shard_formats::{image, Container};
use shard_model::{Effect, EffectKind, Layer, Source};

fn effects(es: &[Effect], layer: &str, out: &mut Vec<(String, u128, String)>) {
    for e in es {
        match &e.kind {
            EffectKind::Fill(f) => {
                for s in &f.sources {
                    if let Source::Bitmap { channels, resource: Some(r), .. } = s {
                        out.push((r.clone(), channels.0, layer.to_string()));
                    }
                }
            }
            EffectKind::Group { children } => effects(children, layer, out),
            _ => {}
        }
    }
}

fn walk(ls: &[Layer], out: &mut Vec<(String, u128, String)>) {
    for l in ls {
        effects(&l.content, &l.name, out);
        walk(&l.children, out);
    }
}

fn main() {
    let path = std::env::args().nth(1).expect("usage: colour_bitmaps PROJECT.spp");
    let mut c = Container::open(&path).expect("open");
    let mut all = Vec::new();
    for d in shard_model::import::import_project_stacks(&path).expect("stacks") {
        walk(&d.layers, &mut all);
    }
    all.sort();
    all.dedup();
    for (url, ch, layer) in all {
        let hash = url.rsplit("version=").next().unwrap_or("").trim_end_matches(".image").to_string();
        let Ok(b) = c.read(&format!("resources/{hash}.image")).or_else(|_| c.read(&format!("resources/{hash}"))) else { continue };
        let Ok(i) = image::decode(&b) else { continue };
        println!("{ch:#x} {:?} cs={} {}x{} '{}' on '{layer}'", i.format, i.color_space, i.width, i.height, url.split('?').next().unwrap_or(""));
    }
}
