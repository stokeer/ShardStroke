//! Chimera, the procedural engine: runs a graph compiled in a `.sbsar` (`shard_compose::graph`) instead of the
//! external renderer, for the graphs measured against it (`docs/SBAM.md`). It takes the very request the external
//! renderer would get (values, bound images); anything it cannot run exactly returns `None` and goes to the external
//! renderer as before.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use shard_compose::Image;
use shard_formats::sbam::Sbam;

use crate::oracle::Request;

/// Graphs whose run matches the external renderer (256-1024, smooth and noise inputs, MAE on 0..255):
/// `histogram_scan` 0.25, `contrast_luminosity` 0, `sharpen` 0.26, `hsl_perceptive` 0.25-0.42, `light` 0.003-0.005, `blur_directional`
/// 0.001-0.005 along the axes and diagonals, `mg_curvature` 0.04-0.47 (micro details 0.2-0.43), `mg_mask_editor`
/// 0.02-0.37 (micro details included) and `mg_ambient_occlusion` 0-0.27 over the parameter sets measured; on the real
/// requests of a test vehicle (`SHARD_CHIMERA_CHECK=1`) 0-1.06. The micro ambient occlusion matches up to 512 (0.04-0.17)
/// and falls short above (half the occlusion at 1024, MAE 0.5; 1.6 at 2048): those go external, like nodes not
/// measured yet (other blur angles, FX-maps...).
fn validated(name: &str, req: &Request) -> bool {
    let value = |key: &str| req.values.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.split(',').next()?.trim().parse::<f32>().ok());
    match name {
        "histogram_scan" | "contrast_luminosity" | "sharpen" | "hsl_perceptive" | "light" | "mg_curvature" | "mg_mask_editor" => true,
        "mg_ambient_occlusion" => value("visibleifMicro").unwrap_or(0.0) == 0.0 || req.size_log2 <= 9,
        "blur_directional" => {
            let eighth = value("mblurangle").unwrap_or(0.0) * 8.0;
            (eighth - eighth.round()).abs() < 1e-4
        }
        _ => false,
    }
}

/// Attribute `key` of the XML element whose head is `head`.
fn attr<'a>(head: &'a str, key: &str) -> Option<&'a str> {
    let at = head.find(&format!(" {key}=\""))? + key.len() + 3;
    Some(&head[at..at + head[at..].find('"')?])
}

struct Parsed {
    graph: Sbam,
    /// A bitmap grunge: an embedded source through transforms, blends and levels only, no random numbers (0-0.13 at
    /// 256-2048 over Invert, Balance, Contrast, flips).
    bitmap_grunge: bool,
    /// `(identifier, uid, type, default)` of every input.
    inputs: Vec<(String, u32, u32, Vec<f32>)>,
}

fn parse(sbsar: &[u8]) -> Option<Parsed> {
    let files = shard_formats::sbsar::extract_content(sbsar).ok()?;
    let asm = files.iter().find(|(n, _)| n.ends_with(".sbsasm"))?;
    let xml = files.iter().find(|(n, _)| n.ends_with(".xml")).map(|(_, b)| String::from_utf8_lossy(b).into_owned())?;
    let graph = Sbam::parse(&asm.1).ok()?;
    let inputs = xml
        .split("<input ")
        .skip(1)
        .filter_map(|part| {
            let head = format!(" {}", &part[..part.find('>').unwrap_or(part.len())]);
            let id = attr(&head, "identifier")?.to_string();
            let uid = attr(&head, "uid")?.parse().ok()?;
            let ty = attr(&head, "type").and_then(|t| t.parse().ok()).unwrap_or(0);
            let default = attr(&head, "default").map(|d| d.split(',').filter_map(|t| t.trim().parse().ok()).collect()).unwrap_or_default();
            Some((id, uid, ty, default))
        })
        .collect();
    Some(Parsed { bitmap_grunge: bitmap_grunge(&graph), graph, inputs })
}

