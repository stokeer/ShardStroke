//! Penumbra: what each kind of material-graph node computes (`shard_model::penumbra`, `docs/PENUMBRA.md`). The
//! generators and filters are the native ones (`native`), so a graph and a layer stack compute them the same way;
//! blending, levels, uniform colours, height to normal and the outputs are graph nodes of their own. Every node runs
//! at the graph's size; results are kept by content (kind, values, size, seed and the keys of its inputs), so an edit
//! recomputes only the nodes downstream of it.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use rayon::prelude::*;
use shard_formats::sbsar::{DefaultValue, Widget};
use shard_model::penumbra::{MaterialGraph, Node, GRAPH_INPUT, GRAPH_OUTPUT, SUBGRAPH};
use shard_model::{ChannelSet, Procedural, Source, Tweak};

use crate::{native, BitmapProvider, Image, MeshMap, MeshMaps};

pub mod func;
mod fx;
mod gen;
mod material;
mod nodes;
mod nodes2;
mod nodes3;
pub mod templates;
mod text;

use material::Material;

#[derive(Debug, Clone, PartialEq)]
pub enum ParamKind {
    Float { min: f32, max: f32, int: bool },
    Color,
    Choice(&'static [&'static str]),
    /// Keys `position, r, g, b` (sRGB, like a colour), in any number.
    Gradient,
    /// Points `x, y` of a curve from 0..1 to 0..1.
    Curve,
    /// Words, and the ones it starts with.
    Text(String),
    /// A picture of the project or the shelf, by its address.
    Picture,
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
    /// `noises`, `patterns`, `filters`, `adjust`, `transform`, `channels`, `blend`, `material`, `function`, `inputs`,
    /// `utility` or `outputs`; the nodes of a function graph have their own (`func`).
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

/// All the channels of a material on one link.
pub const OUT_MATERIAL: &str = "out_material";

const MESH_MAP: &str = "mesh_map";
const BITMAP: &str = "bitmap";
const MESH_MAPS: &[(&str, MeshMap)] = &[
    ("Ambient occlusion", MeshMap::AmbientOcclusion),
    ("Curvature", MeshMap::Curvature),
    ("World space normal", MeshMap::WorldNormal),
    ("Normal", MeshMap::NormalBase),
    ("Position", MeshMap::Position),
    ("UV coverage", MeshMap::UvMask),
];
const MESH_MAP_NAMES: &[&str] = &["Ambient occlusion", "Curvature", "World space normal", "Normal", "Position", "UV coverage"];

/// The pictures a graph reads from outside it: the texture set's mesh maps and bitmaps.
#[derive(Default, Clone)]
pub struct Externals {
    images: HashMap<String, (Arc<Image>, u64)>,
}

impl Externals {
    fn wanted(g: &MaterialGraph, out: &mut Vec<String>) {
        for n in &g.nodes {
            if let Some(k) = external_of(n) {
                out.push(k);
            }
            if let Some(inner) = n.instance() {
                Externals::wanted(&inner, out);
            }
        }
    }

    pub fn needed(g: &MaterialGraph) -> bool {
        let mut v = Vec::new();
        Externals::wanted(g, &mut v);
        !v.is_empty()
    }

    pub fn collect(g: &MaterialGraph, maps: &dyn MeshMaps, bitmaps: &dyn BitmapProvider) -> Externals {
        let mut names = Vec::new();
        Externals::wanted(g, &mut names);
        let mut images = HashMap::new();
        for name in names {
            if images.contains_key(&name) {
                continue;
            }
            let img = match name.strip_prefix("mesh:") {
                Some(i) => i.parse::<usize>().ok().and_then(|i| MESH_MAPS.get(i)).and_then(|m| maps.mesh_map(m.1)),
                None => bitmaps.bitmap(&name),
            };
            if let Some(img) = img {
                let key = content_key(&img);
                images.insert(name, (img, key));
            }
        }
        Externals { images }
    }
}

