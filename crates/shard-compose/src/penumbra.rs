//! Penumbra: what each kind of material-graph node computes (`shard_model::penumbra`, `docs/PENUMBRA.md`). The
//! generators and filters are the native ones (`native`), so a graph and a layer stack compute them the same way;
//! blending, levels, uniform colours, height to normal and the outputs are graph nodes of their own. Every node runs
//! at the graph's size; results are kept by content (kind, values, size, seed and the keys of its inputs), so an edit
//! recomputes only the nodes downstream of it.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use rayon::prelude::*;
use shard_formats::sbsar::{DefaultValue, Widget};
use shard_model::penumbra::{MaterialGraph, Node};
use shard_model::{ChannelSet, Procedural, Source, Tweak};

use crate::{native, Image};

mod gen;
mod nodes;
mod nodes2;

#[derive(Debug, Clone, PartialEq)]
pub enum ParamKind {
    Float { min: f32, max: f32, int: bool },
    Color,
    Choice(&'static [&'static str]),
    /// Keys `position, r, g, b` (sRGB, like a colour), in any number.
    Gradient,
    /// Points `x, y` of a curve from 0..1 to 0..1.
    Curve,
}

#[derive(Debug, Clone)]
pub struct ParamSpec {
    pub id: String,
    pub label: String,
    pub default: Vec<f32>,
    pub kind: ParamKind,
}

#[derive(Debug, Clone)]
pub struct Kind {
    pub id: String,
    pub label: String,
    /// `noises`, `patterns`, `filters`, `adjust`, `transform`, `channels`, `blend`, `utility` or `outputs`.
    pub category: &'static str,
    pub inputs: Vec<&'static str>,
    pub params: Vec<ParamSpec>,
    /// The material channel an output node writes (`base_color`, `roughness`...).
    pub channel: Option<&'static str>,
}

/// Green up (OpenGL) or down (DirectX, what the viewport, the bakes and the projects use).
pub const NORMAL_FORMATS: &[&str] = &["OpenGL", "DirectX"];

pub const BLEND_MODES: &[&str] = &["Copy", "Add", "Subtract", "Multiply", "Screen", "Overlay", "Max", "Min"];

/// `(kind id, channel, label, channel bit)` of the output nodes, in channel order.
pub const OUTPUTS: &[(&str, &str, &str, u32)] = &[
    ("out_base_color", "base_color", "Base color", 0),
    ("out_roughness", "roughness", "Roughness", 7),
    ("out_metallic", "metallic", "Metallic", 13),
    ("out_normal", "normal", "Normal", 22),
    ("out_height", "height", "Height", 1),
];

/// Resource scheme of a fill source that reads its fill's graph: `penumbra:<channel>`.
pub const SCHEME: &str = "penumbra:";

pub fn is_graph_source(p: &Procedural) -> bool {
    p.resource.as_deref().is_some_and(|r| r.starts_with(SCHEME))
}

/// The channels a procedural layer writes.
pub fn fill_channels() -> ChannelSet {
    ChannelSet(OUTPUTS.iter().fold(0u128, |a, o| a | 1u128 << o.3))
}

/// The sources of a procedural layer's fill: one per output channel, each reading the graph.
pub fn fill_sources() -> Vec<Source> {
    OUTPUTS
        .iter()
        .map(|(_, channel, _, bit)| Source::Procedural {
            channels: ChannelSet(1u128 << bit),
            procedural: Procedural { resource: Some(format!("{SCHEME}{channel}")), ..Default::default() },
            opacity: 1.0,
        })
        .collect()
}

/// The graph's picture for channel `bit` at the graph's size; `None` when it has no output for it.
pub fn channel_image(g: &MaterialGraph, bit: u32) -> Option<Result<Arc<Image>, String>> {
    static SHARED: OnceLock<Mutex<Evaluator>> = OnceLock::new();
    let (kind, ..) = OUTPUTS.iter().find(|o| o.3 == bit)?;
    let id = g.nodes.iter().find(|n| n.kind == *kind)?.id;
    let side = 1u32 << g.size_log2.clamp(5, 13);
    let mut ev = SHARED.get_or_init(|| Mutex::new(Evaluator::new(512 << 20))).lock().ok()?;
    ev.run(g, side, &[id]).remove(&id)
}