fn bitmap_grunge(g: &Sbam) -> bool {
    let random = |nd: &shard_formats::sbam::Node| nd.words.iter().any(|w| *w & 0xffff == 0x0532 || *w >> 16 == 0x0532);
    let measured = |nd: &shard_formats::sbam::Node| match nd.class {
        0x04 | 0x05 => nd.words.get(1).is_some_and(|f| f & 0x0400_0080 == 0),
        c => matches!(c, 0x20 | 0x21 | 0x02 | 0x03 | 0x1e | 0x1f),
    };
    let embedded = |nd: &shard_formats::sbam::Node| nd.words.get(1).is_some_and(|r| g.bitmap_bytes(*r).is_some());
    g.nodes.iter().any(|nd| matches!(nd.class, 0x20 | 0x21) && embedded(nd))
        && g.nodes.iter().all(|nd| measured(nd) && !random(nd))
}

/// Parsed graphs by archive, and results by request: a composition asks for the same graph output several times.
fn graphs() -> &'static Mutex<HashMap<u64, Option<Arc<Parsed>>>> {
    static G: OnceLock<Mutex<HashMap<u64, Option<Arc<Parsed>>>>> = OnceLock::new();
    G.get_or_init(Default::default)
}

/// Node results across requests: an edit re-runs only the nodes downstream of the values it changed
/// (`SHARD_CHIMERA_CACHE_MB`, default 1024).
fn nodes() -> &'static Mutex<shard_compose::graph::NodeCache> {
    static N: OnceLock<Mutex<shard_compose::graph::NodeCache>> = OnceLock::new();
    N.get_or_init(|| {
        let mb = std::env::var("SHARD_CHIMERA_CACHE_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(1024);
        Mutex::new(shard_compose::graph::NodeCache::new(mb << 20))
    })
}

fn results() -> &'static Mutex<HashMap<u64, Arc<Image>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Image>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Run the request with Chimera when its graph is one it runs exactly.
pub fn render_request(req: &Request) -> Option<Arc<Image>> {
    if std::env::var_os("SHARD_NO_CHIMERA").is_some() || req.output.as_deref().is_some_and(|o| o != "output") {
        return None;
    }
    let name = req.label.as_str();
    let key = crate::oracle::request_key(req);
    if let Some(hit) = results().lock().ok().and_then(|m| m.get(&key).cloned()) {
        return Some(hit);
    }
    let gkey = req.sbsar.len() as u64 ^ crate::oracle::hash_bytes(&req.sbsar);
    let parsed = {
        let cached = graphs().lock().ok().and_then(|m| m.get(&gkey).cloned());
        match cached {
            Some(p) => p,
            None => {
                let p = parse(&req.sbsar).map(Arc::new);
                if let Ok(mut m) = graphs().lock() {
                    m.insert(gkey, p.clone());
                }
                p
            }
        }
    }?;
    if !validated(name, req) && !parsed.bitmap_grunge {
        return None;
    }
    let mut params: shard_formats::sbam::Params = HashMap::new();
    for (id, uid, ty, default) in &parsed.inputs {
        if *ty == 5 {
            continue;
        }
        let v = req.values.iter().find(|(k, _)| k == id).and_then(|(_, v)| v.split(',').next()?.trim().parse::<f32>().ok());
        params.insert(*uid, v.or(default.first().copied()).unwrap_or(0.0));
    }
    let mut images = HashMap::new();
    let mut keys = HashMap::new();
    for (id, img) in &req.inputs {
        if let Some((_, uid, ..)) = parsed.inputs.iter().find(|(i, ..)| i == id) {
            images.insert(*uid, img.as_ref());
            keys.insert(*uid, crate::oracle::image_hash_shared(img));
        }
    }
    let side = 1u32 << req.size_log2;
    let t0 = std::time::Instant::now();
    let inputs = shard_compose::graph::Inputs { params, images, w: side, h: side };
    let out = shard_compose::graph::run_cached(&parsed.graph, &inputs, nodes(), gkey, &keys);
    if std::env::var_os("SHARD_TRACE_RENDER").is_some() {
        eprintln!("[chimera] {name} {side}x{side}: {} in {:?}", out.as_ref().map(|i| format!("n={}", i.n)).unwrap_or_else(|e| e.clone()), t0.elapsed());
    }
    let img = out.ok()?;
    if let Ok(mut m) = results().lock() {
        if m.len() > 256 {
            m.clear();
        }
        m.insert(key, img.clone());
    }
    Some(img)
}