/// The outside picture node `n` reads.
fn external_of(n: &Node) -> Option<String> {
    match n.kind.as_str() {
        MESH_MAP => Some(format!("mesh:{}", kind(MESH_MAP)?.params.first().map_or(0, |p| value(n, p)[0].round() as usize))),
        BITMAP => match n.params.get("picture") {
            Some(Tweak::Text(t)) if !t.is_empty() => Some(t.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn content_key(img: &Image) -> u64 {
    let parts: Vec<u64> = img
        .data
        .par_chunks(1 << 16)
        .map(|c| c.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, v| (h ^ v.to_bits() as u64).wrapping_mul(0x0100_0000_01b3)))
        .collect();
    let mut h = std::hash::DefaultHasher::new();
    (img.w, img.h, img.n, parts).hash(&mut h);
    h.finish()
}

/// The graph's picture for channel `bit` at the graph's size; `None` when it has no output for it.
pub fn channel_image(g: &MaterialGraph, bit: u32, maps: &dyn MeshMaps, bitmaps: &dyn BitmapProvider) -> Option<Result<Arc<Image>, String>> {
    static SHARED: OnceLock<Mutex<Evaluator>> = OnceLock::new();
    let k = OUTPUTS.iter().position(|o| o.3 == bit)?;
    let side = 1u32 << g.size_log2.clamp(5, 13);
    let ext = Externals::collect(g, maps, bitmaps);
    let mut ev = SHARED.get_or_init(|| Mutex::new(Evaluator::new(512 << 20))).lock().ok()?;
    ev.set_externals(ext);
    ev.outputs(g, side, &[k]).pop()?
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
    out.extend(nodes3::noises());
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
    out.extend(nodes3::patterns());
    out.extend(gen::scatter());
    out.extend(fx::kinds());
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
    out.extend(nodes3::adjust());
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
    out.extend(nodes3::filters());
    out.extend(gen::flood());
    out.extend(nodes::transforms());
    out.extend(nodes2::transforms());
    out.extend(nodes3::transforms());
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
    out.extend(material::kinds());
    let images = || vec!["input 1", "input 2", "input 3", "input 4"];
    out.push(nodes::kind(PIXEL_PROCESSOR, "Pixel processor", "function", images(), vec![nodes::int("seed", "Seed", 0.0, 0.0, 1000.0)]));
    out.push(nodes::kind(VALUE_PROCESSOR, "Value processor", "function", images(), vec![nodes::int("seed", "Seed", 0.0, 0.0, 1000.0)]));
    out.push(nodes::kind(MESH_MAP, "Mesh map", "inputs", vec![], vec![nodes::choice("map", "Map", MESH_MAP_NAMES, 0)]));
    out.push(nodes::kind(BITMAP, "Bitmap", "inputs", vec![], vec![ParamSpec { id: "picture".into(), label: "Picture".into(), default: vec![], kind: ParamKind::Picture }]));
    out.push(nodes::kind(GRAPH_INPUT, "Graph input", "inputs", vec![], vec![float("value", "Value when not linked", 0.5, 0.0, 1.0)]));
    out.push(nodes::kind(SUBGRAPH, "Subgraph", "utility", vec![], vec![]));
    out.push(Kind { id: "dot".into(), label: "Dot".into(), category: "utility", inputs: vec!["input"], params: vec![], channel: None });
    out.extend(nodes2::utility());
    for (id, channel, label, _) in OUTPUTS {
        out.push(Kind { id: (*id).into(), label: (*label).into(), category: "outputs", inputs: vec!["input"], params: vec![], channel: Some(channel) });
    }
    out.push(Kind { id: OUT_MATERIAL.into(), label: "Material output".into(), category: "outputs", inputs: vec!["material"], params: vec![], channel: Some("material") });
    out.push(Kind { id: GRAPH_OUTPUT.into(), label: "Graph output".into(), category: "outputs", inputs: vec!["input"], params: vec![], channel: Some("graph") });
    out
}

/// Every node kind, in menu order.
pub fn kinds() -> &'static [Kind] {
    static K: OnceLock<Vec<Kind>> = OnceLock::new();
    K.get_or_init(build)
}

/// The kind `id`, of a material graph or of a function graph.
pub fn kind(id: &str) -> Option<&'static Kind> {
    static AT: OnceLock<HashMap<&'static str, &'static Kind>> = OnceLock::new();
    AT.get_or_init(|| func::kinds().iter().chain(kinds()).map(|k| (k.id.as_str(), k)).collect()).get(id).copied()
}

/// What a node's inner graph is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Pictures: a material graph.
    Graph,
    /// Numbers: a function (`func`).
    Function,
}

pub const PIXEL_PROCESSOR: &str = "pixel_processor";
pub const VALUE_PROCESSOR: &str = "value_processor";
pub const FX_MAP: &str = "fx_map";

impl Scope {
    /// The kinds of node a graph of this scope takes.
    pub fn kinds(self) -> &'static [Kind] {
        match self {
            Scope::Graph => kinds(),
            Scope::Function => func::kinds(),
        }
    }
}

/// The graph inside nodes of kind `id`; `None` for a kind without one.
pub fn inner_scope(id: &str) -> Option<Scope> {
    match id {
        PIXEL_PROCESSOR | VALUE_PROCESSOR | FX_MAP => Some(Scope::Function),
        SUBGRAPH => Some(Scope::Graph),
        _ => None,
    }
}

/// The inner graph a new node of kind `id` starts with.
pub fn starting_inner(id: &str) -> Option<MaterialGraph> {
    match id {
        FX_MAP => Some(fx::default_function()),
        PIXEL_PROCESSOR | VALUE_PROCESSOR => {
            let mut g = MaterialGraph::new(0, "Function");
            let end = g.add(func::OUTPUT, [216.0, 0.0]);
            let src = g.add(if id == PIXEL_PROCESSOR { "fn_sample" } else { "fn_stats" }, [0.0, 0.0]);
            g.connect(src, end, 0);
            Some(g)
        }
        SUBGRAPH => {
            let mut g = MaterialGraph::new(0, "Subgraph");
            let (src, end) = (g.add(GRAPH_INPUT, [0.0, 0.0]), g.add(GRAPH_OUTPUT, [216.0, 0.0]));
            g.connect(src, end, 0);
            Some(g)
        }
        _ => None,
    }
}

