//! MATERIAL mode, as validated in design/mockup (board 03): the node graph as the background, graph tools on the
//! left, a graph bar centred on top, the add-node search at the cursor and the graph windows. The graph is a
//! `shard_model::penumbra::MaterialGraph` saved with the project; a worker evaluates it (`shard_compose::penumbra`)
//! for the node thumbnails and the 2D view, reusing every node an edit did not reach.

use super::*;
use egui::Pos2;
use std::collections::HashMap;
use shard_compose::penumbra as pn;
use shard_model::penumbra::{Link, MaterialGraph, Node};
use std::collections::BTreeSet;

mod automation;
mod canvas;
mod editors;
mod nest;
mod view2d;
use canvas::{Nav, Wire};
use nest::node_label;

/// Graph tools: (name, how it is used, icon, built)
const GTOOLS: [(&str, &str, Icon, bool); 8] = [
    ("Select / move", "Click, drag a marquee; Ctrl: add, Shift: remove", Icon::Select, true),
    ("Pan", "Middle mouse, Ctrl + right drag; wheel or Alt + right drag zooms", Icon::Swap, true),
    ("Add node", "Space, double-click the graph", Icon::Plus, true),
    ("Connect pins", "Drag from a pin; Alt + click a pin removes its links", Icon::Anchor, true),
    ("Cut links", "Drag across links", Icon::Close, true),
    ("Fit in view", "F", Icon::Maximize, true),
    ("Frame", "Around the selection", Icon::Menu, true),
    ("Sample output color", "", Icon::Dropper, false),
];

const CATS: [&str; 13] = ["all", "noises", "patterns", "filters", "adjust", "transform", "channels", "blend", "material", "function", "inputs", "utility", "outputs"];
const FUNCTION_CATS: [&str; 8] = ["all", "constants", "variables", "sampling", "math", "vector", "logic", "result"];

fn categories(scope: pn::Scope) -> &'static [&'static str] {
    match scope {
        pn::Scope::Graph => &CATS,
        pn::Scope::Function => &FUNCTION_CATS,
    }
}
const NODE: egui::Vec2 = egui::Vec2::new(150.0, 104.0);
/// Largest graph seed (the bar's field, its random button and the Graph Parameters slider share it).
const SEED_MAX: u32 = 9_999;
/// Side of the node thumbnails, evaluated for every node after each edit.
const THUMB: u32 = 256;

/// Number of node kinds the Nodes window lists.
pub(super) fn library_len() -> usize {
    pn::kinds().len()
}

/// Where the pictures from outside the graph come from: the texture set's mesh maps and the project's bitmaps.
struct Outside {
    project: Option<std::path::PathBuf>,
    urls: Vec<String>,
    set: usize,
    set_name: String,
    mesh: std::sync::Arc<crate::mesh::Mesh>,
}

impl Outside {
    fn read(&self, g: &MaterialGraph) -> pn::Externals {
        let bitmaps = crate::bitmaps::ProjectBitmaps::open_or_detached(self.project.as_deref(), 1024);
        let Some(b) = bitmaps.as_ref() else { return pn::Externals::default() };
        let maps = shard_engine::compose::SetMaps::new(b, &self.urls, &self.set_name, false, Some(&self.mesh), self.set);
        pn::Externals::collect(g, &maps, b)
    }
}

struct Request {
    gen: u64,
    /// The whole graph, and the nodes entered from it: the thumbnails and the 2D view are of the graph in there.
    graph: MaterialGraph,
    path: Vec<u32>,
    outside: Option<Outside>,
    view: Option<u32>,
    view_side: u32,
    /// Side of the material maps of the 3D Preview.
    material_side: u32,
}

/// Material maps of the 3D Preview: side, base colour (sRGB), AO / roughness / metallic, normal (RGBA8).
pub(crate) type PreviewMaps = (u32, Vec<u8>, Vec<u8>, Vec<u8>);

/// A node's picture (RGBA8) and how many of its texels have each brightness (0 to 1, the largest is 1).
struct Thumb {
    rgba: Vec<u8>,
    hist: Histogram,
}

const BINS: usize = 64;
type Histogram = [f32; BINS];

fn histogram(rgba: &[u8]) -> Histogram {
    let mut h = [0u32; BINS];
    for c in rgba.chunks_exact(4) {
        let l = (c[0] as u32 * 54 + c[1] as u32 * 183 + c[2] as u32 * 19) >> 8;
        h[l as usize * BINS / 256] += 1;
    }
    let top = h.iter().copied().max().unwrap_or(1).max(1) as f32;
    h.map(|v| v as f32 / top)
}

enum Response {
    Thumbs { gen: u64, items: Vec<(u32, Result<Thumb, String>)>, ms: f32, stats: (usize, usize) },
    View { gen: u64, id: u32, side: u32, rgba: Result<Vec<u8>, String> },
    Material { gen: u64, maps: PreviewMaps },
}

/// The 3D Preview's maps from the graph's outputs; a missing output takes its neutral value.
fn material_maps(g: &MaterialGraph, ev: &mut pn::Evaluator, side: u32) -> PreviewMaps {
    let all: Vec<usize> = (0..pn::OUTPUTS.len()).collect();
    let out: Vec<Option<std::sync::Arc<shard_compose::Image>>> = ev.outputs(g, side, &all).into_iter().map(|r| r.and_then(|r| r.ok())).collect();
    let px = (side * side) as usize;
    let base = out[0].as_ref().map_or_else(|| [128u8, 128, 128, 255].repeat(px), |img| rgba(img));
    let nrm = out[3].as_ref().map_or_else(|| [128u8, 128, 255, 255].repeat(px), |img| rgba(img));
    let q = |img: &Option<std::sync::Arc<shard_compose::Image>>, i: usize, d: u8| img.as_ref().map_or(d, |m| (m.data[i * m.n].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
    let mut aux = vec![255u8; px * 4];
    {
        use rayon::prelude::*;
        aux.par_chunks_mut(4).enumerate().for_each(|(i, o)| {
            o[1] = q(&out[1], i, 140);
            o[2] = q(&out[2], i, 0);
        });
    }
    (side, base, aux, nrm)
}

struct Worker {
    tx: std::sync::mpsc::Sender<Request>,
    rx: std::sync::mpsc::Receiver<Response>,
}

fn rgba(img: &shard_compose::Image) -> Vec<u8> {
    use rayon::prelude::*;
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let mut out = vec![255u8; (img.w * img.h) as usize * 4];
    out.par_chunks_mut(4).zip(img.data.par_chunks(img.n)).for_each(|(o, px)| {
        let (r, g, b) = if img.n >= 3 { (px[0], px[1], px[2]) } else { (px[0], px[0], px[0]) };
        o[..3].copy_from_slice(&[q(r), q(g), q(b)]);
    });
    out
}

impl Worker {
    fn start() -> Option<Worker> {
        let (tx, jobs) = std::sync::mpsc::channel::<Request>();
        let (done, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("penumbra".into())
            .spawn(move || {
                crate::lower_thread_priority();
                let mut ev = pn::Evaluator::new(512 << 20);
                while let Ok(mut r) = jobs.recv() {
                    while let Ok(newer) = jobs.try_recv() {
                        r = newer;
                    }
                    let t0 = std::time::Instant::now();
                    ev.set_externals(r.outside.as_ref().map(|o| o.read(&r.graph)).unwrap_or_default());
                    let shown = r.path.iter().try_fold(&r.graph, |g, id| g.node(*id)?.inner.as_deref());
                    let ids: Vec<u32> = shown.map(|g| g.nodes.iter().map(|n| n.id).collect()).unwrap_or_default();
                    let thumb = |img: &shard_compose::Image| {
                        let rgba = rgba(img);
                        Thumb { hist: histogram(&rgba), rgba }
                    };
                    let items = ev.run_inside(&r.graph, &r.path, THUMB, &ids).into_iter().map(|(id, o)| (id, o.map(|img| thumb(&img)))).collect();
                    let ms = t0.elapsed().as_secs_f32() * 1000.0;
                    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
                        eprintln!("[penumbra] thumbnails {}x{THUMB}²: {ms:.1} ms ({} reused, {} computed)", ids.len(), ev.stats.0, ev.stats.1);
                    }
                    if done.send(Response::Thumbs { gen: r.gen, items, ms, stats: ev.stats }).is_err() {
                        break;
                    }
                    crate::wake();
                    if let Some(id) = r.view {
                        let t1 = std::time::Instant::now();
                        let out = ev.run_inside(&r.graph, &r.path, r.view_side, &[id]).remove(&id).unwrap_or_else(|| Err("no node".into()));
                        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
                            eprintln!("[penumbra] 2D view {}²: {:.1} ms", r.view_side, t1.elapsed().as_secs_f32() * 1000.0);
                        }
                        if done.send(Response::View { gen: r.gen, id, side: r.view_side, rgba: out.map(|img| rgba(&img)) }).is_err() {
                            break;
                        }
                        crate::wake();
                    }
                    let t2 = std::time::Instant::now();
                    let maps = material_maps(&r.graph, &mut ev, r.material_side);
                    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
                        eprintln!("[penumbra] 3D preview maps {}²: {:.1} ms", r.material_side, t2.elapsed().as_secs_f32() * 1000.0);
                    }
                    if done.send(Response::Material { gen: r.gen, maps }).is_err() {
                        break;
                    }
                    crate::wake();
                }
            })
            .ok()?;
        Some(Worker { tx, rx })
    }
}

/// A new graph: the five outputs, already fed (a neutral base colour, clouds for roughness and the relief, no metal).
fn starter() -> MaterialGraph {
    let mut g = MaterialGraph::new(1, "Material");
    let set = |g: &mut MaterialGraph, id: u32, k: &str, v: shard_model::Tweak| {
        if let Some(n) = g.node_mut(id) {
            n.params.insert(k.into(), v);
        }
    };
    let colour = g.add("uniform_color", [216.0, 0.0]);
    let clouds = g.add("clouds", [0.0, 480.0]);
    let levels = g.add("levels", [216.0, 120.0]);
    let metal = g.add("uniform_grey", [216.0, 240.0]);
    let normal = g.add("height_to_normal", [216.0, 360.0]);
    set(&mut g, colour, "color", shard_model::Tweak::Float3([0.55, 0.52, 0.48]));
    set(&mut g, levels, "out_low", shard_model::Tweak::Float(0.35));
    set(&mut g, levels, "out_high", shard_model::Tweak::Float(0.75));
    set(&mut g, metal, "value", shard_model::Tweak::Float(0.0));
    let outs: Vec<u32> = pn::OUTPUTS.iter().enumerate().map(|(i, (k, ..))| g.add(k, [456.0, i as f32 * 120.0])).collect();
    g.connect(colour, outs[0], 0);
    g.connect(clouds, levels, 0);
    g.connect(levels, outs[1], 0);
    g.connect(metal, outs[2], 0);
    g.connect(clouds, normal, 0);
    g.connect(normal, outs[3], 0);
    g.connect(clouds, outs[4], 0);
    g
}

/// A new graph from template `i` of [`pn::templates::NAMES`], or the plain one.
fn from_template(i: Option<usize>) -> MaterialGraph {
    i.and_then(pn::templates::make).unwrap_or_else(starter)
}