fn float(id: &str, label: &str, default: f32, min: f32, max: f32) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![default], kind: ParamKind::Float { min, max, int: false } }
}

fn build() -> Vec<Kind> {
    let mut out = Vec::new();
    let native_kind = |id: &str, label: &str, category: &'static str, inputs: Vec<&'static str>| {
        let params = native::interface(&format!("{}{id}", native::SCHEME))
            .map(|i| {
                i.params
                    .iter()
                    .map(|p| {
                        let default = match &p.default {
                            DefaultValue::Float(v) => v.clone(),
                            DefaultValue::Int(v) => v.iter().map(|x| *x as f32).collect(),
                            DefaultValue::None => vec![0.0],
                        };
                        let (min, max) = match p.widget {
                            Widget::Slider { min, max, .. } => (min, max),
                            _ => (0.0, 1.0),
                        };
                        ParamSpec { id: p.identifier.clone(), label: p.label.clone(), default, kind: ParamKind::Float { min, max, int: p.ty == 4 } }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Kind { id: id.into(), label: label.into(), category, inputs, params, channel: None }
    };
    for (id, label) in native::generators() {
        out.push(native_kind(id, label, if id == "gradient" { "patterns" } else { "noises" }, vec![]));
    }
    out.extend(gen::noises());
    out.push(Kind { id: "uniform_grey".into(), label: "Uniform grey".into(), category: "patterns", inputs: vec![], params: vec![float("value", "Value", 0.5, 0.0, 1.0)], channel: None });
    out.push(Kind {
        id: "uniform_color".into(),
        label: "Uniform color".into(),
        category: "patterns",
        inputs: vec![],
        params: vec![ParamSpec { id: "color".into(), label: "Color".into(), default: vec![0.5, 0.5, 0.5], kind: ParamKind::Color }],
        channel: None,
    });
    out.extend(nodes::patterns());
    out.extend(gen::patterns());
    out.extend(gen::scatter());
    for (id, label) in native::filters() {
        let category = if matches!(id, "blur" | "directional_blur" | "sharpen" | "highpass") { "filters" } else { "adjust" };
        out.push(native_kind(id, label, category, vec!["input"]));
    }
    out.push(Kind {
        id: "levels".into(),
        label: "Levels".into(),
        category: "adjust",
        inputs: vec!["input"],
        params: vec![
            float("in_low", "Input low", 0.0, 0.0, 1.0),
            float("in_high", "Input high", 1.0, 0.0, 1.0),
            float("gamma", "Gamma", 1.0, 0.1, 10.0),
            float("out_low", "Output low", 0.0, 0.0, 1.0),
            float("out_high", "Output high", 1.0, 0.0, 1.0),
        ],
        channel: None,
    });
    out.extend(nodes::adjust());
    out.extend(nodes2::adjust());
    out.push(Kind {
        id: "height_to_normal".into(),
        label: "Height to normal".into(),
        category: "filters",
        inputs: vec!["height"],
        params: vec![
            float("intensity", "Intensity", 1.0, 0.0, 10.0),
            ParamSpec { id: "format".into(), label: "Format".into(), default: vec![1.0], kind: ParamKind::Choice(NORMAL_FORMATS) },
        ],
        channel: None,
    });
    out.extend(nodes::filters());
    out.extend(nodes2::filters());
    out.extend(gen::flood());
    out.extend(nodes::transforms());
    out.extend(nodes2::transforms());
    out.extend(nodes::channels());
    out.extend(nodes2::channels());
    out.push(Kind {
        id: "blend".into(),
        label: "Blend".into(),
        category: "blend",
        inputs: vec!["foreground", "background", "mask"],
        params: vec![
            ParamSpec { id: "mode".into(), label: "Mode".into(), default: vec![0.0], kind: ParamKind::Choice(BLEND_MODES) },
            float("opacity", "Opacity", 1.0, 0.0, 1.0),
        ],
        channel: None,
    });
    out.extend(nodes2::blends());
    out.push(Kind { id: "dot".into(), label: "Dot".into(), category: "utility", inputs: vec!["input"], params: vec![], channel: None });
    out.extend(nodes2::utility());
    for (id, channel, label, _) in OUTPUTS {
        out.push(Kind { id: (*id).into(), label: (*label).into(), category: "outputs", inputs: vec!["input"], params: vec![], channel: Some(channel) });
    }
    out
}

/// Every node kind, in menu order.
pub fn kinds() -> &'static [Kind] {
    static K: OnceLock<Vec<Kind>> = OnceLock::new();
    K.get_or_init(build)
}

pub fn kind(id: &str) -> Option<&'static Kind> {
    kinds().iter().find(|k| k.id == id)
}

/// Colour of gradient `keys` (`position, r, g, b` each, any order) at `t`.
pub fn gradient_at(keys: &[f32], t: f32) -> [f32; 3] {
    let mut k: Vec<&[f32]> = keys.chunks_exact(4).collect();
    if k.is_empty() {
        return [t, t, t];
    }
    k.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let first = k[0];
    if t <= first[0] {
        return [first[1], first[2], first[3]];
    }
    for w in k.windows(2) {
        let (a, b) = (w[0], w[1]);
        if t <= b[0] {
            let f = if b[0] - a[0] > 1e-6 { (t - a[0]) / (b[0] - a[0]) } else { 1.0 };
            return [a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f, a[3] + (b[3] - a[3]) * f];
        }
    }
    let last = k[k.len() - 1];
    [last[1], last[2], last[3]]
}

/// Value of the curve through `points` (`x, y` each) at `x`: monotone cubic (no overshoot between points).
pub fn curve_at(points: &[f32], x: f32) -> f32 {
    let mut p: Vec<(f32, f32)> = points.chunks_exact(2).map(|c| (c[0], c[1])).collect();
    if p.len() < 2 {
        return x;
    }
    p.sort_by(|a, b| a.0.total_cmp(&b.0));
    if x <= p[0].0 {
        return p[0].1.clamp(0.0, 1.0);
    }
    let n = p.len();
    if x >= p[n - 1].0 {
        return p[n - 1].1.clamp(0.0, 1.0);
    }
    let d: Vec<f32> = p.windows(2).map(|w| (w[1].1 - w[0].1) / (w[1].0 - w[0].0).max(1e-6)).collect();
    let mut m = vec![0.0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = if d[i - 1] * d[i] <= 0.0 { 0.0 } else { 2.0 / (1.0 / d[i - 1] + 1.0 / d[i]) };
    }
    let i = p.windows(2).position(|w| x <= w[1].0).unwrap_or(n - 2);
    let (x0, y0, x1, y1) = (p[i].0, p[i].1, p[i + 1].0, p[i + 1].1);
    let h = (x1 - x0).max(1e-6);
    let t = (x - x0) / h;
    let (t2, t3) = (t * t, t * t * t);
    let y = (2.0 * t3 - 3.0 * t2 + 1.0) * y0 + (t3 - 2.0 * t2 + t) * h * m[i] + (-2.0 * t3 + 3.0 * t2) * y1 + (t3 - t2) * h * m[i + 1];
    y.clamp(0.0, 1.0)
}

/// The node's value of `spec` (its own when set, else the default).
pub fn value(node: &Node, spec: &ParamSpec) -> Vec<f32> {
    match node.params.get(&spec.id) {
        Some(Tweak::Float(f)) => vec![*f],
        Some(Tweak::Int(i)) => vec![*i as f32],
        Some(Tweak::Float2(v)) => v.to_vec(),
        Some(Tweak::Float3(v)) => v.to_vec(),
        Some(Tweak::Float4(v)) => v.to_vec(),
        Some(Tweak::Bool(b)) => vec![if *b { 1.0 } else { 0.0 }],
        Some(Tweak::List(v)) if !v.is_empty() => v.clone(),
        _ => spec.default.clone(),
    }
}

/// What a node produced: its picture, or why it has none.
pub type Output = Result<Arc<Image>, String>;

/// Results of graph nodes by content, across evaluations.
pub struct Evaluator {
    cache: HashMap<u64, (Arc<Image>, u64)>,
    bytes: usize,
    budget: usize,
    tick: u64,
    /// Nodes reused and computed by the last [`Evaluator::run`].
    pub stats: (usize, usize),
}

impl Evaluator {
    pub fn new(budget: usize) -> Evaluator {
        Evaluator { cache: HashMap::new(), bytes: 0, budget, tick: 0, stats: (0, 0) }
    }

    /// Evaluate the nodes `wanted` (and what they read) at `side` x `side`.
    pub fn run(&mut self, g: &MaterialGraph, side: u32, wanted: &[u32]) -> HashMap<u32, Output> {
        self.tick += 1;
        self.stats = (0, 0);
        let mut pass = Pass { g, side, done: HashMap::new() };
        let mut out = HashMap::new();
        for id in wanted {
            out.insert(*id, self.eval(&mut pass, *id).map(|(img, _)| img));
        }
        self.trim();
        out
    }

    fn eval(&mut self, pass: &mut Pass, id: u32) -> Result<(Arc<Image>, u64), String> {
        if let Some(r) = pass.done.get(&id) {
            return r.clone();
        }
        pass.done.insert(id, Err("loop".into()));
        let r = self.compute(pass, id);
        pass.done.insert(id, r.clone());
        r
    }

    fn compute(&mut self, pass: &mut Pass, id: u32) -> Result<(Arc<Image>, u64), String> {
        let g = pass.g;
        let node = g.node(id).ok_or("no such node")?;
        let kind = kind(&node.kind).ok_or_else(|| format!("unknown node kind {}", node.kind))?;
        if node.disabled || kind.id == "dot" {
            let src = g.source(id, 0).ok_or(if node.disabled { "disabled, nothing on its first input" } else { "input not connected" })?;
            return self.eval(pass, src);
        }
        let mut inputs: Vec<Option<(Arc<Image>, u64)>> = Vec::with_capacity(kind.inputs.len());
        for k in 0..kind.inputs.len() {
            inputs.push(match g.source(id, k as u8) {
                Some(src) => Some(self.eval(pass, src).map_err(|e| format!("{}: {e}", kind.inputs[k]))?),
                None => None,
            });
        }
        let mut h = std::hash::DefaultHasher::new();
        node.kind.hash(&mut h);
        for p in &kind.params {
            for v in value(node, p) {
                v.to_bits().hash(&mut h);
            }
        }
        (pass.side, g.seed).hash(&mut h);
        for i in &inputs {
            i.as_ref().map_or(0, |x| x.1).hash(&mut h);
        }
        let key = h.finish();
        if let Some((img, used)) = self.cache.get_mut(&key) {
            *used = self.tick;
            self.stats.0 += 1;
            return Ok((img.clone(), key));
        }
        let t0 = std::time::Instant::now();
        let img = Arc::new(run_node(node, kind, g.seed, pass.side, &inputs.iter().map(|i| i.as_ref().map(|x| &*x.0)).collect::<Vec<_>>())?);
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("[penumbra] {} {}² {:.2} ms", node.kind, pass.side, t0.elapsed().as_secs_f64() * 1000.0);
        }
        self.stats.1 += 1;
        self.bytes += img.data.len() * 4;
        self.cache.insert(key, (img.clone(), self.tick));
        Ok((img, key))
    }

    fn trim(&mut self) {
        if self.bytes <= self.budget {
            return;
        }
        let mut by_age: Vec<(u64, u64)> = self.cache.iter().filter(|(_, v)| v.1 != self.tick).map(|(k, v)| (v.1, *k)).collect();
        by_age.sort_unstable();
        for (_, k) in by_age {
            if self.bytes <= self.budget {
                break;
            }
            if let Some((img, _)) = self.cache.remove(&k) {
                self.bytes -= img.data.len() * 4;
            }
        }
    }
}

struct Pass<'a> {
    g: &'a MaterialGraph,
    side: u32,
    done: HashMap<u32, Result<(Arc<Image>, u64), String>>,
}