/// Inputs node `n` has before the ones its parameters are read from.
pub fn base_inputs(n: &Node) -> usize {
    match &n.inner {
        Some(g) if n.kind == SUBGRAPH => g.input_nodes().len(),
        _ => kind(&n.kind).map_or(0, |k| k.inputs.len()),
    }
}

pub fn input_count(n: &Node) -> usize {
    base_inputs(n) + n.pins.len()
}

/// The names of the inputs of node `n`: its kind's (a subgraph's: its input nodes'), then the parameters read from links.
pub fn input_names(n: &Node) -> Vec<Cow<'static, str>> {
    let mut v: Vec<Cow<'static, str>> = match &n.inner {
        Some(g) if n.kind == SUBGRAPH => g
            .input_nodes()
            .into_iter()
            .enumerate()
            .map(|(i, id)| g.node(id).and_then(|n| n.name.clone()).unwrap_or_else(|| format!("input {}", i + 1)).into())
            .collect(),
        _ => kind(&n.kind).map(|k| k.inputs.iter().map(|i| Cow::Borrowed(*i)).collect()).unwrap_or_default(),
    };
    if !n.pins.is_empty() {
        let specs = specs(n);
        v.extend(n.pins.iter().map(|p| specs.iter().find(|s| s.id == *p).map_or_else(|| p.clone(), |s| s.label.to_lowercase()).into()));
    }
    v
}

/// The parameters of node `n`: its kind's, then the ones its inner graph exposes.
pub fn specs(n: &Node) -> Cow<'static, [ParamSpec]> {
    let own = kind(&n.kind).map(|k| k.params.as_slice()).unwrap_or_default();
    let Some(inner) = n.inner.as_ref().filter(|g| !g.exposed.is_empty()) else { return Cow::Borrowed(own) };
    let mut v = own.to_vec();
    for (id, param) in &inner.exposed {
        let Some(node) = inner.node(*id) else { continue };
        let Some(spec) = specs(node).iter().find(|s| s.id == *param).cloned() else { continue };
        let alone = inner.exposed.iter().filter(|e| e.0 == *id).count() == 1;
        let label = match &node.name {
            Some(name) if alone => name.clone(),
            Some(name) => format!("{name} · {}", spec.label),
            None => format!("{} · {}", kind(&node.kind).map_or("", |k| k.label.as_str()), spec.label),
        };
        let what = match spec.kind {
            ParamKind::Text(ref t) => ParamKind::Text(words(node, param).unwrap_or(t).to_string()),
            ref k => k.clone(),
        };
        v.push(ParamSpec { id: format!("{id}.{param}"), label, default: value(node, &spec), kind: what });
    }
    Cow::Owned(v)
}

/// The words node `n` holds in parameter `param`.
pub fn words<'a>(n: &'a Node, param: &str) -> Option<&'a str> {
    match n.params.get(param) {
        Some(Tweak::Text(t)) => Some(t),
        _ => None,
    }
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

/// What goes along a link: a picture, or every channel of a material (then `img` is what stands for it).
#[derive(Clone)]
struct Val {
    img: Arc<Image>,
    mat: Option<Arc<Material>>,
    key: u64,
}

struct Kept {
    img: Arc<Image>,
    mat: Option<Arc<Material>>,
    bytes: usize,
    used: u64,
}

/// Results of graph nodes by content, across evaluations.
pub struct Evaluator {
    cache: HashMap<u64, Kept>,
    bytes: usize,
    budget: usize,
    tick: u64,
    ext: Arc<Externals>,
    /// Nodes reused and computed by the last [`Evaluator::run`].
    pub stats: (usize, usize),
}

impl Evaluator {
    pub fn new(budget: usize) -> Evaluator {
        Evaluator { cache: HashMap::new(), bytes: 0, budget, tick: 0, ext: Arc::default(), stats: (0, 0) }
    }

    /// The outside pictures the next evaluations read.
    pub fn set_externals(&mut self, ext: Externals) {
        self.ext = Arc::new(ext);
    }

    /// Evaluate the nodes `wanted` (and what they read) at `side` x `side`.
    pub fn run(&mut self, g: &MaterialGraph, side: u32, wanted: &[u32]) -> HashMap<u32, Output> {
        self.run_inside(g, &[], side, wanted)
    }