pub struct Graph {
    /// The graph on the canvas: the whole one, or the one inside a node (`nest`).
    doc: MaterialGraph,
    /// The graphs around it, from the outermost.
    levels: Vec<nest::Level>,
    /// The graph edited is the one of this layer `(set, layer uid)`: every change goes back into it.
    link: Option<(usize, u64)>,
    /// The project's own graphs (not in a layer); `doc` is a working copy of `looses[current]` unless a layer's
    /// graph is open.
    looses: Vec<MaterialGraph>,
    current: usize,
    sel: Option<u32>,
    tool: usize,
    view: usize,
    snap: bool,
    origin: Pos2,
    pan: egui::Vec2,
    add: Option<Pos2>,
    add_k: f32,
    add_find: String,
    add_cat: usize,
    add_sel: usize,
    /// First row the add-node list shows.
    add_top: usize,
    /// A link being drawn.
    wire: Option<Wire>,
    /// The link dropped on the empty graph, waiting for the node picked in the add-node search.
    add_wire: Option<Wire>,
    zoom: f32,
    /// Every selected node; `sel` is the one whose properties are shown.
    selected: BTreeSet<u32>,
    sel_link: Option<Link>,
    sel_frame: Option<u32>,
    frame_edit: Option<(u32, String)>,
    /// The frame name field asks for the keys once, when its editing starts.
    frame_focus: bool,
    /// Screenshot requests of the automation connection, answered after the next frame.
    /// Pointer events the control sends to the window, one group per frame.
    pointer: std::collections::VecDeque<Vec<egui::Event>>,
    shots: Vec<std::sync::mpsc::Sender<Result<serde_json::Value, String>>>,
    /// Evaluator of the automation's node renders (they run off the UI thread and share its cache).
    ctl_eval: std::sync::Arc<std::sync::Mutex<pn::Evaluator>>,
    /// Nodes without thumbnails, and the look of the links (`canvas::LINK_STYLES`): from the settings.
    compact: bool,
    link_style: u8,
    v2: view2d::View2d,
    /// "Save as material" waiting for its name: the name typed, and the layer it is for (None: the graph shown).
    save_dialog: Option<(String, Option<(usize, u64)>)>,
    frame_drag: Option<(u32, Vec<u32>)>,
    /// The node the 2D view keeps showing (double-click), and the one shown while Alt + click is held.
    viewed: Option<u32>,
    quick: Option<u32>,
    marquee: Option<(Pos2, u8)>,
    cut: Option<Vec<Pos2>>,
    nav: Option<Nav>,
    /// The pointer over the graph (not over a window).
    hover: Option<Pos2>,
    menu_at: Option<Pos2>,
    clip: Option<(Vec<Node>, Vec<Link>)>,
    /// A node kind dragged from the Nodes window.
    lib_drag: Option<String>,
    lib_find: String,
    kind_thumbs: HashMap<String, egui::TextureHandle>,
    outside: Option<Outside>,
    find: Option<(String, usize)>,
    /// Undo of the loose graphs (a layer's graph is undone with the layers): states before, after, and the last
    /// recorded one with its time.
    undo: Vec<MaterialGraph>,
    redo: Vec<MaterialGraph>,
    last: Option<(MaterialGraph, f64)>,
    thumbs: HashMap<u32, egui::TextureHandle>,
    hists: HashMap<u32, Histogram>,
    /// The navigation pin F2 went to last.
    mark: usize,
    errors: HashMap<u32, String>,
    view_tex: Option<(u32, egui::TextureHandle)>,
    worker: Option<Worker>,
    sent: u64,
    shown: u64,
    shown_view: u64,
    /// The graph changed: evaluate it again.
    changed: bool,
    /// What the 2D view shows changed: evaluate it (the project is not edited).
    refresh: bool,
    /// Nodes were moved: the project is edited, nothing to evaluate.
    moved: bool,
    ms: f32,
    preview: PreviewState,
}

/// The 3D Preview window: what it shows, its camera, and the picture the renderer made of it.
struct PreviewState {
    shape: crate::renderer::Shape,
    yaw: f32,
    pitch: f32,
    zoom: f32,
    /// Size of the window in pixels.
    size: (u32, u32),
    /// Draw it again (camera, size, shape or maps changed).
    dirty: bool,
    /// Maps not handed to the renderer yet.
    maps: Option<PreviewMaps>,
    shown_maps: u64,
    tex: Option<egui::TextureId>,
    /// The window was drawn this frame / ever.
    seen: bool,
    used: bool,
    /// `(vertex count, centre, radius)` of the project mesh.
    bounds: Option<(usize, glam::Vec3, f32)>,
    /// Camera pan (in units of the camera distance), the environment's own turn, exposure (EV) and whether the
    /// environment shows behind the object.
    pan: egui::Vec2,
    env_yaw: f32,
    ev: f32,
    background: bool,
}

impl Default for PreviewState {
    fn default() -> Self {
        PreviewState {
            shape: crate::renderer::Shape::Sphere,
            yaw: 0.6,
            pitch: 0.35,
            zoom: 1.0,
            size: (0, 0),
            dirty: true,
            maps: None,
            shown_maps: 0,
            tex: None,
            seen: false,
            used: false,
            bounds: None,
            pan: egui::Vec2::ZERO,
            env_yaw: 0.0,
            ev: 0.0,
            background: true,
        }
    }
}

/// One draw of the 3D Preview for the renderer.
pub(crate) struct PreviewJob {
    pub shape: crate::renderer::Shape,
    pub size: (u32, u32),
    pub view_proj: glam::Mat4,
    pub eye: glam::Vec3,
    pub maps: Option<PreviewMaps>,
    pub look: crate::renderer::PreviewLook,
}

impl Graph {
    /// "GRAPH · 7 NODES · 1024 · 4 MS" for the status bar.
    pub fn summary(&self) -> String {
        format!("GRAPH · {} NODES · {} · {:.1} MS", self.doc.nodes.len(), 1u32 << self.root_ref().size_log2, self.ms)
    }

    /// The graphs to save with the project.
    pub fn docs(&self) -> Vec<MaterialGraph> {
        let mut v = self.looses.clone();
        if self.link.is_none() {
            if let Some(g) = v.get_mut(self.current) {
                *g = self.root();
            }
        }
        v
    }

    /// The graphs of an opened project (none: the starter graph).
    pub fn restore(&mut self, graphs: Vec<MaterialGraph>) {
        *self = Graph::default();
        if !graphs.is_empty() {
            self.looses = graphs;
            self.doc = self.looses[0].clone();
            self.sel = self.doc.nodes.first().map(|n| n.id);
        }
    }

    /// The loose graph being edited follows `doc`.
    fn keep_loose(&mut self) {
        if self.link.is_none() {
            let root = self.root();
            if let Some(g) = self.looses.get_mut(self.current) {
                *g = root;
            }
        }
    }

    /// Every evaluation asked for is in (the thumbnails and the 2D view).
    pub fn settled(&self) -> bool {
        let preview = &self.preview;
        let preview_done = !preview.used || (preview.tex.is_some() && preview.maps.is_none() && !preview.dirty && preview.shown_maps >= self.sent);
        self.sent > 0 && !self.changed && !self.refresh && self.shown >= self.sent && (self.view_node().is_none() || self.shown_view >= self.sent) && preview_done
    }

    fn touch(&mut self) {
        self.changed = true;
    }

    fn view_node(&self) -> Option<u32> {
        self.quick.or(self.viewed).or(self.sel).filter(|id| self.doc.node(*id).is_some()).or_else(|| match self.levels.is_empty() {
            true => self.output_node(self.view),
            false => self.doc.nodes.iter().find(|n| pn::kind(&n.kind).is_some_and(|k| k.category == "result" || k.category == "outputs")).map(|n| n.id),
        })
    }

    /// The first output node there is for channel `i`: its own, or the material's.

    fn output_node(&self, i: usize) -> Option<u32> {
        let (kind, ..) = pn::OUTPUTS.get(i)?;
        let g = self.root_ref();
        g.nodes.iter().find(|n| n.kind == *kind).or_else(|| g.nodes.iter().find(|n| n.kind == pn::OUT_MATERIAL)).map(|n| n.id)
    }

    fn request(&mut self) {
        if self.worker.is_none() {
            self.worker = Worker::start();
        }
        let Some(w) = &self.worker else { return };
        self.sent += 1;
        let graph = self.root();
        let view_side = (1u32 << graph.size_log2).min(1024);
        // the 3D Preview at the graph's size: fine patterns vanish when its maps are halved
        let material_side = (1u32 << graph.size_log2).min(2048);
        let _ = w.tx.send(Request { gen: self.sent, graph, path: self.path(), outside: self.outside.take(), view: self.view_node(), view_side, material_side });
    }

    fn pump(&mut self, ctx: &egui::Context) {
        let Some(w) = &self.worker else { return };
        let mut got = Vec::new();
        while let Ok(r) = w.rx.try_recv() {
            got.push(r);
        }
        if !got.is_empty() {
            // the status bar was drawn before the results came in this frame
            ctx.request_repaint();
        }
        for r in got {
            match r {
                Response::Thumbs { gen, items, ms, stats } if gen > self.shown => {
                    self.shown = gen;
                    if stats.1 > 0 {
                        self.ms = ms;
                    }
                    self.errors.clear();
                    let ids: Vec<u32> = items.iter().map(|(id, _)| *id).collect();
                    self.thumbs.retain(|id, _| ids.contains(id));
                    self.hists.retain(|id, _| ids.contains(id));
                    for (id, r) in items {
                        match r {
                            Ok(t) => {
                                let img = egui::ColorImage::from_rgba_unmultiplied([THUMB as usize; 2], &t.rgba);
                                self.hists.insert(id, t.hist);
                                match self.thumbs.get_mut(&id) {
                                    Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                                    None => {
                                        self.thumbs.insert(id, ctx.load_texture(format!("gthumb-{id}"), img, egui::TextureOptions::LINEAR_REPEAT));
                                    }
                                }
                            }
                            Err(e) => {
                                self.thumbs.remove(&id);
                                self.hists.remove(&id);
                                self.errors.insert(id, e);
                            }
                        }
                    }
                }
                Response::View { gen, id, side, rgba } if gen > self.shown_view => {
                    self.shown_view = gen;
                    match rgba {
                        Ok(px) => {
                            let img = egui::ColorImage::from_rgba_unmultiplied([side as usize; 2], &px);
                            self.v2.px = Some((id, side, px));
                            match &mut self.view_tex {
                                Some((at, t)) => {
                                    *at = id;
                                    t.set(img, egui::TextureOptions::LINEAR_REPEAT);
                                }
                                None => self.view_tex = Some((id, ctx.load_texture("gview", img, egui::TextureOptions::LINEAR_REPEAT))),
                            }
                        }
                        Err(_) => self.view_tex = None,
                    }
                }
                Response::Material { gen, maps } if gen > self.preview.shown_maps => {
                    self.preview.shown_maps = gen;
                    self.preview.maps = Some(maps);
                    self.preview.dirty = true;
                }
                _ => {}
            }
        }
    }
}

impl Default for Graph {
    fn default() -> Self {
        let doc = starter();
        let sel = doc.nodes.first().map(|n| n.id);
        Graph {
            looses: vec![doc.clone()],
            current: 0,
            doc,
            levels: Vec::new(),
            link: None,
            sel,
            tool: 0,
            view: 0,
            snap: true,
            origin: Pos2::ZERO,
            pan: egui::Vec2::ZERO,
            add: None,
            add_k: 0.0,
            add_find: String::new(),
            add_cat: 0,
            add_sel: 0,
            add_top: 0,
            wire: None,
            add_wire: None,
            zoom: 1.0,
            selected: sel.into_iter().collect(),
            sel_link: None,
            sel_frame: None,
            frame_edit: None,
            frame_focus: false,
            pointer: Default::default(),
            shots: Vec::new(),
            ctl_eval: std::sync::Arc::new(std::sync::Mutex::new(pn::Evaluator::new(512 << 20))),
            compact: false,
            link_style: 0,
            v2: view2d::View2d::default(),
            save_dialog: None,
            frame_drag: None,
            viewed: None,
            quick: None,
            marquee: None,
            cut: None,
            nav: None,
            hover: None,
            menu_at: None,
            clip: None,
            lib_drag: None,
            lib_find: String::new(),
            kind_thumbs: HashMap::new(),
            outside: None,
            find: None,
            undo: Vec::new(),
            redo: Vec::new(),
            last: None,
            thumbs: HashMap::new(),
            hists: HashMap::new(),
            mark: 0,
            errors: HashMap::new(),
            view_tex: None,
            worker: None,
            sent: 0,
            shown: 0,
            shown_view: 0,
            changed: true,
            refresh: false,
            moved: false,
            ms: 0.0,
            preview: PreviewState::default(),
        }
    }
}

/// What each node kind makes with its defaults (fed with clouds; a function's node, with the position), for the
/// library.
fn kind_thumbnails(ctx: &egui::Context) -> HashMap<String, egui::TextureHandle> {
    let mut g = MaterialGraph::new(0, "library");
    let src = g.add("clouds", [0.0, 0.0]);
    let mut function = MaterialGraph::new(0, "functions");
    let pos = function.add("fn_position", [0.0, 0.0]);
    let fill = |g: &mut MaterialGraph, src: u32, kinds: &[pn::Kind]| -> Vec<(String, u32)> {
        kinds
            .iter()
            .filter(|k| k.channel.is_none() && k.id != "dot" && k.category != "result")
            .map(|k| {
                let id = g.add(&k.id, [0.0, 0.0]);
                for i in 0..k.inputs.len() {
                    g.connect(src, id, i as u8);
                }
                if let Some(n) = g.node_mut(id) {
                    n.inner = pn::starting_inner(&k.id).map(Box::new);
                }
                (k.id.clone(), id)
            })
            .collect()
    };
    let ids = fill(&mut g, src, pn::kinds());
    let inner = fill(&mut function, pos, pn::func::kinds());
    let host = g.add(pn::PIXEL_PROCESSOR, [0.0, 0.0]);
    g.connect(src, host, 0);
    if let Some(n) = g.node_mut(host) {
        n.inner = Some(Box::new(function));
    }
    let mut ev = pn::Evaluator::new(64 << 20);
    let wanted = |v: &[(String, u32)]| v.iter().map(|i| i.1).collect::<Vec<u32>>();
    let outer = ev.run(&g, 64, &wanted(&ids));
    let inside = ev.run_inside(&g, &[host], 64, &wanted(&inner));
    ids.into_iter()
        .map(|(kind, id)| (kind, outer.get(&id)))
        .chain(inner.into_iter().map(|(kind, id)| (kind, inside.get(&id))))
        .filter_map(|(kind, img)| {
            let img = img?.as_ref().ok()?;
            let pic = egui::ColorImage::from_rgba_unmultiplied([img.w as usize, img.h as usize], &rgba(img));
            Some((kind.clone(), ctx.load_texture(format!("kind_{kind}"), pic, egui::TextureOptions::LINEAR)))
        })
        .collect()
}