fn grey(img: &Image) -> Image {
    if img.n == 1 {
        return img.clone();
    }
    let data = img.data.par_chunks(img.n).map(|c| 0.2126 * c[0] + 0.7152 * c[1.min(img.n - 1)] + 0.0722 * c[2.min(img.n - 1)]).collect();
    Image { w: img.w, h: img.h, n: 1, data }
}

fn colour(img: &Image) -> Image {
    match img.n {
        3 => img.clone(),
        1 => Image { w: img.w, h: img.h, n: 3, data: img.data.iter().flat_map(|v| [*v, *v, *v]).collect() },
        n => Image { w: img.w, h: img.h, n: 3, data: img.data.chunks(n).flat_map(|c| [c[0], c[1], c[2]]).collect() },
    }
}

fn blend(fg: &Image, bg: Option<&Image>, mask: Option<&Image>, mode: usize, opacity: f32) -> Image {
    let n = fg.n.max(bg.map_or(1, |b| b.n));
    let (fg, bg) = (if n == 3 { colour(fg) } else { fg.clone() }, bg.map(|b| if n == 3 { colour(b) } else { b.clone() }));
    let bg = bg.unwrap_or_else(|| Image::filled(fg.w, fg.h, &vec![0.0; n]));
    let mask = mask.map(grey);
    let op = |a: f32, b: f32| match mode {
        1 => a + b,
        2 => b - a,
        3 => a * b,
        4 => 1.0 - (1.0 - a) * (1.0 - b),
        5 => {
            if b < 0.5 {
                2.0 * a * b
            } else {
                1.0 - 2.0 * (1.0 - a) * (1.0 - b)
            }
        }
        6 => a.max(b),
        7 => a.min(b),
        _ => a,
    };
    let mut out = bg.clone();
    out.data.par_chunks_mut(n).enumerate().for_each(|(i, px)| {
        let k = opacity * mask.as_ref().map_or(1.0, |m| m.data[i]);
        for c in 0..n {
            let (a, b) = (fg.data[i * n + c], px[c]);
            px[c] = (b + (op(a, b).clamp(0.0, 1.0) - b) * k).clamp(0.0, 1.0);
        }
    });
    out
}