    /// Evaluate the nodes `wanted` of the graph inside node `path[0]` of `g`, or inside `path[1]` of that one, and so
    /// on; the inputs are what the outer graphs feed it.
    pub fn run_inside(&mut self, g: &MaterialGraph, path: &[u32], side: u32, wanted: &[u32]) -> HashMap<u32, Output> {
        self.tick += 1;
        self.stats = (0, 0);
        let mut pass = Pass { g, side, seed: g.seed, binds: Vec::new(), done: HashMap::new() };
        let out = self.inside(&mut pass, path, wanted);
        self.trim();
        out
    }

    fn inside(&mut self, pass: &mut Pass, path: &[u32], wanted: &[u32]) -> HashMap<u32, Output> {
        let fail = |e: &str| wanted.iter().map(|id| (*id, Err(e.to_string()))).collect();
        let Some((host, rest)) = path.split_first() else {
            return wanted.iter().map(|id| (*id, self.eval(pass, *id).map(|v| v.img))).collect();
        };
        let Some(node) = pass.g.node(*host) else { return fail("the node of this graph is gone") };
        // a broken input leaves the others working
        let inputs: Vec<Option<Val>> = (0..base_inputs(node)).map(|k| pass.g.source(*host, k as u8).and_then(|src| self.eval(pass, src).ok())).collect();
        let node = match self.with_pins(pass, node) {
            Ok(n) => n,
            Err(e) => return fail(&e),
        };
        let Some(inner) = node.instance().or_else(|| starting_inner(&node.kind)) else { return fail("the node has no graph inside") };
        match inner_scope(&node.kind) {
            Some(Scope::Graph) => {
                let mut sub = Pass { g: &inner, side: pass.side, seed: pass.seed.wrapping_add(inner.seed), binds: inputs, done: HashMap::new() };
                self.inside(&mut sub, rest, wanted)
            }
            _ => {
                let images: Vec<Option<&Image>> = inputs.iter().map(|i| i.as_ref().map(|v| &*v.img)).collect();
                self.stats.1 += wanted.len();
                func::pictures(&inner, wanted, &images, pass.side, function_seed(&node, pass.seed)).into_iter().map(|(id, r)| (id, r.map(Arc::new))).collect()
            }
        }
    }

    /// The pictures of the outputs `wanted` (positions in [`OUTPUTS`]): each one's own node when it is linked, else
    /// the material output's; `None` for a channel the graph does not write.
    pub fn outputs(&mut self, g: &MaterialGraph, side: u32, wanted: &[usize]) -> Vec<Option<Output>> {
        self.tick += 1;
        self.stats = (0, 0);
        let mut pass = Pass { g, side, seed: g.seed, binds: Vec::new(), done: HashMap::new() };
        let out = wanted.iter().map(|k| self.output(&mut pass, *k).map(|r| r.map(|v| v.0))).collect();
        self.trim();
        out
    }

    fn output(&mut self, pass: &mut Pass, k: usize) -> Option<Result<(Arc<Image>, u64), String>> {
        let g = pass.g;
        let own = g.nodes.iter().find(|n| n.kind == OUTPUTS[k].0);
        let whole = g.nodes.iter().find(|n| n.kind == OUT_MATERIAL && g.source(n.id, 0).is_some());
        if let Some(n) = own.filter(|n| whole.is_none() || g.source(n.id, 0).is_some()) {
            return Some(self.eval(pass, n.id).map(|v| (v.img, v.key)));
        }
        match self.eval(pass, whole?.id) {
            Ok(v) => match &v.mat {
                Some(m) => m[k].clone().map(|img| Ok((img, v.key))),
                None => (k == 0).then(|| Ok((material::shaped(0, &v.img), v.key))),
            },
            Err(e) => Some(Err(e)),
        }
    }

    fn eval(&mut self, pass: &mut Pass, id: u32) -> Result<Val, String> {
        if let Some(r) = pass.done.get(&id) {
            return r.clone();
        }
        pass.done.insert(id, Err("loop".into()));
        let r = self.compute(pass, id);
        pass.done.insert(id, r.clone());
        r
    }

    /// `node` with the parameters it reads from links set to the averages of their pictures.
    fn with_pins(&mut self, pass: &mut Pass, node: &Node) -> Result<Node, String> {
        let mut n = node.clone();
        if n.pins.is_empty() {
            return Ok(n);
        }
        let (base, specs) = (base_inputs(node), specs(node));
        for (k, pin) in node.pins.iter().enumerate() {
            let (Some(src), Some(spec)) = (pass.g.source(node.id, (base + k) as u8), specs.iter().find(|s| s.id == *pin)) else { continue };
            let img = self.eval(pass, src).map_err(|e| format!("{}: {e}", spec.label))?.img;
            let mean = |c: usize| (img.data.par_iter().skip(c).step_by(img.n).map(|v| *v as f64).sum::<f64>() / (img.data.len() / img.n) as f64) as f32;
            let t = match spec.kind {
                ParamKind::Color => Tweak::Float3(if img.n >= 3 { [mean(0), mean(1), mean(2)] } else { [mean(0); 3] }),
                _ => Tweak::Float(if img.n >= 3 { 0.2126 * mean(0) + 0.7152 * mean(1) + 0.0722 * mean(2) } else { mean(0) }),
            };
            n.params.insert(pin.clone(), t);
        }
        Ok(n)
    }