/// Pins a new node of this kind has: (inputs, outputs).
fn pins(kind: &str) -> (usize, usize) {
    let ins = match kind {
        shard_model::penumbra::SUBGRAPH => 1,
        _ => pn::kind(kind).map_or(0, |k| k.inputs.len()),
    };
    (ins, outputs(kind))
}

fn outputs(kind: &str) -> usize {
    pn::kind(kind).is_some_and(|k| k.channel.is_none() && k.category != "result") as usize
}

fn label(kind: &str) -> String {
    pn::kind(kind).map_or_else(|| kind.to_string(), |k| k.label.clone())
}

/// A procedural layer whose graph opens in MATERIAL (not a shelf material).
pub(super) fn has_editor(l: &Layer) -> bool {
    l.content.iter().any(|e| matches!(&e.kind, EffectKind::Fill(f) if f.graph.as_ref().is_some_and(|g| g.source.is_none())))
}

/// What the PROCEDURAL section of a layer's properties asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GraphAct {
    Edit,
    SaveMaterial,
}

/// A procedural layer named `name` whose fill computes `g`.
fn procedural_layer(name: String, g: MaterialGraph) -> Layer {
    let ch = pn::fill_channels();
    Layer {
        uid: shard_model::next_uid(),
        kind: LayerKind::Layer,
        name,
        visible: true,
        blend: vec![],
        content: vec![Effect {
            uid: shard_model::next_uid(),
            visible: true,
            channels: ch,
            label: None,
            blend: vec![],
            kind: EffectKind::Fill(Fill {
                projection: Projection::Uv,
                filtering: 2,
                uv: UvTransform::default(),
                sources: pn::fill_sources(),
                projector: None,
                graph: Some(g),
            }),
        }],
        mask: None,
        children: vec![],
        excluded_parts: Vec::new(),
    }
}

pub(super) fn file_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { '_' }).collect();
    let s = s.trim().to_string();
    if s.is_empty() { "Material".into() } else { s }
}