fn run_node(node: &Node, kind: &Kind, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
    let v = |id: &str| kind.params.iter().find(|p| p.id == id).map(|p| value(node, p)).unwrap_or_default();
    let f = |id: &str| v(id).first().copied().unwrap_or(0.0);
    let input = |k: usize| inputs.get(k).copied().flatten().ok_or_else(|| format!("{} not connected", kind.inputs.get(k).unwrap_or(&"input")));
    let native_proc = || {
        let mut p = native::procedural(&kind.id).ok_or("not a native node")?;
        for spec in &kind.params {
            let mut x = value(node, spec)[0];
            if spec.id == "seed" {
                x += graph_seed as f32;
            }
            p.tweaks.insert(spec.id.clone(), Tweak::Float(x));
        }
        Ok::<Procedural, String>(p)
    };
    if let Some(r) = nodes::run(&kind.id, &f, graph_seed, side, inputs) {
        return r;
    }
    if let Some(r) = nodes2::run(&kind.id, &f, &v, side, inputs) {
        return r;
    }
    if let Some(r) = gen::run(&kind.id, &f, graph_seed, side, inputs) {
        return r;
    }
    match kind.id.as_str() {
        "uniform_grey" => Ok(Image::filled(side, side, &[f("value")])),
        "uniform_color" => {
            let c = v("color");
            Ok(Image::filled(side, side, &[c[0], c[1], c[2]]))
        }
        "levels" => {
            let src = input(0)?;
            let (lo, hi, gamma, olo, ohi) = (f("in_low"), f("in_high"), f("gamma").max(1e-3), f("out_low"), f("out_high"));
            let span = if (hi - lo).abs() < 1e-6 { 1e-6 } else { hi - lo };
            let mut out = src.clone();
            out.data.par_iter_mut().for_each(|x| *x = olo + (ohi - olo) * ((*x - lo) / span).clamp(0.0, 1.0).powf(1.0 / gamma));
            Ok(out)
        }
        "height_to_normal" => Ok(crate::normal_from_height(&grey(input(0)?), f("intensity") * 1e-2, f("format").round() as usize == 0)),
        "blend" => Ok(blend(input(0)?, inputs.get(1).copied().flatten(), inputs.get(2).copied().flatten(), f("mode").round() as usize, f("opacity"))),
        _ if kind.channel.is_some() => {
            let src = input(0)?;
            Ok(if matches!(kind.channel, Some("base_color" | "normal")) { colour(src) } else { grey(src) })
        }
        _ if kind.inputs.is_empty() => {
            let data = native::generate(&native_proc()?, side, side).ok_or("not a generator")?;
            Ok(Image { w: side, h: side, n: 1, data })
        }
        _ => {
            let mut out = input(0)?.clone();
            native::apply(&native_proc()?, &mut out.data, out.n, out.w, out.h).ok_or("not a filter")?;
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph() -> (MaterialGraph, u32, u32, u32) {
        let mut g = MaterialGraph::new(1, "t");
        let noise = g.add("perlin", [0.0, 0.0]);
        let lv = g.add("levels", [0.0, 0.0]);
        let out = g.add("out_base_color", [0.0, 0.0]);
        g.connect(noise, lv, 0);
        g.connect(lv, out, 0);
        (g, noise, lv, out)
    }

    #[test]
    fn every_kind_runs() {
        let mut g = MaterialGraph::new(1, "all");
        let src = g.add("clouds", [0.0, 0.0]);
        let ids: Vec<u32> = kinds().iter().map(|k| g.add(&k.id, [0.0, 0.0])).collect();
        for (k, id) in kinds().iter().zip(&ids) {
            for i in 0..k.inputs.len() {
                g.connect(src, *id, i as u8);
            }
        }
        let r = Evaluator::new(1 << 28).run(&g, 64, &ids);
        for (k, id) in kinds().iter().zip(&ids) {
            let img = r[id].as_ref().unwrap_or_else(|e| panic!("{}: {e}", k.id));
            assert_eq!((img.w, img.h), (64, 64), "{}", k.id);
            assert!(img.data.iter().all(|v| v.is_finite()), "{}", k.id);
        }
    }

    #[test]
    fn edits_recompute_downstream_only() {
        let (mut g, _, lv, out) = graph();
        let mut ev = Evaluator::new(1 << 28);
        let a = ev.run(&g, 128, &[out])[&out].clone().unwrap();
        assert_eq!(ev.stats, (0, 3));
        ev.run(&g, 128, &[out]);
        assert_eq!(ev.stats, (3, 0));
        g.node_mut(lv).unwrap().params.insert("gamma".into(), Tweak::Float(2.0));
        let b = ev.run(&g, 128, &[out])[&out].clone().unwrap();
        assert_eq!(ev.stats, (1, 2));
        assert_ne!(a.data, b.data);
        g.node_mut(lv).unwrap().params.remove("gamma");
        let c = ev.run(&g, 128, &[out])[&out].clone().unwrap();
        assert_eq!(ev.stats, (3, 0));
        assert_eq!(a.data, c.data);
    }

    /// `SHARD_TRACE_TIMING=1 cargo test --release -p shard-compose penumbra_1k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn penumbra_1k() {
        let (mut g, _, lv, out) = graph();
        let mut ev = Evaluator::new(1 << 30);
        for side in [256, 1024, 2048] {
            let t = std::time::Instant::now();
            ev.run(&g, side, &[out]);
            let cold = t.elapsed();
            g.node_mut(lv).unwrap().params.insert("gamma".into(), Tweak::Float(1.5 + side as f32 * 1e-4));
            let t = std::time::Instant::now();
            ev.run(&g, side, &[out]);
            eprintln!("perlin -> levels -> base color {side}²: cold {cold:?}, levels edit {:?}", t.elapsed());
        }
    }

    #[test]
    fn disabled_nodes_and_dots_pass_their_input() {
        let (mut g, noise, lv, out) = graph();
        let mut ev = Evaluator::new(1 << 28);
        let n = ev.run(&g, 64, &[noise])[&noise].clone().unwrap();
        g.node_mut(lv).unwrap().disabled = true;
        assert!(Arc::ptr_eq(ev.run(&g, 64, &[lv])[&lv].as_ref().unwrap(), &n));
        assert!(ev.run(&g, 64, &[out])[&out].is_ok());
        g.node_mut(lv).unwrap().disabled = false;
        let dot = g.add("dot", [0.0, 0.0]);
        g.connect(noise, dot, 0);
        assert!(Arc::ptr_eq(ev.run(&g, 64, &[dot])[&dot].as_ref().unwrap(), &n));
    }

    /// `cargo test --release -p shard-compose all_kinds_1k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn all_kinds_1k() {
        let mut g = MaterialGraph::new(1, "all");
        let src = g.add("clouds", [0.0, 0.0]);
        let mut ev = Evaluator::new(1 << 31);
        ev.run(&g, 1024, &[src]);
        let mut rows = Vec::new();
        for k in kinds() {
            let id = g.add(&k.id, [0.0, 0.0]);
            for i in 0..k.inputs.len() {
                g.connect(src, id, i as u8);
            }
            let t = std::time::Instant::now();
            let r = ev.run(&g, 1024, &[id]);
            rows.push((t.elapsed().as_secs_f64() * 1000.0, k.id.clone(), r[&id].is_ok()));
        }
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (ms, id, ok) in rows {
            eprintln!("{id:24} {ms:8.1} ms {}", if ok { "" } else { "ERROR" });
        }
    }

    #[test]
    fn missing_input_is_reported() {
        let (mut g, noise, lv, out) = graph();
        g.disconnect(lv, 0);
        let r = Evaluator::new(1 << 28).run(&g, 32, &[out, noise]);
        assert!(r[&out].as_ref().unwrap_err().contains("not connected"));
        assert!(r[&noise].is_ok());
    }

    #[test]
    fn normals_are_green_down_and_curvature_reads_them() {
        let mut g = MaterialGraph::new(1, "t");
        let (dome, n, c) = (g.add("shape", [0.0; 2]), g.add("height_to_normal", [0.0; 2]), g.add("curvature", [0.0; 2]));
        g.node_mut(dome).unwrap().params.insert("pattern".into(), Tweak::Float(2.0));
        assert!(g.connect(dome, n, 0) && g.connect(n, c, 0));
        let r = Evaluator::new(1 << 28).run(&g, 256, &[n, c]);
        let at = |id: u32, x: usize, y: usize, ch: usize| {
            let i = r[&id].as_ref().unwrap();
            i.data[(y * 256 + x) * i.n + ch]
        };
        assert!(at(n, 192, 128, 0) > 0.5 && at(n, 64, 128, 0) < 0.5, "red leans right on the right side");
        assert!(at(n, 128, 192, 1) > 0.5 && at(n, 128, 64, 1) < 0.5, "green leans down on the lower side");
        assert!(at(c, 128, 128, 0) > 0.5, "a dome is convex");
    }
}