    fn compute(&mut self, pass: &mut Pass, id: u32) -> Result<Val, String> {
        let g = pass.g;
        let node = g.node(id).ok_or("no such node")?;
        let kind = kind(&node.kind).ok_or_else(|| format!("unknown node kind {}", node.kind))?;
        if node.disabled || matches!(kind.id.as_str(), "dot" | OUT_MATERIAL | GRAPH_OUTPUT) {
            let src = g.source(id, 0).ok_or(if node.disabled { "disabled, nothing on its first input" } else { "input not connected" })?;
            return self.eval(pass, src);
        }
        if kind.id == GRAPH_INPUT {
            let k = g.input_nodes().iter().position(|n| *n == id);
            if let Some(v) = k.and_then(|k| pass.binds.get(k)).cloned().flatten() {
                return Ok(v);
            }
        }
        let names = input_names(node);
        let base = base_inputs(node);
        let mut inputs: Vec<Option<Val>> = Vec::with_capacity(base);
        for (k, name) in names.iter().enumerate().take(base) {
            inputs.push(match g.source(id, k as u8) {
                Some(src) => Some(self.eval(pass, src).map_err(|e| format!("{name}: {e}"))?),
                None => None,
            });
        }
        let node = &self.with_pins(pass, node)?;
        if kind.id == SUBGRAPH {
            let inner = node.instance().ok_or("the subgraph is empty")?;
            let mut sub = Pass { g: &inner, side: pass.side, seed: pass.seed.wrapping_add(inner.seed), binds: inputs, done: HashMap::new() };
            if let Some(end) = inner.nodes.iter().find(|n| n.kind == GRAPH_OUTPUT) {
                return self.eval(&mut sub, end.id);
            }
            let mut m = Material::default();
            let mut h = std::hash::DefaultHasher::new();
            for (k, slot) in m.iter_mut().enumerate() {
                if let Some((img, key)) = self.output(&mut sub, k).transpose()? {
                    (k, key).hash(&mut h);
                    *slot = Some(img);
                }
            }
            if m.iter().all(|c| c.is_none()) {
                return Err("the subgraph has no output".into());
            }
            return Ok(Val { img: material::face(&m, pass.side), mat: Some(Arc::new(m)), key: h.finish() });
        }
        let outside = external_of(node).and_then(|name| self.ext.images.get(&name)).cloned();
        let mut h = std::hash::DefaultHasher::new();
        node.kind.hash(&mut h);
        for p in &kind.params {
            for v in value(node, p) {
                v.to_bits().hash(&mut h);
            }
            words(node, &p.id).hash(&mut h);
        }
        let inner = inner_scope(&kind.id).and_then(|_| node.instance().or_else(|| starting_inner(&kind.id)));
        if let Some(inner) = &inner {
            hash_graph(inner, &mut h);
        }
        (pass.side, pass.seed, outside.as_ref().map(|o| o.1)).hash(&mut h);
        for i in &inputs {
            i.as_ref().map_or(0, |x| x.key).hash(&mut h);
        }
        let key = h.finish();
        if let Some(k) = self.cache.get_mut(&key) {
            k.used = self.tick;
            self.stats.0 += 1;
            return Ok(Val { img: k.img.clone(), mat: k.mat.clone(), key });
        }
        let t0 = std::time::Instant::now();
        let (img, mat) = match kind.id.as_str() {
            "material" => {
                let mut m = Material::default();
                for (k, slot) in m.iter_mut().enumerate() {
                    *slot = inputs[k].as_ref().map(|v| material::shaped(k, &v.img));
                }
                if m.iter().all(|c| c.is_none()) {
                    return Err("nothing connected".into());
                }
                (material::face(&m, pass.side), Some(Arc::new(m)))
            }
            "material_channel" => {
                let src = inputs[0].as_ref().ok_or("material not connected")?;
                let k = (value(node, &kind.params[0])[0].round().max(0.0) as usize).min(OUTPUTS.len() - 1);
                let img = match &src.mat {
                    Some(m) => m[k].clone(),
                    None => (k == 0).then(|| material::shaped(0, &src.img)),
                };
                (img.unwrap_or_else(|| material::neutral(k, pass.side)), None)
            }
            "material_blend" | "material_transform" | "material_adjust" => {
                let given: Vec<Option<Material>> = inputs
                    .iter()
                    .map(|i| {
                        i.as_ref().map(|v| match &v.mat {
                            Some(m) => (**m).clone(),
                            None => [Some(material::shaped(0, &v.img)), None, None, None, None],
                        })
                    })
                    .collect();
                let p = |id: &str| kind.params.iter().find(|p| p.id == id).map_or(0.0, |p| value(node, p)[0]);
                let m = material::run(&kind.id, &p, pass.side, &given, inputs.get(2).and_then(|i| i.as_ref()).map(|v| &*v.img))?;
                (material::face(&m, pass.side), Some(Arc::new(m)))
            }
            MESH_MAP | BITMAP => {
                let what = if kind.id == BITMAP { "no picture" } else { "not baked for this texture set" };
                (Arc::new(fitted(&outside.ok_or(what)?.0, pass.side)), None)
            }
            _ => {
                let pics: Vec<Option<&Image>> = inputs.iter().map(|i| i.as_ref().map(|x| &*x.img)).collect();
                (Arc::new(run_node(node, kind, inner.as_ref(), pass.seed, pass.side, &pics)?), None)
            }
        };
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("[penumbra] {} {}² {:.2} ms", node.kind, pass.side, t0.elapsed().as_secs_f64() * 1000.0);
        }
        self.stats.1 += 1;
        // a channel handed on unchanged is already counted where it was made
        let made = |i: &Arc<Image>| if Arc::strong_count(i) > 2 { 0 } else { i.data.len() * 4 };
        let bytes = mat.as_ref().map_or_else(|| made(&img), |m| m.iter().flatten().map(made).sum());
        self.bytes += bytes;
        self.cache.insert(key, Kept { img: img.clone(), mat: mat.clone(), bytes, used: self.tick });
        Ok(Val { img, mat, key })
    }

    fn trim(&mut self) {
        if self.bytes <= self.budget {
            return;
        }
        let mut by_age: Vec<(u64, u64)> = self.cache.iter().filter(|(_, v)| v.used != self.tick).map(|(k, v)| (v.used, *k)).collect();
        by_age.sort_unstable();
        for (_, k) in by_age {
            if self.bytes <= self.budget {
                break;
            }
            if let Some(kept) = self.cache.remove(&k) {
                self.bytes -= kept.bytes;
            }
        }
    }
}