/// One parameter of a node as a form row; the new value when it was changed.
fn param_widget(ui: &mut egui::Ui, node: &shard_model::penumbra::Node, spec: &pn::ParamSpec, label: &str, salt: &str) -> Option<shard_model::Tweak> {
    let v = pn::value(node, spec);
    match &spec.kind {
        pn::ParamKind::Float { min, max, int } => {
            let mut x = v[0];
            w::form_slider(ui, label, &mut x, *min..=*max, if *int { 0 } else { 2 }).then(|| shard_model::Tweak::Float(if *int { x.round() } else { x }))
        }
        pn::ParamKind::Color => {
            // stored as the texture holds it (sRGB-encoded, like a base colour)
            let mut c = [v[0], v[1], v[2]].map(|x| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            w::form_row(ui, label, |ui| egui::color_picker::color_edit_button_srgb(ui, &mut c).changed())
                .then(|| shard_model::Tweak::Float3(c.map(|x| x as f32 / 255.0)))
        }
        pn::ParamKind::Choice(items) => {
            let current = items.get(v[0].round() as usize).copied().unwrap_or("");
            w::form_combo(ui, salt, label, current, items, true).map(|i| shard_model::Tweak::Float(i as f32))
        }
        pn::ParamKind::Gradient => editors::gradient_edit(ui, salt, label, &v).map(shard_model::Tweak::List),
        pn::ParamKind::Curve => editors::curve_edit(ui, salt, label, &v).map(shard_model::Tweak::List),
        pn::ParamKind::Text(start) => {
            let mut t = pn::words(node, &spec.id).unwrap_or(start).to_string();
            ui.label(RichText::new(label.to_uppercase()).size(10.0).color(theme::TEXT));
            ui.add(egui::TextEdit::multiline(&mut t).id_salt(salt).desired_rows(2).desired_width(f32::INFINITY)).changed().then_some(shard_model::Tweak::Text(t))
        }
        pn::ParamKind::Picture => editors::picture_edit(ui, salt, label, pn::words(node, &spec.id).unwrap_or("")).map(shard_model::Tweak::Text),
    }
}

/// "PROCEDURAL" (or "MATERIAL", for a shelf material) section of a procedural layer's properties: the graph's exposed
/// parameters. A copy of another procedural layer keeps what is set here when the original changes. Returns whether
/// the layer changed and what was asked for.
pub(super) fn draw_graph_section(ui: &mut egui::Ui, f: &mut Fill) -> (bool, Option<GraphAct>) {
    let Some(g) = f.graph.as_mut() else { return (false, None) };
    let mut changed = false;
    let mut act = None;
    let copy = g.inherits.is_some();
    match &g.source {
        Some(src) => {
            w::form_title(ui, "MATERIAL", false, false);
            let name = std::path::Path::new(src).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            w::form_row(ui, "Shelf material", |ui| ui.label(RichText::new(name.to_uppercase()).size(10.0).color(theme::TEXT)));
        }
        None => {
            w::form_title(ui, "PROCEDURAL", false, false);
            w::form_row(ui, "Graph", |ui| {
                ui.horizontal(|ui| {
                    let edit = if copy { "EDIT ORIGINAL" } else { "EDIT GRAPH" };
                    let tip = if copy { "Open the graph this copy follows" } else { "Open this layer's graph in MATERIAL" };
                    if ui.button(edit).on_hover_text(tip).clicked() {
                        act = Some(GraphAct::Edit);
                    }
                    if !copy && ui.button("SAVE AS MATERIAL").on_hover_text("Put the graph in the shelf; this layer becomes that material").clicked() {
                        act = Some(GraphAct::SaveMaterial);
                    }
                    if copy && ui.button("MAKE INDEPENDENT").on_hover_text("Stop following the original: the graph becomes this layer's own").clicked() {
                        g.inherits = None;
                        g.overrides.clear();
                        changed = true;
                    }
                });
            });
        }
    }
    if g.exposed.is_empty() {
        ui.label(RichText::new("EXPOSE A PARAMETER IN A NODE'S PROPERTIES (THE EYE BESIDE IT) TO SHOW IT HERE").size(8.0).color(theme::TEXT_DISABLED));
    }
    for (id, param) in g.exposed.clone() {
        let Some(node) = g.node(id).cloned() else { continue };
        let specs = pn::specs(&node);
        let Some(spec) = specs.iter().find(|p| p.id == param) else { continue };
        let own = copy && g.is_overridden(id, &param);
        let label = format!("{}{} · {}", if own { "● " } else { "" }, node_label(&node), spec.label);
        if let Some(t) = param_widget(ui, &node, spec, &label, &format!("lx_{id}_{param}")) {
            if copy {
                g.set_override(id, &param, t);
            } else if let Some(n) = g.node_mut(id) {
                n.params.insert(param.clone(), t);
            }
            changed = true;
        }
        if own && w::form_row(ui, "", |ui| ui.small_button("BACK TO THE ORIGINAL'S VALUE").clicked()) {
            g.clear_override(id, &param);
            changed = true;
        }
    }
    (changed, act)
}

impl AppState {
    /// The graph of procedural layer `uid` in set `set`.
    fn layer_graph(&self, set: usize, uid: u64) -> Option<MaterialGraph> {
        let layers = &self.stacks.get(set)?.layers;
        let path = shard_model::edit::path_of_uid(layers, uid)?;
        let l = shard_model::edit::layer_at(layers, &path)?;
        l.content.iter().find_map(|e| match &e.kind {
            EffectKind::Fill(f) => f.graph.clone(),
            _ => None,
        })
    }

    fn layer_name(&self, set: usize, uid: u64) -> Option<String> {
        let layers = &self.stacks.get(set)?.layers;
        let path = shard_model::edit::path_of_uid(layers, uid)?;
        shard_model::edit::layer_at(layers, &path).map(|l| l.name.clone())
    }

    fn set_layer_graph(&mut self, set: usize, uid: u64, g: MaterialGraph) {
        let Some(st) = self.stacks.get_mut(set) else { return };
        let Some(path) = shard_model::edit::path_of_uid(&st.layers, uid) else { return };
        let Some(l) = layer_at_mut(&mut st.layers, &path) else { return };
        if let Some(f) = l.content.iter_mut().find_map(|e| match &mut e.kind {
            EffectKind::Fill(f) if f.graph.is_some() => Some(f),
            _ => None,
        }) {
            f.graph = Some(g);
        }
    }

    /// A new procedural layer on top of the active set: a fill whose channels are the outputs of its own graph.
    pub(super) fn add_procedural_layer(&mut self) {
        self.sync_stacks();
        let a = self.active();
        let st = &mut self.stacks[a];
        let name = format!("Procedural {}", st.layers.len() + 1);
        let mut g = starter();
        g.id = shard_model::next_uid();
        g.name = name.clone();
        st.layers.insert(0, procedural_layer(name, g));
        st.session_layers += 1;
        st.selected = Some(vec![0]);
        self.status = "Procedural layer added: Edit opens its graph".into();
        self.mark_recompose();
    }

    /// A shelf material (`.shardmat`) as a layer of the active set, at `at` (parent path, index) or above the
    /// selection.
    pub(super) fn insert_shelf_material(&mut self, path: &std::path::Path, at: Option<(Vec<usize>, usize)>) {
        let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Material".into());
        let mut g: MaterialGraph = match std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
            Ok(g) => g,
            Err(e) => {
                self.status = format!("{name}: {e}");
                return;
            }
        };
        g.id = shard_model::next_uid();
        g.name = name.clone();
        g.source = Some(path.to_string_lossy().into_owned());
        g.inherits = None;
        g.overrides.clear();
        self.sync_stacks();
        let a = self.active();
        let st = &mut self.stacks[a];
        let (parent, index) = at.unwrap_or_else(|| match &st.selected {
            Some(p) if !p.is_empty() => (p[..p.len() - 1].to_vec(), p[p.len() - 1]),
            _ => (Vec::new(), 0),
        });
        match shard_model::edit::insert(&mut st.layers, &parent, index, procedural_layer(name.clone(), g)) {
            Some(p) => {
                st.selected = Some(p);
                st.session_layers += 1;
                self.status = format!("Added the material {name}");
                self.mark_recompose();
            }
            None => self.status = format!("{name}: could not place it there"),
        }
    }

    /// Set and uid of the procedural layer whose graph is `gid`.
    fn graph_layer(&self, gid: u64) -> Option<(usize, u64)> {
        fn find(layers: &[Layer], gid: u64) -> Option<u64> {
            layers.iter().find_map(|l| {
                let own = l.content.iter().any(|e| matches!(&e.kind, EffectKind::Fill(f) if f.graph.as_ref().is_some_and(|g| g.id == gid)));
                if own { Some(l.uid) } else { find(&l.children, gid) }
            })
        }
        self.stacks.iter().enumerate().find_map(|(i, st)| find(&st.layers, gid).map(|u| (i, u)))
    }

    /// Bring every copy of a procedural layer up to date with its original (a copy whose original is gone becomes
    /// independent). Returns the sets that changed.
    pub(super) fn propagate_inheritance(&mut self) -> Vec<usize> {
        let mut originals: HashMap<u64, MaterialGraph> = HashMap::new();
        for st in &self.stacks {
            shard_model::penumbra::graphs(&st.layers, &mut |g| {
                if g.inherits.is_none() {
                    originals.insert(g.id, g.clone());
                }
            });
        }
        let mut changed = Vec::new();
        for (i, st) in self.stacks.iter_mut().enumerate() {
            let mut any = false;
            shard_model::penumbra::graphs_mut(&mut st.layers, &mut |g| {
                let Some(pid) = g.inherits else { return };
                let new = match originals.get(&pid) {
                    Some(o) => g.resolved_from(o),
                    None => {
                        let mut n = g.clone();
                        n.inherits = None;
                        n.overrides.clear();
                        n
                    }
                };
                if new != *g {
                    *g = new;
                    any = true;
                }
            });
            if any {
                changed.push(i);
            }
        }
        changed
    }

    /// Where shelf materials are saved: `materials` of the default library (a library of our own in the config
    /// folder when none is set up).
    pub(super) fn material_dir(&mut self) -> Option<std::path::PathBuf> {
        let lib = self.config.libraries.iter().find(|l| l.default).or(self.config.libraries.first()).map(|l| l.path.clone());
        let root = match lib {
            Some(p) => crate::library::resolve_root(&p),
            None => {
                let dir = crate::config::config_dir()?.join("library");
                self.config.libraries.push(crate::config::Library { name: "ShardStroke".into(), path: dir.clone(), default: true });
                self.config.save();
                dir
            }
        };
        Some(root.join("materials"))
    }

    /// Write `g` to the shelf as a material; its path.
    fn save_graph_material(&mut self, g: &MaterialGraph) -> Option<std::path::PathBuf> {
        let dir = self.material_dir()?;
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status = format!("Save as material: {}: {e}", dir.display());
            return None;
        }
        let base = file_name(&g.name);
        let mut path = dir.join(format!("{base}.shardmat"));
        let mut n = 2;
        while path.exists() {
            path = dir.join(format!("{base} {n}.shardmat"));
            n += 1;
        }
        let mut m = g.clone();
        m.source = None;
        m.inherits = None;
        m.overrides.clear();
        match serde_json::to_vec_pretty(&m).map_err(|e| e.to_string()).and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string())) {
            Ok(()) => {
                self.rescan_libraries();
                self.status = format!("Saved the material {} to the shelf", path.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default());
                Some(path)
            }
            Err(e) => {
                self.status = format!("Save as material: {e}");
                None
            }
        }
    }

    /// "Save as material" for layer `target` (None: the graph shown): asks for the material's name first.
    pub(super) fn ask_material_name(&mut self, target: Option<(usize, u64)>) {
        let g = match target {
            Some((set, uid)) => self.layer_graph(set, uid),
            None => Some(self.graph.root()),
        };
        let Some(g) = g else { return };
        let name = match target {
            Some((set, uid)) if g.name.is_empty() || g.name.starts_with("Procedural") => self.layer_name(set, uid).unwrap_or_else(|| "Material".into()),
            _ => g.name.clone(),
        };
        self.graph.save_dialog = Some((name, target));
    }

    /// The name dialog of "Save as material".
    pub(super) fn material_name_dialog(&mut self, ctx: &egui::Context) {
        let Some((mut name, target)) = self.graph.save_dialog.clone() else { return };
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(20))
            .shadow(egui::epaint::Shadow { offset: [0, 14], blur: 44, spread: 0, color: Color32::from_black_alpha(170) });
        let exists = self.material_dir().map(|d| d.join(format!("{}.shardmat", file_name(name.trim())))).filter(|p| p.exists());
        let (mut ok, mut cancel) = (false, false);
        egui::Modal::new(egui::Id::new("save_material"))
            .area(egui::Modal::default_area(egui::Id::new("save_material")).fade_in(false))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(150))
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new("SAVE AS MATERIAL").size(12.0).color(Color32::WHITE));
                ui.add_space(6.0);
                let tip = if target.is_some() { "The material goes to the shelf and this layer becomes it (its graph is no longer edited)." } else { "The material goes to the shelf; the graph stays here." };
                ui.label(RichText::new(tip).size(9.0).color(theme::TEXT_DIM));
                ui.add_space(12.0);
                ui.label(RichText::new("NAME").size(8.0).color(theme::TEXT_DIM));
                let te = ui.add(egui::TextEdit::singleline(&mut name).desired_width(f32::INFINITY));
                if !te.has_focus() && ui.memory(|m| m.focused().is_none()) {
                    te.request_focus();
                }
                if te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    ok = true;
                }
                if exists.is_some() {
                    ui.label(RichText::new("A material with this name is on the shelf: this one gets a number after it.").size(9.0).color(theme::TEXT_DIM));
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add_enabled(!name.trim().is_empty(), egui::Button::new("SAVE")).clicked() {
                            ok = true;
                        }
                        if ui.button("CANCEL").clicked() {
                            cancel = true;
                        }
                    });
                });
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.graph.save_dialog = None;
        } else if ok && !name.trim().is_empty() {
            self.graph.save_dialog = None;
            let name = name.trim().to_string();
            match target {
                Some((set, uid)) => self.save_layer_as_material(set, uid, Some(name)),
                None => {
                    self.graph.root_mut().name = name;
                    self.graph.keep_loose();
                    let g = self.graph.root();
                    self.save_graph_material(&g);
                }
            }
        } else {
            self.graph.save_dialog = Some((name, target));
        }
    }

    /// The layer's graph goes to the shelf and the layer becomes that material (its graph is not edited any more).
    pub(super) fn save_layer_as_material(&mut self, set: usize, uid: u64, name: Option<String>) {
        let Some(mut g) = self.layer_graph(set, uid) else { return };
        if let Some(n) = name {
            g.name = n;
        } else if g.name.is_empty() || g.name.starts_with("Procedural") {
            g.name = self.layer_name(set, uid).unwrap_or_else(|| "Material".into());
        }
        let Some(path) = self.save_graph_material(&g) else { return };
        g.source = Some(path.to_string_lossy().into_owned());
        g.inherits = None;
        g.overrides.clear();
        self.set_layer_graph(set, uid, g);
        if self.graph.link == Some((set, uid)) {
            self.unlink_graph();
        }
        self.selected_set = set;
        self.mark_recompose();
    }

    /// Save what MATERIAL shows to the shelf: a layer's graph turns its layer into the material; a loose graph stays.
    #[cfg(test)]
    fn save_shown_as_material(&mut self) {
        match self.graph.link {
            Some((set, uid)) => self.save_layer_as_material(set, uid, None),
            None => {
                let g = self.graph.doc.clone();
                self.save_graph_material(&g);
            }
        }
    }

    /// A new loose graph, shown in MATERIAL: plain, or one of the materials to start from.
    fn new_loose_graph(&mut self, template: Option<usize>) {
        self.graph.keep_loose();
        self.graph.levels.clear();
        let mut g = from_template(template);
        g.id = shard_model::next_uid();
        if template.is_none() {
            g.name = format!("Material {}", self.graph.looses.len() + 1);
        }
        self.graph.looses.push(g.clone());
        self.graph.current = self.graph.looses.len() - 1;
        self.graph.doc = g;
        self.graph.link = None;
        self.graph.clear_selection();
        self.graph.viewed = None;
        self.edit_rev += 1;
    }

    fn show_loose_graph(&mut self, i: usize) {
        self.graph.keep_loose();
        let Some(g) = self.graph.looses.get(i).cloned() else { return };
        self.graph.levels.clear();
        self.graph.current = i;
        self.graph.doc = g;
        self.graph.link = None;
        self.graph.clear_selection();
        self.graph.viewed = None;
    }

    /// Open the graph of procedural layer `uid` (set `set`) in MATERIAL, linked: every change goes into the layer. A
    /// copy opens its original; a shelf material has no graph to edit.
    pub(super) fn open_layer_graph(&mut self, set: usize, uid: u64) {
        let Some(g) = self.layer_graph(set, uid) else { return };
        if let Some(src) = &g.source {
            let name = std::path::Path::new(src).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            self.status = format!("This layer is the shelf material {name}: change it with its parameters");
            return;
        }
        if let Some(pid) = g.inherits {
            match self.graph_layer(pid) {
                Some((s, u)) => {
                    let name = self.layer_name(s, u).unwrap_or_default();
                    self.open_layer_graph(s, u);
                    self.status = format!("Editing the original, '{name}': its copies follow it");
                    return;
                }
                None => {
                    let mut own = g.clone();
                    own.inherits = None;
                    own.overrides.clear();
                    self.set_layer_graph(set, uid, own);
                }
            }
        }
        let Some(g) = self.layer_graph(set, uid) else { return };
        self.graph.keep_loose();
        self.graph.levels.clear();
        self.graph.doc = g;
        self.graph.link = Some((set, uid));
        self.graph.clear_selection();
        self.graph.viewed = None;
        self.selected_set = set;
        self.material = true;
        self.baking = false;
    }

    /// Back to the project's loose graph.
    fn unlink_graph(&mut self) {
        self.graph.levels.clear();
        if let Some(l) = self.graph.looses.get(self.graph.current) {
            self.graph.doc = l.clone();
        }
        self.graph.link = None;
        self.graph.clear_selection();
        self.graph.viewed = None;
    }

    /// TEXTURE mode with the linked layer selected.
    fn back_to_linked_layer(&mut self) {
        let Some((set, uid)) = self.graph.link else { return };
        if let Some(st) = self.stacks.get_mut(set) {
            st.selected = shard_model::edit::path_of_uid(&st.layers, uid);
        }
        self.selected_set = set;
        self.material = false;
    }

    /// The layer's graph changed outside the graph window (undo, redo, its properties): show it as it is now.
    fn graph_sync_link(&mut self) {
        if let Some((set, uid)) = self.graph.link {
            match self.layer_graph(set, uid) {
                None => {
                    self.unlink_graph();
                    self.status = "The layer of that graph is gone: back to the loose graph".into();
                }
                Some(g) if !self.graph.changed && !self.graph.moved && g != self.graph.root() => {
                    self.graph.set_root(g);
                    self.graph.prune_selection();
                    self.graph.refresh = true;
                }
                _ => {}
            }
        }
    }

    /// After the graph window's frame: changes go into the linked layer (one undo step, a recomposition), or mark
    /// the project edited; then the graph is evaluated again.
    fn graph_after_frame(&mut self) {
        let link = self.graph.link;
        if std::mem::take(&mut self.graph.moved) {
            self.edit_rev += 1;
            // positions only: kept in the layer, nothing to compose
            match link {
                Some((set, uid)) => self.set_layer_graph(set, uid, self.graph.root()),
                None => self.graph.keep_loose(),
            }
        }
        let refresh = std::mem::take(&mut self.graph.refresh);
        if std::mem::take(&mut self.graph.changed) {
            match link {
                Some((set, uid)) => {
                    self.set_layer_graph(set, uid, self.graph.root());
                    self.mark_recompose();
                }
                None => {
                    self.graph.keep_loose();
                    if self.graph.sent > 0 {
                        self.edit_rev += 1;
                    }
                }
            }
            self.request_graph();
        } else if refresh {
            self.request_graph();
        }
    }

    /// Where the graph's outside pictures are, when it has any.
    fn graph_outside(&self) -> Option<Outside> {
        pn::Externals::needed(&self.graph.root()).then(|| {
            let set = self.graph.link.map_or(self.active(), |l| l.0);
            Outside {
                project: self.project_path.clone(),
                urls: self.bake_urls.clone(),
                set,
                set_name: self.stacks.get(set).map(|s| s.name.clone()).unwrap_or_default(),
                mesh: self.scene.mesh.clone(),
            }
        })
    }

    fn request_graph(&mut self) {
        self.graph.outside = self.graph_outside();
        self.graph.request();
    }

    /// Over the graph: its bar, the add-node search; F9 goes back to painting.
    pub(super) fn graph_overlays(&mut self, ctx: &egui::Context) {
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::F9)) {
            self.material = false;
            self.mode_t = ctx.input(|i| i.time);
            return;
        }
        self.graph_bar(ctx);
        self.graph_trail(ctx);
        self.add_node_popup(ctx);
        self.graph_finder(ctx);
    }

    /// The graph bar, centred over the graph: the graph (its menu: the layer it belongs to, the project's graphs, new,
    /// save as material), its output size and seed, then the view and layout tools.
    fn graph_bar(&mut self, ctx: &egui::Context) {
        let free = self.free_area;
        if !free.is_finite() {
            return;
        }
        const TOOLS: [(Icon, &str); 9] = [
            (Icon::Fit, "Fit in view (F) - Z: 100%"),
            (Icon::Search, "Find a node (Ctrl+F)"),
            (Icon::Align, "Align and distribute the selected nodes"),
            (Icon::Magnet, "Snap moved nodes to the grid"),
            (Icon::Link, "Link style"),
            (Icon::Picture, "Node thumbnails"),
            (Icon::Dots, "Background: dots or lines"),
            (Icon::Frame, "Frame around the selection"),
            (Icon::Sliders, "Graph parameters"),
        ];
        let head_w = 170.0;
        let fixed = head_w + 8.0 + 34.0 + 70.0 + 14.0 + 34.0 + 54.0 + 26.0 + 14.0;
        let full_w = fixed + TOOLS.len() as f32 * 30.0 + 8.0 + 120.0;
        let w_ = full_w.min(free.width() - 16.0);
        let bar = Rect::from_center_size(pos2(free.center().x, free.min.y + 19.0), vec2(w_, 34.0));
        let tools_shown = (((w_ - fixed - 8.0) / 30.0).floor().max(0.0) as usize).min(TOOLS.len());
        egui::Area::new(egui::Id::new("graph_bar")).order(egui::Order::Middle).fixed_pos(bar.min).fade_in(false).show(ctx, |ui| {
            let (_, _) = ui.allocate_exact_size(bar.size(), Sense::hover());
            let p = ui.painter().with_clip_rect(bar);
            let cr = theme::radius();
            p.rect_filled(bar, cr, theme::PANEL);
            p.rect_stroke(bar, cr, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
            let cy = bar.center().y;

            // the graph: its name (the layer's when linked) and its menu
            let hr = Rect::from_min_size(bar.min, vec2(head_w, 34.0));
            let linked = self.graph.link.and_then(|(set, uid)| self.layer_name(set, uid));
            let hresp = ui.interact(hr, ui.id().with("graph_head"), Sense::click());
            let hh = ui.ctx().animate_bool_with_time(hresp.id, hresp.hovered(), theme::anim(0.16));
            p.rect_filled(hr.shrink(1.0), cr, w::mix(theme::PANEL_ALT, theme::TEXT, hh));
            p.vline(hr.max.x, hr.y_range(), Stroke::new(1.0, theme::BORDER));
            let (tag, name) = match &linked {
                Some(n) => ("LAYER", n.clone()),
                None => ("GRAPH", self.graph.root_ref().name.clone()),
            };
            let tag_col = if linked.is_some() { theme::accent() } else { theme::TEXT_DIM };
            p.text(pos2(hr.min.x + 10.0, cy - 7.0), Align2::LEFT_CENTER, tag, FontId::proportional(7.0), w::mix(tag_col, theme::BG_VIEWPORT, hh));
            p.with_clip_rect(hr.shrink2(vec2(10.0, 0.0)).with_max_x(hr.max.x - 20.0)).text(
                pos2(hr.min.x + 10.0, cy + 6.0),
                Align2::LEFT_CENTER,
                name.to_uppercase(),
                FontId::proportional(10.0),
                w::mix(theme::TEXT, theme::BG_VIEWPORT, hh),
            );
            let c = pos2(hr.max.x - 12.0, cy + 1.0);
            p.add(egui::Shape::convex_polygon(vec![c + vec2(-3.0, -2.0), c + vec2(3.0, -2.0), c + vec2(0.0, 2.0)], w::mix(theme::TEXT, theme::BG_VIEWPORT, hh), Stroke::NONE));
            let tip = match &linked {
                Some(name) => format!("Graph of the layer '{name}': every change goes into it"),
                None => format!("The project's graph '{}'", self.graph.root_ref().name),
            };
            let hresp = hresp.on_hover_text(tip);
            let menu = ui.id().with("graph_menu");
            if hresp.clicked() {
                ui.memory_mut(|m| m.toggle_popup(menu));
            }
            enum Pick {
                Back,
                Loose(usize),
                New(Option<usize>),
                Save,
            }
            let mut pick = None;
            let names: Vec<String> = self.graph.looses.iter().map(|g| g.name.clone()).collect();
            let (current, on_layer) = (self.graph.current, self.graph.link.is_some());
            egui::popup::popup_below_widget(ui, menu, &hresp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                ui.set_min_width(220.0);
                if let Some(name) = &linked {
                    if ui.button(format!("Back to the layer '{name}'")).clicked() {
                        pick = Some(Pick::Back);
                    }
                    ui.separator();
                }
                ui.label(RichText::new("PROJECT GRAPHS").size(8.0).color(theme::TEXT_DIM));
                for (i, n) in names.iter().enumerate() {
                    if ui.selectable_label(!on_layer && i == current, n).clicked() {
                        pick = Some(Pick::Loose(i));
                    }
                }
                if ui.button("New graph").clicked() {
                    pick = Some(Pick::New(None));
                }
                ui.separator();
                ui.label(RichText::new("NEW FROM A MATERIAL").size(8.0).color(theme::TEXT_DIM));
                for (i, n) in pn::templates::NAMES.iter().enumerate() {
                    if ui.button(*n).clicked() {
                        pick = Some(Pick::New(Some(i)));
                    }
                }
                ui.separator();
                let save = if on_layer { "Save as material (the layer becomes it)..." } else { "Save as material..." };
                if ui.button(save).clicked() {
                    pick = Some(Pick::Save);
                }
            });
            match pick {
                Some(Pick::Back) => self.back_to_linked_layer(),
                Some(Pick::Loose(i)) => self.show_loose_graph(i),
                Some(Pick::New(t)) => {
                    self.new_loose_graph(t);
                    self.fit_graph();
                }
                Some(Pick::Save) => self.ask_material_name(self.graph.link),
                None => {}
            }

            // output size (a list) and seed (drag, or a new random one)
            let mut x = hr.max.x + 8.0;
            let field = |p: &egui::Painter, ui: &egui::Ui, r: Rect, id: egui::Id, text: String| {
                let resp = ui.interact(r, id, Sense::click_and_drag());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), theme::anim(0.16));
                p.rect_filled(r, theme::radius(), w::mix(theme::WELL, theme::TEXT, h));
                p.rect_stroke(r, theme::radius(), Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, h)), egui::StrokeKind::Inside);
                p.text(r.center(), Align2::CENTER_CENTER, text, FontId::proportional(9.0), w::mix(theme::TEXT, theme::BG_VIEWPORT, h));
                resp
            };
            let lr = p.text(pos2(x, cy), Align2::LEFT_CENTER, "SIZE", FontId::proportional(7.0), theme::TEXT_DIM);
            let sr = Rect::from_min_size(pos2(lr.max.x + 6.0, cy - 12.0), vec2(70.0, 24.0));
            let size = 1u32 << self.graph.root_ref().size_log2;
            let sresp = field(&p, ui, sr, ui.id().with("gsize"), size.to_string()).on_hover_text("Output size of the graph");
            let size_menu = ui.id().with("gsize_menu");
            if sresp.clicked() {
                ui.memory_mut(|m| m.toggle_popup(size_menu));
            }
            let mut new_size = None;
            egui::popup::popup_below_widget(ui, size_menu, &sresp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                ui.set_min_width(90.0);
                for l in 8..=12u32 {
                    if ui.selectable_label(l == self.graph.root_ref().size_log2, format!("{}", 1u32 << l)).clicked() {
                        new_size = Some(l);
                    }
                }
            });
            if let Some(l) = new_size {
                self.graph.root_mut().size_log2 = l;
                self.graph.touch();
            }
            x = sr.max.x + 14.0;
            let lr = p.text(pos2(x, cy), Align2::LEFT_CENTER, "SEED", FontId::proportional(7.0), theme::TEXT_DIM);
            let dr = Rect::from_min_size(pos2(lr.max.x + 6.0, cy - 12.0), vec2(54.0, 24.0));
            let dresp = field(&p, ui, dr, ui.id().with("gseed"), self.graph.root_ref().seed.to_string()).on_hover_text("Seed of every random node: drag to change");
            if dresp.dragged() {
                let d = (dresp.drag_delta().x * 0.25).round() as i64;
                if d != 0 {
                    let seed = &mut self.graph.root_mut().seed;
                    *seed = (*seed as i64 + d).clamp(0, SEED_MAX as i64) as u32;
                    self.graph.touch();
                }
            }
            let rr = Rect::from_min_size(pos2(dr.max.x + 2.0, cy - 12.0), vec2(24.0, 24.0));
            let rresp = ui.interact(rr, ui.id().with("gseed_new"), Sense::click());
            w::paint_icon_button(ui, rr, &rresp, Icon::Reset, false, true);
            if rresp.on_hover_text("A new random seed").clicked() {
                let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(7);
                self.graph.root_mut().seed = t % (SEED_MAX + 1);
                self.graph.touch();
            }
            x = rr.max.x + 8.0;
            p.vline(x, bar.y_range().shrink(6.0), Stroke::new(1.0, theme::BORDER));
            x += 6.0;

            // view and layout tools
            let mut align_resp = None;
            for (k, (icon, tip)) in TOOLS.iter().enumerate().take(tools_shown) {
                let r = Rect::from_min_size(pos2(x, cy - 13.0), vec2(26.0, 26.0));
                x += 30.0;
                let on = match k {
                    3 => self.graph.snap,
                    5 => !self.config.graph_compact,
                    6 => self.config.graph_grid == 1,
                    _ => false,
                };
                let resp = ui.interact(r, ui.id().with(("gtool", k)), Sense::click());
                w::paint_icon_button(ui, r, &resp, *icon, on, true);
                let tip = match k {
                    4 => format!("{tip}: {} (click for the next)", canvas::LINK_STYLES[self.graph.link_style as usize % 3]),
                    6 => format!("{tip} (now {})", if self.config.graph_grid == 1 { "lines" } else { "dots" }),
                    _ => tip.to_string(),
                };
                let resp = resp.on_hover_text(tip);
                if resp.clicked() {
                    match k {
                        0 => self.fit_graph(),
                        1 => self.graph.find = Some((String::new(), 0)),
                        2 => ui.memory_mut(|m| m.toggle_popup(ui.id().with("galign"))),
                        3 => self.graph.snap = !self.graph.snap,
                        4 => {
                            self.config.graph_links = (self.config.graph_links + 1) % 3;
                            self.config.save();
                        }
                        5 => {
                            self.config.graph_compact = !self.config.graph_compact;
                            self.config.save();
                        }
                        6 => {
                            self.config.graph_grid = 1 - self.config.graph_grid.min(1);
                            self.config.save();
                        }
                        7 => self.graph_add_frame(),
                        _ => self.dock_mat.show(Pane::GraphParameters),
                    }
                }
                if k == 2 {
                    align_resp = Some(resp);
                }
            }
            if let Some(resp) = align_resp {
                let mut act = None;
                egui::popup::popup_below_widget(ui, ui.id().with("galign"), &resp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                    ui.set_min_width(220.0);
                    for (k, t) in ["Align horizontally   H", "Align vertically   V", "Distribute horizontally", "Distribute vertically", "Snap to the grid   S"].into_iter().enumerate() {
                        if ui.button(t).clicked() {
                            act = Some(k);
                        }
                    }
                });
                match act {
                    Some(0) => self.graph_align(true),
                    Some(1) => self.graph_align(false),
                    Some(2) => self.graph_distribute(true),
                    Some(3) => self.graph_distribute(false),
                    Some(_) => self.graph_snap(),
                    None => {}
                }
            }
            if x + 100.0 < bar.max.x {
                let picked = if self.graph.selected.len() > 1 { format!("{} PICKED · ", self.graph.selected.len()) } else { String::new() };
                let txt = format!("{picked}{} NODES · {:.0}%", self.graph.doc.nodes.len(), self.graph.zoom * 100.0);
                p.text(pos2(bar.max.x - 10.0, cy), Align2::RIGHT_CENTER, txt, FontId::proportional(8.0), theme::TEXT_DISABLED);
            }
        });
    }

    fn add_node_popup(&mut self, ctx: &egui::Context) {
        let Some(at) = self.graph.add else { return };
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        self.graph.add_k = if theme::animation() == 0 { 1.0 } else { (self.graph.add_k + dt / 0.12).min(1.0) };
        let k = self.graph.add_k;
        let screen = ctx.screen_rect().shrink(8.0);
        let at = pos2(at.x.min(screen.max.x - 560.0).max(screen.min.x), at.y.min(screen.max.y - 400.0).max(screen.min.y));
        let r = Rect::from_min_size(at + vec2(0.0, -6.0 * (1.0 - k)), vec2(560.0, 400.0));
        let q = self.graph.add_find.to_lowercase();
        let scope = self.graph.scope();
        let cats = categories(scope);
        self.graph.add_cat = self.graph.add_cat.min(cats.len() - 1);
        let cat = cats[self.graph.add_cat];
        let wire = self.graph.add_wire;
        let host = self.graph.host_kind().map(str::to_string);
        let mut items: Vec<(u8, &pn::Kind)> = scope
            .kinds()
            .iter()
            .filter(|kd| nest::offered(kd, host.as_deref()))
            .filter(|kd| cat == "all" || kd.category == cat)
            .filter(|kd| match wire {
                Some(Wire::Out(_)) => pins(&kd.id).0 > 0,
                Some(Wire::In(..)) => outputs(&kd.id) > 0,
                None => true,
            })
            .filter_map(|kd| {
                let name = kd.label.to_lowercase();
                let hay = format!("{name} {} {}", kd.id.replace('_', " "), kd.category);
                q.split_whitespace().all(|t| hay.contains(t)).then(|| (if name.starts_with(q.trim()) { 0 } else if name.contains(q.trim()) { 1 } else { 2 }, kd))
            })
            .collect();
        items.sort_by_key(|i| i.0);
        let items: Vec<&pn::Kind> = items.into_iter().map(|i| i.1).collect();
        let (up, down, enter, esc) =
            ctx.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
        if up {
            self.graph.add_sel = self.graph.add_sel.saturating_sub(1);
        }
        if down {
            self.graph.add_sel = (self.graph.add_sel + 1).min(items.len().saturating_sub(1));
        }
        let fr_bottom = r.min.y + 54.0;
        let font = FontId::proportional(8.0);
        let mut tabs = Vec::with_capacity(cats.len());
        let (mut x, mut ty) = (r.min.x + 10.0, fr_bottom + 6.0);
        for c in cats {
            let ww = ctx.fonts(|f| f.layout_no_wrap(c.to_uppercase(), font.clone(), Color32::WHITE).size().x) + 16.0;
            if x + ww > r.max.x - 10.0 && x > r.min.x + 10.0 {
                x = r.min.x + 10.0;
                ty += 26.0;
            }
            tabs.push(Rect::from_min_size(pos2(x, ty), vec2(ww, 22.0)));
            x += ww + 4.0;
        }
        let list_top = ty + 30.0;
        let rows = ((r.max.y - 18.0 - list_top) / 26.0).floor().max(1.0) as usize;
        let wheel = ctx.input(|i| i.pointer.hover_pos().is_some_and(|q| r.contains(q)).then_some(i.raw_scroll_delta.y).unwrap_or(0.0));
        if wheel != 0.0 {
            let top = self.graph.add_top as i64 - (wheel / 26.0).round().clamp(-3.0, 3.0).abs().max(1.0) as i64 * wheel.signum() as i64;
            self.graph.add_top = top.clamp(0, items.len().saturating_sub(rows) as i64) as usize;
            self.graph.add_sel = self.graph.add_sel.clamp(self.graph.add_top, self.graph.add_top + rows - 1);
        }
        if up || down || self.graph.add_sel < self.graph.add_top {
            self.graph.add_top = self.graph.add_top.min(self.graph.add_sel).max((self.graph.add_sel + 1).saturating_sub(rows));
        }
        self.graph.add_top = self.graph.add_top.min(items.len().saturating_sub(rows));
        let mut pick = enter.then_some(self.graph.add_sel);
        egui::Area::new(egui::Id::new("add_node")).order(egui::Order::Foreground).fixed_pos(r.min).fade_in(false).show(ctx, |ui| {
            ui.multiply_opacity(k);
            let (_, _) = ui.allocate_exact_size(r.size(), Sense::hover());
            let p = ui.painter().clone();
            theme::glow(&p, r, Color32::BLACK, 0.6, 20);
            p.rect_filled(r, 0.0, theme::PANEL_ALT);
            p.rect_stroke(r, 0.0, Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG), egui::StrokeKind::Inside);
            let title = if wire.is_some() { "ADD NODE > LINKED TO THE DROPPED LINK" } else { "ADD NODE >" };
            p.text(pos2(r.min.x + 12.0, r.min.y + 16.0), Align2::LEFT_CENTER, title, FontId::proportional(10.0), theme::TEXT);
            let fr = Rect::from_min_size(pos2(r.min.x + 10.0, r.min.y + 30.0), vec2(r.width() - 20.0, 24.0));
            p.rect_filled(fr, 0.0, theme::WELL);
            p.rect_stroke(fr, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
            let te = ui.put(fr.shrink2(vec2(8.0, 3.0)), egui::TextEdit::singleline(&mut self.graph.add_find).frame(false).hint_text("SEARCH"));
            if k < 0.3 {
                te.request_focus();
            }
            for (i, (c, cr)) in cats.iter().zip(&tabs).enumerate() {
                let cr = *cr;
                let resp = ui.interact(cr, ui.id().with(("add_cat", i)), Sense::click());
                if resp.clicked() {
                    self.graph.add_cat = i;
                    self.graph.add_sel = 0;
                    self.graph.add_top = 0;
                }
                let on = ui.ctx().animate_bool_with_time(resp.id, self.graph.add_cat == i || resp.hovered(), theme::anim(0.16));
                p.rect_filled(cr, 0.0, w::mix(theme::WELL, theme::TEXT, on));
                p.rect_stroke(cr, 0.0, Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, on)), egui::StrokeKind::Inside);
                p.text(cr.center(), Align2::CENTER_CENTER, c.to_uppercase(), FontId::proportional(8.0), w::mix(theme::TEXT_DIM, theme::BG_VIEWPORT, on));
            }
            let mut y = list_top;
            for (n, kd) in items.iter().enumerate().skip(self.graph.add_top) {
                if y + 26.0 > r.max.y - 18.0 {
                    break;
                }
                let ir = Rect::from_min_size(pos2(r.min.x + 2.0, y), vec2(r.width() - 4.0, 26.0));
                y += 26.0;
                let resp = ui.interact(ir, ui.id().with(("add_it", kd.id.as_str())), Sense::click());
                if resp.hovered() {
                    self.graph.add_sel = n;
                }
                let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), self.graph.add_sel == n, theme::anim(0.12));
                p.rect_filled(ir, 0.0, w::mix(Color32::TRANSPARENT, theme::TEXT, on));
                p.text(pos2(ir.min.x + 12.0, ir.center().y), Align2::LEFT_CENTER, kd.label.to_uppercase(), FontId::proportional(10.0), w::mix(theme::TEXT, theme::BG_VIEWPORT, on));
                let tag = if n == self.graph.add_sel { format!("{} · ENTER", kd.category.to_uppercase()) } else { kd.category.to_uppercase() };
                p.text(pos2(ir.max.x - 12.0, ir.center().y), Align2::RIGHT_CENTER, tag, FontId::proportional(8.0), w::mix(theme::TEXT_DISABLED, theme::BG_VIEWPORT, on));
                if resp.clicked() {
                    pick = Some(n);
                }
            }
            p.text(pos2(r.min.x + 12.0, r.max.y - 10.0), Align2::LEFT_CENTER, format!("ENTER ADDS · ESC CLOSES · {} / {}", items.len(), scope.kinds().len()), FontId::proportional(8.0), theme::TEXT_DISABLED);
        });
        if let Some(n) = pick {
            if let Some(kd) = items.get(n) {
                let id = kd.id.clone();
                self.add_graph_node(&id, at);
            }
            self.graph.add = None;
        }
        let out = ctx.input(|i| i.pointer.any_click()) && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|q| !r.contains(q));
        if esc || (out && self.graph.add_k >= 1.0) {
            self.graph.add = None;
        }
        if self.graph.add.is_none() {
            self.graph.add_wire = None;
        }
        if self.graph.add_k < 1.0 {
            ctx.request_repaint();
        }
    }

    /// Graph tools (left strip of MATERIAL mode); the ones without an engine behind them are greyed.
    pub(super) fn graph_strip(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            for (i, (name, how, icon, built)) in GTOOLS.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), if *built { Sense::click() } else { Sense::hover() });
                w::paint_icon_button(ui, rect, &resp, *icon, self.graph.tool == i, *built);
                let tip = if *built { format!("{name}  ·  {how}") } else { format!("{name} - not built yet") };
                if resp.on_hover_text(tip).clicked() && *built {
                    match i {
                        5 => self.fit_graph(),
                        6 => self.graph_add_frame(),
                        _ => self.graph.tool = i,
                    }
                }
            }
        });
    }

    /// Window buttons of MATERIAL mode down the right edge.
    pub(super) fn graph_dock_strip(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            let buttons: [(Icon, Pane); 9] = [
                (Icon::Grid, Pane::Nodes),
                (Icon::Sphere, Pane::Preview3d),
                (Icon::Sliders, Pane::NodeProperties),
                (Icon::Shader, Pane::GraphParameters),
                (Icon::Material, Pane::Outputs),
                (Icon::Display, Pane::View2d),
                (Icon::History, Pane::History),
                (Icon::Assets, Pane::Assets),
                (Icon::Terminal, Pane::Log),
            ];
            for (icon, pane) in buttons {
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                let shown = self.dock_mat.contains(pane);
                let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), shown, theme::anim(0.16));
                let hov = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), theme::anim(0.16));
                let p = ui.painter();
                let [r, g, b] = theme::accent_rgb();
                p.rect_filled(rect, 0.0, w::mix(Color32::TRANSPARENT, Color32::from_rgba_unmultiplied(r, g, b, 56), on));
                p.rect_filled(rect, 0.0, w::mix(Color32::TRANSPARENT, theme::TEXT, hov));
                p.rect_filled(Rect::from_min_size(pos2(rect.max.x + 1.0, rect.min.y + 6.0), vec2(2.0, (rect.height() - 12.0) * on)), 0.0, theme::accent());
                crate::icons::draw(p, rect.shrink(8.0), icon, w::mix(w::mix(theme::TEXT_DIM, theme::TEXT, on), theme::BG_VIEWPORT, hov));
                if resp.on_hover_text(pane.title()).clicked() {
                    if shown && self.dock_mat.shown(pane) {
                        self.dock_mat.remove(pane);
                    } else {
                        self.dock_mat.show(pane);
                    }
                }
            }
            ui.add_space(4.0);
            w::separator(ui);
            ui.add_space(4.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
            w::paint_icon_button(ui, rect, &resp, Icon::Export, false, false);
            resp.on_hover_text("Export material - not built yet");
        });
    }

    // ------------------------------------------------------------ the windows of MATERIAL mode

    /// The node library: search, a picture of what each kind makes, a click adds it in the middle of the graph, a
    /// drag drops it where it is let go.
    pub(super) fn nodes_pane(&mut self, ui: &mut egui::Ui) {
        if self.graph.kind_thumbs.is_empty() {
            self.graph.kind_thumbs = kind_thumbnails(ui.ctx());
        }
        let fr = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover()).0;
        ui.painter().rect_filled(fr, 0.0, theme::WELL);
        ui.painter().rect_stroke(fr, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
        ui.put(fr.shrink2(vec2(8.0, 3.0)), egui::TextEdit::singleline(&mut self.graph.lib_find).frame(false).hint_text("SEARCH NODES"));
        ui.add_space(4.0);
        let q = self.graph.lib_find.to_lowercase();
        let mut add = None;
        let scope = self.graph.scope();
        let host = self.graph.host_kind().map(str::to_string);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for cat in &categories(scope)[1..] {
                let list: Vec<&pn::Kind> = scope
                    .kinds()
                    .iter()
                    .filter(|kd| nest::offered(kd, host.as_deref()))
                    .filter(|kd| kd.category == *cat)
                    .filter(|kd| {
                        let hay = format!("{} {} {}", kd.label.to_lowercase(), kd.id.replace('_', " "), kd.category);
                        q.split_whitespace().all(|t| hay.contains(t))
                    })
                    .collect();
                if list.is_empty() {
                    continue;
                }
                ui.add_space(4.0);
                ui.label(RichText::new(cat.to_uppercase()).size(8.0).color(theme::TEXT_DIM));
                for kd in list {
                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click_and_drag());
                    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), theme::anim(0.16));
                    let p = ui.painter();
                    p.rect_filled(r, 0.0, w::mix(Color32::TRANSPARENT, theme::TEXT, h));
                    let tr = Rect::from_min_size(pos2(r.min.x + 4.0, r.min.y + 3.0), vec2(24.0, 24.0));
                    match self.graph.kind_thumbs.get(&kd.id) {
                        Some(t) => {
                            p.image(t.id(), tr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                        }
                        None => {
                            p.rect_filled(tr, 0.0, theme::WELL);
                        }
                    }
                    p.text(pos2(tr.max.x + 8.0, r.center().y), Align2::LEFT_CENTER, kd.label.to_uppercase(), FontId::proportional(10.0), w::mix(theme::TEXT, theme::BG_VIEWPORT, h));
                    p.text(pos2(r.max.x - 8.0, r.center().y), Align2::RIGHT_CENTER, "+", FontId::proportional(10.0), w::mix(theme::TEXT_DISABLED, theme::BG_VIEWPORT, h));
                    let resp = resp.on_hover_text("Click: add in the middle of the graph · drag: drop it where you want");
                    if resp.clicked() {
                        add = Some(kd.id.clone());
                    }
                    if resp.drag_started() {
                        self.graph.lib_drag = Some(kd.id.clone());
                    }
                }
            }
        });
        if let Some(id) = add {
            let at = self.free_area.center();
            self.add_graph_node(&id, at);
        }
    }

    pub(super) fn node_props_pane(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.graph.sel else {
            ui.label(RichText::new("PICK A NODE IN THE GRAPH").size(8.0).color(theme::TEXT_DISABLED));
            return;
        };
        let Some(node) = self.graph.doc.node(id).cloned() else { return };
        let Some(kind) = pn::kind(&node.kind) else { return };
        ui.label(RichText::new(kind.label.to_uppercase()).size(10.0).color(theme::TEXT));
        if let Some(e) = self.graph.errors.get(&id) {
            ui.label(RichText::new(e.to_uppercase()).size(8.0).color(theme::ERROR));
        }
        ui.add_space(6.0);
        w::form_row(ui, "Name", |ui| {
            let mut name = node.name.clone().unwrap_or_default();
            if ui.add(egui::TextEdit::singleline(&mut name).id_salt(("gname", id)).hint_text(&kind.label).desired_width(f32::INFINITY)).changed() {
                if let Some(n) = self.graph.doc.node_mut(id) {
                    n.name = Some(name).filter(|n| !n.trim().is_empty());
                }
                self.graph.moved = true;
            }
        });
        let scope = pn::inner_scope(&node.kind);
        if let Some(sc) = scope {
            let (text, tip) = match sc {
                pn::Scope::Function => ("EDIT THE FUNCTION", "Open what this node computes, in the graph"),
                pn::Scope::Graph => ("OPEN THE SUBGRAPH", "Open the graph inside this node"),
            };
            if w::form_row(ui, "Inside", |ui| ui.button(text).on_hover_text(tip).clicked()) {
                self.open_inner_graph(id);
                return;
            }
        }
        let specs = pn::specs(&node);
        if specs.is_empty() {
            ui.label(RichText::new("NO PARAMETERS").size(8.0).color(theme::TEXT_DISABLED));
        }
        if specs.iter().any(|s| matches!(s.kind, pn::ParamKind::Picture)) {
            let shelf: Vec<(String, String)> =
                self.assets.iter().filter(|a| a.kind == crate::library::AssetKind::Texture).map(|a| (a.name.clone(), format!("file:{}", a.path.display()))).collect();
            ui.data_mut(|d| d.insert_temp::<editors::Textures>(editors::textures_id(), std::sync::Arc::new(shelf)));
        }
        let mut set: Vec<(String, shard_model::Tweak)> = Vec::new();
        let (mut expose, mut pin) = (None, None);
        if node.kind == "levels" {
            let hist = self.graph.doc.source(id, 0).and_then(|s| self.graph.hists.get(&s)).copied();
            let v = |k: &str| specs.iter().find(|s| s.id == k).map_or(0.0, |s| pn::value(&node, s)[0]);
            if let Some((k, x)) = editors::levels_edit(ui, id, hist.as_ref(), [v("in_low"), v("in_high"), v("gamma"), v("out_low"), v("out_high")]) {
                set.push((k.into(), shard_model::Tweak::Float(x)));
            }
        }
        let inside = !self.graph.levels.is_empty();
        let function = self.graph.scope() == pn::Scope::Function;
        for spec in specs.iter() {
            // an input's own value has no say while something is linked to it
            let fed = pn::input_names(&node).iter().position(|n| *n == spec.id).is_some_and(|k| function && self.graph.doc.source(id, k as u8).is_some());
            let pinned = node.pins.iter().position(|p| *p == spec.id);
            let driven = pinned.is_some_and(|k| self.graph.doc.source(id, (pn::base_inputs(&node) + k) as u8).is_some());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let ww = ui.available_width() - 46.0;
                ui.vertical(|ui| {
                    ui.set_width(ww);
                    ui.add_enabled_ui(!fed && !driven, |ui| {
                        if let Some(t) = param_widget(ui, &node, spec, &spec.label, &format!("gp_{id}_{}", spec.id)) {
                            set.push((spec.id.clone(), t));
                        }
                    });
                });
                let small = |ui: &mut egui::Ui, icon: Icon, on: bool, tip: &str| {
                    let (r, resp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                    let col = if on { theme::accent() } else if resp.hovered() { theme::TEXT } else { theme::TEXT_DISABLED };
                    crate::icons::draw(ui.painter(), r.shrink(4.0), icon, col);
                    resp.on_hover_text(tip).clicked()
                };
                let number = matches!(spec.kind, pn::ParamKind::Float { .. } | pn::ParamKind::Choice(_) | pn::ParamKind::Color);
                if !function && number {
                    if small(ui, Icon::Link, pinned.is_some(), "Read it from a link: the node gets an input for it (the average of the picture)") {
                        pin = Some(spec.id.clone());
                    }
                } else {
                    ui.add_space(22.0);
                }
                let on = self.graph.doc.exposed.iter().any(|e| e.0 == id && e.1 == spec.id);
                let tip = if inside { "Make it a parameter of the node this graph is in" } else { "Show it on the layer and in the saved material" };
                if small(ui, if on { Icon::Eye } else { Icon::EyeOff }, on, tip) {
                    expose = Some(spec.id.clone());
                }
            });
        }
        if let Some(k) = expose {
            self.graph.doc.toggle_exposed(id, &k);
            self.graph.touch();
        }
        if let Some(k) = pin {
            self.graph.doc.toggle_pin(id, &k, pn::base_inputs(&node));
            self.graph.touch();
        }
        if let Some(n) = self.graph.doc.node_mut(id).filter(|_| !set.is_empty()) {
            n.params.extend(set);
            self.graph.touch();
        }
    }

    pub(super) fn preview3d_pane(&mut self, ui: &mut egui::Ui) {
        use crate::renderer::Shape;
        let pv = &mut self.graph.preview;
        pv.seen = true;
        pv.used = true;
        let shapes = [Shape::Sphere, Shape::Plane, Shape::Mesh];
        let at = shapes.iter().position(|s| *s == pv.shape).unwrap_or(0);
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
        let bar = Rect::from_min_size(row.min, vec2(row.width().min(220.0), 24.0));
        if let Some(k) = w::segmented_at(ui, bar, &[("SPHERE", true, ""), ("PLANE", true, ""), ("MESH", true, "")], at) {
            let pv = &mut self.graph.preview;
            pv.shape = shapes[k];
            pv.dirty = true;
        }
        // background, exposure, camera reset
        let pv = &mut self.graph.preview;
        let ev = format!("EV {:+.1}", pv.ev);
        let tools: [(String, f32, &str, bool); 5] = [
            ("BG".into(), 32.0, "Show the environment behind the object", pv.background),
            ("-".into(), 22.0, "Darker (exposure)", false),
            (ev, 58.0, "Exposure: click for 0", false),
            ("+".into(), 22.0, "Brighter (exposure)", false),
            ("RESET".into(), 48.0, "Camera and environment back to the start", false),
        ];
        let mut x = bar.max.x + 8.0;
        for (k, (t, ww, tip, on)) in tools.into_iter().enumerate() {
            let r = Rect::from_min_size(pos2(x, row.min.y + 1.0), vec2(ww, 22.0));
            x += ww + 3.0;
            if r.max.x > row.max.x {
                break;
            }
            let resp = ui.interact(r, ui.id().with(("p3d_tool", k)), Sense::click()).on_hover_text(tip);
            let h = ui.ctx().animate_bool_with_time(resp.id, on || resp.hovered(), theme::anim(0.16));
            let p = ui.painter();
            p.rect_filled(r, theme::radius(), w::mix(theme::WELL, theme::TEXT, h));
            p.rect_stroke(r, theme::radius(), Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, h)), egui::StrokeKind::Inside);
            p.text(r.center(), Align2::CENTER_CENTER, t, FontId::proportional(8.0), w::mix(theme::TEXT_DIM, theme::BG_VIEWPORT, h));
            if resp.clicked() {
                match k {
                    0 => pv.background = !pv.background,
                    1 => pv.ev = (pv.ev - 0.5).max(-6.0),
                    2 => pv.ev = 0.0,
                    3 => pv.ev = (pv.ev + 0.5).min(6.0),
                    _ => {
                        (pv.yaw, pv.pitch, pv.zoom, pv.pan, pv.env_yaw) = (0.6, 0.35, 1.0, egui::Vec2::ZERO, 0.0);
                    }
                }
                pv.dirty = true;
            }
        }
        ui.add_space(4.0);
        let r = ui.available_rect_before_wrap();
        if r.width() < 16.0 || r.height() < 16.0 {
            return;
        }
        let ppp = ui.ctx().pixels_per_point();
        let pv = &mut self.graph.preview;
        let size = ((r.width() * ppp).round() as u32, (r.height() * ppp).round() as u32);
        if size != pv.size {
            pv.size = size;
            pv.dirty = true;
        }
        // left drag orbits, middle drag pans, Shift + right drag turns the environment (the reference's key),
        // Alt + right drag or the wheel zooms
        let resp = ui.interact(r, ui.id().with("preview3d"), Sense::drag());
        let (d, mods) = (resp.drag_delta(), ui.input(|i| i.modifiers));
        if d != egui::Vec2::ZERO {
            if resp.dragged_by(egui::PointerButton::Primary) {
                pv.yaw -= d.x * 0.01;
                pv.pitch = (pv.pitch + d.y * 0.01).clamp(-1.5, 1.5);
            } else if resp.dragged_by(egui::PointerButton::Middle) {
                pv.pan += vec2(-d.x, d.y) / r.height().max(1.0) * 0.8;
            } else if resp.dragged_by(egui::PointerButton::Secondary) && mods.shift {
                pv.env_yaw += d.x * 0.01;
            } else if resp.dragged_by(egui::PointerButton::Secondary) && mods.alt {
                pv.zoom = (pv.zoom * ((d.y - d.x) * 0.005).exp()).clamp(0.05, 5.0);
            }
            pv.dirty = true;
        }
        if resp.hovered() {
            let scroll = ui.ctx().input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 {
                pv.zoom = (pv.zoom * (-scroll * 0.002).exp()).clamp(0.05, 5.0);
                pv.dirty = true;
            }
        }
        match pv.tex {
            Some(id) => {
                ui.painter().image(id, r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
            None => {
                ui.painter().text(r.center(), Align2::CENTER_CENTER, "COMPUTING...", FontId::proportional(9.0), theme::TEXT_DISABLED);
            }
        }
    }

    /// The 3D Preview to draw this frame, if it changed and its window is on screen.
    pub(crate) fn graph_preview_job(&mut self) -> Option<PreviewJob> {
        use crate::renderer::Shape;
        if !self.material || !std::mem::take(&mut self.graph.preview.seen) {
            return None;
        }
        let pv = &mut self.graph.preview;
        if !pv.dirty || pv.size.0 < 8 || pv.size.1 < 8 || (pv.tex.is_none() && pv.maps.is_none()) {
            return None;
        }
        pv.dirty = false;
        let (centre, radius) = match pv.shape {
            Shape::Mesh => {
                let vs = &self.scene.mesh.vertices;
                if pv.bounds.is_none_or(|b| b.0 != vs.len()) {
                    let (mut lo, mut hi) = (glam::Vec3::splat(f32::MAX), glam::Vec3::splat(f32::MIN));
                    for v in vs {
                        lo = lo.min(glam::Vec3::from(v.pos));
                        hi = hi.max(glam::Vec3::from(v.pos));
                    }
                    let c = if vs.is_empty() { glam::Vec3::ZERO } else { (lo + hi) * 0.5 };
                    let rad = if vs.is_empty() { 1.0 } else { ((hi - lo).length() * 0.5).max(1e-3) };
                    pv.bounds = Some((vs.len(), c, rad));
                }
                let b = pv.bounds.unwrap();
                (b.1, b.2)
            }
            _ => (glam::Vec3::ZERO, 1.0),
        };
        let dist = radius * 3.4 * pv.zoom;
        let dir = glam::Vec3::new(pv.pitch.cos() * pv.yaw.sin(), pv.pitch.sin(), pv.pitch.cos() * pv.yaw.cos());
        let right = glam::Vec3::Y.cross(dir).normalize_or_zero();
        let up = dir.cross(right).normalize_or_zero();
        let centre = centre + (right * pv.pan.x + up * pv.pan.y) * dist;
        let eye = centre + dir * dist;
        let aspect = pv.size.0 as f32 / pv.size.1 as f32;
        let proj = glam::Mat4::perspective_rh(35f32.to_radians(), aspect, dist * 0.01, dist * 10.0);
        let view = glam::Mat4::look_at_rh(eye, centre, glam::Vec3::Y);
        let look = crate::renderer::PreviewLook { env_yaw: pv.env_yaw, exposure: pv.ev.exp2(), background: pv.background };
        Some(PreviewJob { shape: pv.shape, size: pv.size, view_proj: proj * view, eye, maps: pv.maps.take(), look })
    }

    /// The renderer drew the 3D Preview into the egui texture `id`.
    pub(crate) fn graph_preview_shown(&mut self, id: egui::TextureId) {
        self.graph.preview.tex = Some(id);
    }

    pub(crate) fn graph_preview_tex(&self) -> Option<egui::TextureId> {
        self.graph.preview.tex
    }

    pub(super) fn graph_params_pane(&mut self, ui: &mut egui::Ui) {
        w::form_row(ui, "Output size", |ui| {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
            let at = self.graph.root_ref().size_log2.clamp(9, 12) as usize - 9;
            if let Some(k) = w::segmented_at(ui, r, &[("512", true, ""), ("1K", true, ""), ("2K", true, ""), ("4K", true, "")], at) {
                self.graph.root_mut().size_log2 = 9 + k as u32;
                self.graph.touch();
            }
        });
        let mut seed = self.graph.root_ref().seed as f32;
        if w::form_slider(ui, "Seed", &mut seed, 0.0..=SEED_MAX as f32, 0) {
            self.graph.root_mut().seed = seed.round().max(0.0) as u32;
            self.graph.touch();
        }
    }

    pub(super) fn outputs_pane(&mut self, ui: &mut egui::Ui) {
        for (i, (_, _, name, _)) in pn::OUTPUTS.iter().enumerate() {
            let node = self.graph.output_node(i);
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
            if resp.clicked() {
                self.leave_inner_graph(0);
                self.graph.view = i;
                if node.is_some() {
                    self.graph.pick(node);
                    self.graph.viewed = None;
                }
            }
            let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), self.graph.view == i, theme::anim(0.16));
            let h = ui.ctx().animate_bool_with_time(resp.id.with("h"), resp.hovered(), theme::anim(0.16));
            let p = ui.painter();
            p.rect_filled(r, 0.0, w::mix(w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, h), theme::SELECTED, on));
            p.rect_filled(Rect::from_min_size(r.min, vec2(2.0, r.height() * on)), 0.0, theme::accent());
            let tr = Rect::from_center_size(pos2(r.min.x + 24.0, r.center().y), vec2(30.0, 30.0));
            match node.filter(|_| self.graph.levels.is_empty()).and_then(|id| self.graph.thumbs.get(&id)) {
                Some(t) => {
                    p.image(t.id(), tr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    p.rect_filled(tr, 0.0, theme::WELL);
                }
            }
            let text = if node.is_some() { name.to_uppercase() } else { format!("{} · NOT IN THE GRAPH", name.to_uppercase()) };
            p.text(pos2(r.min.x + 50.0, r.center().y), Align2::LEFT_CENTER, text, FontId::proportional(10.0), w::mix(theme::TEXT_DIM, theme::TEXT, on));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels_out_high(g: &MaterialGraph) -> Vec<f32> {
        let n = g.nodes.iter().find(|n| n.kind == "levels").unwrap();
        let spec = pn::kind("levels").unwrap().params.iter().find(|p| p.id == "out_high").unwrap();
        pn::value(n, spec)
    }

    #[test]
    fn linked_graph_edits_reach_the_layer_and_undo_with_it() {
        let mut st = AppState::new();
        st.sync_stacks();
        let a = st.active();
        st.add_procedural_layer();
        st.record_layer_change(a);
        let uid = st.stacks[a].layers[0].uid;
        assert!(has_editor(&st.stacks[a].layers[0]));
        let loose = st.graph.doc.clone();
        st.open_layer_graph(a, uid);
        assert_eq!(st.graph.link, Some((a, uid)));
        assert!(st.material);
        assert_eq!(st.graph.docs(), vec![loose.clone()], "the project's own graph is kept while a layer's is open");

        // an edit in the graph goes into the layer, as one recorded change
        let lv = st.graph.doc.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
        st.graph.doc.node_mut(lv).unwrap().params.insert("out_high".into(), shard_model::Tweak::Float(0.9));
        st.graph.touch();
        st.recompose = false;
        st.graph_after_frame();
        assert!(st.recompose);
        assert_eq!(levels_out_high(&st.layer_graph(a, uid).unwrap()), vec![0.9]);
        let before = st.undo_stack.len();
        st.last_layer_undo = None;
        st.record_layer_change(a);
        assert_eq!(st.undo_stack.len(), before + 1);

        // undo puts the layer back and the open graph follows it
        st.undo();
        assert_eq!(levels_out_high(&st.layer_graph(a, uid).unwrap()), vec![0.75]);
        st.graph_sync_link();
        assert_eq!(levels_out_high(&st.graph.doc), vec![0.75]);
        st.redo();
        st.graph_sync_link();
        assert_eq!(levels_out_high(&st.graph.doc), vec![0.9]);

        // an exposed parameter changed on the layer (its properties) shows in the graph
        st.graph.doc.toggle_exposed(lv, "out_low");
        st.graph.touch();
        st.graph_after_frame();
        let mut g = st.layer_graph(a, uid).unwrap();
        assert_eq!(g.exposed, vec![(lv, "out_low".to_string())]);
        g.node_mut(lv).unwrap().params.insert("out_low".into(), shard_model::Tweak::Float(0.1));
        st.set_layer_graph(a, uid, g);
        st.graph_sync_link();
        assert_eq!(st.graph.doc.node(lv).unwrap().params.get("out_low"), Some(&shard_model::Tweak::Float(0.1)));

        // the layer goes away: back to the project's own graph
        st.stacks[a].layers.remove(0);
        st.graph_sync_link();
        assert_eq!(st.graph.link, None);
        assert_eq!(st.graph.doc, loose);
    }

    fn layer_gamma(st: &AppState, set: usize, uid: u64) -> Vec<f32> {
        let g = st.layer_graph(set, uid).unwrap();
        let n = g.nodes.iter().find(|n| n.kind == "levels").unwrap();
        let spec = pn::kind("levels").unwrap().params.iter().find(|p| p.id == "gamma").unwrap();
        pn::value(n, spec)
    }

    #[test]
    fn duplicates_follow_their_original() {
        let mut st = AppState::new();
        st.sync_stacks();
        let a = st.active();
        st.add_procedural_layer();
        let orig = st.stacks[a].layers[0].uid;
        let orig_gid = st.layer_graph(a, orig).unwrap().id;
        st.layer_action(LayerAction::Duplicate);
        let copy = st.stacks[a].layers[0].uid;
        assert_ne!(copy, orig);
        let cg = st.layer_graph(a, copy).unwrap();
        assert_ne!(cg.id, orig_gid);
        assert_eq!(cg.inherits, Some(orig_gid));

        // the original changes: the copy follows, except what it set itself
        let mut og = st.layer_graph(a, orig).unwrap();
        let lv = og.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
        og.node_mut(lv).unwrap().params.insert("gamma".into(), shard_model::Tweak::Float(2.0));
        og.node_mut(lv).unwrap().params.insert("out_low".into(), shard_model::Tweak::Float(0.2));
        st.set_layer_graph(a, orig, og);
        let mut cg = st.layer_graph(a, copy).unwrap();
        cg.set_override(lv, "out_low", shard_model::Tweak::Float(0.5));
        st.set_layer_graph(a, copy, cg);
        assert_eq!(st.propagate_inheritance(), vec![a]);
        assert_eq!(layer_gamma(&st, a, copy), vec![2.0]);
        let cg = st.layer_graph(a, copy).unwrap();
        assert_eq!(cg.node(lv).unwrap().params.get("out_low"), Some(&shard_model::Tweak::Float(0.5)));
        assert!(st.propagate_inheritance().is_empty(), "up to date: nothing to recompose");

        // EDIT on the copy opens the original
        st.open_layer_graph(a, copy);
        assert_eq!(st.graph.link, Some((a, orig)));
        st.unlink_graph();

        // a pasted layer is a plain copy with its own graph id
        st.stacks[a].selected = Some(vec![1]);
        st.layer_action(LayerAction::Copy);
        st.layer_action(LayerAction::Paste);
        let pasted = shard_model::edit::layer_at(&st.stacks[a].layers, st.stacks[a].selected.as_ref().unwrap()).unwrap().uid;
        let pg = st.layer_graph(a, pasted).unwrap();
        assert!(pg.id != orig_gid && pg.inherits.is_none());

        // the original goes away: its copies become independent
        let path = shard_model::edit::path_of_uid(&st.stacks[a].layers, orig).unwrap();
        shard_model::edit::remove(&mut st.stacks[a].layers, &path);
        st.propagate_inheritance();
        assert_eq!(st.layer_graph(a, copy).unwrap().inherits, None);
        assert_eq!(layer_gamma(&st, a, copy), vec![2.0], "the copy keeps the graph it had");
    }

    #[test]
    fn save_as_material_turns_the_layer_into_the_shelf_material() {
        let dir = std::env::temp_dir().join(format!("shard_shelf_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut st = AppState::new();
        st.config.libraries = vec![crate::config::Library { name: "test".into(), path: dir.clone(), default: true }];
        st.sync_stacks();
        let a = st.active();
        st.add_procedural_layer();
        let uid = st.stacks[a].layers[0].uid;
        st.stacks[a].layers[0].name = "Rusty steel".into();
        st.open_layer_graph(a, uid);
        st.save_shown_as_material();
        let file = dir.join("materials").join("Rusty steel.shardmat");
        assert!(file.exists(), "{}", st.status);
        let g = st.layer_graph(a, uid).unwrap();
        assert_eq!(g.source.as_deref(), Some(file.to_string_lossy().as_ref()));
        assert!(!has_editor(&st.stacks[a].layers[0]));
        assert_eq!(st.graph.link, None, "MATERIAL leaves the layer's graph");
        assert!(st.assets.iter().any(|x| x.path == file && x.kind == crate::library::AssetKind::Material));

        // the shelf material as a new layer
        st.insert_shelf_material(&file, None);
        let placed = shard_model::edit::layer_at(&st.stacks[a].layers, st.stacks[a].selected.as_ref().unwrap()).unwrap();
        assert_eq!(placed.name, "Rusty steel");
        let pg = st.layer_graph(a, placed.uid).unwrap();
        assert_eq!(pg.source.as_deref(), Some(file.to_string_lossy().as_ref()));
        assert_eq!(pg.nodes, g.nodes);
        // a second save does not overwrite the first
        st.save_graph_material(&g.clone());
        assert!(dir.join("materials").join("Rusty steel 2.shardmat").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn procedural_layer_is_composed_across_the_surface() {
        let mut st = AppState::new();
        st.sync_stacks();
        let a = st.active();
        assert!(!crate::ui::has_procedural_source(&st.stacks[a].layers));
        st.add_procedural_layer();
        assert!(crate::ui::has_procedural_source(&st.stacks[a].layers));
        st.job_queue.clear();
        st.do_recompose(Some(a));
        assert!(st.job_queue.iter().any(|j| j.0 == a), "a material graph varies across the surface: composed, not one colour");
    }

    #[test]
    fn loose_graphs_are_kept_with_the_project() {
        let mut st = AppState::new();
        st.sync_stacks();
        let first = st.graph.doc.id;
        st.new_loose_graph(None);
        let second = st.graph.doc.id;
        assert_ne!(first, second);
        let lv = st.graph.doc.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
        st.graph.doc.node_mut(lv).unwrap().params.insert("gamma".into(), shard_model::Tweak::Float(3.0));
        st.graph.touch();
        st.graph_after_frame();
        st.show_loose_graph(0);
        assert_eq!(st.graph.doc.id, first);
        let docs = st.graph.docs();
        assert_eq!(docs.iter().map(|g| g.id).collect::<Vec<_>>(), vec![first, second]);
        assert_eq!(levels_out_high(&docs[1]), levels_out_high(&docs[0]));
        let n = docs[1].nodes.iter().find(|n| n.kind == "levels").unwrap();
        assert_eq!(n.params.get("gamma"), Some(&shard_model::Tweak::Float(3.0)));
        let mut back = Graph::default();
        back.restore(docs.clone());
        assert_eq!(back.docs(), docs);
    }

    /// `cargo test --release -p shard-app preview_maps_edit -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn preview_maps_edit() {
        let mut g = starter();
        let mut ev = pn::Evaluator::new(1 << 30);
        for side in [512, 1024] {
            let t = std::time::Instant::now();
            material_maps(&g, &mut ev, side);
            let cold = t.elapsed();
            let lv = g.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
            g.node_mut(lv).unwrap().params.insert("gamma".into(), shard_model::Tweak::Float(side as f32 * 1e-3 + 1.2));
            let t = std::time::Instant::now();
            material_maps(&g, &mut ev, side);
            eprintln!("3D preview maps {side}²: cold {cold:?}, levels edit {:?}", t.elapsed());
        }
    }
}