struct Pass<'a> {
    g: &'a MaterialGraph,
    side: u32,
    seed: u32,
    /// What feeds the graph inputs of a subgraph.
    binds: Vec<Option<Val>>,
    done: HashMap<u32, Result<Val, String>>,
}

fn function_seed(node: &Node, graph_seed: u32) -> u32 {
    let own = kind(&node.kind).and_then(|k| k.params.iter().find(|p| p.id == "seed")).map_or(0.0, |p| value(node, p)[0]);
    own.round() as u32 ^ graph_seed.wrapping_mul(0x9e37_79b9)
}

/// What `g` computes: its nodes, their values and links, not where they are.
fn hash_graph(g: &MaterialGraph, h: &mut impl Hasher) {
    g.seed.hash(h);
    for n in &g.nodes {
        (n.id, &n.kind, n.disabled, &n.pins).hash(h);
        for s in specs(n).iter() {
            s.id.hash(h);
            value(n, s).iter().for_each(|v| v.to_bits().hash(h));
            words(n, &s.id).hash(h);
        }
        if let Some(inner) = &n.inner {
            hash_graph(inner, h);
        }
    }
    for l in &g.links {
        (l.from, l.to, l.input).hash(h);
    }
}

/// An outside picture at the graph's size.
fn fitted(src: &Image, side: u32) -> Image {
    let n = src.n.min(3);
    let n = if n == 2 { 1 } else { n };
    let (w, h, s) = (src.w as usize, src.h as usize, side as usize);
    let mut data = vec![0.0f32; s * s * n];
    data.par_chunks_mut(s * n).enumerate().for_each(|(y, row)| {
        let (y0, y1) = (y * h / s, ((y + 1) * h).div_ceil(s).max(y * h / s + 1));
        let mut px = [0.0f32; 4];
        for x in 0..s {
            let (x0, x1) = (x * w / s, ((x + 1) * w).div_ceil(s).max(x * w / s + 1));
            let o = &mut row[x * n..x * n + n];
            if w <= s && h <= s {
                let mut full = [0.0f32; 4];
                nodes::sample(src, (x as f32 + 0.5) * w as f32 / s as f32 - 0.5, (y as f32 + 0.5) * h as f32 / s as f32 - 0.5, if src.n > 4 { &mut px[..0] } else { &mut full[..src.n] });
                o.copy_from_slice(&full[..n]);
                continue;
            }
            for yy in y0..y1 {
                for xx in x0..x1 {
                    (0..n).for_each(|c| o[c] += src.data[(yy * w + xx) * src.n + c]);
                }
            }
            let k = 1.0 / ((y1 - y0) * (x1 - x0)) as f32;
            o.iter_mut().for_each(|v| *v *= k);
        }
    });
    Image { w: side, h: side, n, data }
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

fn run_node(node: &Node, kind: &Kind, inner: Option<&MaterialGraph>, graph_seed: u32, side: u32, inputs: &[Option<&Image>]) -> Result<Image, String> {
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
    if let Some(r) = nodes3::run(&kind.id, &f, &v, node.params.get("text"), graph_seed, side, inputs) {
        return r;
    }
    match kind.id.as_str() {
        FX_MAP => fx::run(&f, inner, graph_seed, side, inputs),
        PIXEL_PROCESSOR => {
            let g = inner.ok_or("no function")?;
            let end = func::result_node(g)?;
            func::pictures(g, &[end], inputs, side, function_seed(node, graph_seed)).remove(&end).ok_or("no result")?
        }
        VALUE_PROCESSOR => func::single(inner.ok_or("no function")?, inputs, side, function_seed(node, graph_seed)),
        GRAPH_INPUT => Ok(Image::filled(side, side, &[f("value")])),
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

    struct Maps;

    impl MeshMaps for Maps {
        fn mesh_map(&self, map: MeshMap) -> Option<Arc<Image>> {
            (map == MeshMap::AmbientOcclusion).then(|| Arc::new(Image { w: 256, h: 256, n: 1, data: (0..1 << 16).map(|i| (i % 256) as f32 / 255.0).collect() }))
        }
    }

    impl BitmapProvider for Maps {
        fn bitmap(&self, url: &str) -> Option<Arc<Image>> {
            (url == "file:a").then(|| Arc::new(Image::filled(2, 2, &[0.1, 0.2, 0.3, 1.0])))
        }
    }

    /// The outside pictures of `g`, its bitmap nodes set to one there is.
    fn outside(g: &mut MaterialGraph) -> Externals {
        g.nodes.iter_mut().filter(|n| n.kind == BITMAP).for_each(|n| {
            n.params.insert("picture".into(), Tweak::Text("file:a".into()));
        });
        Externals::collect(g, &Maps, &Maps)
    }

    #[test]
    fn outside_pictures_are_read_at_the_graphs_size() {
        let mut g = MaterialGraph::new(1, "t");
        let (ao, pic, curv) = (g.add(MESH_MAP, [0.0; 2]), g.add(BITMAP, [0.0; 2]), g.add(MESH_MAP, [0.0; 2]));
        g.node_mut(curv).unwrap().params.insert("map".into(), Tweak::Float(1.0));
        let ext = outside(&mut g);
        for side in [64u32, 512] {
            let mut ev = Evaluator::new(1 << 28);
            assert!(ev.run(&g, side, &[ao])[&ao].is_err());
            ev.set_externals(ext.clone());
            let r = ev.run(&g, side, &[ao, pic, curv]);
            let img = r[&ao].as_ref().unwrap();
            assert_eq!((img.w, img.n), (side, 1));
            assert!((img.data[side as usize / 2] - 0.5).abs() < 0.02, "{}", img.data[side as usize / 2]);
            assert_eq!(r[&pic].as_ref().unwrap().data[..3], [0.1, 0.2, 0.3]);
            assert!(r[&curv].as_ref().unwrap_err().contains("not baked"));
        }
    }

    #[test]
    fn a_subgraph_computes_what_its_nodes_did() {
        let mut g = MaterialGraph::new(1, "t");
        let ids: Vec<u32> = ["perlin", "clouds", "blend", "levels", "out_height"].iter().map(|k| g.add(k, [0.0; 2])).collect();
        let [a, b, mix, lv, out] = ids[..] else { unreachable!() };
        g.node_mut(mix).unwrap().params.insert("opacity".into(), Tweak::Float(0.4));
        g.node_mut(lv).unwrap().params.insert("gamma".into(), Tweak::Float(1.7));
        for (f, t, k) in [(a, mix, 0), (b, mix, 1), (mix, lv, 0), (lv, out, 0)] {
            assert!(g.connect(f, t, k));
        }
        let mut ev = Evaluator::new(1 << 28);
        let before = ev.run(&g, 64, &[out])[&out].clone().unwrap();
        let host = g.group(&[mix, lv], "Mix").unwrap();
        assert_eq!(input_count(g.node(host).unwrap()), 2);
        assert_eq!(ev.run(&g, 64, &[out])[&out].as_ref().unwrap().data, before.data);

        // seen from inside, a node reads what the outer graph feeds the subgraph
        let inside = ev.run_inside(&g, &[host], 64, &[mix, lv]);
        assert_eq!(inside[&lv].as_ref().unwrap().data, before.data);

        // an exposed parameter is one of the subgraph node's, by its own value or by a link's
        let mut inner = *g.node(host).unwrap().inner.clone().unwrap();
        inner.toggle_exposed(lv, "gamma");
        g.set_inner(host, inner);
        let name = format!("{lv}.gamma");
        let spec = specs(g.node(host).unwrap()).iter().find(|s| s.id == name).cloned().unwrap();
        assert_eq!(value(g.node(host).unwrap(), &spec), vec![1.7]);
        g.node_mut(host).unwrap().params.insert(name.clone(), Tweak::Float(1.0));
        let flat = ev.run(&g, 64, &[out])[&out].clone().unwrap();
        assert_ne!(flat.data, before.data);
        let grey = g.add("uniform_grey", [0.0; 2]);
        g.node_mut(grey).unwrap().params.insert("value".into(), Tweak::Float(1.7));
        let base = base_inputs(g.node(host).unwrap());
        g.toggle_pin(host, &name, base);
        assert!(g.connect(grey, host, base as u8));
        assert_eq!(ev.run(&g, 64, &[out])[&out].as_ref().unwrap().data, before.data);
    }

    #[test]
    fn a_material_link_feeds_every_output() {
        let mut g = MaterialGraph::new(1, "t");
        let (red, grey, m, out) = (g.add("uniform_color", [0.0; 2]), g.add("uniform_grey", [0.0; 2]), g.add("material", [0.0; 2]), g.add(OUT_MATERIAL, [0.0; 2]));
        g.node_mut(red).unwrap().params.insert("color".into(), Tweak::Float3([1.0, 0.0, 0.0]));
        g.connect(red, m, 0);
        g.connect(grey, m, 1);
        g.connect(m, out, 0);
        let mut ev = Evaluator::new(1 << 28);
        let r = ev.outputs(&g, 32, &[0, 1, 2, 3, 4]);
        assert_eq!(r[0].as_ref().unwrap().as_ref().unwrap().data[..3], [1.0, 0.0, 0.0]);
        assert_eq!(r[1].as_ref().unwrap().as_ref().unwrap().data[0], 0.5);
        assert!(r[2].is_none() && r[3].is_none() && r[4].is_none());
        // an output of its own goes before the material's
        let (own, white) = (g.add("out_roughness", [0.0; 2]), g.add("uniform_grey", [0.0; 2]));
        assert_eq!(ev.outputs(&g, 32, &[1])[0].as_ref().unwrap().as_ref().unwrap().data[0], 0.5, "not linked: the material's");
        g.node_mut(white).unwrap().params.insert("value".into(), Tweak::Float(1.0));
        g.connect(white, own, 0);
        assert_eq!(ev.outputs(&g, 32, &[1])[0].as_ref().unwrap().as_ref().unwrap().data[0], 1.0);
        // a picture node given a material reads its base colour
        let inv = g.add("invert", [0.0; 2]);
        g.connect(m, inv, 0);
        assert_eq!(ev.run(&g, 32, &[inv])[&inv].as_ref().unwrap().data[..3], [0.0, 1.0, 1.0]);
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
        for (k, id) in kinds().iter().zip(&ids) {
            g.node_mut(*id).unwrap().inner = starting_inner(&k.id).map(Box::new);
        }
        let input = g.nodes.iter().find(|n| n.kind == SUBGRAPH).unwrap().id;
        g.connect(src, input, 0);
        let mut ev = Evaluator::new(1 << 28);
        ev.set_externals(outside(&mut g));
        let r = ev.run(&g, 64, &ids);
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

    /// `SHARD_OUT=<folder> cargo test --release -p shard-compose node_sheet -- --ignored`: every kind as a PPM.
    #[test]
    #[ignore]
    fn node_sheet() {
        let dir = std::path::PathBuf::from(std::env::var("SHARD_OUT").unwrap());
        let mut g = MaterialGraph::new(1, "all");
        let src = g.add("tile_generator", [0.0, 0.0]);
        let mut ev = Evaluator::new(1 << 30);
        for k in kinds() {
            let id = g.add(&k.id, [0.0, 0.0]);
            (0..k.inputs.len()).for_each(|i| {
                g.connect(src, id, i as u8);
            });
            g.node_mut(id).unwrap().inner = starting_inner(&k.id).map(Box::new);
            let Ok(img) = ev.run(&g, 256, &[id]).remove(&id).unwrap() else { continue };
            let mut out = format!("P6 {} {} 255\n", img.w, img.h).into_bytes();
            out.extend(colour(&img).data.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0) as u8));
            std::fs::write(dir.join(format!("{}.ppm", k.id)), out).unwrap();
        }
    }

    /// `cargo test --release -p shard-compose all_kinds_1k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn all_kinds_1k() {
        let mut g = MaterialGraph::new(1, "all");
        let src = g.add("clouds", [0.0, 0.0]);
        let mut ev = Evaluator::new(1 << 31);
        ev.run(&g, 1024, &[src]);
        ev.set_externals({
            let mut all = MaterialGraph::new(1, "outside");
            all.add(MESH_MAP, [0.0; 2]);
            Externals::collect(&all, &Maps, &Maps)
        });
        let mut rows = Vec::new();
        for k in kinds() {
            let id = g.add(&k.id, [0.0, 0.0]);
            for i in 0..k.inputs.len() {
                g.connect(src, id, i as u8);
            }
            g.node_mut(id).unwrap().inner = starting_inner(&k.id).map(Box::new);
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
