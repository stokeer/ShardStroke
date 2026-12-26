//! Application UI (egui). Layout and widgets follow docs/UI_SPEC.md (Painter structure, dark theme).

use std::collections::HashSet;
use std::path::PathBuf;

use egui::{pos2, vec2, Align, Align2, Color32, FontId, Layout, Rect, RichText, Sense, Stroke, UiBuilder};
use shard_model::{
    BlendMode, ChannelBlend, ChannelSet, DocKind, Document, Effect, EffectKind, Fill, Layer, LayerKind,
    Projection, Projector, Source, UvTransform,
};

use crate::dock::{self, Pane};
use crate::icons::Icon;
use crate::paint::Tool;
use crate::scene::Scene;
use crate::theme;
use crate::widgets as w;

mod colour;
mod quick;
mod graph;
mod start;
pub mod bake;
mod new_project;
mod setup;
pub mod uv;
mod smart;
mod tools;

/// The camera a stroke is painted through: eye, target and field of view (degrees).
type Eye = (glam::Vec3, glam::Vec3, f32);

/// A stroke being painted on a paint layer: recorded like a mask stroke and stored in the layer at mouse up.
struct LayerStroke {
    set: usize,
    path: Vec<usize>,
    keys: Vec<(f32, f32, f32, f32, f32)>,
    started: std::time::Instant,
    diameter: f32,
    camera: Eye,
}

/// Does the layer hold painted content (its content ends with a paint or eraser action)?
fn is_paint_layer(l: &Layer) -> bool {
    l.kind == LayerKind::Layer && matches!(l.content.last().map(|e| &e.kind), Some(EffectKind::Paint(_) | EffectKind::Eraser(_) | EffectKind::Smudge(_)))
}

/// The recorded keys of a stroke as stored in the document: view positions (0..1) and the camera.
fn recorded_stroke(keys: &[(f32, f32, f32, f32, f32)], camera: Eye, aspect_est: f32, symmetry: bool) -> shard_model::Stroke {
    let (eye, target, fov) = camera;
    let v = glam::Mat4::look_at_rh(eye, target, glam::Vec3::Y);
    let p = glam::Mat4::perspective_rh(fov.to_radians(), 1.0, 0.05, 100.0);
    shard_model::Stroke {
        keys: keys
            .iter()
            .map(|(x, y, asp, t, _)| shard_model::StrokeKey { pos: [(x * asp + aspect_est) * 0.5, (y + 1.0) * 0.5], time: *t, kind: 0 })
            .collect(),
        view: v.to_cols_array(),
        projection: p.to_cols_array(),
        seed: 1,
        view_type: 1,
        lazy_distance: 0.0,
        pressure: if keys.iter().all(|k| k.4 >= 1.0) { Vec::new() } else { keys.iter().map(|k| k.4).collect() },
        duplicate_count: symmetry as u32,
        duplicate_matrix: symmetry.then(|| glam::Mat4::from_scale(glam::Vec3::new(-1.0, 1.0, 1.0)).to_cols_array()),
    }
}

/// A stroke painted in the 2D view: its keys are texture positions (v up) and there is no camera.
fn flat_stroke(keys: &[(f32, f32, f32, f32, f32)]) -> shard_model::Stroke {
    let mut s = recorded_stroke(keys, (glam::Vec3::Z, glam::Vec3::ZERO, 45.0), 0.0, false);
    s.keys = keys.iter().map(|(u, v, _, t, _)| shard_model::StrokeKey { pos: [*u, 1.0 - v], time: *t, kind: 0 }).collect();
    (s.view, s.projection, s.view_type) = ([0.0; 16], [0.0; 16], 0);
    s
}

/// The stamp settings of a recorded stroke.
fn recorded_brush(diameter: f32, brush: &crate::paint::Brush) -> shard_model::Brush {
    let shape = brush.alpha_procedural().unwrap_or_else(|| {
        let mut shape = shard_model::Procedural::default();
        shape.resource = Some("/shape_v2/shape_v2".to_string());
        shape.tweaks.insert("hardness".into(), shard_model::Tweak::Float(brush.hardness));
        shape
    });
    shard_model::Brush {
        class: "DataBrushStamp".into(),
        size: diameter,
        size_space: 1,
        flow: brush.flow,
        spacing: (brush.spacing / 100.0).max(0.02),
        // backface culling at 90 degrees (the brush default; a fraction of 180): 0 would keep only surfaces facing
        // the camera exactly, and the replay painted nothing
        culling_enabled: true,
        culling_angle: 0.5,
        rotation: brush.angle.to_radians(),
        rotation_jitter: brush.angle_jitter.to_radians(),
        follow_path: brush.follow_path,
        size_jitter: brush.size_jitter,
        flow_jitter: brush.flow_jitter,
        position_jitter: brush.position_jitter,
        pressure_size: brush.pressure_size,
        pressure_size_min: brush.size_min,
        pressure_flow: brush.pressure_flow,
        pressure_flow_min: brush.flow_min,
        shape: Some(shape),
        ..Default::default()
    }
}

/// What the brush material writes on a paint layer, one uniform value per channel.
fn brush_values(brush: &crate::paint::Brush, m: &shard_color::Manager) -> Vec<Source> {
    let one = |bit: u32, c: [f32; 3]| Source::Uniform { channels: ChannelSet(1u128 << bit), color: Some(c), opacity: 1.0 };
    let mut out = Vec::new();
    if brush.color_on {
        out.push(one(0, m.enter(brush.color.map(shard_compose::srgb_to_linear))));
    }
    for (bit, v) in [(1, brush.height), (7, brush.roughness), (13, brush.metallic)] {
        if let Some(v) = v {
            out.push(one(bit, [v; 3]));
        }
    }
    out
}

/// Segments of the 0.5 contour of a square alpha (`side` x `side`, row 0 on top) traced on a `grid` x `grid`
/// lattice (marching squares), in the unit stamp: -1..1, y up.
fn alpha_outline(img: &[f32], side: u32, grid: usize) -> Vec<[(f32, f32); 2]> {
    let at = |gx: usize, gy: usize| {
        let x = ((gx as f32 / grid as f32) * side as f32).min(side as f32 - 1.0) as usize;
        let y = ((gy as f32 / grid as f32) * side as f32).min(side as f32 - 1.0) as usize;
        img[y * side as usize + x] - 0.5
    };
    let unit = |gx: f32, gy: f32| (gx / grid as f32 * 2.0 - 1.0, 1.0 - gy / grid as f32 * 2.0);
    let mut out = Vec::new();
    for gy in 0..grid {
        for gx in 0..grid {
            let c = [(gx, gy), (gx + 1, gy), (gx + 1, gy + 1), (gx, gy + 1)];
            let v = c.map(|(x, y)| at(x, y));
            let mut pts = Vec::with_capacity(4);
            for e in 0..4 {
                let (a, b) = (e, (e + 1) % 4);
                if (v[a] < 0.0) != (v[b] < 0.0) {
                    let t = v[a] / (v[a] - v[b]);
                    let (x, y) = (c[a].0 as f32 + (c[b].0 as f32 - c[a].0 as f32) * t, c[a].1 as f32 + (c[b].1 as f32 - c[a].1 as f32) * t);
                    pts.push(unit(x, y));
                }
            }
            for pair in pts.chunks_exact(2) {
                out.push([pair[0], pair[1]]);
            }
        }
    }
    out
}

fn pen_toggle(ui: &mut egui::Ui, label: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(label);
        if ui.add_sized([ui.available_width(), 20.0], egui::Button::new(if *on { "On" } else { "Off" }).selected(*on)).clicked() {
            *on = !*on;
        }
    });
}

fn new_paint_layer(name: &str) -> Layer {
    let all = ChannelSet(u128::MAX);
    Layer {
        uid: shard_model::next_uid(),
        kind: LayerKind::Layer,
        name: name.to_string(),
        visible: true,
        blend: vec![],
        content: vec![Effect {
            uid: shard_model::next_uid(),
            visible: true,
            channels: all,
            label: None,
            blend: vec![],
            kind: EffectKind::Paint(shard_model::PaintAction { opacity: 1.0, ..Default::default() }),
        }],
        mask: None,
        children: vec![],
        excluded_parts: Vec::new(),
    }
}

struct MaskEdit {
    set: usize,
    path: Vec<usize>,
    res: u32,
    /// Mask image (base) plus the strokes painted now (overlay), in texture space.
    tex: crate::paint::PaintTexture,
    /// Keys of the stroke in progress: `(ndc x, ndc y, viewport aspect, seconds)`.
    keys: Vec<(f32, f32, f32, f32, f32)>,
    started: std::time::Instant,
    /// World-space diameter of the brush for the stroke in progress.
    diameter: f32,
    camera: Eye,
    last_upload: std::time::Instant,
    dirty: bool,
}

/// Finished thumbnails of one texture set (see `AppState::pump_thumbs`).
struct ThumbResult {
    sig: (usize, u64, u32, bool),
    items: Vec<shard_engine::compose::LayerThumb>,
}

/// Finished background composition of one texture set.
pub struct JobResult {
    set: usize,
    gen: u64,
    res: u32,
    channels: Vec<(u32, shard_compose::Image)>,
    /// Mask preview jobs: layer name and why the mask is not exact.
    info: Option<(String, Vec<String>, bool)>,
    /// Evaluated masks of the set (quantised, at most 512 wide) for the mask cache.
    masks: Vec<(Vec<usize>, u32, Vec<u8>)>,
    /// Every requested channel as 8 bit for the channel views: `(bit, width, height, components, bytes)`.
    views: Vec<(u32, u32, u32, u8, Vec<u8>)>,
    /// Constructs left out or approximated by this composition.
    inexact: usize,
}

/// Painter's own picture of a texture set, read from the project's texture cache (what Painter composed when the
/// file was saved). Shown until the set's stack is edited; our composition takes over from the first edit.
pub struct CacheLoad {
    set: usize,
    /// `refine_gen` of the set when the load started: a load for a stack edited meanwhile is dropped.
    gen: u64,
    res: u32,
    /// sRGB 8-bit RGB, `res` x `res`.
    base: Option<Vec<u8>>,
    rough: Option<shard_compose::Image>,
    metal: Option<shard_compose::Image>,
    /// The viewport normal (bake + the cached Normal channel + the cached Height), RGBA8.
    normal: Option<Vec<u8>>,
    /// Emissive colour, sRGB 8-bit RGB, `emissive_res` square (absent when the set has no emission).
    emissive: Option<(u32, Vec<u8>)>,
}

/// Read the cached channels of every listed set `(set, sceneMaterialUID, name, resolution, gen)` and send them one
/// set at a time (worker thread: decoding a 4K channel takes ~0.2 s).
fn load_painter_cache(
    path: PathBuf,
    mesh: std::sync::Arc<crate::mesh::Mesh>,
    urls: Vec<String>,
    sets: Vec<(usize, u64, String, u32, u64)>,
    tx: std::sync::mpsc::Sender<CacheLoad>,
) {
    crate::lower_thread_priority();
    let Ok(mut c) = shard_formats::Container::open(&path) else { return };
    let bitmaps = crate::bitmaps::ProjectBitmaps::open(&path, 2048);
    for (set, uid, name, size, gen) in sets {
        let t0 = std::time::Instant::now();
        if c.texture_cache_channels(uid).is_empty() {
            if std::env::var_os("SHARD_TRACE").is_some() {
                eprintln!("[painter cache] set {set} '{name}': nothing cached for uid {uid}");
            }
            continue;
        }
        let res = view_res(size);
        let cov = crate::export::coverage(&mesh, set, res, res);
        let iters = (res / 128).clamp(4, 16);
        // one component (or three) of a cached channel at `res`, island borders padded outwards
        let mut field = |ch: u32, k: usize| -> Option<shard_compose::Image> {
            let img = c.texture_cache(uid, ch)?;
            let side = res.min(img.width);
            let mut data = img.to_f32_over(k, side, &shard_compose::default_value(ch));
            if side == res {
                crate::export::dilate_f32(&mut data, k, &cov, res, res, iters);
            }
            Some(shard_compose::Image { w: side, h: side, n: k, data })
        };
        // the cache holds colours in the working space, sRGB-encoded: to sRGB like the export
        let colours = bitmaps.as_ref().map_or_else(shard_color::Manager::legacy, |b| b.colour());
        let base = field(0, 3).map(|mut b| {
            if let Some(m) = colours.from_working() {
                for v in b.data.iter_mut() {
                    *v = shard_compose::srgb_to_linear(v.clamp(0.0, 1.0));
                }
                shard_compose::convert_colour(&mut b, m);
                for v in b.data.iter_mut() {
                    *v = shard_compose::linear_to_srgb(v.clamp(0.0, 1.0));
                }
            }
            b.data.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect::<Vec<u8>>()
        });
        let base_res = base.as_ref().map(|b| ((b.len() / 3) as f32).sqrt() as u32).unwrap_or(res);
        // emission (same encoding as the base colour); an all-black map is not sent
        let emissive = field(4, 3).and_then(|mut e| {
            if e.data.iter().all(|v| *v <= 0.0) {
                return None;
            }
            if let Some(m) = colours.from_working() {
                for v in e.data.iter_mut() {
                    *v = shard_compose::srgb_to_linear(v.clamp(0.0, 1.0));
                }
                shard_compose::convert_colour(&mut e, m);
                for v in e.data.iter_mut() {
                    *v = shard_compose::linear_to_srgb(v.clamp(0.0, 1.0));
                }
            }
            Some((e.w, e.data.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect::<Vec<u8>>()))
        });
        let rough = field(7, 1);
        let metal = field(13, 1);
        let height = field(1, 1);
        // the Normal channel is stored encoded (0..1) with its coverage: an unwritten texel is flat
        let stack_normal = c.texture_cache(uid, 22).map(|img| {
            let side = res.min(img.width);
            let raw = img.to_f32(4, side);
            let data: Vec<f32> = raw
                .chunks_exact(4)
                .flat_map(|p| {
                    let a = p[3].clamp(0.0, 1.0);
                    [0.5 + (p[0] - 0.5) * a, 0.5 + (p[1] - 0.5) * a, 1.0 + (p[2] - 1.0) * a]
                })
                .collect();
            shard_compose::Image { w: side, h: side, n: 3, data }
        });
        let normal = shard_engine::compose::assemble_job_normal(bitmaps.as_ref(), &urls, &name, res, height.as_ref(), stack_normal.as_ref(), Some((&mesh, set)))
            .map(|mut n| {
                let inner = crate::export::erode(&cov, res, res);
                crate::export::dilate_f32(&mut n.data, n.n, &inner, res, res, iters);
                let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                n.data.chunks_exact(n.n).flat_map(|p| [q(p[0]), q(p[1.min(n.n - 1)]), q(p[2.min(n.n - 1)]), 255]).collect::<Vec<u8>>()
            });
        // diagnostic: SHARD_CACHE_NORMAL_DIR=<plugin extraction> shows Painter's final normal
        // (final/<set>/NormalMixed.png, OpenGL: green flipped to the DirectX convention of the bakes) instead of
        // the assembled one
        let painter = std::env::var_os("SHARD_CACHE_NORMAL_DIR")
            .and_then(|d| shard_engine::oracle::read_png(&PathBuf::from(d).join("final").join(&name).join("NormalMixed.png")).ok())
            .filter(|img| img.n == 3);
        let normal = match painter {
            Some(img) => {
                eprintln!("[painter cache] set {set}: normal from SHARD_CACHE_NORMAL_DIR ({}x{})", img.w, img.h);
                let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                // bilinear to the view size
                let at = |x: f32, y: f32, c: usize| {
                    let (fx, fy) = ((x - 0.5).max(0.0), (y - 0.5).max(0.0));
                    let (x0, y0) = ((fx as u32).min(img.w - 1), (fy as u32).min(img.h - 1));
                    let (x1, y1) = ((x0 + 1).min(img.w - 1), (y0 + 1).min(img.h - 1));
                    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
                    let p = |x: u32, y: u32| img.data[((y * img.w + x) * 3) as usize + c];
                    (p(x0, y0) * (1.0 - tx) + p(x1, y0) * tx) * (1.0 - ty) + (p(x0, y1) * (1.0 - tx) + p(x1, y1) * tx) * ty
                };
                let (sx, sy) = (img.w as f32 / res as f32, img.h as f32 / res as f32);
                let mut out = Vec::with_capacity((res * res * 4) as usize);
                for y in 0..res {
                    for x in 0..res {
                        let (u, v) = ((x as f32 + 0.5) * sx, (y as f32 + 0.5) * sy);
                        out.extend_from_slice(&[q(at(u, v, 0)), q(1.0 - at(u, v, 1)), q(at(u, v, 2)), 255]);
                    }
                }
                Some(out)
            }
            None => normal,
        };
        if std::env::var_os("SHARD_TRACE").is_some() {
            eprintln!("[painter cache] set {set} '{name}' {res}x{res}: {:.2}s", t0.elapsed().as_secs_f32());
        }
        if tx.send(CacheLoad { set, gen, res: base_res, base, rough, metal, normal, emissive }).is_err() {
            return;
        }
        crate::wake();
    }
}

/// A channel image as the 8 bit data a channel view shows (colour channels sRGB-encoded here): 3 or 1 components.
fn quantise_view(img: &shard_compose::Image, srgb: bool) -> (u32, u32, u8, Vec<u8>) {
    use rayon::prelude::*;
    let comps = if img.n >= 3 { 3usize } else { 1 };
    let mut out = vec![0u8; (img.w as usize) * (img.h as usize) * comps];
    let q = |v: f32| ((if srgb { shard_compose::linear_to_srgb(v) } else { v.clamp(0.0, 1.0) }) * 255.0 + 0.5) as u8;
    out.par_chunks_mut(comps * 4096).enumerate().for_each(|(ci, chunk)| {
        for (k, px) in chunk.chunks_exact_mut(comps).enumerate() {
            let i = (ci * 4096 + k) * img.n;
            for (c, o) in px.iter_mut().enumerate() {
                *o = q(img.data[i + c]);
            }
        }
    });
    (img.w, img.h, comps as u8, out)
}

/// One undoable change; applying an entry returns the entry that reverts it.
pub enum UndoEntry {
    Paint { set: usize, tiles: Vec<crate::paint::TileSnap> },
    /// A map of `set` painted in BAKE mode.
    BakePaint { kind: bake::BakePaint, set: usize, tiles: Vec<crate::paint::TileSnap> },
    /// Layer stack of `set` as it was before the change named `label`.
    Layers { set: usize, layers: Vec<Layer>, session: usize, label: String },
}

impl UndoEntry {
    fn bytes(&self) -> usize {
        match self {
            UndoEntry::Paint { tiles, .. } | UndoEntry::BakePaint { tiles, .. } => tiles.iter().map(|t| t.data.len()).sum(),
            // strokes and polygon-fill hits are shared with the live stack: only the nodes are new
            UndoEntry::Layers { layers, .. } => shard_model::edit::count_layers(layers) * 2048,
        }
    }

    /// Name of the edit this entry undoes (shown in the status bar and the history).
    pub fn label(&self) -> &str {
        match self {
            UndoEntry::Paint { .. } => "Paint stroke",
            UndoEntry::BakePaint { kind: bake::BakePaint::Skew, .. } => "Skew correction",
            UndoEntry::BakePaint { kind: bake::BakePaint::Cage, .. } => "Cage amount",
            UndoEntry::Layers { label, .. } => label,
        }
    }
}

/// Layer stack of one texture set (material). Each set has its own stack, like in Painter.
pub struct SetStack {
    pub name: String,
    pub layers: Vec<Layer>,
    /// Layer state last stored in the undo history (to detect and record changes).
    committed: Vec<Layer>,
    committed_session: usize,
    /// Number of layers added in this session at the top of `layers`.
    pub session_layers: usize,
    /// Every picked layer when there are several (`selected` is one of them); stale without it.
    pub picked: Vec<u64>,
    pub selected: Option<Vec<usize>>,
    pub collapsed: HashSet<Vec<usize>>,
    /// Layers whose effects are listed under them (closed by default).
    pub content_open: HashSet<Vec<usize>>,
}

impl SetStack {
    fn new(name: &str, layers: Vec<Layer>) -> Self {
        Self {
            name: name.to_string(),
            committed: layers.clone(),
            committed_session: 0,
            layers,
            session_layers: 0,
            picked: Vec::new(),
            selected: None,
            collapsed: HashSet::new(),
            content_open: HashSet::new(),
        }
    }
}

/// Resolution at which a texture set of `size` is composed for the viewport: its own, up to
/// `SHARD_VIEW_MAX_RES` (default 4096; the viewport used to stop at 1024 and looked soft on 2048 sets).
fn view_res(size: u32) -> u32 {
    let cap = std::env::var("SHARD_VIEW_MAX_RES").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(4096);
    size.clamp(64, cap.max(1024))
}

pub struct AppState {
    /// Diagnostic `SHARD_REOPEN="seconds;path"` (see `draw`) and the clock it counts from.
    reopen_spec: Option<String>,
    reopen_clock: std::time::Instant,
    /// File > Open found an autosave newer than the project: `(project, autosave)` waiting for the answer, asked
    /// in a window of the program (a native modal box froze it, and could hide behind it).
    recovery: Option<(PathBuf, PathBuf)>,
    pub scene: Scene,
    /// One stack per texture set (same order as `scene.texs`).
    pub stacks: Vec<SetStack>,
    pub doc_name: String,
    pub active_channel: u32,
    pub status: String,
    /// Free area the windows leave open over the viewport, in egui points (valid after `draw`): the scene
    /// is centred in it and the brush works in it.
    pub central: Rect,
    /// Where the strokes are painted from (physical pixels): mouse and pen alike. The brush cursor is drawn there, not
    /// at egui's pointer, which a pen's touch events and drags leave behind.
    pub pointer_px: Option<egui::Pos2>,
    /// Post-processing (tone mapping + exposure) of the shaded viewport.
    pub post: crate::renderer::PostFx,
    /// Viewport statistics (frame times, FPS, GPU time, CPU / GPU usage).
    pub stats: crate::stats::Stats,
    /// Session log (seconds since start, message) and the last status logged.
    log: Vec<(f32, String)>,
    log_last: String,
    started: std::time::Instant,
    /// Viewport render mode: path traced (true) or real-time.
    pub path_trace: bool,
    /// The GPU can path trace; samples of the path-traced picture shown.
    pub path_trace_supported: bool,
    pub path_trace_samples: Option<u32>,
    /// Samples of the neural denoiser's picture on screen.
    pub path_trace_ai: Option<u32>,
    /// Post effects the project turns on that the viewport does not render yet (bloom, glare...).
    pub post_unrendered: Vec<&'static str>,
    /// `ao_intensity` and `emissive_intensity` of the project's shader (read at open).
    pub ao_intensity: f32,
    pub emissive_intensity: f32,
    /// Texture sets whose emissive map was sent to the viewport (a stack that stops writing it sends black).
    emissive_sent: HashSet<usize>,
    /// Environment rotation around the vertical axis, radians (the project's, then Shift + right drag or the
    /// viewport shading menu).
    pub env_yaw: f32,
    /// Exposure of the shaded view in stops (0 = as the project shows it).
    pub exposure_ev: f32,
    /// Draw the environment image behind the mesh.
    pub show_background: bool,
    /// Sample counts the GPU offers for the viewport's antialiasing (filled when the renderer starts).
    pub msaa_supported: Vec<u32>,
    /// The viewport shading popover (next to the render-mode spheres) is open.
    shading_open: bool,
    /// The environment picker (opened from the HDRI banner of that popover) is open; the banner's rect.
    hdri_picker_open: bool,
    hdri_banner_rect: Rect,
    /// Search text of the environment picker; focus it on the next frame.
    hdri_query: String,
    hdri_picker_focus: bool,
    /// Width of the viewport display pill in the last frame (to place it beside the toolbar when there is room).
    display_pill_w: f32,
    /// Set when the mesh changed; the renderer re-uploads vertex/index buffers.
    pub mesh_dirty: bool,
    /// Image-based lighting environment (the project's HDRI when available).
    pub env: crate::env::Environment,
    /// Set when `env` changed; the renderer re-uploads it.
    pub env_dirty: bool,
    /// Path of the open `.spp` (background refinement re-opens it on its own thread).
    project_path: Option<std::path::PathBuf>,
    /// The `.shard` file of this session (Ctrl+S writes here).
    pub shard_path: Option<std::path::PathBuf>,
    /// Layer copied with Ctrl+C / Ctrl+X.
    layer_clipboard: Vec<Layer>,
    /// Layer being renamed in the panel: (path, text).
    renaming: Option<(Vec<usize>, String)>,
    /// Window aspect ratio of the painting session (see `strokes::estimate_aspect`).
    pub stroke_aspect: f32,
    refine_tx: std::sync::mpsc::Sender<JobResult>,
    refine_rx: std::sync::mpsc::Receiver<JobResult>,
    /// Pictures of the layers panel: the content / mask of each layer of a set on the shown channel,
    /// keyed `(set, layer uid, is_mask)`.
    thumb_tex: std::collections::HashMap<(usize, u64, bool), egui::TextureHandle>,
    thumb_tx: std::sync::mpsc::Sender<ThumbResult>,
    thumb_rx: std::sync::mpsc::Receiver<ThumbResult>,
    thumb_busy: bool,
    /// What `thumb_tex` was last made from: `(set, edit generation, channel, exact)`.
    thumb_done: Option<(usize, u64, u32, bool)>,
    /// The layers panel was drawn this recently: pictures are only worth computing while it is on screen.
    thumbs_wanted: std::time::Instant,
    /// Pending background compositions `(set, resolution, channel bits)`; one runs at a time.
    job_queue: std::collections::VecDeque<(usize, u32, Vec<u32>, Option<Vec<usize>>)>,
    /// Layer whose mask is shown in the viewport (Alt+click on its thumbnail): (set, path).
    mask_preview: Option<(usize, Vec<usize>)>,
    /// Layer whose mask content list is expanded in the layers panel.
    mask_open_ui: Option<Vec<usize>>,
    /// Stroke in progress on a paint layer.
    layer_stroke: Option<LayerStroke>,
    /// Lazy mouse: where the brush is (NDC) while the pointer runs ahead of it.
    lazy_pos: Option<glam::Vec2>,
    /// Surface point where the last stroke ended: Shift + click draws a straight line from it.
    last_stroke_end: Option<glam::Vec3>,
    /// Sets whose live stroke preview waits for the composition that includes the stroke: `refine_gen` at commit.
    overlay_clear: std::collections::HashMap<usize, u64>,
    /// Masks evaluated by the last background composition of a set: `(set, layer path) -> (res, values)`.
    mask_cache: std::collections::HashMap<(usize, Vec<usize>), (u32, Vec<u8>)>,
    /// Interactive mask editing (Painter: the mask is a channel you can paint in).
    mask_edit: Option<MaskEdit>,
    /// Generation counter per set: results of outdated jobs are dropped.
    refine_gen: Vec<u64>,
    refine_pending: usize,
    /// Resolution of the colour job running on the worker (0 when idle): the layers' pictures wait only for
    /// the passes up to 1024, not for the long full-resolution ones.
    running_res: u32,
    /// Sets with a base composition running (at most one job per set; `SHARD_JOBS` jobs at a time).
    running_sets: Vec<usize>,
    mesh_extent: Option<(usize, glam::Vec3, f32)>,
    pub uv: uv::UvView,
    pub tools: tools::ToolState,
    parts: ((usize, usize), std::sync::Arc<Vec<String>>),
    /// Both views together (the viewport's own controls float over it).
    views: Rect,
    /// Outline of the brush alpha (segments in the unit stamp, -1..1, y up) and the alpha it was traced from.
    brush_outline: Option<(Option<&'static str>, [f32; 3], Vec<[(f32, f32); 2]>)>,
    /// Approximated constructs last reported for the active stack: an edit reports them again only when they change.
    unsupported_noted: Option<(String, usize)>,
    /// Running passes of at most 1024 (the quick ones a full-resolution pass waits for).
    running_res_quick: usize,
    /// The "Open" dialog running on its own thread.
    open_dialog_rx: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
    /// Painter's cached textures of the open project, arriving set by set.
    cache_rx: Option<std::sync::mpsc::Receiver<CacheLoad>>,
    /// Sets showing Painter's cached picture, with the `refine_gen` it belongs to: compositions of that same
    /// generation (no edit since the file was opened) are not uploaded over it.
    cache_shown: std::collections::HashMap<usize, u64>,
    /// What the channel views show, per `(set, channel bit)`: `(pass resolution, width, height, components, bytes)`,
    /// filled by the background passes (the viewport never composes on the interface thread).
    view_cache: std::collections::HashMap<(usize, u32), (u32, u32, u32, u8, Vec<u8>)>,
    /// Passes already asked for to fill the cache: `(set, bit, resolution)`.
    view_requested: std::collections::HashSet<(usize, u32, u32)>,
    /// A mask preview job is running (own worker: never queued behind a base composition).
    mask_pending: usize,
    /// Per set: the background refinement matches the current layers.
    refine_done: Vec<bool>,
    /// A set waiting for the running refinement to finish.
    refine_wanted: Option<usize>,
    last_refine_check: usize,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    /// Counts every recorded edit (also undo / redo); autosave runs when it moved since the last save.
    edit_rev: u64,
    autosaved_rev: u64,
    last_autosave: std::time::Instant,
    /// When an autosave last wrote a file (None: not yet this session).
    autosave_done: Option<std::time::Instant>,
    /// The GPU and graphics API (from the renderer), shown in the status bar.
    pub gpu_label: String,
    autosave_slot: usize,
    autosave_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Why the last save (by hand or autosave) failed; cleared by the next one that works. Drives the save dot.
    save_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Time of the last layer-change entry (consecutive edits, e.g. a slider drag, are merged).
    last_layer_undo: Option<std::time::Instant>,
    /// Layer eyes changed by a drag still going on: recorded as one undo step when it ends.
    eye_drag_pending: bool,
    /// User configuration (library locations...).
    pub config: crate::config::Config,
    /// Assets found in the configured libraries (the shelf).
    pub assets: Vec<crate::library::Asset>,
    settings_open: bool,
    project_config: Option<colour::Editing>,
    /// Most texture sets composing at once in the current loading run (0 = nothing loading): the status bar's progress.
    load_peak: u32,
    /// Shading popover tab: 0 viewport shading, 1 post effects.
    shading_tab: usize,
    /// Tab: only the viewport (and the bars) show.
    pub hide_ui: bool,
    /// Assets window: its view options popup, the picked asset, the libraries hidden from it.
    assets_view_open: bool,
    asset_picked: Option<usize>,
    assets_hidden_libs: Vec<usize>,
    /// Start screen (popup over the window) open, its fade, and the recent-projects filter.
    start_open: bool,
    /// The first-launch setup window, its fade, and the layout picked in it (0 default, 1 focused).
    setup_open: bool,
    setup_k: f32,
    setup_layout: u8,
    /// Style, font or highlight changed: fonts and visuals are applied again on the next frame.
    theme_dirty: bool,
    /// The patch notes window (opened from the start screen).
    patch_notes_open: bool,
    start_k: f32,
    start_find: String,
    /// Export Textures dialog: open, the texture sets ticked, the result of the last export.
    export_open: bool,
    /// Color space of the next export; `None`: the project's.
    export_space: Option<String>,
    export_name_space: bool,
    bake: bake::BakeState,
    export_sets: Vec<bool>,
    export_result: Option<String>,
    /// Export under way: one texture set is written per frame so the dialog can show its progress.
    export_run: Option<ExportRun>,
    settings_tab: usize,
    asset_filter: Option<crate::library::AssetKind>,
    asset_query: String,
    /// `.exr` environments found in the HDRI folder, and the one in use (`None` = project / procedural).
    pub hdri_files: Vec<std::path::PathBuf>,
    pub hdri_current: Option<usize>,
    /// Previews of the HDRIs (None: being made, or the file could not be read), made by `hdri_thumb_worker`.
    hdri_thumbs: std::collections::HashMap<std::path::PathBuf, Option<egui::TextureHandle>>,
    hdri_thumb_tx: Option<std::sync::mpsc::Sender<std::path::PathBuf>>,
    hdri_thumb_rx: Option<std::sync::mpsc::Receiver<(std::path::PathBuf, Option<(u32, u32, Vec<u8>)>)>>,
    pub view: ViewKind,
    pub render_cmds: Vec<RenderCmd>,
    /// `.image` resource URLs of the project (mesh maps among them).
    bake_urls: Vec<String>,
    /// Mask effect shown in the properties dock: (layer path, effect position).
    props_sel: Option<(Vec<usize>, usize, bool)>,
    /// Open resource picker (the slot of a fill source was clicked).
    picker: Option<Picker>,
    /// Quick panel of the viewport's right click (colour, brush, recent colours and brushes).
    pub quick: quick::QuickPanel,
    /// Thumbnails of shelf textures (None = could not be decoded).
    thumbs: std::collections::HashMap<String, Thumb>,
    previews: crate::previews::PreviewLoader,
    /// Tool seen by the properties tab last frame (a tool change brings the tool's properties back).
    props_last_tool: Tool,
    /// Texture sets whose baked normal map was already sent to the renderer (it never changes).
    normal_sent: HashSet<usize>,
    /// Texture sets whose viewport normal map is the baked one combined with the stack's Height/Normal.
    stack_normal: HashSet<usize>,
    /// Diagnostic: textures exported by Painter are shown instead of the composed ones (`--painter-export`).
    pub painter_override: Option<String>,
    /// Baked AO per set with the island borders padded outwards (the bake has a black background).
    ao_padded: std::collections::HashMap<usize, std::sync::Arc<shard_compose::Image>>,
    /// Per set: did its normal bake use face normals (when decidable).
    face_votes: std::collections::HashMap<usize, bool>,
    /// Resolution/generation of the last result applied per (set, channel): older/lower ones are dropped.
    applied_res: std::collections::HashMap<(usize, u32), (u64, u32)>,
    /// A parameter of the open mask's generator/filter changed: re-evaluate the mask view.
    mask_reeval: bool,
    /// Full-resolution re-evaluation of the open mask is due at this time (low-res preview ran first).
    mask_full_due: Option<std::time::Instant>,
    /// Base-colour recomposition postponed while a mask is open (kept responsive); flushed when idle.
    defer_base: bool,
    force_base: bool,
    last_mask_change: std::time::Instant,
    /// Channel view needs rebuilding (throttled; it evaluates synchronously).
    view_dirty: bool,
    last_view_refresh: std::time::Instant,
    iface_cache: std::collections::HashMap<String, Option<std::sync::Arc<shard_formats::sbsar::Interface>>>,
    /// Bitmap resources of the open project (None for standalone presets).
    pub new_project: new_project::NewProjectState,
    pub bitmaps: Option<crate::bitmaps::ProjectBitmaps>,
    /// Active texture set: the one painted and whose layer stack is shown.
    selected_set: usize,
    props_tab: usize,
    /// Arrangement of the windows (Properties, Assets, Layers, viewport...).
    dock: dock::Dock,
    /// Serialized form of `dock` last written to disk.
    layout_saved: String,
    material_saved: String,
    bake_saved: String,
    /// BAKE mode (F8): its own windows and the 3D / UV split viewport.
    pub baking: bool,
    dock_bake: dock::Dock,
    /// MATERIAL mode: on, when it was switched (the work area fades in), its windows and its graph.
    material: bool,
    mode_t: f64,
    /// The 3D viewport is covered (MATERIAL mode's graph is the background): the scene is neither drawn nor uploaded,
    /// and the texture side starts no pass above 1024 (the quick ones still run) until it is shown again.
    pub scene_hidden: bool,
    dock_mat: dock::Dock,
    graph: graph::Graph,
    /// The area the windows leave open this frame (the viewport's).
    free_area: Rect,
    /// Title of the Properties window: it follows the tool / the effect being edited.
    props_title: &'static str,
    /// Window to bring to front after the dock was shown (set while it is borrowed).
    pending_focus: Option<Pane>,
    /// Arrangement requested by the Window menu (reset / load) and applied after the dock was shown.
    pending_layout: Option<dock::Dock>,
    recompose: bool,
    pub quit: bool,
}

const CHANNEL_CHOICES: [u32; 6] = [0, 1, 7, 13, 22, 4];

/// Draws the windows of the dock with the application state.
const BLEND_NAMES: [&str; 32] = [
    "Disable", "Replace", "Normal", "Darken", "Multiply", "ColorBurn", "LinearBurn", "Lighten", "Screen",
    "ColorDodge", "LinearDodge", "Overlay", "SoftLight", "HardLight", "VividLight", "LinearLight", "PinLight",
    "Difference", "Exclusion", "Tint", "Saturation", "Color", "Value", "Divide", "InverseDivide",
    "Passthrough", "NormalMapCombine", "NormalMapDetail", "NormalMapInverseDetail", "Subtract",
    "InverseSubtract", "SignedAddition",
];

/// What the viewport shows: the shaded material, one composited channel, or a baked mesh map.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewKind {
    Material,
    Channel(u32),
    Bake(Bake),
}

pub use shard_compose::MeshMap as Bake;
use shard_engine::compose::{collect_key_u, compose_job, compose_job_masks, find_bake_url, layer_name_at, mask_job, SetMaps};

/// Painter's own default environment, "Studio Tomoco", from an installed Substance 3D Painter (or Designer).
/// `SHARD_DEFAULT_HDRI=<file.exr>` names another default, `SHARD_DEFAULT_HDRI=project` keeps the HDRI saved in
/// the project (or the procedural studio) instead.
pub fn studio_tomoco() -> Option<std::path::PathBuf> {
    if let Some(v) = std::env::var_os("SHARD_DEFAULT_HDRI") {
        if v.to_string_lossy().eq_ignore_ascii_case("project") {
            return None;
        }
        let p = std::path::PathBuf::from(v);
        return p.exists().then_some(p);
    }
    const CANDIDATES: [&str; 2] = [
        "C:/Program Files/Adobe/Adobe Substance 3D Painter/resources/starter_assets/environments/Studio/Studio Tomoco.exr",
        "C:/Program Files/Adobe/Adobe Substance 3D Designer/resources/view3d/maps/tomoco_studio.exr",
    ];
    CANDIDATES.iter().map(std::path::PathBuf::from).find(|p| p.exists())
}

/// Makes the HDRI previews asked for, one at a time: from the disk cache (`<config>/hdri_thumbs`, keyed by path, size
/// and date of the file) or read from the EXR (a few seconds for an 8K file) and stored there.
fn hdri_thumb_worker(
    rx: std::sync::mpsc::Receiver<std::path::PathBuf>,
    tx: std::sync::mpsc::Sender<(std::path::PathBuf, Option<(u32, u32, Vec<u8>)>)>,
    ctx: egui::Context,
) {
    crate::lower_thread_priority();
    let dir = crate::config::config_dir().map(|d| d.join("hdri_thumbs"));
    for path in rx {
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut h);
            if let Ok(m) = std::fs::metadata(&path) {
                m.len().hash(&mut h);
                m.modified().ok().hash(&mut h);
            }
            h.finish()
        };
        let file = dir.as_ref().map(|d| d.join(format!("{key:016x}.png")));
        let img = file.as_deref().and_then(read_rgba_png).or_else(|| {
            let r = crate::env::exr_preview(&path, 320).ok();
            if let (Some((w, h, px)), Some(f)) = (&r, &file) {
                if let Some(d) = f.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = crate::paint::save_png(f, *w, *h, px);
            }
            r
        });
        if tx.send((path, img)).is_err() {
            return;
        }
        crate::wake();
        ctx.request_repaint();
    }
}

/// An 8-bit PNG as RGBA.
fn read_rgba_png(path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let f = std::fs::File::open(path).ok()?;
    let mut dec = png::Decoder::new(std::io::BufReader::new(f));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = dec.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let px = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        _ => return None,
    };
    Some((info.width, info.height, px))
}

/// Caption of a group of post effects.
fn effect_category(ui: &mut egui::Ui, title: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(title).font(theme::semibold(9.5)).color(theme::TEXT_DISABLED));
    ui.add_space(2.0);
}

/// One post effect in its own box: name (and a hint) with its switch; its settings below while it is on.
fn effect_box(ui: &mut egui::Ui, name: &str, hint: &str, on: &mut bool, body: impl FnOnce(&mut egui::Ui)) {
    let active = *on;
    egui::Frame::new()
        .fill(Color32::from_gray(33))
        .stroke(Stroke::new(1.0, if active { theme::accent() } else { theme::BORDER }))
        .corner_radius(0)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(name).font(theme::semibold(10.0)).color(if active { Color32::WHITE } else { theme::TEXT }));
                    if !hint.is_empty() {
                        ui.label(RichText::new(hint).size(10.0).color(theme::TEXT_DIM));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if w::switch(ui, *on, true).clicked() {
                        *on = !*on;
                    }
                });
            });
            if *on {
                ui.add_space(2.0);
                body(ui);
            }
        });
    ui.add_space(6.0);
}

/// An HDRI preview (2:1) painted into `r`, cropped to its aspect around the horizon.
fn paint_hdri_thumb(ui: &egui::Ui, t: &egui::TextureHandle, r: Rect, radius: u8) {
    let v = (2.0 * r.height() / r.width()).min(1.0);
    let uv = Rect::from_min_max(pos2(0.0, 0.5 - v * 0.5), pos2(1.0, 0.5 + v * 0.5));
    egui::Image::new((t.id(), r.size())).uv(uv).corner_radius(radius).paint_at(ui, r);
}

/// Painter's post effects that need image passes (`editor/posteffects.ini` key, display name): listed in the viewport
/// shading menu, not rendered yet.
const UNRENDERED_POST: [(&str, &str); 6] = [
    ("glareParametersV2", "Glare"),
    ("sharpenParametersV2", "Sharpen"),
    ("dofParametersV2", "Depth of field"),
    ("lateralAberrationParametersV2", "Chromatic aberration"),
    ("lensFlareParametersV2", "Lens flare"),
    ("colorGradingParametersV2", "Color grading (LUT)"),
];

/// `.exr` files of the HDRI folder (`SHARD_HDRI_DIR`, default `~/Documents/HDRI`), sorted by name, after
/// Painter's default environment when it is installed.
fn scan_hdri_dir() -> Vec<std::path::PathBuf> {
    let dir = std::env::var_os("SHARD_HDRI_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| std::path::PathBuf::from(h).join("Documents").join("HDRI")));
    let mut out: Vec<std::path::PathBuf> = dir
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("exr")))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    if let Some(t) = studio_tomoco() {
        out.retain(|p| p != &t);
        out.insert(0, t);
    }
    out
}

fn doc_for(st: &SetStack) -> Document {
    shard_engine::compose::document(&st.name, &st.layers)
}

/// Roughness / metallic feeding the shaded material: constants or per-texel maps.
enum AuxSource {
    Const(f32, f32),
    Maps(shard_compose::Image, shard_compose::Image),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewGroup {
    Channels,
    MeshMaps,
}

/// Entries of the viewport channel selector, in display order.
/// An export in progress (one texture set written per frame).
struct ExportRun {
    sets: Vec<usize>,
    done: usize,
    files: usize,
    opts: crate::export::ExportOptions,
    dir: PathBuf,
    t0: std::time::Instant,
    /// The progress has been on screen once (the first set starts the frame after).
    shown: bool,
}

pub const VIEW_CHOICES: [(ViewKind, &str); 12] = [
    (ViewKind::Material, "Material"),
    (ViewKind::Channel(0), "Base color"),
    (ViewKind::Channel(7), "Roughness"),
    (ViewKind::Channel(13), "Metallic"),
    (ViewKind::Channel(1), "Height"),
    (ViewKind::Channel(22), "Normal"),
    (ViewKind::Channel(4), "Emissive"),
    (ViewKind::Bake(Bake::AmbientOcclusion), "Ambient occlusion"),
    (ViewKind::Bake(Bake::Curvature), "Curvature"),
    (ViewKind::Bake(Bake::NormalBase), "Normal map from mesh"),
    (ViewKind::Bake(Bake::WorldNormal), "World space normal"),
    (ViewKind::Bake(Bake::Position), "Position"),
];

/// Work for the renderer queued by the UI state (drained once per frame by the host).
pub enum RenderCmd {
    /// Ambient-occlusion map `(set, w, h, rgba)` used by the shaded material.
    SetAux(usize, u32, u32, Vec<u8>),
    /// Per-set unlit images, or `None` to go back to the shaded material.
    SetView(Option<Vec<(u32, u32, Vec<u8>)>>),
    /// Baked tangent-space normal map `(set, w, h, rgba)` used by the shaded material.
    SetNormal(usize, u32, u32, Vec<u8>),
    /// Shade with face normals (the bake used them) instead of the authored vertex normals.
    FaceNormals(bool),
    /// Emissive colour map `(set, w, h, rgba)` (sRGB); 1x1 black = none.
    SetEmissive(usize, u32, u32, Vec<u8>),
    /// Shade everything with one grey material.
    Neutral(bool),
    /// Baking visualization over the scene.
    BakeShapes(Option<crate::bake_shapes::Shapes>),
}

fn image_rgba8(img: &shard_compose::Image) -> Vec<u8> {
    image_rgba8_enc(img, false)
}

/// RGBA8 of a float image; `srgb` encodes linear colour values for display.
fn image_rgba8_enc(img: &shard_compose::Image, srgb: bool) -> Vec<u8> {
    let q = |v: f32| ((if srgb { shard_compose::linear_to_srgb(v) } else { v.clamp(0.0, 1.0) }) * 255.0 + 0.5) as u8;
    img.data
        .chunks_exact(img.n)
        .flat_map(|p| {
            if img.n >= 3 {
                [q(p[0]), q(p[1]), q(p[2]), 255]
            } else {
                [q(p[0]), q(p[0]), q(p[0]), 255]
            }
        })
        .collect()
}

impl AppState {
    pub fn new() -> Self {
        let mut st = Self::blank();
        st.config = crate::config::Config::load();
        st.load_swatches();
        if let Some(d) = crate::config::config_dir() {
            shard_engine::bitmaps::set_kept_resources(d.join("resources"));
        }
        if let Some(h) = st.config.highlight {
            theme::set_accent(h);
        }
        theme::set_selection_outline(st.config.selection_outline);
        theme::set_animation(st.config.animation);
        theme::set_style(theme::Style::from_u8(st.config.ui_style));
        theme::set_font(theme::Font::from_u8(st.config.ui_font));
        st.theme_dirty = true;
        // offered once; SHARD_SHOT_SETUP (diagnostic) shows it in a shot
        st.setup_open = (!cfg!(test) && !st.config.setup_done && std::env::var_os("SHARD_NO_PROMPT").is_none())
            || std::env::var_os("SHARD_SHOT_SETUP").is_some();
        if std::env::var_os("SHARD_SHOT_SETUP").is_some() {
            st.setup_k = 1.0;
        }
        // SHARD_SHOT_MATERIAL (diagnostic): start in MATERIAL mode
        st.material = std::env::var_os("SHARD_SHOT_MATERIAL").is_some();
        // SHARD_SHOT_START (diagnostic): the start screen open from the first frame
        if std::env::var_os("SHARD_SHOT_START").is_some() {
            st.start_open = true;
            st.start_k = 1.0;
        }
        shard_engine::oracle::set_enabled(!st.config.substance_engine_off);
        st.rescan_libraries();
        st
    }

    fn blank() -> Self {
        let (refine_tx, refine_rx) = std::sync::mpsc::channel();
        let (thumb_tx, thumb_rx) = std::sync::mpsc::channel();
        Self {
            project_path: None,
            shard_path: None,
            layer_clipboard: Vec::new(),
            renaming: None,
            stroke_aspect: 1.0,
            refine_tx,
            refine_rx,
            thumb_tex: std::collections::HashMap::new(),
            thumb_tx,
            thumb_rx,
            thumb_busy: false,
            thumb_done: None,
            thumbs_wanted: std::time::Instant::now() - std::time::Duration::from_secs(60),
            refine_gen: Vec::new(),
            refine_pending: 0,
            running_res: 0,
            running_sets: Vec::new(),
            mesh_extent: None,
            uv: uv::UvView::default(),
            tools: tools::ToolState::default(),
            parts: Default::default(),
            views: Rect::NOTHING,
            brush_outline: None,
            unsupported_noted: None,
            running_res_quick: 0,
            open_dialog_rx: None,
            cache_rx: None,
            cache_shown: std::collections::HashMap::new(),
            view_cache: Default::default(),
            view_requested: Default::default(),
            mask_pending: 0,
            job_queue: std::collections::VecDeque::new(),
            mask_preview: None,
            mask_open_ui: None,
            layer_stroke: None,
            lazy_pos: None,
            last_stroke_end: None,
            overlay_clear: std::collections::HashMap::new(),
            mask_cache: std::collections::HashMap::new(),
            mask_edit: None,
            refine_done: Vec::new(),
            refine_wanted: None,
            last_refine_check: usize::MAX,
            scene: Scene::new(),
            stacks: vec![SetStack::new("Material", Vec::new())],
            doc_name: "Untitled".into(),
            active_channel: 0,
            status: "Ready".into(),
            central: Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0)),
            pointer_px: None,
            post: crate::renderer::PostFx::default(),
            stats: crate::stats::Stats::default(),
            log: Vec::new(),
            log_last: String::new(),
            started: std::time::Instant::now(),
            path_trace: false,
            path_trace_supported: false,
            path_trace_samples: None,
            path_trace_ai: None,
            post_unrendered: Vec::new(),
            ao_intensity: 1.0,
            emissive_intensity: 1.0,
            emissive_sent: HashSet::new(),
            env_yaw: 0.0,
            exposure_ev: 0.0,
            show_background: false,
            msaa_supported: vec![1],
            // SHARD_SHADING_OPEN=1: start with the viewport shading menu open (screenshots)
            shading_open: std::env::var_os("SHARD_SHADING_OPEN").is_some(),
            display_pill_w: 330.0,
            // SHARD_SHADING_OPEN=picker: the environment picker open too
            hdri_picker_open: std::env::var("SHARD_SHADING_OPEN").is_ok_and(|v| v == "picker"),
            hdri_banner_rect: Rect::NOTHING,
            hdri_query: String::new(),
            hdri_picker_focus: false,
            mesh_dirty: false,
            env: crate::env::Environment::procedural(),
            env_dirty: false,
            undo_stack: Vec::new(),
            edit_rev: 0,
            autosaved_rev: 0,
            last_autosave: std::time::Instant::now(),
            autosave_done: None,
            gpu_label: String::new(),
            autosave_slot: 0,
            autosave_busy: Default::default(),
            save_error: Default::default(),
            redo_stack: Vec::new(),
            last_layer_undo: None,
            eye_drag_pending: false,
            config: crate::config::Config::default(),
            assets: Vec::new(),
            // SHARD_SETTINGS_TAB=n: start with Settings open on page n (screenshots)
            settings_open: std::env::var_os("SHARD_SETTINGS_TAB").is_some(),
            project_config: None,
            start_open: false,
            setup_open: false,
            setup_k: 0.0,
            setup_layout: 0,
            theme_dirty: false,
            patch_notes_open: false,
            load_peak: 0,
            shading_tab: 0,
            hide_ui: false,
            assets_view_open: false,
            asset_picked: None,
            assets_hidden_libs: Vec::new(),
            start_k: 0.0,
            start_find: String::new(),
            // SHARD_EXPORT_OPEN=1: start with the Export Textures dialog open (screenshots)
            export_open: std::env::var_os("SHARD_EXPORT_OPEN").is_some(),
            export_space: None,
            export_name_space: false,
            bake: bake::BakeState::default(),
            new_project: new_project::NewProjectState::default(),
            export_sets: Vec::new(),
            export_run: None,
            export_result: None,
            settings_tab: std::env::var("SHARD_SETTINGS_TAB").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            asset_filter: None,
            asset_query: String::new(),
            hdri_files: scan_hdri_dir(),
            hdri_current: None,
            hdri_thumbs: std::collections::HashMap::new(),
            hdri_thumb_tx: None,
            hdri_thumb_rx: None,
            view: ViewKind::Material,
            render_cmds: Vec::new(),
            bake_urls: Vec::new(),
            props_sel: None,
            picker: None,
            quick: Default::default(),
            thumbs: std::collections::HashMap::new(),
            previews: crate::previews::PreviewLoader::new(),
            props_last_tool: Tool::Paint,
            normal_sent: HashSet::new(),
            stack_normal: HashSet::new(),
            painter_override: None,
            ao_padded: std::collections::HashMap::new(),
            face_votes: std::collections::HashMap::new(),
            applied_res: std::collections::HashMap::new(),
            mask_reeval: false,
            mask_full_due: None,
            defer_base: false,
            force_base: false,
            recovery: None,
            reopen_spec: std::env::var("SHARD_REOPEN").ok(),
            reopen_clock: std::time::Instant::now(),
            last_mask_change: std::time::Instant::now(),
            view_dirty: false,
            last_view_refresh: std::time::Instant::now(),
            iface_cache: std::collections::HashMap::new(),
            bitmaps: None,
            selected_set: 0,
            props_tab: 0,
            dock: dock::load_layout().unwrap_or_else(dock::default_layout),
            layout_saved: String::new(),
            material_saved: String::new(),
            bake_saved: String::new(),
            baking: false,
            dock_bake: dock::load_layout_of(dock::LayoutKind::Bake).map(|mut d| { d.remove(Pane::MeshMapSettings); d.show(Pane::BakeCommonSettings); d }).unwrap_or_else(dock::bake_layout),
            material: false,
            mode_t: -10.0,
            scene_hidden: false,
            dock_mat: dock::load_material_layout().unwrap_or_else(dock::material_layout),
            graph: graph::Graph::default(),
            free_area: Rect::NOTHING,
            props_title: "Properties",
            pending_focus: None,
            pending_layout: None,
            recompose: false,
            quit: false,
        }
    }

    /// The key the project's color settings are kept under.
    pub(crate) fn colour_key(&self) -> String {
        self.project_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// The color management of the open project.
    pub(crate) fn colours(&self) -> std::sync::Arc<shard_color::Manager> {
        match &self.bitmaps {
            Some(b) => b.colour(),
            None => shard_engine::colour::of(&self.colour_key(), || None),
        }
    }

    /// Index of the active texture set (always valid).
    pub fn active(&self) -> usize {
        self.selected_set.min(self.stacks.len().saturating_sub(1))
    }

    /// Keep exactly one stack per texture set of the current mesh.
    /// After a mesh file replaced the scene: no project behind it any more, one empty stack per texture set.
    pub(crate) fn mesh_imported(&mut self) {
        self.forget_jobs();
        self.mesh_dirty = true;
        self.project_path = None;
        self.bitmaps = Some(crate::bitmaps::ProjectBitmaps::detached(1024));
        shard_engine::colour::set("", &shard_color::Settings::for_new_project());
        self.bake_urls.clear();
        self.bake.forget();
        self.stacks.clear();
        self.sync_stacks();
    }

    fn sync_stacks(&mut self) {
        let n = self.scene.texs.len();
        while self.stacks.len() < n {
            let name = self.scene.mesh.set_names.get(self.stacks.len()).cloned().unwrap_or_default();
            self.stacks.push(SetStack::new(&name, Vec::new()));
        }
        self.stacks.truncate(n.max(1));
    }

    /// Save the session as a ShardStroke project: layer stacks, hand-painted overlays and the view, on top of
    /// the base scene (the Painter project or mesh it was opened from).
    pub fn save_project(&mut self, path: &std::path::Path) -> Result<(), String> {
        let pf = self.build_project_file(path);
        shard_engine::persist::save(path, &pf)?;
        self.shard_path = Some(path.to_path_buf());
        self.doc_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string();
        self.autosaved_rev = self.edit_rev;
        self.status = format!("Saved {}", path.display());
        Ok(())
    }

    /// The session as a project file for `path` (the base scene is stored relative to it).
    fn build_project_file(&self, path: &std::path::Path) -> shard_engine::persist::ProjectFile {
        use shard_engine::persist;
        let (kind, base_path) = if let Some(p) = &self.project_path {
            ("spp", p.clone())
        } else if let Some(p) = &self.scene.mesh_path {
            ("obj", p.clone())
        } else {
            ("none", PathBuf::new())
        };
        let base = if kind == "none" {
            persist::Base { kind: "none".into(), ..Default::default() }
        } else {
            persist::Base::of(kind, &base_path, path)
        };
        let overlays = self
            .scene
            .texs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.has_paint())
            .map(|(set, t)| {
                let (rgba, w, h) = t.overlay();
                persist::PaintOverlay { set, w, h, rgba: rgba.to_vec() }
            })
            .collect();
        let cam = &self.scene.cam;
        let b = &self.scene.brush;
        let view = serde_json::json!({
            "camera": { "yaw": cam.yaw, "pitch": cam.pitch, "dist": cam.dist, "target": [cam.target.x, cam.target.y, cam.target.z] },
            "brush": { "radius": b.radius, "hardness": b.hardness, "flow": b.flow, "opacity": b.opacity, "spacing": b.spacing, "color": b.color },
            "active_set": self.selected_set,
            "baked_maps": self.baked_json(path),
            "skew_maps": self.bake_paint_json(path),
            "bake_settings": self.bake_settings_json(path),
            "uv_tiles_split": self.scene.split_uv_tiles,
            "color_management": self.colours().settings,
        });
        let pf = persist::ProjectFile {
            manifest: persist::Manifest {
                format: persist::FORMAT.into(),
                version: persist::VERSION,
                app: format!("shard-studio {}", env!("CARGO_PKG_VERSION")),
                name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string(),
                base,
                sets: self.stacks.iter().map(|s| s.name.clone()).collect(),
            },
            sets: self
                .stacks
                .iter()
                .map(|s| persist::SetDoc { name: s.name.clone(), layers: s.layers.clone(), session_layers: s.session_layers })
                .collect(),
            overlays,
            view,
            graphs: self.graph.docs(),
        };
        pf
    }

    // ------------------------------------------------------------ autosave

    /// Where `slot` of the autosave of this session lives: next to the project (or mesh) file.
    fn autosave_path(&self, slot: usize) -> Option<PathBuf> {
        let base = self
            .shard_path
            .as_ref()
            .or(self.project_path.as_ref())
            .or(self.scene.mesh_path.as_ref())
            .cloned();
        let (dir, stem) = match base {
            Some(p) => (
                p.parent()?.to_path_buf(),
                p.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string(),
            ),
            None => return None,
        };
        Some(dir.join(format!("{stem}_autosave_{slot}.shard")))
    }

    /// Write the autosave when the project was edited since the last save and the interval passed. The
    /// project file is assembled here (a clone of the stacks and overlays) and written on a worker thread.
    /// How long until the next autosave is due, when one is pending (the window waits for events: it must wake for it).
    fn autosave_due(&self) -> Option<std::time::Duration> {
        let secs = self.config.autosave_secs;
        (secs != 0 && self.edit_rev != self.autosaved_rev).then(|| std::time::Duration::from_secs(secs as u64).saturating_sub(self.last_autosave.elapsed()))
    }

    fn autosave_tick(&mut self) {
        let secs = self.config.autosave_secs;
        if secs == 0 || self.edit_rev == self.autosaved_rev || self.last_autosave.elapsed().as_secs() < secs as u64 {
            return;
        }
        if self.autosave_busy.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let slot = self.autosave_slot;
        let Some(path) = self.autosave_path(slot) else {
            return;
        };
        let pf = self.build_project_file(&path);
        self.autosave_slot = (slot + 1) % 2;
        self.autosaved_rev = self.edit_rev;
        self.last_autosave = std::time::Instant::now();
        self.autosave_done = Some(self.last_autosave);
        let busy = self.autosave_busy.clone();
        let error = self.save_error.clone();
        busy.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            crate::lower_thread_priority();
            let result = shard_engine::persist::save(&path, &pf);
            if let Err(e) = &result {
                eprintln!("autosave failed: {e}");
            }
            if let Ok(mut slot) = error.lock() {
                *slot = result.err().map(|e| format!("autosave failed: {e}"));
            }
            busy.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }

    /// Ask whether to open the autosave of `path` instead, when one is newer than the file.
    pub fn offer_recovery(path: PathBuf) -> PathBuf {
        let Some(auto) = Self::newer_autosave(&path) else { return path };
        let age = std::fs::metadata(&auto)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .map(|d| {
                let m = d.as_secs() / 60;
                if m < 90 { format!("{m} min ago") } else { format!("{} h ago", m / 60) }
            })
            .unwrap_or_default();
        let yes = rfd::MessageDialog::new()
            .set_title("Autosave found")
            .set_description(format!(
                "{} has a newer autosave ({age}). Open the autosave instead?",
                path.file_name().and_then(|s| s.to_str()).unwrap_or("This project")
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if matches!(yes, rfd::MessageDialogResult::Yes) {
            auto
        } else {
            path
        }
    }

    /// Open `path`, asking first (in the program's own window) when an autosave newer than it exists.
    fn request_open(&mut self, path: PathBuf) {
        match Self::newer_autosave(&path) {
            Some(auto) if std::env::var_os("SHARD_NO_PROMPT").is_none() => self.recovery = Some((path, auto)),
            _ => self.open_document(&path),
        }
    }

    /// Opening `path` from the command line: asked inside the program when it has a newer autosave.
    pub fn ask_recovery(&mut self, path: PathBuf) {
        self.start_open = false;
        self.request_open(path);
    }

    /// "Autosave found", inside the program (never a system dialog), as on board 18 of the design.
    fn recovery_window(&mut self, ctx: &egui::Context) {
        let Some((orig, auto)) = self.recovery.clone() else { return };
        let age = |p: &std::path::Path| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
                .map(|d| {
                    let m = d.as_secs() / 60;
                    if m < 90 { format!("{m} MIN AGO") } else if m < 2880 { format!("{} H AGO", m / 60) } else { format!("{} DAYS AGO", m / 1440) }
                })
                .unwrap_or_default()
        };
        let name = |p: &std::path::Path| p.file_name().and_then(|s| s.to_str()).unwrap_or("?").to_string();
        let mut choice: Option<Option<bool>> = None;
        let full = ctx.screen_rect();
        egui::Area::new(egui::Id::new("recovery")).order(egui::Order::Foreground).fixed_pos(full.min).fade_in(false).show(ctx, |ui| {
            let (_, _) = ui.allocate_exact_size(full.size(), Sense::click());
            ui.painter().rect_filled(full, 0.0, Color32::from_black_alpha(150));
            let r = Rect::from_center_size(full.center(), vec2(520.0, 250.0));
            let p = ui.painter().clone();
            theme::glow(&p, r, Color32::BLACK, 0.6, 30);
            p.rect_filled(r, 0.0, theme::PANEL_ALT);
            p.rect_stroke(r, 0.0, Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG), egui::StrokeKind::Inside);
            let hd = Rect::from_min_size(r.min, vec2(r.width(), 40.0));
            p.hline(hd.x_range(), hd.max.y, Stroke::new(1.0, theme::BORDER));
            p.rect_filled(Rect::from_center_size(pos2(hd.min.x + 20.0, hd.center().y), vec2(8.0, 8.0)), 0.0, theme::WARNING);
            p.text(pos2(hd.min.x + 34.0, hd.center().y), Align2::LEFT_CENTER, "AUTOSAVE FOUND", FontId::proportional(10.0), Color32::WHITE);
            let mut y = hd.max.y + 16.0;
            let job = egui::text::LayoutJob::simple(
                format!("{} has a newer autosave ({}). Open the autosave instead?", name(&orig), age(&auto).to_lowercase()),
                FontId::proportional(10.0),
                theme::TEXT,
                r.width() - 32.0,
            );
            let g = p.layout_job(job);
            let gh = g.size().y;
            p.galley(pos2(r.min.x + 16.0, y), g, theme::TEXT);
            y += gh + 12.0;
            for (label, path, hot) in [("PROJECT", &orig, false), ("AUTOSAVE", &auto, true)] {
                let row = Rect::from_min_size(pos2(r.min.x + 16.0, y), vec2(r.width() - 32.0, 32.0));
                p.rect_filled(row, 0.0, theme::PANEL);
                p.rect_stroke(row, 0.0, Stroke::new(1.0, if hot { theme::accent() } else { theme::BORDER }), egui::StrokeKind::Inside);
                p.text(pos2(row.min.x + 10.0, row.center().y), Align2::LEFT_CENTER, label, FontId::proportional(8.0), theme::TEXT_DIM);
                p.text(pos2(row.min.x + 100.0, row.center().y), Align2::LEFT_CENTER, name(path).to_uppercase(), FontId::proportional(10.0), theme::TEXT);
                p.text(pos2(row.max.x - 10.0, row.center().y), Align2::RIGHT_CENTER, age(path), FontId::proportional(8.0), if hot { Color32::WHITE } else { theme::TEXT_DIM });
                y += 38.0;
            }
            let foot = r.max.y - 44.0;
            p.hline(r.x_range(), foot, Stroke::new(1.0, theme::BORDER));
            let mut x = r.max.x - 16.0;
            for (k, (label, primary)) in [("OPEN THE AUTOSAVE", true), ("OPEN THE PROJECT", false), ("CANCEL", false)].into_iter().enumerate() {
                let bw = label.len() as f32 * 8.5 + 24.0;
                let b = Rect::from_min_size(pos2(x - bw, foot + 8.0), vec2(bw, 28.0));
                x -= bw + 8.0;
                let resp = ui.interact(b, ui.id().with(("recover", k)), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), theme::anim(0.16));
                if primary {
                    theme::glow(&p, b, theme::accent(), 0.5 * (1.0 - h), 6);
                }
                let fill = if primary { theme::accent() } else { theme::WIDGET };
                p.rect_filled(b, 0.0, w::mix(fill, theme::TEXT, h));
                p.rect_stroke(b, 0.0, Stroke::new(1.0, w::mix(if primary { theme::accent() } else { theme::BORDER_STRONG }, theme::TEXT, h)), egui::StrokeKind::Inside);
                p.text(b.center(), Align2::CENTER_CENTER, label, FontId::proportional(8.0), w::mix(if primary { Color32::WHITE } else { theme::TEXT }, theme::BG_VIEWPORT, h));
                if resp.clicked() {
                    choice = Some(match k {
                        0 => Some(true),
                        1 => Some(false),
                        _ => None,
                    });
                }
            }
        });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            choice = Some(None);
        }
        if let Some(c) = choice {
            self.recovery = None;
            if let Some(use_auto) = c {
                let p = if use_auto { auto } else { orig };
                self.open_document(&p);
            }
        }
    }

    /// The newest autosave of `path` that is newer than the file itself.
    pub fn newer_autosave(path: &std::path::Path) -> Option<PathBuf> {
        let dir = path.parent()?;
        let stem = path.file_stem()?.to_str()?;
        let own = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
        (0..2)
            .map(|k| dir.join(format!("{stem}_autosave_{k}.shard")))
            .filter_map(|p| {
                let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
                (t > own + std::time::Duration::from_secs(2)).then_some((t, p))
            })
            .max_by_key(|(t, _)| *t)
            .map(|(_, p)| p)
    }

    /// Ctrl+S: save to the project's file, asking for one the first time.
    pub fn save_current(&mut self, ask: bool) {
        let target = match (&self.shard_path, ask) {
            (Some(p), false) => Some(p.clone()),
            _ => {
                let mut d = rfd::FileDialog::new().add_filter("ShardStroke project", &["shard"]);
                if let Some(p) = self.project_path.as_ref().or(self.scene.mesh_path.as_ref()) {
                    if let Some(dir) = p.parent() {
                        d = d.set_directory(dir);
                    }
                    d = d.set_file_name(format!("{}.shard", p.file_stem().and_then(|s| s.to_str()).unwrap_or("project")));
                } else {
                    d = d.set_file_name("project.shard");
                }
                d.save_file()
            }
        };
        if let Some(mut p) = target {
            if p.extension().is_none() {
                p.set_extension("shard");
            }
            let result = self.save_project(&p);
            if let Err(e) = &result {
                self.status = format!("Save failed: {e}");
            }
            if let Ok(mut slot) = self.save_error.lock() {
                *slot = result.err();
            }
        }
    }

    /// Open a ShardStroke project: the base scene first, then the saved stacks, overlays and view.
    fn open_shard(&mut self, path: &std::path::Path) {
        use shard_engine::persist;
        let pf = match persist::load(path) {
            Ok(p) => p,
            Err(e) => {
                self.status = format!("Open failed: {e}");
                return;
            }
        };
        let base = pf.manifest.base.clone();
        match base.kind.as_str() {
            "spp" | "obj" => {
                let Some(bp) = base.resolve(path) else {
                    self.status = format!("Open failed: base file not found: {}", base.path);
                    return;
                };
                if base.kind == "spp" {
                    self.open_document(&bp);
                } else {
                    self.scene.split_uv_tiles = pf.view["uv_tiles_split"].as_bool().unwrap_or(false);
                    match self.scene.load_mesh(&bp) {
                        Ok(()) => self.mesh_imported(),
                        Err(e) => self.status = format!("Open failed: {e}"),
                    }
                }
                if self.status.starts_with("Open failed") {
                    return;
                }
                if std::fs::metadata(&bp).map(|m| m.len()).unwrap_or(0) != base.len {
                    log_note(&format!("base file {} changed since the project was saved", bp.display()));
                }
            }
            _ => {}
        }
        // saved stacks replace the base's: Painter's cached picture of the base no longer applies
        self.cache_rx = None;
        self.cache_shown.clear();
        self.restore_colour(&pf.view["color_management"]);
        let mut applied = 0;
        for sd in &pf.sets {
            if let Some(i) = self.stacks.iter().position(|s| s.name == sd.name) {
                self.stacks[i] = SetStack::new(&sd.name, sd.layers.clone());
                self.stacks[i].session_layers = sd.session_layers;
                applied += 1;
            }
        }
        for o in &pf.overlays {
            if let Some(t) = self.scene.texs.get_mut(o.set) {
                t.set_overlay(o.w, o.h, &o.rgba);
            }
        }
        self.graph.restore(pf.graphs.clone());
        self.restore_baked(path, &pf.view["baked_maps"]);
        self.restore_bake_settings(path, &pf.view["bake_settings"]);
        self.restore_bake_paint(path, &pf.view["skew_maps"]);
        let f = |v: &serde_json::Value| v.as_f64().map(|x| x as f32);
        let cam = &pf.view["camera"];
        if let (Some(y), Some(p), Some(d)) = (f(&cam["yaw"]), f(&cam["pitch"]), f(&cam["dist"])) {
            self.scene.cam.yaw = y;
            self.scene.cam.pitch = p;
            self.scene.cam.dist = d;
            if let Some(t) = cam["target"].as_array() {
                if t.len() == 3 {
                    self.scene.cam.target = glam::Vec3::new(
                        f(&t[0]).unwrap_or(0.0),
                        f(&t[1]).unwrap_or(0.0),
                        f(&t[2]).unwrap_or(0.0),
                    );
                }
            }
        }
        let br = &pf.view["brush"];
        let b = &mut self.scene.brush;
        for (dst, key) in [
            (&mut b.radius, "radius"),
            (&mut b.hardness, "hardness"),
            (&mut b.flow, "flow"),
            (&mut b.opacity, "opacity"),
            (&mut b.spacing, "spacing"),
        ] {
            if let Some(v) = f(&br[key]) {
                *dst = v;
            }
        }
        if let Some(c) = br["color"].as_array() {
            if c.len() == 3 {
                b.color = [f(&c[0]).unwrap_or(0.0), f(&c[1]).unwrap_or(0.0), f(&c[2]).unwrap_or(0.0)];
            }
        }
        if let Some(s) = pf.view["active_set"].as_u64() {
            if (s as usize) < self.stacks.len() {
                self.selected_set = s as usize;
            }
        }
        self.shard_path = Some(path.to_path_buf());
        self.doc_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string();
        self.clear_undo();
        self.mark_recompose();
        self.do_recompose(None);
        self.status = format!("Opened {} ({applied} texture set stack(s) restored)", path.display());
    }

    pub fn open_document(&mut self, path: &PathBuf) {
        // headless checks and shots run with SHARD_NO_PROMPT and leave the user's recent list alone
        if std::env::var_os("SHARD_NO_PROMPT").is_none() {
            self.config.note_recent(path);
            self.config.save();
        }
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("shard") || e.eq_ignore_ascii_case("pigma")) {
            self.open_shard(path);
            return;
        }
        let is_spp = path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("spp")).unwrap_or(false);
        if is_spp {
            let stacks = match shard_model::import::import_project_stacks(path) {
                Ok(s) => s,
                Err(e) => {
                    self.status = format!("Open failed: {e}");
                    return;
                }
            };
            self.forget_jobs();
            self.doc_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string();
            let mesh_status = match self.scene.load_project_mesh(path) {
                Ok(n) => format!("{n} meshes"),
                Err(e) => format!("mesh: {e}"),
            };
            self.scene.cam = crate::scene::Camera::new();
            self.mesh_dirty = true;
            self.env = crate::env::Environment::from_project(path).unwrap_or_else(crate::env::Environment::procedural);
            self.env_dirty = true;
            // the viewport lights the model like Painter's default does (Studio Tomoco)
            self.use_default_environment();
            self.apply_project_display(path);
            shard_engine::colour::forget(&path.to_string_lossy());
            self.bitmaps = crate::bitmaps::ProjectBitmaps::open(path, 1024);
            self.project_path = Some(path.clone());
            self.bake_urls = self.bitmaps.as_ref().map(|b| b.resource_urls()).unwrap_or_default();
            for st in &stacks {
                self.bake_urls.extend(shard_engine::compose::assignment_records(&st.name, &st.mesh_maps));
            }
            self.bake.forget();
            self.normal_sent.clear();
            self.stack_normal.clear();
            self.ao_padded.clear();
            self.face_votes.clear();
            self.applied_res.clear();
            // one stack per scene texture set, matched by material name; resolution from the project
            let names: Vec<String> = self.scene.mesh.set_names.clone();
            let res: Vec<(u32, u32)> = names
                .iter()
                .map(|n| stacks.iter().find(|s| &s.name == n).map(|s| s.resolution).unwrap_or((1024, 1024)))
                .collect();
            self.scene.set_resolutions(&res);
            self.stacks = names
                .iter()
                .map(|n| {
                    let layers = stacks.iter().find(|s| &s.name == n).map(|s| s.layers.clone()).unwrap_or_default();
                    SetStack::new(n, layers)
                })
                .collect();
            if self.stacks.is_empty() {
                self.stacks.push(SetStack::new("Material", Vec::new()));
            }
            self.selected_set = 0;
            {
                let mut us = Vec::new();
                for st in &self.stacks {
                    collect_key_u(&st.layers, &mut us);
                }
                self.stroke_aspect = crate::strokes::estimate_aspect(us);
            }
            self.status = format!("Opened {} ({mesh_status}, {} texture sets)", path.display(), self.stacks.len());
            self.do_recompose(None); // base colours now, so sets start as flat 1x1 GPU textures
            // Painter's own picture of every set (its texture cache) is shown while the stack is untouched: what the
            // file looks like in Painter, at once. SHARD_NO_PAINTER_CACHE=1 shows only our composition.
            self.cache_shown.clear();
            self.cache_rx = None;
            if std::env::var_os("SHARD_NO_PAINTER_CACHE").is_none() {
                let sets: Vec<(usize, u64, String, u32, u64)> = (0..self.stacks.len().min(self.scene.texs.len()))
                    .filter_map(|i| {
                        let st = stacks.iter().find(|s| s.name == self.stacks[i].name)?;
                        (st.uid != 0).then(|| {
                            (i, st.uid, st.name.clone(), self.scene.texs[i].w, self.refine_gen.get(i).copied().unwrap_or(0))
                        })
                    })
                    .collect();
                if !sets.is_empty() {
                    // up to three readers (a 4K set takes a few seconds to decode, pad and assemble): the active set
                    // goes first in the first reader
                    let (tx, rx) = std::sync::mpsc::channel();
                    let active = self.active();
                    let mut sets = sets;
                    sets.sort_by_key(|s| s.0 != active);
                    let n = sets.len().min(3);
                    let mut parts: Vec<Vec<(usize, u64, String, u32, u64)>> = vec![Vec::new(); n];
                    for (k, s) in sets.into_iter().enumerate() {
                        parts[k % n].push(s);
                    }
                    for part in parts {
                        let (p, mesh, urls, tx) = (path.clone(), self.scene.mesh.clone(), self.bake_urls.clone(), tx.clone());
                        std::thread::spawn(move || load_painter_cache(p, mesh, urls, part, tx));
                    }
                    self.cache_rx = Some(rx);
                }
            }
            self.view = ViewKind::Material;
            self.clear_undo();
            self.render_cmds.push(RenderCmd::SetView(None));
            return;
        }
        match shard_model::import::import_file(path) {
            Ok(d) => {
                // smart material / preset: its layers go to the active texture set
                self.doc_name = d.name.clone();
                self.sync_stacks();
                let a = self.active();
                let (old, old_session) = (self.stacks[a].layers.clone(), self.stacks[a].session_layers);
                self.stacks[a] = SetStack::new(&self.stacks[a].name.clone(), d.layers);
                self.stacks[a].committed = old;
                self.stacks[a].committed_session = old_session;
                self.status = format!("Opened {} into texture set '{}'", path.display(), self.stacks[a].name);
                self.mark_recompose();
            }
            Err(e) => self.status = format!("Open failed: {e}"),
        }
    }

    /// The project's own display settings (Painter's Display Settings, stored with it): tone mapping, the contrast of
    /// the colour correction and the shader's `ao_intensity`. The viewport shows the project as Painter does.
    fn apply_project_display(&mut self, path: &std::path::Path) {
        self.post = crate::renderer::PostFx::default();
        self.post_unrendered.clear();
        self.ao_intensity = 1.0;
        self.emissive_intensity = 1.0;
        self.env_yaw = 0.0;
        let Ok(mut c) = shard_formats::Container::open(path) else { return };
        if let Ok(v) = c.decode("editor/posteffects.ini") {
            let j = v.to_json();
            let on = |o: &serde_json::Value| o["enable"].as_bool().unwrap_or(false);
            let f = |o: &serde_json::Value, k: &str, d: f32| o[k].as_f64().map(|v| v as f32).unwrap_or(d);
            let p = &mut self.post;
            p.enabled = j["enable"].as_bool().unwrap_or(true);
            p.tone_mapping = on(&j["toneMappingParametersV2"]);
            let cc = &j["colorCorrectionParametersV2"];
            p.color_correction = on(cc);
            p.brightness = f(cc, "brightness", 0.0);
            p.contrast = f(cc, "contrast", 1.0);
            p.gamma = f(cc, "gamma", 1.0);
            p.saturation = f(cc, "saturation", 0.0);
            p.temperature = f(cc, "temperature", 0.0);
            p.magenta_green = f(cc, "magentagreen", 0.0);
            let vg = &j["vignetteParametersV2"];
            p.vignette = on(vg);
            p.vignette_level = f(vg, "level", 1.0);
            p.vignette_radius = f(vg, "radius", 0.5);
            p.vignette_feather = f(vg, "feather", 0.5);
            p.vignette_ratio = f(vg, "ratio", 1.5);
            let fg = &j["filmGrainParametersV2"];
            p.grain = on(fg);
            p.grain_level = f(fg, "level", 0.01);
            let bl = &j["bloomParametersV2"];
            p.bloom = on(bl);
            p.bloom_level = f(bl, "level", 1.0);
            p.bloom_threshold = f(bl, "softThreshold", 1.5);
            p.bloom_falloff = f(bl, "falloff", 0.8);
            for (key, name) in UNRENDERED_POST {
                if p.enabled && on(&j[key]) {
                    self.post_unrendered.push(name);
                }
            }
        }
        if let Ok(v) = c.decode("editor/viewersettings2.ini") {
            let j = v.to_json();
            // Environment Rotation: stored as a fraction of a turn (a test screen's 1.0 shows 360 in Painter's
            // Display Settings); SHARD_ENV_ROT_SIGN=-1 turns it the other way
            if let Some(rot) = j["materialSettings"]["cubemapRotation"].as_f64() {
                let sign = std::env::var("SHARD_ENV_ROT_SIGN").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(1.0);
                self.env_yaw = sign * rot as f32 * std::f32::consts::TAU;
            }
            let tweaks = j["materialSettings"]["shaders"][0]["tweaks"].as_array().cloned().unwrap_or_default();
            for t in tweaks {
                if t["identifier"].as_str() == Some("ao_intensity") {
                    self.ao_intensity = t["value"].as_f64().unwrap_or(1.0) as f32;
                }
                if t["identifier"].as_str() == Some("emissive_intensity") {
                    self.emissive_intensity = t["value"].as_f64().unwrap_or(1.0) as f32;
                }
            }
        }
    }

    /// Recompute the base colour of every texture set from its own layer stack. When a stack
    /// contains constructs the compositor cannot evaluate yet (bitmaps, procedurals, filters...),
    /// only the layers added in this session are evaluated, over a neutral grey base.
    /// Ask for a recomposition of the active set at the end of the frame (SHARD_TRACE logs who asked).
    #[track_caller]
    fn mark_recompose(&mut self) {
        if std::env::var_os("SHARD_TRACE").is_some() && !self.recompose {
            eprintln!("[recompose asked] {:.1}s by {}", self.reopen_clock.elapsed().as_secs_f32(), std::panic::Location::caller());
        }
        self.recompose = true;
    }

    #[track_caller]
    fn do_recompose(&mut self, only: Option<usize>) {
        if std::env::var_os("SHARD_TRACE").is_some() {
            eprintln!("[recompose] {:.1}s only={only:?} from {}", self.reopen_clock.elapsed().as_secs_f32(), std::panic::Location::caller());
        }
        self.sync_stacks();
        let active = self.active();
        for i in 0..self.stacks.len().min(self.scene.texs.len()) {
            if only.is_some_and(|o| o != i) {
                continue;
            }
            let st = &self.stacks[i];
            let doc = Document {
                kind: DocKind::Project,
                name: st.name.clone(),
                root_class: String::new(),
                layers: st.layers.clone(),
            };
            let full = shard_compose::compose(&doc, 4, 4, &[0]);
            // one colour for the whole set only when nothing in it varies across the surface: a procedural source
            // (a material graph) composes without notes yet is not uniform
            let color = if full.unsupported.is_empty() && !st.layers.is_empty() && !has_procedural_source(&st.layers) {
                let p = full.channels[&0].pixel(0, 0);
                Some([p[0], p[1], p[2]])
            } else if st.layers.is_empty() {
                let eff = Document { layers: vec![new_fill_layer("Base", [0.62, 0.62, 0.64], &shard_color::Manager::legacy())], ..doc };
                let c = shard_compose::compose(&eff, 4, 4, &[0]);
                let p = c.channels[&0].pixel(0, 0);
                Some([p[0], p[1], p[2]])
            } else {
                None // evaluated spatially below
            };
            // while a mask is open the base colour is not shown: do not compete with the mask preview
            if self.mask_preview.is_some() && !self.force_base {
                self.defer_base = true;
                self.last_mask_change = std::time::Instant::now();
                continue;
            }
            // viewport resolution follows the texture size of the set (capped for interactivity)
            let size = self.scene.texs[i].w;
            let res = size.clamp(64, 1024);
            match color {
                Some(c) => {
                    self.scene.texs[i].set_base_solid(c.map(shard_compose::linear_to_srgb));
                    self.scene.texs[i].shown = true;
                    // roughness / metallic of a fully supported stack are constants
                    let rm = shard_compose::compose(&doc_for(&self.stacks[i]), 4, 4, &[7, 13]);
                    let (r, m) = (rm.channels[&7].pixel(0, 0)[0], rm.channels[&13].pixel(0, 0)[0]);
                    self.push_aux(i, &AuxSource::Const(r, m));
                }
                None => {
                    // evaluated on a worker thread; until it arrives keep what is shown (neutral grey first)
                    if !self.scene.texs[i].shown {
                        self.scene.texs[i].set_base_solid([0.4, 0.4, 0.4]);
                    }
                    if self.refine_done.len() <= i {
                        self.refine_done.resize(i + 1, false);
                    }
                    self.refine_done[i] = false;
                    // a quick low-res pass first so something appears at once (the active set only: the others
                    // would spend seconds each on a picture that is replaced at once), then 1024, then the
                    // texture set's own resolution -- the viewport shows the set at its real size
                    let bits = self.colour_bits(i);
                    let full = view_res(size);
                    if res > 512 && i == active {
                        self.queue_compose(i, 512, bits.clone(), true);
                        self.queue_compose(i, res, bits.clone(), false);
                    } else {
                        self.queue_compose(i, res, bits.clone(), true);
                    }
                    // Height / Normal (when the stack writes them) follow the colour pass in their own job
                    let normal = self.writes_normal(i);
                    if normal {
                        self.queue_compose(i, res, vec![1, 22], false);
                    } else if self.stack_normal.remove(&i) {
                        // no longer written: the baked normal map again with the next colour result
                        self.normal_sent.remove(&i);
                    }
                    if full > res {
                        // a 4K set gets a 2048 step first: it fits the checkpoints (a 4K picture does not), so after
                        // the first one an edit shows sharp in seconds while the 4K pass refines behind it
                        if full > 2048 && std::env::var_os("SHARD_NO_2K_STEP").is_none() {
                            self.queue_compose(i, 2048, bits.clone(), false);
                            if normal {
                                self.queue_compose(i, 2048, vec![1, 22], false);
                            }
                        }
                        self.queue_compose(i, full, bits, false);
                        if normal {
                            self.queue_compose(i, full, vec![1, 22], false);
                        }
                    }
                }
            }
            continue;
        }

        self.recompose = false;
        if self.mask_reeval {
            self.mask_reeval = false;
            if let Some((set, path)) = self.mask_preview.clone() {
                let full = self.scene.texs.get(set).map(|t| t.w.clamp(64, 1024)).unwrap_or(512);
                self.queue_job(set, full.min(256), vec![2000], false, Some(path));
                if full > 256 {
                    self.mask_full_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(350));
                }
            }
        }
        // an open mask owns the viewport; the channel view is rebuilt later, throttled
        if self.mask_edit.is_none() && matches!(self.view, ViewKind::Channel(_)) {
            self.view_dirty = true;
        }
    }

    /// Approximate evaluation of channel `bit` of texture set `set` at `res`x`res`: bitmaps and mesh maps
    /// from the project, known procedurals approximated, unsupported layers left out.
    pub(crate) fn approx_compose(&self, set: usize, bits: &[u32], res: u32) -> shard_compose::Composite {
        let st = &self.stacks[set];
        compose_job(&doc_for(st), self.bitmaps.as_ref(), &self.bake_urls, &st.name, &self.scene.mesh, set, bits, res, self.stroke_aspect)
    }

    /// Does the stack of `set` write Height or Normal (they change the normal map shown in the viewport)?
    /// Channels of a set's colour passes: base colour, roughness, metallic, and emissive when the stack writes it.
    /// A stack that no longer writes emissive gets a black map at once.
    fn colour_bits(&mut self, set: usize) -> Vec<u32> {
        let emissive = self.stacks.get(set).is_some_and(|st| shard_compose::writes_channel(&doc_for(st), 4));
        if emissive {
            vec![0, 4, 7, 13]
        } else {
            if self.emissive_sent.remove(&set) {
                self.render_cmds.push(RenderCmd::SetEmissive(set, 1, 1, vec![0, 0, 0, 255]));
            }
            vec![0, 7, 13]
        }
    }

    fn writes_normal(&self, set: usize) -> bool {
        if std::env::var_os("SHARD_NO_STACK_NORMAL").is_some() {
            return false;
        }
        self.stacks.get(set).is_some_and(|st| {
            let doc = doc_for(st);
            [1u32, 22].into_iter().any(|b| shard_compose::writes_channel(&doc, b))
        })
    }

    /// Final normal map of `set` at `res` (baked normal + the stack's Height and Normal channels); `None` when
    /// the stack writes neither.
    pub(crate) fn approx_normal(&self, set: usize, res: u32) -> Option<shard_compose::Image> {
        let st = self.stacks.get(set)?;
        shard_engine::compose::normal_job(
            &doc_for(st),
            self.bitmaps.as_ref(),
            &self.bake_urls,
            &st.name,
            &self.scene.mesh,
            set,
            res,
            self.stroke_aspect,
            None,
        )
    }

    /// Queue the evaluation of `set` at `res` (channels `bits`) for the worker thread. An edit
    /// (`bump`) invalidates results of older jobs of the same set; the active set runs first.
    fn queue_compose(&mut self, set: usize, res: u32, bits: Vec<u32>, bump: bool) {
        self.queue_job(set, res, bits, bump, None);
    }

    fn queue_job(&mut self, set: usize, res: u32, bits: Vec<u32>, bump: bool, mask_path: Option<Vec<usize>>) {
        if self.painter_override.is_some() && mask_path.is_none() {
            return; // Painter's own textures are shown
        }
        if self.refine_gen.len() <= set {
            self.refine_gen.resize(set + 1, 0);
        }
        if bump {
            self.refine_gen[set] += 1;
            self.view_cache.retain(|k, _| k.0 != set);
            self.view_requested.retain(|k| k.0 != set);
        }
        // an edit makes everything queued for the set stale (its passes are queued again by the caller); a
        // follow-up pass of the same edit only replaces the pass of the same size and kind
        let is_mask = mask_path.is_some();
        self.job_queue.retain(|(s, r, b, mp)| {
            !(*s == set && mp.is_some() == is_mask && if bump && !is_mask { true } else { *r == res && *b == bits })
        });
        let p = self.job_priority(set, res, &bits, is_mask);
        let at = if p == 0 {
            0
        } else {
            self.job_queue
                .iter()
                .position(|(s, r, b, mp)| self.job_priority(*s, *r, b, mp.is_some()) > p)
                .unwrap_or(self.job_queue.len())
        };
        self.job_queue.insert(at, (set, res, bits, mask_path));
        self.pump_jobs();
    }

    /// Order of the background passes (lower runs first): the active set up to 1024, the other sets up to 1024,
    /// Height / Normal, then the sets at their own resolution (the active one first).
    fn job_priority(&self, set: usize, res: u32, bits: &[u32], is_mask: bool) -> u8 {
        if is_mask {
            return 0;
        }
        let active = set == self.active();
        let normal_only = !bits.is_empty() && bits.iter().all(|b| matches!(*b, 1 | 22));
        match (res > 1024, active, normal_only) {
            (false, true, false) => 0,
            (false, false, false) => 1,
            (false, _, true) => 2,
            (true, true, _) => 3,
            (true, false, _) => 4,
        }
    }

    /// Put the queue back in order after the active set changed.
    fn resort_jobs(&mut self) {
        let mut jobs: Vec<_> = std::mem::take(&mut self.job_queue).into_iter().collect();
        jobs.sort_by_key(|(s, r, b, mp)| self.job_priority(*s, *r, b, mp.is_some()));
        self.job_queue = jobs.into();
    }

    fn pump_jobs(&mut self) {
        // mask previews have their own worker: a long base composition never delays them
        if self.mask_pending == 0 {
            if let Some(i) = self.job_queue.iter().position(|j| j.3.is_some()) {
                if let Some(job) = self.job_queue.remove(i) {
                    self.mask_pending = 1;
                    self.spawn_job(job);
                }
            }
        }
        // Several sets compose at once: much of a job is serial (stroke replay, the external renderer's
        // processes), so a few of them keep the cores busy (a test vehicle's eight sets at full resolution: 145 s of
        // jobs one after the other, 117 s two at a time, 96 s three at a time on 12 threads). SHARD_JOBS=n.
        static MAX_JOBS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let max_jobs = *MAX_JOBS.get_or_init(|| {
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
            let default = if cores >= 8 { 3 } else { 2 };
            std::env::var("SHARD_JOBS").ok().and_then(|v| v.parse().ok()).unwrap_or(default).max(1)
        });
        while self.refine_pending < max_jobs {
            let busy = &self.running_sets;
            // A pass at the set's own resolution waits for the quick ones (<= 1024) of every set: run beside them it
            // took their cores (a 1024 pass after hiding a group went from 1.5 s to 13 s next to a 4K one).
            let quick_pending = self.running_res_quick > 0 || self.job_queue.iter().any(|j| j.3.is_none() && j.1 <= 1024);
            let Some(i) = self
                .job_queue
                .iter()
                .position(|j| j.3.is_none() && !busy.contains(&j.0) && (j.1 <= 1024 || (!quick_pending && !self.scene_hidden)))
            else {
                break;
            };
            let Some(job) = self.job_queue.remove(i) else { break };
            self.refine_pending += 1;
            self.running_sets.push(job.0);
            if job.1 <= 1024 {
                self.running_res_quick += 1;
            }
            self.running_res = job.1;
            self.spawn_job(job);
        }
    }

    /// Another project replaces this one: the queued passes go, and the passes still running (old set indices,
    /// another mesh) come back with a generation no set has any more, so their results are dropped. They still
    /// count as running until they end. (A queued pass for set 1 of one project ran on a one-set project and crashed.)
    fn forget_jobs(&mut self) {
        self.graph = graph::Graph::default();
        self.job_queue.clear();
        for g in &mut self.refine_gen {
            *g += 1 << 32;
        }
        self.mask_preview = None;
        self.mask_cache.clear();
    }

    fn spawn_job(&mut self, job: (usize, u32, Vec<u32>, Option<Vec<usize>>)) {
        let (set, res, bits, mask_path) = job;
        if set >= self.stacks.len() {
            // no such set (any more): drop the pass and free its slot
            if mask_path.is_some() {
                self.mask_pending = 0;
            } else {
                self.refine_pending = self.refine_pending.saturating_sub(1);
                self.running_sets.retain(|s| *s != set);
                if res <= 1024 {
                    self.running_res_quick = self.running_res_quick.saturating_sub(1);
                }
            }
            return;
        }
        let path = self.project_path.clone();
        let gen = self.refine_gen.get(set).copied().unwrap_or(0);
        let doc = doc_for(&self.stacks[set]);
        let urls = self.bake_urls.clone();
        let name = self.stacks[set].name.clone();
        let mesh = self.scene.mesh.clone();
        let tx = self.refine_tx.clone();
        let aspect = self.stroke_aspect;
        let layer_name = mask_path.as_ref().map(|p| layer_name_at(&self.stacks[set].layers, p));
        if mask_path.is_none() && !self.scene.texs.get(set).is_some_and(|t| t.shown) {
            self.status = format!("Composing '{name}' at {res}x{res} in the background...");
        }
        std::thread::spawn(move || {
            crate::lower_thread_priority();
            // the interface thread keeps its core: background work runs below normal priority
            crate::lower_thread_priority();
            if let (Some(mp), Some(ln)) = (mask_path, layer_name) {
                let t0 = std::time::Instant::now();
                let bitmaps = crate::bitmaps::ProjectBitmaps::open_or_detached(path.as_deref(), 1024);
                let t_open = t0.elapsed();
                let r = mask_job(&doc, bitmaps.as_ref(), &urls, &name, &mesh, set, &mp, res, aspect);
                if std::env::var_os("SHARD_TRACE").is_some() {
                    eprintln!("[mask job] {res}x{res}: open {:?}, eval {:?}", t_open, t0.elapsed() - t_open);
                }
                let (channels, info) = match r {
                    Some(m) => {
                        let img = shard_compose::Image { w: res, h: res, n: 1, data: m.values };
                        (vec![(2000u32, img)], Some((ln, m.notes, m.reliable)))
                    }
                    None => (Vec::new(), Some((ln, vec!["mask not found".to_string()], false))),
                };
                let _ = tx.send(JobResult { set, gen, res, channels, info, masks: Vec::new(), views: Vec::new(), inexact: 0 });
                crate::wake();
                return;
            }
            let t0 = std::time::Instant::now();
            let bitmaps = crate::bitmaps::ProjectBitmaps::open_or_detached(path.as_deref(), res.clamp(1024, 4096));
            let (c, masks) = compose_job_masks(&doc, bitmaps.as_ref(), &urls, &name, &mesh, set, &bits, res, aspect);
            if std::env::var_os("SHARD_TRACE").is_some() {
                eprintln!("[job] '{name}' {res}x{res} bits={bits:?}: {:.1}s", t0.elapsed().as_secs_f32());
            }
            // pad the island borders: bilinear/mip sampling at UV seams must not blend with the (arbitrary)
            // texels outside the islands, which shows up as dark cut lines along seams
            let cov = crate::export::coverage(&mesh, set, res, res);
            let iters = (res / 128).clamp(4, 16);
            let mut channels: Vec<(u32, shard_compose::Image)> = bits
                .iter()
                .filter(|b| !matches!(**b, 1 | 22))
                .filter_map(|b| {
                    c.channels.get(b).map(|i| {
                        let mut img = i.clone();
                        if img.w == res && img.h == res {
                            crate::export::dilate_f32(&mut img.data, img.n, &cov, res, res, iters);
                        }
                        (*b, img)
                    })
                })
                .collect();
            // the stack writes Height / Normal: the viewport normal map is the baked one with them combined
            if bits.iter().any(|b| matches!(*b, 1 | 22)) {
                let t1 = std::time::Instant::now();
                if let Some(mut n) = shard_engine::compose::assemble_job_normal(
                    bitmaps.as_ref(),
                    &urls,
                    &name,
                    res,
                    c.channels.get(&1),
                    c.channels.get(&22),
                    Some((&mesh, set)),
                ) {
                    // the outermost covered ring is blended with the background by the bake
                    let inner = crate::export::erode(&cov, res, res);
                    crate::export::dilate_f32(&mut n.data, n.n, &inner, res, res, iters);
                    channels.push((3000, n));
                }
                if std::env::var_os("SHARD_TRACE").is_some() {
                    eprintln!("[job] '{name}' normal assembled: {:.2}s", t1.elapsed().as_secs_f32());
                }
            }
            // the channel views (Base color, Roughness... in the viewport) show these, at the pass's own resolution
            let views: Vec<(u32, u32, u32, u8, Vec<u8>)> = bits
                .iter()
                .filter_map(|b| {
                    let img = channels.iter().find(|(k, _)| k == b).map(|(_, i)| i).or_else(|| c.channels.get(b))?;
                    let (w, h, comps, bytes) = quantise_view(img, matches!(*b, 0 | 4));
                    Some((*b, w, h, comps, bytes))
                })
                .collect();
            // the base colour reaches the viewport sRGB-encoded: done here, in parallel, not on the interface thread
            for (bit, img) in channels.iter_mut() {
                if *bit == 0 || *bit == 4 {
                    use rayon::prelude::*;
                    img.data.par_chunks_mut(8192).for_each(|c| c.iter_mut().for_each(|v| *v = shard_compose::linear_to_srgb(*v)));
                }
            }
            let inexact = c.unsupported.len() + c.approximated.len();
            let _ = tx.send(JobResult { set, gen, res, channels, info: None, masks, views, inexact });
            crate::wake();
        });
    }

    /// The set at its own resolution (the viewport's cap, see `view_res`) when it exceeds 1024: every channel.
    fn request_refine(&mut self, set: usize) {
        let size = self.scene.texs.get(set).map(|t| t.w).unwrap_or(0);
        let full = view_res(size);
        if full <= 1024 || self.refine_done.get(set).copied().unwrap_or(false) {
            return;
        }
        // only after the first (<= 1024) result of the set exists, and once per edit
        if self.scene.texs[set].has_image_base() && !self.job_queue.iter().any(|(s, r, _, mp)| *s == set && *r == full && mp.is_none()) {
            let bits = self.colour_bits(set);
            self.queue_compose(set, full, bits, false);
            if self.writes_normal(set) {
                self.queue_compose(set, full, vec![1, 22], false);
            }
        }
    }

    /// Write every mask of the active set as `<n>_<layer>.png` plus `index.txt` (diagnostic).
    pub fn dump_masks(&mut self, dir: &std::path::Path, res: u32) -> Result<usize, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let set = self.active();
        let st = &self.stacks[set];
        let doc = doc_for(st);
        let none = shard_compose::NoBitmaps;
        let provider: &dyn shard_compose::BitmapProvider = self.bitmaps.as_ref().map(|b| b as _).unwrap_or(&none);
        let no_maps = shard_compose::NoMaps;
        // the Substance engine like the app's own passes (SHARD_DUMP_APPROX=1: the native approximations)
        let exact = std::env::var_os("SHARD_DUMP_APPROX").is_none();
        let set_maps = self.bitmaps.as_ref().map(|b| SetMaps::new(b, &self.bake_urls, &st.name, exact, Some(&self.scene.mesh), set));
        let maps: &dyn shard_compose::MeshMaps = set_maps.as_ref().map(|m| m as _).unwrap_or(&no_maps);
        let raster = crate::strokes::SetStrokes::new(&self.scene.mesh, set, self.stroke_aspect);
        let strokes: Option<&dyn shard_compose::StrokeRaster> = Some(&raster);
        let colour = self.colours();
        let opts = shard_compose::Options { gpu: shard_engine::compose::gpu_compositor(), bitmaps: provider, maps, strokes, skip_unsupported: true, allow_approx: true, colour };
        let mut index = String::new();
        for (label, b) in [("AO", Bake::AmbientOcclusion), ("curvature", Bake::Curvature), ("normal", Bake::NormalBase)] {
            let url = find_bake_url(&self.bake_urls, &st.name, b).map(str::to_string);
            let loaded = self.bake_image(set, b).map(|i| (i.w, i.h, i.n));
            index.push_str(&format!("# bake {label}: url={url:?} loaded={loaded:?}
"));
        }
        index.push_str(&format!("# bake_urls={:?}
", self.bake_urls));
        let all = shard_compose::all_masks(&doc, res, res, &opts);
        for (n, (path, name, m)) in all.iter().enumerate() {
            let safe: String = name.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
            let mean = m.values.iter().sum::<f32>() / m.values.len().max(1) as f32;
            let rgba: Vec<u8> = m
                .values
                .iter()
                .flat_map(|v| {
                    let g = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    [g, g, g, 255]
                })
                .collect();
            let file = format!("{n:02}_{safe}.png");
            crate::paint::save_png(&dir.join(&file), res, res, &rgba)?;
            index.push_str(&format!(
                "{file}	path={path:?}	mean={mean:.3}	{}	{}
",
                if m.reliable { "exact-ish" } else { "NOT EXACT" },
                m.notes.join(" | ")
            ));
        }
        std::fs::write(dir.join("index.txt"), index).map_err(|e| e.to_string())?;
        Ok(all.len())
    }

    /// Open a mask for interactive painting and show it in the viewport.
    fn enter_mask_edit(&mut self, set: usize, path: Vec<usize>, res: u32, values: Vec<f32>) {
        trace_view("enter_mask_edit");
        let mut tex = crate::paint::PaintTexture::new(res, res);
        tex.set_base_image(res, res, 1, &values);
        let name = layer_name_at(&self.stacks[set].layers, &path);
        self.mask_edit = Some(MaskEdit {
            set,
            path,
            res,
            tex,
            keys: Vec::new(),
            started: std::time::Instant::now(),
            diameter: 0.02,
            camera: (glam::Vec3::ZERO, glam::Vec3::ZERO, 45.0),
            last_upload: std::time::Instant::now(),
            dirty: true,
        });
        self.upload_mask_view();
        self.status = format!("Mask of '{name}': paint with the brush (white adds, black removes). Alt+click the thumbnail to leave.");
    }

    /// Resolve the mask being edited and show it unlit (other sets dark).
    fn upload_mask_view(&mut self) {
        let Some(me) = self.mask_edit.as_mut() else { return };
        let mut images: Vec<(u32, u32, Vec<u8>)> = vec![(1, 1, vec![20, 20, 22, 255]); self.stacks.len()];
        images[me.set] = (me.res, me.res, me.tex.resolve_full());
        me.dirty = false;
        me.last_upload = std::time::Instant::now();
        self.render_cmds.push(RenderCmd::SetView(Some(images)));
    }

    /// Mouse down in the viewport (paint target = the open mask, else the texture set).
    pub fn paint_begin(&mut self, aspect: f32, vp: (f32, f32), ndc: glam::Vec2) -> Option<glam::Vec2> {
        if self.baking {
            self.begin_bake_stroke();
            return self.bake_stroke(aspect, vp, ndc, None);
        }
        if !self.can_paint() {
            self.status = "Select a paint layer or open a mask to paint".into();
            return None;
        }
        self.quick_note_stroke();
        let (cam, brush) = (&self.scene.cam, &self.scene.brush);
        let (o, d) = cam.ray(aspect, ndc);
        let diameter = match self.scene.hit(o, d) {
            _ if self.scene.flat.is_some() => {
                let f = self.scene.flat.unwrap();
                // the replay lays 2D marks at 0.7 of the stored size
                2.0 * brush.radius / ((f.max.x - f.min.x) * 0.5 * vp.0).max(1.0) / 0.7
            }
            Some(h) => {
                let dist = (h.point - cam.eye()).length();
                let world_per_px = 2.0 * (cam.fov.clamp(5.0, 120.0).to_radians() * 0.5).tan() * dist / vp.1.max(1.0);
                (2.0 * brush.radius * world_per_px).max(1e-4)
            }
            None => 0.02,
        };
        let eye_target = (cam.eye(), cam.target, cam.fov.clamp(5.0, 120.0));
        if self.mask_edit.is_none() {
            let set = self.active();
            self.layer_stroke = self.stacks[set]
                .selected
                .clone()
                .filter(|p| shard_model::edit::layer_at(&self.stacks[set].layers, p).is_some_and(is_paint_layer))
                .map(|path| LayerStroke { set, path, keys: Vec::new(), started: std::time::Instant::now(), diameter, camera: eye_target });
            let (layer, b, tool) = (self.layer_stroke.is_some(), &self.scene.brush, self.scene.tool);
            self.scene.live_color = !layer || b.color_on || tool == Tool::Eraser;
            self.scene.live_aux = layer && tool != Tool::Eraser && (b.roughness.is_some() || b.metallic.is_some());
            self.scene.live_height = layer && tool != Tool::Eraser && b.height.is_some();
            if !self.begin_pull(aspect, ndc) {
                self.layer_stroke = None;
                return None;
            }
            self.begin_stroke();
            if tool == Tool::PolyFill {
                self.poly_begin(aspect, ndc);
                return Some(ndc);
            }
            return self.paint_move(aspect, vp, ndc, None);
        }
        (self.scene.live_color, self.scene.live_aux, self.scene.live_height) = (true, false, false);
        if !self.begin_pull(aspect, ndc) {
            return None;
        }
        if self.scene.tool == Tool::PolyFill {
            self.poly_begin(aspect, ndc);
            return Some(ndc);
        }
        let me = self.mask_edit.as_mut().unwrap();
        me.tex.begin_stroke();
        me.keys.clear();
        me.started = std::time::Instant::now();
        me.diameter = diameter;
        me.camera = eye_target;
        self.paint_move(aspect, vp, ndc, None)
    }

    /// L: mirror symmetry on / off.
    pub fn toggle_symmetry(&mut self) {
        self.scene.symmetry = !self.scene.symmetry;
        self.status = if self.scene.symmetry { "Symmetry: mirror X" } else { "Symmetry off" }.into();
    }

    /// D: lazy mouse on / off.
    pub fn toggle_lazy(&mut self) {
        self.scene.lazy = !self.scene.lazy;
        self.status = if self.scene.lazy { format!("Lazy mouse: {:.0} px", self.scene.lazy_distance) } else { "Lazy mouse off".into() };
    }

    /// Shift + click: a straight stroke from where the last stroke ended (wherever the camera is now) to `to`;
    /// with `snap` (Ctrl + Shift) its angle on the screen goes by steps of 15 degrees. False when there is no
    /// last stroke or nothing can be painted (the click then starts an ordinary stroke).
    pub fn paint_line(&mut self, aspect: f32, vp: (f32, f32), to: glam::Vec2, snap: bool) -> bool {
        if !self.can_paint() {
            return false;
        }
        let from = match self.scene.flat {
            Some(f) => self.scene.last_flat.map(|uv| f.ndc(uv)),
            None => self.last_stroke_end.and_then(|end| {
                let c = self.scene.cam.view_proj(aspect) * end.extend(1.0);
                (c.w > 1e-6).then(|| glam::Vec2::new(c.x, c.y) / c.w)
            }),
        };
        let Some(from) = from else { return false };
        let mut to = to;
        if snap {
            let d = glam::Vec2::new((to.x - from.x) * aspect, to.y - from.y);
            let step = 15f32.to_radians();
            let a = (d.y.atan2(d.x) / step).round() * step;
            to = from + glam::Vec2::new(a.cos() / aspect, a.sin()) * d.length();
        }
        let lazy = std::mem::replace(&mut self.scene.lazy, false);
        let mut prev = self.paint_begin(aspect, vp, from);
        let n = (((to - from) * glam::Vec2::new(vp.0, vp.1) * 0.5).length() / 4.0).ceil().clamp(1.0, 512.0) as u32;
        for i in 1..=n {
            let q = from + (to - from) * (i as f32 / n as f32);
            prev = self.paint_move(aspect, vp, q, prev.or(Some(q)));
        }
        self.end_stroke();
        self.scene.lazy = lazy;
        true
    }

    /// Mouse move while painting.
    pub fn paint_move(
        &mut self,
        aspect: f32,
        vp: (f32, f32),
        ndc: glam::Vec2,
        prev: Option<glam::Vec2>,
    ) -> Option<glam::Vec2> {
        if self.baking {
            return self.bake_stroke(aspect, vp, ndc, prev);
        }
        if self.scene.tool == Tool::PolyFill {
            if prev.is_some() {
                self.poly_move(aspect, ndc);
            }
            return prev;
        }
        let ndc = if !self.scene.lazy || prev.is_none() {
            self.lazy_pos = Some(ndc);
            ndc
        } else {
            let px = glam::Vec2::new(vp.0 * 0.5, vp.1 * 0.5);
            let at = self.lazy_pos.unwrap_or(ndc);
            let d = (ndc - at) * px;
            let len = d.length();
            if len <= self.scene.lazy_distance {
                return prev;
            }
            let moved = at + d * (1.0 - self.scene.lazy_distance / len) / px;
            self.lazy_pos = Some(moved);
            moved
        };
        let Some(me) = self.mask_edit.as_mut() else {
            let Some(ls) = self.layer_stroke.as_mut() else { return None };
            let at = self.scene.flat.map_or(ndc - self.scene.cam.center, |f| f.uv(ndc));
            ls.keys.push((at.x, at.y, aspect, ls.started.elapsed().as_secs_f32(), self.scene.pressure));
            return self.scene.paint_stroke(aspect, vp, ndc, prev);
        };
        let set = me.set;
        // paint the mask texture through the regular projection brush
        if set < self.scene.texs.len() {
            std::mem::swap(&mut self.scene.texs[set], &mut me.tex);
            let r = self.scene.paint_stroke(aspect, vp, ndc, prev);
            std::mem::swap(&mut self.scene.texs[set], &mut me.tex);
            // recorded against a plain projection: remove the shift that centres the scene in the free area
            let at = self.scene.flat.map_or(ndc - self.scene.cam.center, |f| f.uv(ndc));
            me.keys.push((at.x, at.y, aspect, me.started.elapsed().as_secs_f32(), self.scene.pressure));
            me.dirty = true;
            let upload = me.last_upload.elapsed().as_millis() > 40;
            if upload {
                self.upload_mask_view();
            }
            return r;
        }
        None
    }

    /// Mouse up on a paint layer: the stroke joins the layer's last action when the brush is the same (one action
    /// per brush and material, like the reference's stacks), else a new action; the live preview stays until the
    /// composition with the stroke arrives.
    fn finish_layer_stroke(&mut self, ls: LayerStroke, pull: Option<shard_model::Pull>) {
        use shard_model::PaintAction;
        if ls.keys.is_empty() {
            return;
        }
        let stroke = if self.scene.flat.is_some() { flat_stroke(&ls.keys) } else { recorded_stroke(&ls.keys, ls.camera, self.stroke_aspect, self.scene.symmetry) };
        let brush = self.scene.brush;
        let mbrush = recorded_brush(ls.diameter, &brush);
        let eraser = self.scene.tool == Tool::Eraser;
        let color = if eraser { Vec::new() } else { brush_values(&brush, &self.colours()) };
        let gen = self.refine_gen.get(ls.set).copied().unwrap_or(0);
        let Some(l) = shard_model::edit::layer_at_mut(&mut self.stacks[ls.set].layers, &ls.path) else { return };
        let same = |a: &PaintAction| a.hits.is_empty() && a.pull == pull && a.brush == mbrush && a.color == color && a.opacity == brush.opacity;
        let joined = match l.content.last_mut().map(|e| &mut e.kind) {
            Some(EffectKind::Paint(a)) if !eraser && pull.is_none() && (a.is_blank() || same(a)) => {
                if a.is_blank() {
                    a.brush = mbrush.clone();
                    a.color = color.clone();
                    a.opacity = brush.opacity;
                }
                let mut v = a.strokes.to_vec();
                v.push(stroke.clone());
                a.strokes = v.into();
                true
            }
            Some(EffectKind::Smudge(a)) if pull.is_some() && same(a) => {
                let mut v = a.strokes.to_vec();
                v.push(stroke.clone());
                a.strokes = v.into();
                true
            }
            Some(EffectKind::Eraser(a)) if eraser && same(a) => {
                let mut v = a.strokes.to_vec();
                v.push(stroke.clone());
                a.strokes = v.into();
                true
            }
            _ => false,
        };
        if !joined {
            let action = PaintAction { brush: mbrush, opacity: brush.opacity, color, strokes: vec![stroke].into(), pull, ..Default::default() };
            l.content.push(Effect {
                uid: shard_model::next_uid(),
                visible: true,
                channels: ChannelSet(u128::MAX),
                label: None,
                blend: vec![],
                kind: if eraser { EffectKind::Eraser(action) } else if pull.is_some() { EffectKind::Smudge(action) } else { EffectKind::Paint(action) },
            });
        }
        self.overlay_clear.insert(ls.set, gen);
        self.mark_recompose();
    }

    /// Mouse up: keep the stroke as a paint effect of the layer's mask and recompose.
    fn finish_mask_stroke(&mut self, pull: Option<shard_model::Pull>) {
        if let Some(me) = self.mask_edit.as_mut() {
            let _ = me.tex.end_stroke();
        }
        use shard_model::{ChannelSet, PaintAction, Source};
        let (aspect_est, brush, tool) = (self.stroke_aspect, self.scene.brush, self.scene.tool);
        let Some(me) = self.mask_edit.as_mut() else { return };
        if me.dirty {
            // final image of the stroke
        }
        if me.keys.is_empty() {
            return;
        }
        let stroke = if self.scene.flat.is_some() { flat_stroke(&me.keys) } else { recorded_stroke(&me.keys, me.camera, aspect_est, self.scene.symmetry) };
        let value = (0.299 * brush.color[0] + 0.587 * brush.color[1] + 0.114 * brush.color[2]).clamp(0.0, 1.0);
        let action = PaintAction {
            brush: recorded_brush(me.diameter, &brush),
            opacity: brush.opacity,
            color: vec![Source::Uniform { channels: ChannelSet(0), color: Some([value; 3]), opacity: 1.0 }],
            strokes: vec![stroke].into(),
            pull,
            ..Default::default()
        };
        let kind = if tool == Tool::Eraser { EffectKind::Eraser(action) } else if pull.is_some() { EffectKind::Smudge(action) } else { EffectKind::Paint(action) };
        let (set, path) = (me.set, me.path.clone());
        me.keys.clear();
        // append to the mask of the layer
        let mut layers = &mut self.stacks[set].layers;
        let mut target: Option<&mut Layer> = None;
        for (k, &i) in path.iter().enumerate() {
            let Some(l) = layers.get_mut(i) else { return };
            if k + 1 == path.len() {
                target = Some(l);
                break;
            }
            layers = &mut l.children;
        }
        if let Some(l) = target {
            if let Some(m) = l.mask.as_mut() {
                m.effects.push(Effect {
                    uid: 0,
                    visible: true,
                    channels: ChannelSet(u128::MAX),
                    label: None,
                    blend: Vec::new(),
                    kind,
                });
                self.mark_recompose();
            }
        }
        self.upload_mask_view();
    }

    /// Path of the first layer called `name` in the active set (diagnostics).
    pub fn find_layer_path(&self, name: &str) -> Option<Vec<usize>> {
        fn walk(ls: &[Layer], name: &str, path: &mut Vec<usize>) -> bool {
            for (i, l) in ls.iter().enumerate() {
                path.push(i);
                if l.name == name || walk(&l.children, name, path) {
                    return true;
                }
                path.pop();
            }
            false
        }
        let mut p = Vec::new();
        walk(&self.stacks[self.active()].layers, name, &mut p).then_some(p)
    }

    /// Diagnostic: open the mask of `name`, paint a white stroke across it and recompose.
    pub fn simulate_mask_paint(&mut self, name: &str) -> Result<(), String> {
        let path = self.find_layer_path(name).ok_or("layer not found")?;
        self.wait_jobs();
        self.toggle_mask_preview(path);
        self.wait_jobs();
        if self.mask_edit.is_none() {
            return Err("mask could not be opened".into());
        }
        self.scene.brush.color = [1.0, 1.0, 1.0];
        self.scene.brush.radius = 40.0;
        let (aspect, vp) = (1.5f32, (900.0f32, 600.0f32));
        let mut prev = self.paint_begin(aspect, vp, glam::Vec2::new(-0.3, 0.0));
        for i in 1..=40 {
            let t = i as f32;
            prev = self.paint_move(aspect, vp, glam::Vec2::new(-0.3 + 0.015 * t, 0.2 * (t * 0.2).sin()), prev);
        }
        self.end_stroke();
        self.do_recompose(Some(self.active()));
        self.wait_jobs();
        Ok(())
    }

    /// Diagnostic: open the mask of `name`, hide each of its effects in turn and report mean value and time.
    pub fn simulate_effect_toggle(&mut self, name: &str) -> Result<(), String> {
        let path = self.find_layer_path(name).ok_or("layer not found")?;
        let set = self.active();
        let mean = |me: &Option<MaskEdit>| -> f32 {
            me.as_ref().map(|m| {
                let v = m.tex.resolve_full();
                v.chunks_exact(4).map(|p| p[0] as f32 / 255.0).sum::<f32>() / (v.len() / 4).max(1) as f32
            }).unwrap_or(-1.0)
        };
        let t = std::time::Instant::now();
        self.toggle_mask_preview(path.clone());
        self.wait_mask();
        println!("open mask: mean={:.4} in {:?}", mean(&self.mask_edit), t.elapsed());
        let n = layer_at_mut(&mut self.stacks[set].layers, &path)
            .and_then(|l| l.mask.as_ref())
            .map(|m| m.effects.len())
            .unwrap_or(0);
        for pos in 0..n {
            let label = {
                let e = &mut layer_at_mut(&mut self.stacks[set].layers, &path).unwrap().mask.as_mut().unwrap().effects[pos];
                e.visible = false;
                effect_label(e)
            };
            let t = std::time::Instant::now();
            self.mask_reeval = true;
            self.do_recompose(Some(set));
            self.wait_mask();
            println!("hide #{pos} '{label}': mean={:.4} in {:?}", mean(&self.mask_edit), t.elapsed());
            layer_at_mut(&mut self.stacks[set].layers, &path).unwrap().mask.as_mut().unwrap().effects[pos].visible = true;
        }
        Ok(())
    }

    /// Alt+click on a mask thumbnail: show that layer's mask in the viewport (again: back to the material).
    pub fn toggle_mask_preview(&mut self, path: Vec<usize>) {
        let set = self.active();
        if self.mask_preview.as_ref() == Some(&(set, path.clone())) {
            self.mask_preview = None;
            self.mask_edit = None;
            self.set_view(self.view);
            if self.defer_base {
                self.defer_base = false;
                self.do_recompose(None);
            }
            self.status = "Mask editing off".into();
            return;
        }
        self.mask_preview = Some((set, path.clone()));
        let res = self.scene.texs.get(set).map(|t| t.w.clamp(64, 1024)).unwrap_or(512);
        if let Some((cached, vals)) = self.mask_cache.get(&(set, path.clone())) {
            // already evaluated by the background composition: instant, then refined when it is coarser than
            // the set (the result of that job replaces this picture)
            let data: Vec<f32> = vals.iter().map(|v| *v as f32 / 255.0).collect();
            let cached = *cached;
            self.enter_mask_edit(set, path.clone(), cached, data);
            let want = self.scene.texs.get(set).map(|t| view_res(t.w)).unwrap_or(512);
            if cached < want {
                // the 1K pass first when the cache is coarser than that; its result chains to the set's size
                self.queue_job(set, if cached < res { res } else { want }, vec![2000], false, Some(path));
            }
            return;
        }
        self.status = "Evaluating mask...".into();
        self.queue_job(set, res, vec![2000], false, Some(path));
    }

    /// Block until the mask preview jobs are done (base compositions may still run).
    fn wait_mask(&mut self) {
        let t = std::time::Instant::now();
        loop {
            self.poll_refine();
            if (self.mask_pending == 0 && !self.job_queue.iter().any(|j| j.3.is_some())) || t.elapsed().as_secs() > 120 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Apply what the background compositions finished so far (headless runs).
    pub fn poll_jobs_once(&mut self) {
        self.poll_refine();
    }

    /// Block until every queued background composition has been applied (headless runs).
    pub fn wait_jobs(&mut self) {
        let t = std::time::Instant::now();
        loop {
            self.poll_refine();
            if (self.refine_pending == 0 && self.mask_pending == 0 && self.job_queue.is_empty()) || t.elapsed().as_secs() > 300 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }

    /// Keep the pictures of the layers panel up to date: a quick pass with the built-in approximations, then
    /// (once nothing else is running) one with the exact Substance engine. Runs on a worker thread, only while
    /// the panel is on screen and no composition is pending.
    fn pump_thumbs(&mut self, ctx: &egui::Context) {
        while let Ok(r) = self.thumb_rx.try_recv() {
            self.thumb_busy = false;
            let (set, _, _, _) = r.sig;
            let keep: std::collections::HashSet<(u64, bool)> = r.items.iter().map(|t| (t.uid, t.mask)).collect();
            self.thumb_tex.retain(|k, _| k.0 != set || keep.contains(&(k.1, k.2)));
            for t in r.items {
                let img = egui::ColorImage::from_rgba_unmultiplied([t.size as usize; 2], &t.rgba);
                let tex = ctx.load_texture(format!("thumb-{set}-{}-{}", t.uid, t.mask), img, egui::TextureOptions::LINEAR);
                self.thumb_tex.insert((set, t.uid, t.mask), tex);
            }
            self.thumb_done = Some(r.sig);
        }
        if self.thumb_busy || self.thumbs_wanted.elapsed().as_millis() > 800 {
            return;
        }
        let short_pass = |r: u32| r <= 1024;
        if (self.refine_pending != 0 && short_pass(self.running_res))
            || self.mask_pending != 0
            || self.job_queue.iter().any(|(_, r, _, _)| short_pass(*r))
            || self.mask_edit.is_some()
        {
            return;
        }
        let set = self.active();
        let Some(stack) = self.stacks.get(set) else { return };
        if stack.layers.is_empty() {
            return;
        }
        let gen = self.refine_gen.get(set).copied().unwrap_or(0);
        let bit = self.active_channel;
        let exact = match self.thumb_done {
            Some((s, g, b, e)) if (s, g, b) == (set, gen, bit) => {
                if e || shard_engine::oracle::installed_path().is_none() || self.config.substance_engine_off {
                    return; // up to date
                }
                true
            }
            _ => false,
        };
        let doc = doc_for(stack);
        let (urls, name, mesh, aspect) = (self.bake_urls.clone(), stack.name.clone(), self.scene.mesh.clone(), self.stroke_aspect);
        let path = self.project_path.clone();
        let (tx, sig) = (self.thumb_tx.clone(), (set, gen, bit, exact));
        self.thumb_busy = true;
        std::thread::spawn(move || {
            crate::lower_thread_priority();
            let bitmaps = crate::bitmaps::ProjectBitmaps::open_or_detached(path.as_deref(), 1024);
            let t0 = std::time::Instant::now();
            let items = shard_engine::compose::thumbs_job(&doc, bitmaps.as_ref(), &urls, &name, &mesh, set, bit, 128, aspect, exact);
            if std::env::var_os("SHARD_TRACE").is_some() {
                eprintln!("[thumbs] '{name}' bit {bit} exact={exact}: {} pictures in {:.1}s", items.len(), t0.elapsed().as_secs_f32());
            }
            let _ = tx.send(ThumbResult { sig, items });
            crate::wake();
        });
    }

    /// Bits of the texture sets whose base composition is queued or running (the viewport stripes them).
    /// Mask previews and the passes past the first full one do not count.
    /// Show only the selected texture set, or everything again (Alt+Q / the isolate button).
    pub fn toggle_isolate(&mut self) {
        self.scene.isolated = match self.scene.isolated {
            Some(_) => None,
            None => Some(self.active()),
        };
        self.status = match self.scene.isolated {
            Some(i) => format!("Isolated texture set {i} (Alt+Q to restore)"),
            None => "Isolate off".to_string(),
        };
    }

    pub fn loading_sets(&self) -> u32 {
        if std::env::var_os("SHARD_NO_LOADING_STRIPES").is_some() {
            return 0;
        }
        // a set that already shows a composition is only being updated or refined: not loading
        let fresh = |s: usize| !self.scene.texs.get(s).is_some_and(|t| t.shown);
        let mut m = 0u32;
        for &s in self.running_sets.iter().chain(self.job_queue.iter().filter(|j| j.3.is_none()).map(|j| &j.0)) {
            if fresh(s) {
                m |= 1u32.checked_shl(s as u32).unwrap_or(0);
            }
        }
        // a set showing Painter's own picture is not loading (its passes only feed the thumbnails and masks)
        for s in self.cache_shown.keys() {
            m &= !1u32.checked_shl(*s as u32).unwrap_or(0);
        }
        m
    }

    /// The pictures of the layers panel match the current stack (diagnostics and `--shot` wait for this).
    pub fn thumbs_settled(&self) -> bool {
        if self.thumb_busy || (self.material && !self.graph.settled()) {
            return false;
        }
        // HDRI previews asked for by the shading menu and not in yet
        if self.hdri_thumbs.values().any(|t| t.is_none()) && self.hdri_thumb_tx.is_some() {
            return false;
        }
        // nothing to wait for while the layers panel is not on screen (no pictures are made then)
        if self.thumbs_wanted.elapsed().as_millis() > 800 {
            return true;
        }
        let set = self.active();
        if self.stacks.get(set).is_none_or(|s| s.layers.is_empty()) {
            return true;
        }
        let gen = self.refine_gen.get(set).copied().unwrap_or(0);
        let exact_possible = shard_engine::oracle::installed_path().is_some() && !self.config.substance_engine_off;
        matches!(self.thumb_done, Some((s, g, b, e)) if (s, g, b) == (set, gen, self.active_channel) && (e || !exact_possible))
    }

    /// The "Open" file dialog on a thread of its own: the interface keeps drawing while Windows lists the folder
    /// (a big Downloads folder stayed on "Working on it..." with the dialog run inside a frame).
    /// File > Import mesh (and the start screen's 3D texturing card): pick an OBJ and load it.
    fn import_mesh_dialog(&mut self) {
        if let Some(p) = rfd::FileDialog::new().add_filter("Mesh", &shard_engine::mesh_import::EXTENSIONS).pick_file() {
            self.scene.split_uv_tiles = true;
            self.status = match self.scene.load_mesh(&p) {
                Ok(()) => {
                    self.mesh_imported();
                    self.config.note_recent(&p);
                    self.config.save();
                    format!("Loaded mesh {}", p.display())
                }
                Err(e) => format!("Mesh load failed: {e}"),
            };
        }
    }

    fn open_dialog(&mut self) {
        if self.open_dialog_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .add_filter("Projects", &["shard", "pigma", "spp", "spsm", "spmsk", "sppr", "spt"])
                .pick_file();
            let _ = tx.send(picked);
            crate::wake();
        });
        self.open_dialog_rx = Some(rx);
    }

    fn poll_open_dialog(&mut self) {
        let Some(rx) = &self.open_dialog_rx else { return };
        match rx.try_recv() {
            Ok(picked) => {
                self.open_dialog_rx = None;
                if let Some(p) = picked {
                    self.request_open(p);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.open_dialog_rx = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Upload the Painter cache of the sets that arrived (only for a stack not edited since the file was opened).
    fn poll_painter_cache(&mut self) {
        let Some(rx) = &self.cache_rx else { return };
        let mut loads = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(l) => loads.push(l),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.cache_rx = None;
                    break;
                }
            }
        }
        for l in loads {
            if self.refine_gen.get(l.set).copied().unwrap_or(0) != l.gen || l.set >= self.scene.texs.len() {
                continue; // edited meanwhile: our composition is the truth now
            }
            // a cache without the base colour (a test munition keeps only Height / Normal / AO there) is not the
            // picture of the set: our composition shows it whole
            let Some(rgb) = &l.base else { continue };
            self.scene.texs[l.set].set_base_rgb8(l.res, l.res, rgb.clone());
            self.scene.texs[l.set].shown = true;
            if let (Some(r), Some(m)) = (&l.rough, &l.metal) {
                self.push_aux(l.set, &AuxSource::Maps(r.clone(), m.clone()));
            }
            if let Some((side, e)) = &l.emissive {
                let rgba: Vec<u8> = e.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
                self.emissive_sent.insert(l.set);
                self.render_cmds.push(RenderCmd::SetEmissive(l.set, *side, *side, rgba));
            }
            if let Some(n) = &l.normal {
                let side = ((n.len() / 4) as f32).sqrt() as u32;
                self.normal_sent.insert(l.set);
                self.stack_normal.insert(l.set);
                self.send_normal(l.set, side, side, n.clone());
            }
            self.cache_shown.insert(l.set, l.gen);
            // The passes queued for the picture are not needed while Painter's is shown: the set's own resolution
            // and the Height / Normal ones only fed the viewport (a test pistol: 90 s + 83 s at 4K). The first colour
            // pass (<= 1024) stays for the thumbnails, masks and channel views; an edit queues everything again.
            // SHARD_CACHE_KEEP_PASSES=1 keeps them.
            if std::env::var_os("SHARD_CACHE_KEEP_PASSES").is_none() {
                let set = l.set;
                // (the 1024 passes, Height / Normal included, stay: they are the reference edits are measured from)
                self.job_queue.retain(|(s, r, _, mp)| !(*s == set && mp.is_none() && *r > 1024));
            }
            if self.refine_done.len() <= l.set {
                self.refine_done.resize(l.set + 1, false);
            }
            self.refine_done[l.set] = true;
            self.status = format!("Showing the project's saved textures ({} set(s)); edits recompose", self.cache_shown.len());
        }
    }

    fn poll_refine(&mut self) {
        self.poll_open_dialog();
        self.poll_painter_cache();
        while let Ok(r) = self.refine_rx.try_recv() {
            if r.info.is_some() {
                self.mask_pending = 0;
            } else {
                self.refine_pending = self.refine_pending.saturating_sub(1);
                self.running_sets.retain(|s| *s != r.set);
                if r.res <= 1024 {
                    self.running_res_quick = self.running_res_quick.saturating_sub(1);
                }
                if self.refine_pending == 0 {
                    self.running_res = 0;
                }
            }
            if let Some((name, notes, reliable)) = r.info.clone() {
                // mask preview: still wanted?
                if self.mask_preview.as_ref().map(|(s, _)| *s) == Some(r.set) {
                    if let Some((_, img)) = r.channels.into_iter().find(|(b, _)| *b == 2000) {
                        if let Some((set, path)) = self.mask_preview.clone() {
                            let shown = img.w;
                            self.enter_mask_edit(set, path.clone(), img.w, img.data);
                            // a set bigger than 1K shows its mask at the set's own resolution once the 1K
                            // pass (the debounced full one) is in
                            let want = self.scene.texs.get(set).map(|t| t.w.clamp(64, 2048)).unwrap_or(512);
                            if shown >= 1024 && shown < want {
                                self.queue_job(set, want, vec![2000], false, Some(path));
                            }
                        }
                    }
                    if self.status.starts_with("Evaluating mask") {
                        self.status = if reliable {
                            format!("Mask of '{name}'")
                        } else {
                            format!("Mask of '{name}' (not exact: {})", notes.join("; "))
                        };
                    }
                }
                continue;
            }
            if self.refine_gen.get(r.set).copied() != Some(r.gen) {
                continue; // an edit happened meanwhile; its own job is queued
            }
            if !r.masks.is_empty() {
                self.mask_cache.retain(|(s, _), _| *s != r.set);
                for (path, res, vals) in r.masks {
                    self.mask_cache.insert((r.set, path), (res, vals));
                }
            }
            let size = self.scene.texs.get(r.set).map(|t| t.w).unwrap_or(0);
            for (bit, w, h, comps, bytes) in r.views {
                let better = self.view_cache.get(&(r.set, bit)).is_none_or(|e| e.0 <= r.res);
                if better {
                    self.view_cache.insert((r.set, bit), (r.res, w, h, comps, bytes));
                    if matches!(self.view, ViewKind::Channel(b) if b == bit) {
                        self.view_dirty = true;
                    }
                }
            }
            // the set shows Painter's own picture of this very stack: keep it (thumbnails, masks and channel views
            // above still come from our composition)
            if self.cache_shown.get(&r.set) == Some(&r.gen) {
                continue;
            }
            self.cache_shown.remove(&r.set);
            let mut maps: (Option<shard_compose::Image>, Option<shard_compose::Image>) = (None, None);
            let mut stack_normal: Option<shard_compose::Image> = None;
            // a result without the latest stroke (or arriving during one) would wipe the relief / roughness the
            // stroke shows live: the result that includes it follows
            let behind_live = self.layer_stroke.as_ref().is_some_and(|l| l.set == r.set)
                || self.overlay_clear.get(&r.set).is_some_and(|g| r.gen <= *g);
            for (bit, img) in r.channels {
                // jobs of one edit finish out of order (a 2048 refine overtakes the 1024 pass): never
                // replace a better image of the same edit with a coarser one
                let prev = self.applied_res.get(&(r.set, bit)).copied();
                if prev.is_some_and(|(g, rs)| g == r.gen && r.res < rs) {
                    continue;
                }
                self.applied_res.insert((r.set, bit), (r.gen, r.res));
                match bit {
                    0 => {
                        if let Some(t) = self.scene.texs.get_mut(r.set) {
                            // already sRGB-encoded by the worker
                            t.set_base_image(img.w, img.h, img.n, &img.data);
                            t.shown = true;
                            if self.overlay_clear.get(&r.set).is_some_and(|g| r.gen > *g) {
                                self.overlay_clear.remove(&r.set);
                                t.clear_paint();
                            }
                        }
                    }
                    4 => {
                        // already sRGB-encoded by the worker
                        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let rgba: Vec<u8> =
                            img.data.chunks_exact(img.n).flat_map(|p| [q(p[0]), q(p[1.min(img.n - 1)]), q(p[2.min(img.n - 1)]), 255]).collect();
                        self.emissive_sent.insert(r.set);
                        self.render_cmds.push(RenderCmd::SetEmissive(r.set, img.w, img.h, rgba));
                    }
                    7 => maps.0 = Some(img),
                    13 => maps.1 = Some(img),
                    3000 => stack_normal = Some(img),
                    1 if !behind_live => {
                        if let Some(t) = self.scene.texs.get_mut(r.set) {
                            t.keep_height(img.w, img.h, img.data.iter().step_by(img.n).copied().collect());
                        }
                    }
                    _ => {}
                }
            }
            if let Some(n) = stack_normal.filter(|_| !behind_live) {
                // baked normal combined with the stack's Height / Normal channels
                let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let mut rgba = Vec::with_capacity((n.w * n.h * 4) as usize);
                for p in n.data.chunks_exact(n.n) {
                    rgba.extend_from_slice(&[q(p[0]), q(p[1.min(n.n - 1)]), q(p[2.min(n.n - 1)]), 255]);
                }
                self.normal_sent.insert(r.set);
                self.stack_normal.insert(r.set);
                self.send_normal(r.set, n.w, n.h, rgba);
            }
            if let (Some(rough), Some(metal), false) = (maps.0, maps.1, behind_live) {
                self.push_aux(r.set, &AuxSource::Maps(rough, metal));
            }
            if self.refine_done.len() <= r.set {
                self.refine_done.resize(r.set + 1, false);
            }
            let want = view_res(size);
            if r.res >= want || want <= 1024 {
                self.refine_done[r.set] = true;
            }
            if self.status.starts_with("Composing") {
                self.status = format!("Composed {}x{}", r.res, r.res);
            }
            if r.set == self.active() {
                let noted = (self.stacks[r.set].name.clone(), r.inexact);
                if r.inexact > 0 && self.unsupported_noted.as_ref() != Some(&noted) {
                    self.status = format!("{}: {} construct(s) not evaluated exactly; procedurals are approximated", noted.0, r.inexact);
                }
                self.unsupported_noted = Some(noted);
            }
            if r.res >= 1024 && r.res < want && r.set == self.active() {
                self.request_refine(r.set);
            }
        }
        self.pump_jobs();
        if let Some(t) = self.mask_full_due {
            if std::time::Instant::now() >= t && self.mask_pending == 0 {
                self.mask_full_due = None;
                if let Some((set, path)) = self.mask_preview.clone() {
                    let full = self.scene.texs.get(set).map(|t| t.w.clamp(64, 1024)).unwrap_or(512);
                    self.queue_job(set, full, vec![2000], false, Some(path));
                }
            }
        }
        if self.defer_base
            && self.mask_full_due.is_none()
            && self.refine_pending == 0
            && self.mask_pending == 0
            && self.last_mask_change.elapsed().as_millis() > 1500
        {
            self.defer_base = false;
            self.force_base = true;
            self.do_recompose(None);
            self.force_base = false;
        }
        if self.view_dirty && self.mask_edit.is_none() && self.last_view_refresh.elapsed().as_millis() > 500 {
            self.view_dirty = false;
            if matches!(self.view, ViewKind::Channel(_)) {
                self.refresh_view();
            }
        }
        // switching to another texture set refines it on demand
        let a = self.active();
        if self.last_refine_check != a {
            self.last_refine_check = a;
            self.resort_jobs();
            self.request_refine(a);
        }
        self.autosave_tick();
    }

    /// Resource URL of `bake` for texture set `set`, matched by the set (material) name.
    fn bake_url(&self, set: usize, bake: Bake) -> Option<&str> {
        find_bake_url(&self.bake_urls, &self.stacks.get(set)?.name, bake)
    }

    pub(crate) fn bake_image(&self, set: usize, bake: Bake) -> Option<std::sync::Arc<shard_compose::Image>> {
        use shard_compose::BitmapProvider;
        let url = self.bake_url(set, bake)?;
        self.bitmaps.as_ref()?.bitmap(url)
    }

    /// Was the baked normal map made against the geometric face normals (strong tangent-space tilt on
    /// triangles whose authored vertex normals deviate) or against the smooth vertex normals (nearly flat
    /// there)? `None` when the mesh has too few deviating triangles to tell.
    fn bake_used_face_normals(&self, set: usize, map: &shard_compose::Image) -> Option<bool> {
        let m = &self.scene.mesh;
        let (mut count, mut tilt) = (0u32, 0.0f32);
        for (t, tri) in m.indices.chunks_exact(3).enumerate() {
            if m.tri_mat.get(t).copied() != Some(set as u32) {
                continue;
            }
            let v: [&crate::mesh::Vertex; 3] = [&m.vertices[tri[0] as usize], &m.vertices[tri[1] as usize], &m.vertices[tri[2] as usize]];
            let p: [glam::Vec3; 3] = [v[0].pos.into(), v[1].pos.into(), v[2].pos.into()];
            let fnr = (p[1] - p[0]).cross(p[2] - p[0]).normalize_or_zero();
            if fnr == glam::Vec3::ZERO {
                continue;
            }
            let avg = (glam::Vec3::from(v[0].normal) + glam::Vec3::from(v[1].normal) + glam::Vec3::from(v[2].normal)).normalize_or_zero();
            let fnr = if fnr.dot(avg) < 0.0 { -fnr } else { fnr };
            let dev = v.iter().map(|x| glam::Vec3::from(x.normal).normalize_or_zero().dot(fnr)).fold(1.0f32, f32::min);
            if dev > 0.99 {
                continue; // vertex normals agree with the face: says nothing
            }
            let uv = [(v[0].uv[0] + v[1].uv[0] + v[2].uv[0]) / 3.0, (v[0].uv[1] + v[1].uv[1] + v[2].uv[1]) / 3.0];
            let (x, y) = (
                ((uv[0] * map.w as f32) as i64).clamp(0, map.w as i64 - 1) as u32,
                (((1.0 - uv[1]) * map.h as f32) as i64).clamp(0, map.h as i64 - 1) as u32,
            );
            let px = map.pixel(x, y);
            let (nx, ny) = (px[0] * 2.0 - 1.0, px[1.min(map.n - 1)] * 2.0 - 1.0);
            tilt += (nx * nx + ny * ny).sqrt();
            count += 1;
        }
        if std::env::var_os("SHARD_NORMAL_PROBE").is_some() {
            // which tangent-frame convention turns the baked map back into the face normal on flat faces
            // whose vertex normals deviate? (stored tangents; centroid sample, all deviating triangles)
            let mut sums = [0.0f64; 8];
            let mut cnt = 0u32;
            for (t, tri) in m.indices.chunks_exact(3).enumerate() {
                if m.tri_mat.get(t).copied() != Some(set as u32) {
                    continue;
                }
                let v: [&crate::mesh::Vertex; 3] = [&m.vertices[tri[0] as usize], &m.vertices[tri[1] as usize], &m.vertices[tri[2] as usize]];
                let p: [glam::Vec3; 3] = [v[0].pos.into(), v[1].pos.into(), v[2].pos.into()];
                let fnr = (p[1] - p[0]).cross(p[2] - p[0]).normalize_or_zero();
                if fnr == glam::Vec3::ZERO || v[0].tangent == [0.0; 3] {
                    continue;
                }
                let avg = (glam::Vec3::from(v[0].normal) + glam::Vec3::from(v[1].normal) + glam::Vec3::from(v[2].normal)).normalize_or_zero();
                let fnr = if fnr.dot(avg) < 0.0 { -fnr } else { fnr };
                let dev = v.iter().map(|x| glam::Vec3::from(x.normal).normalize_or_zero().dot(fnr)).fold(1.0f32, f32::min);
                if dev > 0.96 {
                    continue; // only triangles whose vertex normals clearly leave the face
                }
                let third = 1.0 / 3.0;
                let nrm = ((glam::Vec3::from(v[0].normal) + glam::Vec3::from(v[1].normal) + glam::Vec3::from(v[2].normal)) * third).normalize_or_zero();
                let tg = ((glam::Vec3::from(v[0].tangent) + glam::Vec3::from(v[1].tangent) + glam::Vec3::from(v[2].tangent)) * third).normalize_or_zero();
                let bt = ((glam::Vec3::from(v[0].bitangent) + glam::Vec3::from(v[1].bitangent) + glam::Vec3::from(v[2].bitangent)) * third).normalize_or_zero();
                let uv = [(v[0].uv[0] + v[1].uv[0] + v[2].uv[0]) * third, (v[0].uv[1] + v[1].uv[1] + v[2].uv[1]) * third];
                let (x, y) = (
                    ((uv[0] * map.w as f32) as i64).clamp(0, map.w as i64 - 1) as u32,
                    (((1.0 - uv[1]) * map.h as f32) as i64).clamp(0, map.h as i64 - 1) as u32,
                );
                let px = map.pixel(x, y);
                let (nx, ny, nz) = (px[0] * 2.0 - 1.0, px[1.min(map.n - 1)] * 2.0 - 1.0, px[2.min(map.n - 1)] * 2.0 - 1.0);
                for (k, (sx, sy)) in [(1.0f32, 1.0f32), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)].into_iter().enumerate() {
                    let w = (tg * (nx * sx) + bt * (ny * sy) + nrm * nz.max(0.05)).normalize_or_zero();
                    sums[k] += w.dot(fnr).clamp(-1.0, 1.0).acos() as f64;
                    // swapped roles of the two tilt components
                    let w2 = (tg * (ny * sx) + bt * (nx * sy) + nrm * nz.max(0.05)).normalize_or_zero();
                    sums[k + 4] += w2.dot(fnr).clamp(-1.0, 1.0).acos() as f64;
                }
                cnt += 1;
            }
            if cnt > 0 {
                let deg = |s: f64| (s / cnt as f64).to_degrees();
                eprintln!(
                    "[normal probe] set {set}: {cnt} deviating triangles; mean angle(world normal, face normal): x+y+ {:.1}, x+y- {:.1}, x-y+ {:.1}, x-y- {:.1} | swapped: {:.1}, {:.1}, {:.1}, {:.1}",
                    deg(sums[0]), deg(sums[1]), deg(sums[2]), deg(sums[3]), deg(sums[4]), deg(sums[5]), deg(sums[6]), deg(sums[7])
                );
            }
        }
        if count < 12 {
            return None;
        }
        let mean = tilt / count as f32;
        if std::env::var_os("SHARD_TRACE").is_some() {
            eprintln!("[normals] set {set}: {count} triangles with deviating vertex normals, mean map tilt {mean:.3}");
        }
        // a clear signal only: smooth-bake maps on curved hulls sit around 0.1 (a test vehicle), face-normal
        // bakes of faceted parts well above 0.3 (a test screen)
        Some(mean > 0.2)
    }

    /// Diagnostic: load `<prefix><set>_BaseColor.png`, `_OcclusionRoughnessMetallic.png` and `_Normal.png`
    /// (Painter's own export) as the material of every texture set, to tell texture error from shading error.
    pub fn apply_painter_export(&mut self, prefix: &str) -> Result<usize, String> {
        fn load(path: &str) -> Result<(u32, u32, Vec<u8>), String> {
            let f = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
            let mut dec = png::Decoder::new(std::io::BufReader::new(f));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut r = dec.read_info().map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; r.output_buffer_size()];
            let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
            let ch = info.color_type.samples();
            let rgba: Vec<u8> = buf[..info.buffer_size()]
                .chunks_exact(ch)
                .flat_map(|p| match ch {
                    1 => [p[0], p[0], p[0], 255],
                    2 => [p[0], p[0], p[0], p[1]],
                    3 => [p[0], p[1], p[2], 255],
                    _ => [p[0], p[1], p[2], p[3]],
                })
                .collect();
            Ok((info.width, info.height, rgba))
        }
        let flip_green = std::env::var_os("SHARD_EXPORT_NORMAL_FLIPY").is_some();
        let mut done = 0;
        for i in 0..self.stacks.len().min(self.scene.texs.len()) {
            let name = self.stacks[i].name.clone();
            let base = format!("{prefix}{name}_");
            let Ok((w, h, bc)) = load(&format!("{base}BaseColor.png")) else { continue };
            let enc: Vec<f32> = bc.chunks_exact(4).flat_map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0]).collect();
            self.scene.texs[i].set_base_image(w, h, 3, &enc);
            if let Ok((aw, ah, mut orm)) = load(&format!("{base}OcclusionRoughnessMetallic.png")) {
                orm.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                self.render_cmds.push(RenderCmd::SetAux(i, aw, ah, orm));
            }
            if let Ok((nw, nh, mut nrm)) = load(&format!("{base}Normal.png")) {
                if flip_green {
                    nrm.chunks_exact_mut(4).for_each(|p| p[1] = 255 - p[1]);
                }
                nrm.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                self.normal_sent.insert(i);
                self.send_normal(i, nw, nh, nrm);
            }
            done += 1;
        }
        if done == 0 {
            return Err(format!("no '{prefix}<set>_BaseColor.png' found"));
        }
        self.painter_override = Some(prefix.to_string());
        self.status = format!("Showing the exported textures ({done} set(s))");
        Ok(done)
    }

    /// Baked AO of a set with the island borders padded outwards. The bake has a pure black background and
    /// anti-aliased island edges, so bilinear sampling at a UV seam would otherwise draw a dark line.
    fn padded_ao(&mut self, set: usize) -> Option<std::sync::Arc<shard_compose::Image>> {
        if let Some(a) = self.ao_padded.get(&set) {
            return Some(a.clone());
        }
        let size = self.scene.texs.get(set).map(|t| t.w).unwrap_or(1024);
        let src = {
            // the bake at the set's own size (the shared provider keeps bakes at 1024 at most)
            let url = self.bake_url(set, Bake::AmbientOcclusion).map(str::to_string);
            let full = url.and_then(|u| self.bitmaps.as_ref().and_then(|b| b.bitmap_full(&u, view_res(size).max(1024))));
            match full {
                Some(img) => std::sync::Arc::new(img),
                None => self.bake_image(set, Bake::AmbientOcclusion)?,
            }
        };
        if std::env::var_os("SHARD_NO_AO_PAD").is_some() {
            return Some(src); // diagnostic: the raw bake with its black background
        }
        let cov = crate::export::erode(&crate::export::coverage(&self.scene.mesh, set, src.w, src.h), src.w, src.h);
        let mut data = src.data.clone();
        let iters = (src.w / 32).clamp(8, 64);
        crate::export::dilate_f32(&mut data, src.n, &cov, src.w, src.h, iters);
        let padded = std::sync::Arc::new(shard_compose::Image { w: src.w, h: src.h, n: src.n, data });
        self.ao_padded.insert(set, padded.clone());
        Some(padded)
    }

    /// Painting happens only on a paint layer (selected) or on an open mask; anywhere else the brush does nothing.
    pub fn can_paint(&self) -> bool {
        if self.mask_edit.is_some() {
            return true;
        }
        let st = &self.stacks[self.active()];
        st.selected.as_ref().is_some_and(|p| shard_model::edit::layer_at(&st.layers, p).is_some_and(is_paint_layer))
    }

    /// Diagnostics: a cells fill in projection `k` (1 planar decal ... 4 cylindrical), selected.
    pub fn projection_shot(&mut self, k: i64) {
        self.add_fill_layer();
        self.layer_action(LayerAction::AddGenerator("cells"));
        let (a, mesh) = (self.active(), self.mesh_box());
        let Some(path) = self.stacks[a].selected.clone() else { return };
        let Some(l) = shard_model::edit::layer_at_mut(&mut self.stacks[a].layers, &path) else { return };
        let Some(pos) = l.mask.as_ref().map(|m| m.effects.len() - 1) else { return };
        if let Some(Effect { kind: EffectKind::Fill(f), .. }) = l.mask.as_mut().and_then(|m| m.effects.last_mut()) {
            f.projection = Projection::from_value(k);
            let p = mesh_projector(mesh);
            f.projector = Some(if k == 1 { Projector { size: [0.4 * mesh.1; 3], wrap: 0, ..p } } else { p });
        }
        self.props_sel = Some((path, pos, true));
        self.mark_recompose();
    }

    /// Centre and longest half extent of the mesh.
    fn mesh_box(&mut self) -> (glam::Vec3, f32) {
        let key = std::sync::Arc::as_ptr(&self.scene.mesh) as usize;
        match self.mesh_extent {
            Some((k, c, h)) if k == key => (c, h),
            _ => {
                let (mut lo, mut hi) = (glam::Vec3::MAX, glam::Vec3::MIN);
                for v in &self.scene.mesh.vertices {
                    let p = glam::Vec3::from(v.pos);
                    (lo, hi) = (lo.min(p), hi.max(p));
                }
                let (c, h) = if lo.x > hi.x { (glam::Vec3::ZERO, 1.0) } else { ((lo + hi) * 0.5, ((hi - lo) * 0.5).max_element().max(1e-4)) };
                self.mesh_extent = Some((key, c, h));
                (c, h)
            }
        }
    }

    /// The projector of the fill shown in PROPERTIES: its box, and a handle that drags it across the view.
    fn projector_gizmo(&mut self, ctx: &egui::Context) {
        let Some((path, pos, in_mask)) = self.props_sel.clone() else { return };
        let a = self.active();
        let Some(Effect { kind: EffectKind::Fill(f), .. }) = props_effect_mut(&mut self.stacks[a].layers, &path, pos, in_mask) else { return };
        let Some(pr) = f.projector.filter(|_| shard_compose::is_3d(f.projection)) else { return };
        let screen = ctx.screen_rect();
        let aspect = screen.width() / screen.height().max(1.0);
        let vp = self.scene.cam.view_proj(aspect);
        let project = |p: glam::Vec3| {
            let c = vp * p.extend(1.0);
            (c.w > 1e-4).then(|| pos2(screen.min.x + (c.x / c.w * 0.5 + 0.5) * screen.width(), screen.min.y + (0.5 - c.y / c.w * 0.5) * screen.height()))
        };
        let r = shard_compose::projector_rotation(pr.euler);
        let centre = glam::Vec3::from(pr.position);
        let corner = |k: usize| {
            let l = [0, 1, 2].map(|i| if k >> i & 1 == 1 { pr.size[i] } else { -pr.size[i] });
            centre + glam::Vec3::from([0, 1, 2].map(|i| (0..3).map(|j| r[i][j] * l[j]).sum::<f32>()))
        };
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Background, egui::Id::new("projector_box"))).with_clip_rect(self.central);
        for k in 0..8usize {
            for axis in 0..3 {
                if k >> axis & 1 == 0 {
                    if let (Some(p), Some(q)) = (project(corner(k)), project(corner(k | 1 << axis))) {
                        painter.line_segment([p, q], Stroke::new(1.0, theme::accent()));
                    }
                }
            }
        }
        let Some(at) = project(centre).filter(|p| self.central.contains(*p)) else { return };
        let moved = egui::Area::new(egui::Id::new("projector_handle")).order(egui::Order::Middle).fade_in(false).fixed_pos(at - vec2(9.0, 9.0)).show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::drag());
            let on = resp.hovered() || resp.dragged();
            ui.painter().circle_filled(rect.center(), if on { 7.0 } else { 5.0 }, theme::accent());
            ui.painter().circle_stroke(rect.center(), 8.0, Stroke::new(1.0, Color32::from_black_alpha(160)));
            resp.on_hover_text("Drag to move the projection").drag_delta()
        });
        let d = moved.inner;
        if d != egui::Vec2::ZERO {
            let cam = &self.scene.cam;
            let fwd = (cam.target - cam.eye()).normalize_or_zero();
            let right = fwd.cross(glam::Vec3::Y).normalize_or_zero();
            let depth = (centre - cam.eye()).dot(fwd).max(1e-4);
            let per_point = 2.0 * (cam.fov.clamp(5.0, 120.0).to_radians() * 0.5).tan() * depth / screen.height().max(1.0);
            let to = centre + (right * d.x - right.cross(fwd) * d.y) * per_point;
            if let Some(Effect { kind: EffectKind::Fill(f), .. }) = props_effect_mut(&mut self.stacks[a].layers, &path, pos, in_mask) {
                f.projector = Some(Projector { position: to.to_array(), ..pr });
            }
            self.mark_recompose();
            self.mask_reeval = true;
        }
    }

    /// The brush under the pointer over the viewport: its real size, and with an alpha the outline of the alpha (half
    /// its strength) turned by the brush angle.
    fn brush_cursor(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        let Some(p) = self.pointer_px.map(|q| egui::pos2(q.x / ppp, q.y / ppp)).or_else(|| ctx.input(|i| i.pointer.hover_pos())) else { return };
        if !(self.central.contains(p) || self.flat_at(p, ctx.screen_rect().size()).is_some())
            || ctx.memory(|m| m.any_popup_open())
            || ctx.layer_id_at(p).is_some_and(|l| l.order != egui::Order::Background)
        {
            return;
        }
        let b = self.scene.brush;
        let r = b.radius / ctx.pixels_per_point();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("brush_cursor")));
        if !self.can_paint() || self.scene.tool == Tool::PolyFill {
            return;
        }
        let screen = ctx.screen_rect().size();
        let ndc = glam::Vec2::new(p.x / screen.x * 2.0 - 1.0, 1.0 - p.y / screen.y * 2.0);
        let flat = self.flat_at(p, screen);
        let was = std::mem::replace(&mut self.scene.flat, flat);
        let mark = self.clone_mark(screen.x / screen.y.max(1.0), ndc);
        self.scene.flat = was;
        if let Some(m) = mark {
            let c = pos2((m.x + 1.0) * 0.5 * screen.x, (1.0 - m.y) * 0.5 * screen.y);
            for (w, col) in [(3.0, Color32::from_black_alpha(140)), (1.0, theme::accent())] {
                painter.line_segment([c - vec2(7.0, 0.0), c + vec2(7.0, 0.0)], Stroke::new(w, col));
                painter.line_segment([c - vec2(0.0, 7.0), c + vec2(0.0, 7.0)], Stroke::new(w, col));
            }
        }
        let strokes = [Stroke::new(2.5, Color32::from_black_alpha(110)), Stroke::new(1.0, Color32::from_white_alpha(220))];
        // the system pointer is drawn by the hardware ahead of the picture: over the viewport only the outline
        // shows, so the brush and the stroke never part
        ctx.set_cursor_icon(egui::CursorIcon::None);
        if b.alpha.is_none() {
            for s in strokes {
                painter.circle_stroke(p, r, s);
            }
            return;
        }
        if !self.brush_outline.as_ref().is_some_and(|(a, q, _)| *a == b.alpha && *q == b.alpha_params) {
            let segs = crate::scene::preview_alpha_image(&b).map(|(img, n)| alpha_outline(&img, n, 48)).unwrap_or_default();
            self.brush_outline = Some((b.alpha, b.alpha_params, segs));
        }
        let Some((_, _, segs)) = &self.brush_outline else { return };
        let (sa, ca) = b.angle.to_radians().sin_cos();
        let at = |(u, v): (f32, f32)| {
            let (x, y) = (u * ca - v * sa, u * sa + v * ca);
            p + vec2(x * r, -y * r)
        };
        for s in strokes {
            for seg in segs {
                painter.line_segment([at(seg[0]), at(seg[1])], s);
            }
        }
    }

    /// Show a normal map on set `i` (and keep it, so a stroke can paint relief over it live).
    fn send_normal(&mut self, i: usize, w: u32, h: u32, rgba: Vec<u8>) {
        if let Some(t) = self.scene.texs.get_mut(i) {
            t.keep_normal(w, h, &rgba);
        }
        self.render_cmds.push(RenderCmd::SetNormal(i, w, h, rgba));
    }

    /// Auxiliary shading map of a set: R = baked ambient occlusion, G = roughness, B = metallic.
    fn push_aux(&mut self, i: usize, src: &AuxSource) {
        if self.painter_override.is_some() {
            return;
        }
        let ao = self.padded_ao(i);
        if let Some(dir) = std::env::var_os("SHARD_DUMP_BAKES") {
            // diagnostic: write the baked maps of the set (AO, normal) as PNG
            if let Some(a) = &ao {
                let rgba: Vec<u8> = a
                    .data
                    .chunks_exact(a.n)
                    .flat_map(|p| {
                        let g = (p[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        [g, g, g, 255]
                    })
                    .collect();
                let f = std::path::Path::new(&dir).join(format!("set{i}_ao.png"));
                let _ = crate::paint::save_png(&f, a.w, a.h, &rgba);
            }
        }
        // The map is as large as its largest source (the set's own size once its pass is in): never smaller, so
        // the roughness / metallic / AO that arrive at 2048 are not thrown away at 1024 -- and every source is
        // read with its own size (a source is sampled at the pixel of the map, scaled by ITS dimensions).
        let nn: u32 = match src {
            AuxSource::Maps(r, m) => r.w.max(m.w),
            AuxSource::Const(..) => 64,
        }
        .max(ao.as_ref().map(|a| a.w).unwrap_or(0))
        .clamp(64, 4096);
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        // bilinear read of channel 0 at the centre of pixel (x, y) of an `nn` x `nn` map
        let tap = |img: &shard_compose::Image, x: u32, y: u32| -> f32 {
            if img.w == nn && img.h == nn {
                return img.data[(y as usize * img.w as usize + x as usize) * img.n];
            }
            let fx = ((x as f32 + 0.5) * img.w as f32 / nn as f32 - 0.5).clamp(0.0, img.w as f32 - 1.0);
            let fy = ((y as f32 + 0.5) * img.h as f32 / nn as f32 - 0.5).clamp(0.0, img.h as f32 - 1.0);
            let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
            let (x1, y1) = ((x0 + 1).min(img.w as usize - 1), (y0 + 1).min(img.h as usize - 1));
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let v = |xx: usize, yy: usize| img.data[(yy * img.w as usize + xx) * img.n];
            (v(x0, y0) * (1.0 - tx) + v(x1, y0) * tx) * (1.0 - ty) + (v(x0, y1) * (1.0 - tx) + v(x1, y1) * tx) * ty
        };
        let mut data = vec![255u8; (nn as usize) * (nn as usize) * 4];
        {
            use rayon::prelude::*;
            let ao_ref = ao.as_deref();
            data.par_chunks_mut(nn as usize * 4).enumerate().for_each(|(y, row)| {
                for (x, px) in row.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (x as u32, y as u32);
                    let a = ao_ref.map(|a| tap(a, x, y)).unwrap_or(1.0);
                    let (r, m) = match src {
                        AuxSource::Const(r, m) => (*r, *m),
                        AuxSource::Maps(r, m) => (tap(r, x, y), tap(m, x, y)),
                    };
                    px[0] = q(a);
                    px[1] = q(r);
                    px[2] = q(m);
                }
            });
        }
        if let Some(t) = self.scene.texs.get_mut(i) {
            t.keep_aux(nn, nn, &data);
        }
        self.render_cmds.push(RenderCmd::SetAux(i, nn, nn, data));
        if self.normal_sent.insert(i) {
            // the baked normal map never changes: decode it once, at the texture size (up to 2048),
            // convert straight to RGBA8 and keep no float copy
            let cap = std::env::var("SHARD_NORMAL_MAX").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(4096);
            let max = self.scene.texs.get(i).map(|t| t.w.clamp(256, cap)).unwrap_or(1024);
            let full = self
                .bake_url(i, Bake::NormalBase)
                .and_then(|u| self.bitmaps.as_ref().and_then(|b| b.bitmap_full(u, max)));
            if let Some(mut n) = full {
                if n.w == n.h {
                    // the outermost covered ring is blended with the background by the bake: drop it
                    // before extending the borders outwards
                    let cov = crate::export::erode(&crate::export::coverage(&self.scene.mesh, i, n.w, n.h), n.w, n.h);
                    crate::export::dilate_f32(&mut n.data, n.n, &cov, n.w, n.h, (n.w / 64).clamp(8, 32));
                }
                if let Some(face) = self.bake_used_face_normals(i, &n) {
                    // one shading mode for the viewport: the majority of the sets that could tell
                    self.face_votes.insert(i, face);
                    // Diagnostic only: the face-normal mode made faceted bolts/nuts on a test screen, so the
                    // detection is not applied unless SHARD_AUTO_FACE_NORMALS is set (vertex normals stay).
                    let yes = self.face_votes.values().filter(|v| **v).count();
                    let on = std::env::var_os("SHARD_AUTO_FACE_NORMALS").is_some() && yes * 2 > self.face_votes.len();
                    self.render_cmds.push(RenderCmd::FaceNormals(on));
                }
                let mut rgba = Vec::with_capacity((n.w * n.h * 4) as usize);
                for p in n.data.chunks_exact(n.n) {
                    rgba.extend_from_slice(&[q(p[0]), q(p[1.min(n.n - 1)]), q(p[2.min(n.n - 1)]), 255]);
                }
                self.send_normal(i, n.w, n.h, rgba);
            }
        }
    }

    // ------------------------------------------------------------ undo / redo

    const UNDO_BUDGET: usize = 256 * 1024 * 1024;

    fn push_undo(&mut self, e: UndoEntry) {
        self.edit_rev += 1;
        self.redo_stack.clear();
        self.undo_stack.push(e);
        let mut total: usize = self.undo_stack.iter().map(UndoEntry::bytes).sum();
        while total > Self::UNDO_BUDGET && self.undo_stack.len() > 1 {
            total -= self.undo_stack.remove(0).bytes();
        }
    }

    /// Mouse down in the viewport: start recording the stroke.
    pub fn begin_stroke(&mut self) {
        if self.mask_edit.is_none() {
            self.scene.begin_stroke();
        }
    }

    /// Mouse up: store the stroke's original tiles in the undo history.
    pub fn end_stroke(&mut self) {
        if self.baking {
            self.end_bake_stroke();
            return;
        }
        if self.layer_stroke.is_some() || self.mask_edit.is_some() {
            self.last_stroke_end = self.scene.last_hit.or(self.last_stroke_end);
        }
        let pull = self.scene.pull.take().map(|p| p.pull);
        if self.scene.tool == Tool::PolyFill {
            let _ = self.scene.end_stroke();
            self.poly_end();
            return;
        }
        self.quick_note_brush();
        if self.mask_edit.is_some() {
            self.finish_mask_stroke(pull);
            return;
        }
        if let Some(ls) = self.layer_stroke.take() {
            let _ = self.scene.end_stroke();
            self.finish_layer_stroke(ls, pull);
            return;
        }
        if let Some((set, tiles)) = self.scene.end_stroke() {
            self.push_undo(UndoEntry::Paint { set, tiles });
        }
    }

    /// Record a layer-stack change of set `set` (called when the stack differs from the committed one).
    fn record_layer_change(&mut self, set: usize) {
        let Some(st) = self.stacks.get_mut(set) else { return };
        if st.layers == st.committed {
            return;
        }
        let before = std::mem::replace(&mut st.committed, st.layers.clone());
        let before_session = std::mem::replace(&mut st.committed_session, st.session_layers);
        let merge = self.last_layer_undo.is_some_and(|t| t.elapsed().as_millis() < 700)
            && matches!(self.undo_stack.last(), Some(UndoEntry::Layers { set: s, .. }) if *s == set);
        self.last_layer_undo = Some(std::time::Instant::now());
        if merge {
            self.redo_stack.clear(); // keep the older "before" state, renamed for the merged change
            let now = &self.stacks[set].layers;
            if let Some(UndoEntry::Layers { layers, label, .. }) = self.undo_stack.last_mut() {
                *label = shard_model::edit::describe_change(layers, now);
            }
        } else {
            let label = shard_model::edit::describe_change(&before, &self.stacks[set].layers);
            self.push_undo(UndoEntry::Layers { set, layers: before, session: before_session, label });
        }
    }

    fn apply_undo_entry(&mut self, e: UndoEntry) -> UndoEntry {
        match e {
            UndoEntry::Paint { set, tiles } => {
                let prev = self.scene.texs.get_mut(set).map(|t| t.swap_tiles(tiles)).unwrap_or_default();
                UndoEntry::Paint { set, tiles: prev }
            }
            UndoEntry::BakePaint { kind, set, tiles } => UndoEntry::BakePaint { kind, set, tiles: self.swap_bake_paint(kind, set, tiles) },
            UndoEntry::Layers { set, layers, session, label } => {
                trace_view("undo_layers");
                // keep an open mask view (re-evaluated after the undo) unless its layer is gone
                let keep = self.mask_preview.as_ref().is_some_and(|(s, _)| *s == set);
                let st = &mut self.stacks[set];
                // the selected layer stays selected when it still exists after the change (by identity)
                let sel_uid = st.selected.as_ref().and_then(|p| shard_model::edit::uid_at(&st.layers, p));
                let cur = UndoEntry::Layers {
                    set,
                    layers: std::mem::replace(&mut st.layers, layers),
                    session: st.session_layers,
                    label,
                };
                st.session_layers = session;
                st.committed = st.layers.clone();
                st.committed_session = session;
                st.selected = sel_uid.and_then(|u| shard_model::edit::path_of_uid(&st.layers, u));
                self.last_layer_undo = None;
                if keep {
                    let path = self.mask_preview.as_ref().map(|(_, p)| p.clone()).unwrap_or_default();
                    let exists = layer_at_mut(&mut self.stacks[set].layers, &path)
                        .is_some_and(|l| l.mask.is_some());
                    if exists {
                        self.mask_reeval = true;
                    } else {
                        self.mask_edit = None;
                        self.mask_preview = None;
                        self.set_view(self.view);
                    }
                } else {
                    self.mask_edit = None;
                    self.mask_preview = None;
                }
                for s in self.propagate_inheritance() {
                    if s != set {
                        self.do_recompose(Some(s));
                    }
                }
                self.do_recompose(Some(set));
                cur
            }
        }
    }

    pub fn undo(&mut self) {
        self.edit_rev += 1;
        match self.undo_stack.pop() {
            Some(e) => {
                let label = e.label().to_string();
                let inv = self.apply_undo_entry(e);
                self.redo_stack.push(inv);
                self.status = format!("Undo: {label}");
            }
            None => self.status = "Nothing to undo".into(),
        }
    }

    pub fn redo(&mut self) {
        self.edit_rev += 1;
        match self.redo_stack.pop() {
            Some(e) => {
                let label = e.label().to_string();
                let inv = self.apply_undo_entry(e);
                self.undo_stack.push(inv);
                self.status = format!("Redo: {label}");
            }
            None => self.status = "Nothing to redo".into(),
        }
    }

    /// Names of the recorded edits, oldest first (the History panel's list).
    pub fn undo_labels(&self) -> Vec<String> {
        self.undo_stack.iter().map(|e| e.label().to_string()).collect()
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_layer_undo = None;
    }

    /// Change the texture size of a set (its hand-painted overlay is reset) and recompose it.
    pub fn resize_set(&mut self, set: usize, w: u32, h: u32) {
        self.undo_stack.retain(|e| !matches!(e, UndoEntry::Paint { set: s, .. } if *s == set));
        self.redo_stack.retain(|e| !matches!(e, UndoEntry::Paint { set: s, .. } if *s == set));
        if let Some(t) = self.scene.texs.get_mut(set) {
            *t = crate::paint::PaintTexture::new(w, h);
            self.do_recompose(Some(set));
            self.status = format!(
                "Texture set '{}' resized to {w}x{h} (paint on this set was reset)",
                self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or("?")
            );
        }
    }

    /// Painter's default environment ("Studio Tomoco") when it is installed; otherwise nothing changes.
    pub fn use_default_environment(&mut self) {
        if let Some(p) = studio_tomoco() {
            self.load_hdri_path(&p);
        }
    }

    /// Use the `i`-th file of the HDRI folder as environment (lighting, reflections and background).
    pub fn load_hdri(&mut self, i: usize) {
        let Some(path) = self.hdri_files.get(i).cloned() else { return };
        self.load_hdri_path(&path);
        self.hdri_current = Some(i);
    }

    /// Preview of an HDRI (a tone-mapped 2:1 picture made on a worker thread, cached on disk); None while it is
    /// being made or when the file cannot be read.
    fn hdri_thumb(&mut self, ctx: &egui::Context, path: &std::path::Path) -> Option<egui::TextureHandle> {
        if let Some(rx) = &self.hdri_thumb_rx {
            while let Ok((p, img)) = rx.try_recv() {
                let tex = img.map(|(w, h, px)| {
                    ctx.load_texture(
                        format!("hdri-{}", p.display()),
                        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &px),
                        egui::TextureOptions::LINEAR,
                    )
                });
                self.hdri_thumbs.insert(p, tex);
            }
        }
        if let Some(t) = self.hdri_thumbs.get(path) {
            return t.clone();
        }
        if self.hdri_thumb_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let (rtx, rrx) = std::sync::mpsc::channel();
            let c = ctx.clone();
            std::thread::spawn(move || hdri_thumb_worker(rx, rtx, c));
            self.hdri_thumb_tx = Some(tx);
            self.hdri_thumb_rx = Some(rrx);
        }
        if let Some(tx) = &self.hdri_thumb_tx {
            let _ = tx.send(path.to_path_buf());
        }
        self.hdri_thumbs.insert(path.to_path_buf(), None);
        None
    }

    /// Environment from an `.exr` file (HDRI folder or a library).
    pub fn load_hdri_path(&mut self, path: &std::path::Path) {
        match crate::env::Environment::from_exr(path) {
            Ok(e) => {
                self.status = format!("Environment: {} ({}x{})", e.name, e.width, e.height);
                self.env = e;
                self.env_dirty = true;
                self.hdri_current = self.hdri_files.iter().position(|p| p == path);
            }
            Err(e) => self.status = format!("HDRI failed: {e}"),
        }
    }

    /// Re-scan the configured libraries; their environments join the HDRI selector.
    pub fn rescan_libraries(&mut self) {
        self.assets = crate::library::scan(&self.config.libraries);
        let mut files = scan_hdri_dir();
        for a in &self.assets {
            if a.kind == crate::library::AssetKind::Environment
                && a.path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("exr"))
                && !files.contains(&a.path)
            {
                files.push(a.path.clone());
            }
        }
        // the environment in use keeps its place in the new list
        let current = self.hdri_current.and_then(|i| self.hdri_files.get(i).cloned());
        self.hdri_current = current.and_then(|c| files.iter().position(|p| *p == c));
        self.hdri_files = files;
    }

    /// Double-click on a shelf asset.
    /// Whether `use_asset` does something with this asset (the list's USE button, else NOT YET).
    fn can_use_asset(kind: crate::library::AssetKind, path: &std::path::Path) -> bool {
        use crate::library::AssetKind;
        match kind {
            AssetKind::SmartMaterial | AssetKind::SmartMask => true,
            AssetKind::Environment => path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("exr")),
            _ => false,
        }
    }

    /// A smart material / mask goes into the active set's stack as one group named after it, at `at` (parent,
    /// index) or above the selected layer, and becomes the selection. The rest of the stack stays.
    fn insert_asset(&mut self, i: usize, at: Option<(Vec<usize>, usize)>) {
        let Some(asset) = self.assets.get(i).cloned() else { return };
        if asset.path.extension().is_some_and(|x| x.eq_ignore_ascii_case("shardmat")) {
            self.insert_shelf_material(&asset.path, at);
            return;
        }
        if asset.path.extension().is_some_and(|x| x == smart::MATERIAL_EXT || x == smart::MASK_EXT) {
            self.insert_smart(&asset.path, at);
            return;
        }
        shard_engine::bitmaps::keep_resources_of(&asset.path);
        let d = match shard_model::import::import_file(&asset.path) {
            Ok(d) => d,
            Err(e) => {
                self.status = format!("{}: {e}", asset.name);
                return;
            }
        };
        if d.layers.is_empty() {
            self.status = format!("{} has no layers", asset.name);
            return;
        }
        if asset.kind == crate::library::AssetKind::SmartMask {
            if let Some(m) = d.layers.iter().find_map(|l| l.mask.clone().filter(|m| !m.effects.is_empty())) {
                self.put_mask(m, &asset.name, at);
                return;
            }
        }
        let layer = if d.layers.len() == 1 {
            shard_model::edit::clone_fresh(&d.layers[0])
        } else {
            shard_model::edit::clone_fresh(&shard_model::edit::new_group(&asset.name, d.layers))
        };
        self.sync_stacks();
        let a = self.active();
        let st = &mut self.stacks[a];
        let (parent, index) = at.unwrap_or_else(|| match &st.selected {
            Some(p) if !p.is_empty() => (p[..p.len() - 1].to_vec(), p[p.len() - 1]),
            _ => (Vec::new(), 0),
        });
        match shard_model::edit::insert(&mut st.layers, &parent, index, layer) {
            Some(path) => {
                st.selected = Some(path);
                self.status = format!("Added {} to '{}'", asset.name, self.stacks[a].name);
                self.mark_recompose();
            }
            None => self.status = format!("{}: could not place it there", asset.name),
        }
    }

    fn use_asset(&mut self, i: usize) {
        use crate::library::AssetKind;
        let Some(a) = self.assets.get(i).cloned() else { return };
        match a.kind {
            AssetKind::SmartMaterial | AssetKind::SmartMask => self.insert_asset(i, None),
            AssetKind::Material if a.path.extension().is_some_and(|x| x.eq_ignore_ascii_case("shardmat")) => self.insert_asset(i, None),
            AssetKind::Environment => {
                if a.path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("exr")) {
                    self.load_hdri_path(&a.path);
                } else {
                    self.status = format!("{}: only .exr environments are supported for now", a.name);
                }
            }
            k => self.status = format!("{} ({}): using this asset type is not implemented yet", a.name, k.label()),
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        const PAGES: [(Icon, &str, &str); 5] = [
            (Icon::Shader, "General", "Procedural engine and autosave"),
            (Icon::Brush, "Appearance", "Highlight and loading colors"),
            (Icon::Display, "Viewport", "Render mode and antialiasing"),
            (Icon::Folder, "Libraries", "Asset folders shown in the shelf"),
            (Icon::Select, "Shortcuts", "Industry-standard keys"),
        ];
        let screen = ctx.screen_rect();
        let size = vec2(820.0_f32.min(screen.width() - 40.0), 580.0_f32.min(screen.height() - 60.0));
        let frame = egui::Frame::new()
            .fill(theme::PANEL)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .shadow(egui::epaint::Shadow { offset: [0, 14], blur: 44, spread: 0, color: Color32::from_black_alpha(170) });
        let mut close = false;
        self.settings_tab = self.settings_tab.min(PAGES.len() - 1);
        // modal: the program dims behind the window; Esc or a click outside closes it
        let modal = egui::Modal::new(egui::Id::new("settings"))
            .area(egui::Modal::default_area(egui::Id::new("settings")).fade_in(false))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(150))
            .show(ctx, |ui| {
                let (full, _) = ui.allocate_exact_size(size, Sense::hover());
                // ---- navigation
                let side = Rect::from_min_size(full.min, vec2(200.0, full.height()));
                ui.painter().rect_filled(
                    side,
                    egui::CornerRadius { nw: 14, sw: 14, ne: 0, se: 0 },
                    theme::PANEL_ALT,
                );
                ui.painter().line_segment([side.right_top(), side.right_bottom()], Stroke::new(1.0, theme::BORDER));
                let mut nav = ui.new_child(egui::UiBuilder::new().max_rect(side.shrink2(vec2(12.0, 18.0))).layout(Layout::top_down(Align::Min)));
                nav.label(RichText::new("Settings").font(theme::semibold(14.0)).color(Color32::WHITE));
                nav.label(RichText::new("ShardStroke preferences").size(10.0).color(theme::TEXT_DIM));
                nav.add_space(16.0);
                for (k, (icon, name, _)) in PAGES.iter().enumerate() {
                    let (r, resp) = nav.allocate_exact_size(vec2(nav.available_width(), 34.0), Sense::click());
                    let sel = self.settings_tab == k;
                    let p = nav.painter();
                    if sel {
                        p.rect_filled(r, 0.0, theme::SELECTED);
                        p.rect_filled(Rect::from_min_size(r.min, vec2(2.0, r.height())), 0.0, theme::accent());
                    } else if resp.hovered() {
                        p.rect_filled(r, 0.0, theme::TEXT);
                    }
                    // hover inverts (light block, dark text)
                    let inv = !sel && resp.hovered();
                    let col = if sel { Color32::WHITE } else if inv { theme::BG_VIEWPORT } else { theme::TEXT };
                    let icol = if sel { theme::accent_hover() } else if inv { theme::BG_VIEWPORT } else { theme::TEXT_DIM };
                    crate::icons::draw(p, Rect::from_center_size(pos2(r.min.x + 22.0, r.center().y), vec2(16.0, 16.0)), *icon, icol);
                    p.text(pos2(r.min.x + 40.0, r.center().y), Align2::LEFT_CENTER, *name, theme::semibold(10.0), col);
                    if resp.hovered() {
                        nav.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        self.settings_tab = k;
                    }
                    nav.add_space(2.0);
                }
                // ---- page
                let content = Rect::from_min_max(pos2(side.max.x, full.min.y), full.max);
                let close_r = Rect::from_center_size(pos2(content.max.x - 24.0, content.min.y + 24.0), vec2(26.0, 26.0));
                let cresp = ui.interact(close_r, ui.id().with("settings_close"), Sense::click());
                if cresp.hovered() {
                    ui.painter().rect_filled(close_r, 0.0, theme::WIDGET_HOVER);
                }
                crate::icons::draw(ui.painter(), close_r.shrink(7.0), Icon::Close, if cresp.hovered() { Color32::WHITE } else { theme::TEXT_DIM });
                if cresp.on_hover_text("Close (Esc)").clicked() {
                    close = true;
                }
                let mut page = ui.new_child(
                    egui::UiBuilder::new().max_rect(content.shrink2(vec2(26.0, 20.0))).layout(Layout::top_down(Align::Min)),
                );
                let (_, title, sub) = PAGES[self.settings_tab];
                page.label(RichText::new(title).font(theme::semibold(14.0)).color(Color32::WHITE));
                page.label(RichText::new(sub).size(10.0).color(theme::TEXT_DIM));
                page.add_space(14.0);
                egui::ScrollArea::vertical().id_salt(("settings_page", self.settings_tab)).auto_shrink([false, false]).show(&mut page, |ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    match self.settings_tab {
                        0 => self.settings_general(ui),
                        1 => self.settings_appearance(ui, ctx),
                        2 => self.settings_viewport(ui),
                        3 => self.settings_libraries(ui),
                        _ => settings_shortcuts(ui),
                    }
                    ui.add_space(8.0);
                });
            });
        if close || modal.should_close() {
            self.settings_open = false;
        }
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        let installed = shard_engine::oracle::installed_path();
        settings_card(ui, "Procedural engine", |ui| {
            let on = !self.config.substance_engine_off;
            let mut toggled = false;
            settings_row(
                ui,
                "External procedural engine",
                "Render grunges, generators and filters with an installed material authoring tool (exact). \
                 Off: the built-in approximations.",
                |ui| toggled = w::switch(ui, on, installed.is_some()).clicked(),
            );
            if toggled {
                let on = !on;
                self.config.substance_engine_off = !on;
                self.config.save();
                shard_engine::oracle::set_enabled(on);
                self.mark_recompose();
                self.mask_reeval = true;
                self.refine_done.iter_mut().for_each(|d| *d = false);
                self.do_recompose(None);
                self.status = if on { "External engine on" } else { "External engine off: native approximations" }.into();
            }
            settings_divider(ui);
            let where_ = match &installed {
                Some(p) => p.display().to_string(),
                None => "No material authoring tool was found: procedurals use the built-in approximations.".into(),
            };
            settings_row(ui, "Renderer", &where_, |_| {});
            settings_divider(ui);
            let mb = shard_engine::oracle::cache_bytes() as f64 / (1024.0 * 1024.0);
            settings_row(ui, "Render cache", &format!("{mb:.0} MB of rendered procedurals on disk."), |ui| {
                if ui.button("Clear cache").clicked() {
                    shard_engine::oracle::clear_cache();
                }
            });
        });
        settings_note(
            ui,
            "The renderer is used as an external tool for your own use: exact textures for grunges, generators and \
             filters. It is never bundled.",
        );
        settings_card(ui, "Layout", |ui| {
            let mut toggled = false;
            settings_row(ui, "Lock layout", "Hides the X of every window and stops moving, tabbing, splitting and resizing them.", |ui| {
                toggled = w::switch(ui, self.config.lock_layout, true).clicked();
            });
            if toggled {
                self.config.lock_layout = !self.config.lock_layout;
                self.config.save();
            }
        });
        settings_card(ui, "Autosave", |ui| {
            settings_row(ui, "Backup interval", "Backups are <project>_autosave_0.shard / _1.shard next to the project file.", |ui| {
                let mut secs = self.config.autosave_secs;
                let choices = [("Off", 0u32), ("1 min", 60), ("2 min", 120), ("5 min", 300), ("10 min", 600)];
                let current = choices.iter().find(|c| c.1 == secs).map(|c| c.0.to_string()).unwrap_or_else(|| format!("{secs} s"));
                egui::ComboBox::from_id_salt("autosave_secs").icon(w::combo_icon).width(110.0).selected_text(current).show_ui(ui, |ui| {
                    for (label, v) in choices {
                        ui.selectable_value(&mut secs, v, label);
                    }
                });
                if secs != self.config.autosave_secs {
                    self.config.autosave_secs = secs;
                    self.config.save();
                }
            });
        });
    }

    fn settings_appearance(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        settings_card(ui, "Style", |ui| {
            settings_row(ui, "Interface", "Pixel: square shapes and ASCII effects. Standard: rounded shapes and plain motion.", |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(220.0, 26.0), Sense::hover());
                let cur = (theme::style() == theme::Style::Standard) as usize;
                if let Some(k) = w::segmented_at(ui, r, &[("Pixel", true, ""), ("Standard", true, "")], cur) {
                    let s = if k == 1 { theme::Style::Standard } else { theme::Style::Pixel };
                    theme::set_style(s);
                    self.config.ui_style = s as u8;
                    self.theme_dirty = true;
                    self.config.save();
                }
            });
            settings_divider(ui);
            settings_row(ui, "Font", "The face of all text.", |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(240.0, 26.0), Sense::hover());
                let fonts = [theme::Font::Pixel, theme::Font::Mono, theme::Font::Sans];
                let cur = fonts.iter().position(|f| *f == theme::font()).unwrap_or(0);
                if let Some(k) = w::segmented_at(ui, r, &[("Pixel", true, ""), ("Mono", true, ""), ("Sans", true, "")], cur) {
                    self.set_ui_font(fonts[k]);
                    self.config.save();
                }
            });
        });
        settings_card(ui, "Highlight color", |ui| {
            let mut chosen: Option<[u8; 3]> = None;
            settings_row(ui, "Accent", "The only colored element of the interface: active tool, selection, sliders, focus.", |ui| {
                let cur = theme::accent_rgb();
                let mut c = Color32::from_rgb(cur[0], cur[1], cur[2]);
                if ui.color_edit_button_srgba(&mut c).on_hover_text("Custom color").changed() {
                    chosen = Some([c.r(), c.g(), c.b()]);
                }
                ui.add_space(6.0);
                for (name, rgb) in theme::ACCENT_PRESETS.iter().rev() {
                    let (r, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
                    let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    // square swatches; the current one glows with a light outline
                    if cur == *rgb {
                        theme::glow(ui.painter(), r.shrink(2.0), col, 0.5, 6);
                    }
                    ui.painter().rect_filled(r.shrink(3.0), 0.0, col);
                    if cur == *rgb {
                        ui.painter().rect_stroke(r.shrink(1.0), 0.0, Stroke::new(2.0, Color32::WHITE), egui::StrokeKind::Inside);
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resp.on_hover_text(*name).clicked() {
                        chosen = Some(*rgb);
                    }
                }
            });
            if let Some(rgb) = chosen {
                theme::set_accent(rgb);
                theme::apply_visuals(ctx);
                self.config.highlight = Some(rgb);
                self.config.save();
            }
        });
        settings_card(ui, "Animation", |ui| {
            settings_row(
                ui,
                "Animation level",
                "Basic: fades, glows and sliding highlights. Advanced: also the rolling start text, ASCII rain and dissolve, moving stripes.",
                |ui| {
                    let items = [("Off", true, ""), ("Basic", true, ""), ("Advanced", true, "")];
                    let (r, _) = ui.allocate_exact_size(vec2(240.0, 26.0), Sense::hover());
                    if let Some(k) = w::segmented_at(ui, r, &items, self.config.animation as usize) {
                        self.config.animation = k as u8;
                        theme::set_animation(k as u8);
                        theme::apply_animation(ctx);
                        self.config.save();
                    }
                },
            );
        });
        settings_card(ui, "Automation", |ui| {
            let desc = "Lets an AI assistant (through the shard-mcp bridge) read and edit the material graph and take pictures of the window, over a local connection with a private key. Takes effect at the next start.";
            let mut toggled = false;
            settings_row(ui, "Allow automation (MCP)", desc, |ui| toggled = w::switch(ui, self.config.automation, true).clicked());
            if toggled {
                self.config.automation = !self.config.automation;
                self.config.save();
            }
            if crate::control::running() {
                ui.label(RichText::new("ON: listening on this computer only").size(8.0).color(theme::accent()));
            }
        });
        settings_card(ui, "Material graph", |ui| {
            settings_row(ui, "Background", "What marks the graph behind the nodes; the spacing follows the zoom.", |ui| {
                let items = [("Dots", true, ""), ("Lines", true, "")];
                let (r, _) = ui.allocate_exact_size(vec2(160.0, 26.0), Sense::hover());
                if let Some(k) = w::segmented_at(ui, r, &items, self.config.graph_grid as usize) {
                    self.config.graph_grid = k as u8;
                    self.config.save();
                }
            });
        });
        settings_card(ui, "Loading", |ui| {
            // a texture set whose composition is on its way: stripes and an outline in the viewport
            let mut changed = false;
            let rows = [
                ("Stripes", "Drawn over a texture set while its composition is on its way.", crate::config::LOADING_FILL, true),
                ("Outline", "Outline of that texture set.", crate::config::LOADING_OUTLINE, false),
            ];
            for (k, (label, desc, default, fill)) in rows.into_iter().enumerate() {
                if k > 0 {
                    settings_divider(ui);
                }
                let value = if fill { &mut self.config.loading_fill } else { &mut self.config.loading_outline };
                settings_row(ui, label, desc, |ui| {
                    let mut c = Color32::from_rgb(value[0], value[1], value[2]);
                    if ui.color_edit_button_srgba(&mut c).changed() {
                        *value = [c.r(), c.g(), c.b()];
                        changed = true;
                    }
                    if *value != default && ui.small_button("Reset").clicked() {
                        *value = default;
                        changed = true;
                    }
                });
            }
            if changed {
                self.config.save();
            }
        });
        settings_card(ui, "Selection", |ui| {
            let value = &mut self.config.selection_outline;
            let mut changed = false;
            settings_row(ui, "Selection outline", "Around the selected layer or mask thumbnail.", |ui| {
                let mut c = Color32::from_rgb(value[0], value[1], value[2]);
                if ui.color_edit_button_srgba(&mut c).changed() {
                    *value = [c.r(), c.g(), c.b()];
                    changed = true;
                }
                ui.label(RichText::new(format!("#{:02X}{:02X}{:02X}", value[0], value[1], value[2])).size(8.0).color(theme::TEXT_DIM));
                if *value != crate::config::SELECTION_OUTLINE && ui.small_button("Reset").clicked() {
                    *value = crate::config::SELECTION_OUTLINE;
                    changed = true;
                }
            });
            if changed {
                theme::set_selection_outline(self.config.selection_outline);
                self.config.save();
            }
        });
    }

    fn settings_viewport(&mut self, ui: &mut egui::Ui) {
        settings_card(ui, "Antialiasing", |ui| {
            settings_row(ui, "Multisampling", "Smooths the edges of the mesh. Higher is smoother and costs more GPU time.", |ui| {
                let levels = [(1u32, "Off"), (2, "2x"), (4, "4x"), (8, "8x")];
                let items: Vec<(&str, bool, &str)> =
                    levels.iter().map(|(n, l)| (*l, self.msaa_supported.contains(n), "Not supported by this GPU")).collect();
                let want = self.config.viewport_msaa;
                let cur = levels.iter().rposition(|(n, _)| *n <= want && self.msaa_supported.contains(n)).unwrap_or(0);
                ui.allocate_ui(vec2(220.0, 26.0), |ui| {
                    if let Some(k) = w::segmented(ui, &items, cur) {
                        self.config.viewport_msaa = levels[k].0;
                        self.config.save();
                    }
                });
            });
        });
        settings_card(ui, "Render", |ui| {
            settings_row(
                ui,
                "Mode",
                "Real-time: rasterized physically based shading with image-based lighting. Path tracing: full ray traced \
                 render, with lighting from the environment, real shadows and reflections. Same as the two spheres in the \
                 viewport.",
                |ui| {
                    let items = [("Real-time", true, ""), ("Path tracing", self.path_trace_supported, "Not supported by this GPU")];
                    ui.allocate_ui(vec2(220.0, 26.0), |ui| {
                        if let Some(k) = w::segmented(ui, &items, self.path_trace as usize) {
                            self.path_trace = k == 1;
                        }
                    });
                },
            );
        });
        let mut ai_toggled = false;
        settings_card(ui, "Path tracing", |ui| {
            settings_row(
                ui,
                "Samples",
                &format!(
                    "One sample per pixel each frame while the view is still, up to {}. Moving the camera or editing starts again.",
                    crate::pathtrace::MAX_SAMPLES
                ),
                |ui| {
                    let text = match (self.path_trace, self.path_trace_samples) {
                        (true, Some(n)) => format!("{n} / {}", crate::pathtrace::MAX_SAMPLES),
                        _ => "Not in use".into(),
                    };
                    ui.label(RichText::new(text).size(10.0).color(if self.path_trace { theme::accent_hover() } else { theme::TEXT_DIM }));
                },
            );
            settings_divider(ui);
            settings_row(ui, "Denoise while moving", "A fast filter cleans the picture on every frame, so it never shows grain.", |ui| {
                ui.label(RichText::new("Always on").size(10.0).color(theme::TEXT_DIM));
            });
            settings_divider(ui);
            let installed = crate::oidn::available();
            settings_row(
                ui,
                "AI denoise when still",
                "When the view stops, Intel Open Image Denoise cleans the accumulated picture (at 32, 256, 1024 and 4096 \
                 samples), on the GPU when it can.",
                |ui| {
                    if installed {
                        ai_toggled = w::switch(ui, self.config.ai_denoise, true).clicked();
                    } else {
                        ui.label(RichText::new("Not installed").size(10.0).color(theme::TEXT_DISABLED));
                    }
                },
            );
        });
        if ai_toggled {
            self.config.ai_denoise = !self.config.ai_denoise;
            self.config.save();
        }
        settings_card(ui, "Statistics", |ui| {
            let mut toggled = false;
            settings_row(
                ui,
                "Show statistics",
                "Frame rate, frame time (CPU and GPU) and the CPU / GPU usage of ShardStroke in the corner of the viewport. While \
                 shown, the viewport draws continuously.",
                |ui| toggled = w::switch(ui, self.config.show_stats, true).clicked(),
            );
            if toggled {
                self.config.show_stats = !self.config.show_stats;
                self.config.save();
            }
        });
        settings_note(ui, "Environment, exposure, color profile and post effects are in the viewport's shading menu (the arrow next to the spheres).");
    }

    fn settings_libraries(&mut self, ui: &mut egui::Ui) {
        let (mut remove, mut make_default, mut changed) = (None, None, false);
        settings_card(ui, "Your libraries", |ui| {
            if self.config.libraries.is_empty() {
                ui.label(RichText::new("No libraries configured yet.").size(10.0).color(theme::TEXT_DIM));
            }
            for (i, l) in self.config.libraries.iter().enumerate() {
                if i > 0 {
                    settings_divider(ui);
                }
                settings_row(ui, &l.name, &l.path.display().to_string(), |ui| {
                    if ui.button("Remove").clicked() {
                        remove = Some(i);
                    }
                    if l.default {
                        ui.label(RichText::new("Default").size(10.0).color(theme::accent_hover()));
                    } else if ui.button("Make default").clicked() {
                        make_default = Some(i);
                    }
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Add folder...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_title("Add a library folder").pick_folder() {
                        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("library").to_string();
                        changed |= self.config.add_library(&name, &p);
                    }
                }
                if ui.button("Rescan").clicked() {
                    changed = true;
                }
            });
        });
        let detected: Vec<_> = crate::config::detect_painter_libraries()
            .into_iter()
            .filter(|(_, p)| !self.config.libraries.iter().any(|l| &l.path == p))
            .collect();
        if !detected.is_empty() {
            settings_card(ui, "Found on this computer", |ui| {
                for (k, (name, p)) in detected.iter().enumerate() {
                    if k > 0 {
                        settings_divider(ui);
                    }
                    settings_row(ui, name, &p.display().to_string(), |ui| {
                        if ui.button("Add").clicked() {
                            changed |= self.config.add_library(name, p);
                        }
                    });
                }
            });
        }
        settings_note(
            ui,
            "Libraries are read in place from your own folders. ShardStroke never copies, bundles or redistributes their \
             content; check the licence of any third-party assets you use.",
        );
        if let Some(i) = make_default {
            self.config.set_default(i);
            changed = true;
        }
        if let Some(i) = remove {
            self.config.remove_library(i);
            changed = true;
        }
        if changed {
            self.config.save();
            self.rescan_libraries();
            self.status = format!("Libraries: {} asset(s) in {} location(s)", self.assets.len(), self.config.libraries.len());
        }
    }

    /// The windows of the mode on screen.
    fn mode_dock(&mut self) -> &mut dock::Dock {
        if self.baking {
            &mut self.dock_bake
        } else if self.material {
            &mut self.dock_mat
        } else {
            &mut self.dock
        }
    }

    /// Mode > Rendering (F10): the path-traced render of the viewport, in TEXTURE mode.
    pub fn set_rendering(&mut self) {
        self.material = false;
        self.baking = false;
        if self.path_trace_supported {
            self.path_trace = true;
        }
    }

    /// Mode > Painting (F9).
    pub fn set_painting(&mut self) {
        self.material = false;
        self.baking = false;
    }

    /// Painter's "display next/previous channel" (`C`) and "mesh map" (`B`) shortcuts.
    pub fn cycle_view(&mut self, group: ViewGroup, dir: i32) {
        let list: Vec<ViewKind> = VIEW_CHOICES
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| match (group, k) {
                (ViewGroup::Channels, ViewKind::Channel(_)) => true,
                (ViewGroup::MeshMaps, ViewKind::Bake(_)) => true,
                _ => false,
            })
            .collect();
        if list.is_empty() {
            return;
        }
        let next = match list.iter().position(|k| *k == self.view) {
            Some(i) => list[(i as i32 + dir).rem_euclid(list.len() as i32) as usize],
            None => list[0],
        };
        self.set_view(next);
        self.status = format!("View: {}", VIEW_CHOICES.iter().find(|(k, _)| *k == next).map(|(_, l)| *l).unwrap_or("?"));
    }

    pub fn set_view(&mut self, v: ViewKind) {
        trace_view("set_view");
        self.mask_preview = None;
        self.mask_edit = None;
        self.view = v;
        self.refresh_view();
    }

    /// Rebuild the per-set images of the selected channel / mesh-map view.
    fn refresh_view(&mut self) {
        trace_view("refresh_view");
        self.last_view_refresh = std::time::Instant::now();
        if let Some(images) = self.bake_view_images() {
            self.render_cmds.push(RenderCmd::SetView(images));
            return;
        }
        let images: Option<Vec<(u32, u32, Vec<u8>)>> = match self.view {
            ViewKind::Material => None,
            ViewKind::Bake(b) => Some(
                (0..self.stacks.len())
                    .map(|i| match self.bake_image(i, b) {
                        Some(img) => (img.w, img.h, image_rgba8(&img)),
                        None => (1, 1, vec![40, 40, 40, 255]), // set has no such map
                    })
                    .collect(),
            ),
            ViewKind::Channel(bit) => {
                let mut out: Vec<(u32, u32, Vec<u8>)> = Vec::new();
                for i in 0..self.stacks.len() {
                    let size = self.scene.texs.get(i).map(|t| t.w).unwrap_or(1024);
                    let full = view_res(size);
                    let have = self.view_cache.get(&(i, bit)).map(|e| e.0).unwrap_or(0);
                    // every pass the set goes through (1024, then its own size) is asked for once
                    for want in [size.clamp(64, 1024), full] {
                        if have < want && self.view_requested.insert((i, bit, want)) {
                            self.queue_compose(i, want, vec![bit], false);
                        }
                    }
                    match self.view_cache.get(&(i, bit)) {
                        Some((_, w, h, comps, bytes)) => {
                            let mut rgba = vec![255u8; (*w as usize) * (*h as usize) * 4];
                            for (px, src) in rgba.chunks_exact_mut(4).zip(bytes.chunks_exact(*comps as usize)) {
                                px[0] = src[0];
                                px[1] = src[(*comps as usize > 1) as usize];
                                px[2] = src[if *comps as usize > 2 { 2 } else { 0 }];
                            }
                            out.push((*w, *h, rgba));
                        }
                        // not composed yet: dark until the pass arrives (the view refreshes by itself)
                        None => out.push((1, 1, vec![40, 40, 40, 255])),
                    }
                }
                if out.iter().any(|(w, _, _)| *w == 1) {
                    self.status = "Composing the channel view in the background...".to_string();
                }
                Some(out)
            }
        };
        self.render_cmds.push(RenderCmd::SetView(images));
    }

    pub fn draw(&mut self, ctx: &egui::Context) {
        self.control_poll();
        if self.theme_dirty {
            self.theme_dirty = false;
            theme::apply(ctx);
        }
        // every new status message goes to the Log panel
        if self.status != self.log_last {
            self.log_last = self.status.clone();
            self.log.push((self.started.elapsed().as_secs_f32(), self.status.clone()));
            if self.log.len() > 2000 {
                self.log.drain(..500);
            }
        }
        if let Some(due) = self.autosave_due() {
            ctx.request_repaint_after(due.max(std::time::Duration::from_millis(500)));
        }
        // the Open dialog runs on its own thread: look for its answer every frame, and keep frames coming meanwhile
        self.poll_open_dialog();
        if self.open_dialog_rx.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        // diagnostic: SHARD_REOPEN="seconds;path" opens `path` that many seconds after the start (the File > Open
        // path of a project opened over another one, which the command line cannot reproduce)
        if let Some(spec) = self.reopen_spec.take() {
            match spec.split_once(';') {
                Some((secs, path)) if self.reopen_clock.elapsed().as_secs_f32() >= secs.parse().unwrap_or(0.0) => {
                    self.open_document(&PathBuf::from(path));
                }
                _ => self.reopen_spec = Some(spec),
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // diagnostic: SHARD_TOGGLE="seconds;layer name" toggles the eye of that layer of the active set once, like a
        // click in the layers panel (to time what an edit costs)
        if let Ok(spec) = std::env::var("SHARD_TOGGLE") {
            static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if let Some((secs, name)) = spec.split_once(';') {
                if !DONE.load(std::sync::atomic::Ordering::Relaxed) && self.reopen_clock.elapsed().as_secs_f32() >= secs.parse().unwrap_or(0.0) {
                    fn flip(ls: &mut [Layer], name: &str) -> bool {
                        for l in ls.iter_mut() {
                            if l.name == name {
                                l.visible = !l.visible;
                                return true;
                            }
                            if flip(&mut l.children, name) {
                                return true;
                            }
                        }
                        false
                    }
                    let a = self.active();
                    if let Some(st) = self.stacks.get_mut(a) {
                        if flip(&mut st.layers, name) {
                            DONE.store(true, std::sync::atomic::Ordering::Relaxed);
                            eprintln!("[toggle] {:.1}s: '{name}' toggled", self.reopen_clock.elapsed().as_secs_f32());
                            self.mark_recompose();
                        }
                    }
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        self.sync_stacks();
        self.poll_refine();
        self.pump_thumbs(ctx);
        self.settings_window(ctx);
        self.export_window(ctx);
        self.project_config_window(ctx);
        self.save_swatches();
        self.bake_window(ctx);
        self.new_project_window(ctx);
        self.recovery_window(ctx);
        self.pump_previews(ctx);
        self.picker_window(ctx);
        self.scene.active_set = self.active();
        // the window is the background; menu and status bars sit on it, the tool strips and the dock windows
        // are rounded cards with a gap between them
        let bar = |h: i8| egui::Frame::new().fill(theme::bar()).inner_margin(egui::Margin::symmetric(10, h));
        let gap = theme::GAP as i8;
        let card = |m: i8, outer: egui::Margin| {
            egui::Frame::new()
                .fill(theme::card())
                .corner_radius(theme::radius_card())
                .inner_margin(egui::Margin::same(m))
                .outer_margin(outer)
        };
        egui::TopBottomPanel::top("menu").exact_height(30.0).frame(bar(2)).show(ctx, |ui| {
            self.top_bar(ui)
        });
        // real loading progress (no splash): texture sets still composing in the background, as the kit's block bar
        let loading = self.loading_sets().count_ones();
        if loading == 0 && self.load_peak > 0 && self.status.starts_with("Composing") {
            // the progress ended: the "Composing ..." message would otherwise stay up
            self.status = "Ready".into();
        }
        self.load_peak = if loading == 0 { 0 } else { self.load_peak.max(loading) };
        egui::TopBottomPanel::bottom("status").exact_height(24.0).frame(bar(2)).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                if self.load_peak > 0 {
                    let done = self.load_peak - loading;
                    let (r, _) = ui.allocate_exact_size(vec2(120.0, 10.0), Sense::hover());
                    let shown = ui.ctx().animate_value_with_time(ui.id().with("load_bar"), done as f32 / self.load_peak as f32, theme::anim(0.2));
                    w::blocks(ui.painter(), r, shown.max(0.04), theme::accent(), theme::SLIDER_TRACK);
                    ui.label(RichText::new(format!("COMPOSING {done}/{} SETS", self.load_peak)).color(theme::TEXT).size(10.0));
                    ui.add_space(8.0);
                }
                // right: video memory of this process (sampled once a second; absent where the system doesn't
                // report it), the GPU and the graphics API
                let vram = self.stats.usage().vram.map(|b| format!("VRAM {:.1} GB", b as f64 / (1u64 << 30) as f64));
                let right = vram.into_iter().chain((!self.gpu_label.is_empty()).then(|| self.gpu_label.clone())).collect::<Vec<_>>().join("  ·  ");
                let right_w = ui.fonts(|f| f.layout_no_wrap(right.to_uppercase(), FontId::proportional(10.0), Color32::WHITE).size().x) + 16.0;
                // left: a prompt with the last message and a blinking cursor, then what is open
                let blink = theme::animation() == 0 || (ui.input(|i| i.time) * 2.0) as i64 % 2 == 0;
                if theme::animation() > 0 {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                }
                let autosave = match (self.config.autosave_secs, self.autosave_done) {
                    (0, _) => "AUTOSAVE OFF".to_string(),
                    (_, Some(t)) if t.elapsed().as_secs() < 60 => "AUTOSAVE JUST NOW".to_string(),
                    (_, Some(t)) => format!("AUTOSAVE {} MIN AGO", t.elapsed().as_secs() / 60),
                    (_, None) => "AUTOSAVE ON".to_string(),
                };
                let context = if self.material {
                    format!("{}  ·  {autosave}", self.graph.summary())
                } else {
                    let (a, n) = (self.active(), self.scene.texs.len());
                    let name = self.scene.mesh.set_names.get(a).cloned().unwrap_or_else(|| self.scene.mesh_name.clone());
                    let size = self.scene.texs.get(a).map(|t| t.w).unwrap_or(0);
                    format!("SET {}/{n}  ·  {}  ·  {size}  ·  {} TRIS  ·  {autosave}", a + 1, name.to_uppercase(), self.scene.mesh.triangle_count())
                };
                let left_w = (ui.available_width() - right_w).max(80.0);
                ui.allocate_ui_with_layout(vec2(left_w, 20.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(RichText::new("> ").color(theme::accent_hover()).size(10.0));
                    // long messages are cut (a truncating label would take the whole row from the cursor and context)
                    let msg: String = self.status.to_uppercase().chars().take(64).collect();
                    let msg = if self.status.chars().count() > 64 { format!("{msg}…") } else { msg };
                    ui.label(RichText::new(msg).color(theme::TEXT).size(10.0));
                    ui.label(RichText::new(if blink { "_" } else { " " }).color(theme::TEXT).size(10.0));
                    ui.add_space(18.0);
                    ui.add(egui::Label::new(RichText::new(context).color(theme::TEXT_DISABLED).size(10.0)).truncate());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(6.0);
                    ui.label(RichText::new(right.to_uppercase()).color(theme::TEXT_DIM).size(10.0));
                });
            });
        });
        let left = egui::Margin { left: gap, right: 0, top: gap, bottom: gap };
        let right = egui::Margin { left: 0, right: gap, top: gap, bottom: gap };
        if !self.hide_ui {
            // the strips: a frame around their buttons only (not the whole height of the window)
            let strip = |ui: &mut egui::Ui, f: &mut dyn FnMut(&mut egui::Ui)| {
                let slot = ui.painter().add(egui::Shape::Noop);
                // the glow of a lit button reaches past the panel: don't cut it at the panel's edge
                ui.set_clip_rect(ui.ctx().screen_rect());
                f(ui);
                // centred on the 32 px buttons with 6 px on each side, down to where the last button ended (the
                // panel's own rect is the window's full height)
                let cx = ui.max_rect().center().x;
                let top = ui.max_rect().min.y - 4.0;
                let r = Rect::from_min_max(pos2(cx - 22.0, top), pos2(cx + 22.0, ui.cursor().min.y));
                ui.painter().set(
                    slot,
                    egui::Shape::Vec(vec![
                        egui::Shape::rect_filled(r, theme::radius_card() as f32, theme::PANEL),
                        egui::Shape::rect_stroke(r, theme::radius_card() as f32, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside),
                    ]),
                );
            };
            let bare = |outer: egui::Margin| egui::Frame::new().inner_margin(egui::Margin::same(4)).outer_margin(outer);
            egui::SidePanel::left("tools")
                .exact_width(48.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(bare(left))
                .show(ctx, |ui| strip(ui, &mut |ui| self.tool_strip(ui)));
            egui::SidePanel::right("dockstrip")
                .exact_width(48.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(bare(right))
                .show(ctx, |ui| strip(ui, &mut |ui| self.dock_strip(ui)));
        }
        // every other window: docked on the left / right / bottom of the viewport or floating over it
        let area = ctx.available_rect().shrink(theme::GAP);
        let material = self.material;
        if material {
            // the graph is the background of MATERIAL mode, under its windows
            self.graph_canvas(ctx);
        }
        // a window can switch modes while the dock is out (EDIT on a procedural layer): it goes back where it came from
        let taken_from = (self.material, self.baking);
        let mut d = std::mem::replace(self.mode_dock(), dock::default_layout());
        let props_title = self.props_title;
        let locked = self.config.lock_layout;
        // windows that list things carry their count, drawn dimmer by the dock: "HISTORY [07]"
        let counts = [
            (Pane::TextureSetList, self.scene.texs.len()),
            (Pane::History, self.undo_stack.len() + self.redo_stack.len() + 1),
            (Pane::Assets, self.assets.len()),
            (Pane::Log, self.log.len()),
            (Pane::Nodes, graph::library_len()),
        ];
        let title = move |p: Pane| {
            let name = if p == Pane::Properties { props_title.to_string() } else { p.title().to_string() };
            match counts.iter().find(|(q, _)| *q == p) {
                Some((_, n)) => format!("{name} [{n:02}]"),
                None => name,
            }
        };
        self.free_area = if self.hide_ui { area } else { d.show_in(ctx, area, locked, &title, &mut |ui, p| self.pane_ui(ui, p)) };
        let now_in = (self.material, self.baking);
        (self.material, self.baking) = taken_from;
        *self.mode_dock() = d;
        (self.material, self.baking) = now_in;
        if let Some(l) = self.pending_layout.take() {
            self.dock = l;
        }
        if let Some(p) = self.pending_focus.take() {
            self.show_pane(p);
        }
        // an asset being dragged: its name follows the pointer
        if let (Some(d), Some(at)) = (egui::DragAndDrop::payload::<AssetDrag>(ctx), ctx.pointer_latest_pos()) {
            if let Some(asset) = self.assets.get(d.0) {
                let lp = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("asset_drag")));
                let g = lp.layout_no_wrap(asset.name.to_uppercase(), FontId::proportional(10.0), Color32::WHITE);
                let r = Rect::from_min_size(at + vec2(14.0, 10.0), g.size() + vec2(12.0, 8.0));
                lp.rect_filled(r, 0.0, theme::PANEL_ALT);
                lp.rect_stroke(r, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
                lp.galley(r.min + vec2(6.0, 4.0), g, Color32::WHITE);
            }
        }
        // the free area between the windows: the scene fills the window and is centred in it
        let full_free = self.free_area;
        if self.baking && full_free.is_finite() {
            self.free_area = bake::bake_3d_area(full_free);
        }
        let screen = ctx.screen_rect();
        self.views = if self.free_area.is_finite() && self.free_area.width() > 8.0 { self.free_area } else { screen };
        self.central = self.split_views(self.views);
        let c = if self.central.intersects(screen) { self.central.center() } else { self.views.center() };
        self.scene.cam.center = glam::Vec2::new(
            (c.x - screen.center().x) / (screen.width() * 0.5).max(1.0),
            -(c.y - screen.center().y) / (screen.height() * 0.5).max(1.0),
        );
        if self.material {
            self.graph_overlays(ctx);
        } else if self.baking {
            self.bake_viewports(ctx, full_free);
        } else if !self.hide_ui {
            self.uv_viewport(ctx);
            self.viewport_chrome(ctx);
            self.projector_gizmo(ctx);
            self.brush_cursor(ctx);
            self.quick_panel(ctx);
        }
        self.scene_hidden = self.material && !self.baking;
        self.start_screen(ctx);
        self.setup_window(ctx);
        self.material_name_dialog(ctx);
        self.save_layout_when_idle(ctx);
        // a drag over the layer eyes is one undo step: recorded once the button is released
        let eye_drag = w::drag_toggle_active(ctx, "layer_eye");
        if self.recompose {
            let a = self.active();
            for s in self.propagate_inheritance() {
                if s != a {
                    self.do_recompose(Some(s));
                }
            }
            if eye_drag {
                self.eye_drag_pending = true;
            } else {
                self.record_layer_change(a);
            }
            self.do_recompose(Some(a));
        } else if self.eye_drag_pending && !eye_drag {
            self.eye_drag_pending = false;
            let a = self.active();
            self.record_layer_change(a);
        }
    }

    // ------------------------------------------------------------ menu

    /// Top bar: the logo, the menus, the MATERIAL / TEXTURE mode tabs in the middle, the project name with its
    /// save dot on the right (yellow saving, green saved, red the last save failed).
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let full = ui.max_rect();
        let p = ui.painter().clone();
        p.hline(full.x_range(), full.bottom() + 1.5, Stroke::new(1.0, theme::BORDER));
        // the logo opens the start screen
        let lr = Rect::from_center_size(pos2(full.min.x + 8.0, full.center().y), vec2(17.0, 17.0));
        let lresp = ui.interact(lr.expand(4.0), ui.id().with("logo"), Sense::click()).on_hover_text("Start screen");
        let lh = ui.ctx().animate_bool_with_time(lresp.id, lresp.hovered() || self.start_open, theme::anim(0.16));
        theme::glow(&p, lr.shrink(3.0), theme::accent(), 0.5 * lh, 6);
        crate::icons::draw(&p, lr, Icon::Shard, w::mix(theme::TEXT, theme::accent_hover(), lh));
        if lresp.clicked() {
            self.start_open = true;
        }
        // mode tabs, centred on the window
        let tw = 86.0;
        let tabs = Rect::from_center_size(full.center(), vec2(tw * 2.0, 22.0));
        p.rect_filled(tabs, 0.0, theme::PANEL);
        p.rect_stroke(tabs, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
        // the highlight slides between the modes
        let current = !self.material as usize;
        let at = ui.ctx().animate_value_with_time(ui.id().with("mode_x"), current as f32, theme::anim(0.2));
        p.rect_filled(Rect::from_min_size(tabs.min + vec2(at * tw, 0.0), vec2(tw, 22.0)).shrink(1.0), 0.0, theme::SELECTED);
        let now = ui.input(|i| i.time);
        for (i, (label, tip)) in [("MATERIAL", "Material mode: the node graph (its engine is not built yet)"), ("TEXTURE", "Texture mode (F9)")].into_iter().enumerate() {
            let r = Rect::from_min_size(tabs.min + vec2(i as f32 * tw, 0.0), vec2(tw, 22.0));
            let resp = ui.interact(r, ui.id().with(("mode_tab", i)), Sense::click()).on_hover_text(tip);
            let on = ui.ctx().animate_bool_with_time(resp.id, current == i, theme::anim(0.16));
            let hov = ui.ctx().animate_bool_with_time(resp.id.with("h"), resp.hovered() && current != i, theme::anim(0.16));
            p.rect_filled(r.shrink(1.0), 0.0, w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, hov * (1.0 - on)));
            let dot = Rect::from_center_size(pos2(r.min.x + 12.0, r.center().y), vec2(5.0, 5.0));
            theme::glow(&p, dot, theme::accent(), 0.4 * on, 4);
            p.rect_filled(dot, 0.0, w::mix(Color32::TRANSPARENT, theme::accent(), on));
            p.text(r.center() + vec2(7.0 * on, 0.0), Align2::CENTER_CENTER, label, FontId::proportional(10.0), w::mix(theme::TEXT_DIM, theme::TEXT, on.max(hov)));
            if resp.clicked() && (current != i || self.baking) {
                self.material = i == 0;
                self.baking = false;
                self.mode_t = now;
            }
        }
        // project name + save dot
        let busy = self.autosave_busy.load(std::sync::atomic::Ordering::Relaxed);
        let error = self.save_error.lock().ok().and_then(|e| e.clone());
        let (dot_col, state) = match (&error, busy) {
            (_, true) => (theme::WARNING, "saving...".to_string()),
            (Some(e), false) => (theme::ERROR, e.clone()),
            (None, false) => {
                let edited = self.edit_rev != self.autosaved_rev;
                (Color32::from_rgb(76, 200, 106), if edited { "saved (edited since)".to_string() } else { "saved".to_string() })
            }
        };
        let dot = pos2(full.max.x - 6.0, full.center().y);
        let name = format!("{}.shard", self.doc_name).to_uppercase();
        let nr = p.text(pos2(dot.x - 12.0, dot.y), Align2::RIGHT_CENTER, name, FontId::proportional(10.0), theme::TEXT_DIM);
        theme::glow(&p, Rect::from_center_size(dot, vec2(6.0, 6.0)), dot_col, 0.35, 4);
        p.circle_filled(dot, 3.0, dot_col);
        ui.interact(nr.union(Rect::from_center_size(dot, vec2(10.0, 10.0))), ui.id().with("save_dot"), Sense::hover()).on_hover_text(state);
        if busy {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        let mut menus = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(pos2(full.min.x + 24.0, full.min.y), pos2(tabs.min.x - 8.0, full.max.y))));
        self.menu_bar(&mut menus);
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().button_padding = vec2(8.0, 2.0);
        egui::menu::bar(ui, |ui| {
            ui.menu_button("File", |ui| {
                ui.set_min_width(220.0);
                if ui.button("New project...   Ctrl+N").clicked() {
                    ui.close_menu();
                    self.open_new_project();
                }
                if ui.button("Open...   Ctrl+O").clicked() {
                    ui.close_menu();
                    self.open_dialog();
                }
                ui.add_enabled(false, egui::Button::new("Recent projects"));
                ui.add_enabled(false, egui::Button::new("Open sample project..."));
                ui.separator();
                ui.add_enabled(false, egui::Button::new("Close   Ctrl+F4"));
                if ui.button("Save   Ctrl+S").clicked() {
                    ui.close_menu();
                    self.save_current(false);
                }
                if ui.button("Save as...   Ctrl+Shift+S").clicked() {
                    ui.close_menu();
                    self.save_current(true);
                }
                ui.separator();
                if ui.button("Import mesh...").clicked() {
                    ui.close_menu();
                    self.import_mesh_dialog();
                }
                if ui.button("Start screen").clicked() {
                    ui.close_menu();
                    self.start_open = true;
                }
                if ui.button("Export Textures...   Ctrl+Shift+E").clicked() {
                    ui.close_menu();
                    self.open_export();
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    self.quit = true;
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui.add_enabled(!self.undo_stack.is_empty(), egui::Button::new("Undo   Ctrl+Z")).clicked() {
                    self.undo();
                    ui.close_menu();
                }
                if ui.add_enabled(!self.redo_stack.is_empty(), egui::Button::new("Redo   Ctrl+Y")).clicked() {
                    self.redo();
                    ui.close_menu();
                }
                ui.separator();
                if ui.button("Clear paint").clicked() {
                    self.scene.clear_paint();
                    ui.close_menu();
                }
                if ui.button("Project Configuration...").clicked() {
                    self.open_project_config();
                    ui.close_menu();
                }
                if ui.button("Settings...").clicked() {
                    self.settings_open = true;
                    ui.close_menu();
                }
            });
            ui.menu_button("Mode", |ui| {
                if ui.button("Bake Mesh Maps   F8").clicked() {
                    self.open_bake();
                    ui.close_menu();
                }
                if ui.button("Painting   F9").clicked() {
                    self.set_painting();
                    ui.close_menu();
                }
                if ui.add_enabled(self.path_trace_supported, egui::Button::new("Rendering   F10")).clicked() {
                    self.set_rendering();
                    ui.close_menu();
                }
                if ui.button("Material (graph)").clicked() {
                    self.material = true;
                    self.baking = false;
                    ui.close_menu();
                }
            });
            ui.menu_button("Window", |ui| {
                ui.set_min_width(200.0);
                ui.menu_button("Views", |ui| {
                    let panes: &[Pane] = if self.baking {
                        &Pane::BAKE
                    } else if self.material {
                        &Pane::MATERIAL
                    } else {
                        &Pane::ALL
                    };
                    for &pane in panes {
                        let d = self.mode_dock();
                        let mut on = d.contains(pane);
                        if w::checkbox(ui, &mut on, pane.title()).clicked() {
                            if on {
                                d.show(pane);
                            } else {
                                d.remove(pane);
                            }
                        }
                    }
                });
                ui.add_enabled(false, egui::Button::new("Toolbars"));
                if ui.button("Save UI Layout...").clicked() {
                    ui.close_menu();
                    if let (Some(json), Some(path)) = (
                        dock::layout_json(&self.dock),
                        rfd::FileDialog::new().add_filter("ShardStroke UI layout", &["json"]).set_file_name("layout.json").save_file(),
                    ) {
                        self.status = match std::fs::write(&path, json) {
                            Ok(()) => format!("UI layout saved to {}", path.display()),
                            Err(e) => format!("UI layout not saved: {e}"),
                        };
                    }
                }
                if ui.button("Load UI Layout...").clicked() {
                    ui.close_menu();
                    if let Some(path) = rfd::FileDialog::new().add_filter("ShardStroke UI layout", &["json"]).pick_file() {
                        match std::fs::read_to_string(&path).ok().and_then(|t| dock::parse_layout(&t)) {
                            Some(l) => self.dock = l,
                            None => self.status = format!("{} is not a UI layout", path.display()),
                        }
                    }
                }
                let mut lock = self.config.lock_layout;
                if w::checkbox(ui, &mut lock, "Lock layout").on_hover_text("No X, no moving, tabbing, splitting or resizing of the windows").clicked() {
                    self.config.lock_layout = lock;
                    self.config.save();
                }
                // the layout of the mode on screen only
                if ui.button("Reset layout").clicked() {
                    ui.close_menu();
                    *self.mode_dock() = if self.baking {
                        dock::bake_layout()
                    } else if self.material {
                        dock::material_layout()
                    } else {
                        dock::default_layout()
                    };
                }
            });
            ui.menu_button("Viewport", |ui| {
                for (label, key, l) in [("3D and 2D", "F1", uv::ViewLayout::Both), ("3D only", "F2", uv::ViewLayout::Only3d), ("2D only", "F3", uv::ViewLayout::Only2d)] {
                    if ui.add(egui::Button::new(label).shortcut_text(key).selected(self.uv.layout == l)).clicked() {
                        self.set_view_layout(l);
                        ui.close_menu();
                    }
                }
                if ui.add(egui::Button::new("Swap 3D and 2D").shortcut_text("F4")).clicked() {
                    self.swap_views();
                    ui.close_menu();
                }
                ui.separator();
                if ui.button("Show entire mesh   F").clicked() {
                    self.scene.cam = crate::scene::Camera::new();
                    ui.close_menu();
                }
                if ui.button("Display next channel   C").clicked() {
                    self.cycle_view(ViewGroup::Channels, 1);
                    ui.close_menu();
                }
                if ui.button("Display material   M").clicked() {
                    self.set_view(ViewKind::Material);
                    ui.close_menu();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("Setup...").on_hover_text("Style, font, highlight, animation, layout and autosave").clicked() {
                    ui.close_menu();
                    self.open_setup();
                }
                ui.label("ShardStroke (early build)");
            });
        });
    }

    // ------------------------------------------------------------ tool strip / dock strip

    fn tool_strip(&mut self, ui: &mut egui::Ui) {
        if self.material {
            self.graph_strip(ui);
            return;
        }
        ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            let items: [(Icon, Option<Tool>, &str); 7] = [
                (Icon::Brush, Some(Tool::Paint), "Paint (1)"),
                (Icon::Eraser, Some(Tool::Eraser), "Eraser (2)"),
                (Icon::Cube, None, "Projection (3)"),
                (Icon::PolyFill, Some(Tool::PolyFill), "Polygon Fill (4)"),
                (Icon::Smudge, Some(Tool::Smudge), "Smudge (5)"),
                (Icon::Clone, Some(Tool::Clone), "Clone (6)"),
                (Icon::Picker, None, "Material picker (P)"),
            ];
            for (icon, tool, tip) in items {
                let enabled = tool.is_some();
                let sel = tool == Some(self.scene.tool);
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), if enabled { Sense::click() } else { Sense::hover() });
                w::paint_icon_button(ui, rect, &resp, icon, sel, enabled);
                w::flyout_mark(ui, rect);
                let resp = if enabled { resp.on_hover_text(tip) } else { resp.on_hover_text(format!("{tip} - not implemented yet")) };
                if resp.clicked() {
                    if let Some(t) = tool {
                        self.scene.tool = t;
                        self.props_sel = None;
                    }
                }
            }
            ui.add_space(4.0);
            w::separator(ui);
            ui.add_space(4.0);
            for (icon, tip) in [(Icon::Select, "Select"), (Icon::Camera, "Camera")] {
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                w::paint_icon_button(ui, rect, &resp, icon, false, false);
                resp.on_hover_text(format!("{tip} - not implemented yet"));
            }
        });
    }

    /// Window buttons down the right edge: each one is lit while its window is in the layout. Every window has
    /// one (Layers, Properties, Texture set list and Log had none before).
    fn dock_strip(&mut self, ui: &mut egui::Ui) {
        if self.material {
            self.graph_dock_strip(ui);
            return;
        }
        ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            let buttons: [(Icon, &str, Option<Pane>); 11] = [
                (Icon::Layers, "Layers", Some(Pane::Layers)),
                (Icon::Sliders, "Properties", Some(Pane::Properties)),
                (Icon::Grid, "Texture set list", Some(Pane::TextureSetList)),
                (Icon::Cube, "Texture set settings", Some(Pane::TextureSetSettings)),
                (Icon::Display, "Display settings", Some(Pane::DisplaySettings)),
                (Icon::Shader, "Shader settings", Some(Pane::ShaderSettings)),
                (Icon::Environment, "Environment", Some(Pane::DisplaySettings)),
                (Icon::History, "History", Some(Pane::History)),
                (Icon::Assets, "Assets", Some(Pane::Assets)),
                (Icon::Terminal, "Log", Some(Pane::Log)),
                (Icon::Export, "Export textures", None),
            ];
            for (icon, tip, pane) in buttons {
                if pane.is_none() {
                    ui.add_space(4.0);
                    w::separator(ui);
                    ui.add_space(4.0);
                }
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                let shown = pane.is_some_and(|p| self.dock.contains(p));
                // lit = soft accent and a mark on the edge (many can be lit at once); hover inverts
                let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), shown, theme::anim(0.16));
                let hov = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), theme::anim(0.16));
                let p = ui.painter();
                let [r, g, b] = theme::accent_rgb();
                let rad = theme::radius() as f32;
                p.rect_filled(rect, rad, w::mix(Color32::TRANSPARENT, Color32::from_rgba_unmultiplied(r, g, b, 56), on));
                p.rect_filled(rect, rad, w::mix(Color32::TRANSPARENT, theme::TEXT, hov));
                p.rect_filled(Rect::from_min_size(pos2(rect.max.x + 1.0, rect.min.y + 6.0), vec2(2.0, (rect.height() - 12.0) * on)), 0.0, theme::accent());
                let col = w::mix(w::mix(theme::TEXT_DIM, theme::TEXT, on), theme::BG_VIEWPORT, hov);
                crate::icons::draw(p, rect.shrink(8.0), icon, col);
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.on_hover_text(tip).clicked() {
                    match pane {
                        Some(p) if shown && tip != "Environment" => {
                            // a hidden tab comes to the front first; a showing window closes
                            if self.dock.shown(p) {
                                self.dock.remove(p);
                            } else {
                                self.show_pane(p);
                            }
                        }
                        Some(p) => {
                            self.show_pane(p);
                            if tip == "Environment" {
                                self.shading_open = true;
                            }
                        }
                        None => self.export_dialog(),
                    }
                }
            }
        });
    }

    fn export_dialog(&mut self) {
        self.open_export();
    }

    /// File > Export Textures (Ctrl+Shift+E): the export dialog, every texture set ticked.
    pub fn open_export(&mut self) {
        self.export_open = true;
        self.export_sets = vec![true; self.stacks.len()];
        self.export_result = None;
    }

    /// The Export Textures dialog: texture sets, output folder, template, file type, size, padding, normals.
    fn export_window(&mut self, ctx: &egui::Context) {
        use crate::export::{templates, BitDepth, FileType, NormalFormat};
        if !self.export_open {
            return;
        }
        let all = templates();
        let cfg = self.config.export;
        let tpl = (cfg[0].max(0) as usize).min(all.len() - 1);
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(22))
            .shadow(egui::epaint::Shadow { offset: [0, 14], blur: 44, spread: 0, color: Color32::from_black_alpha(170) });
        let mut run = false;
        let mut close = false;
        let mut cfg_new = cfg;
        let modal = egui::Modal::new(egui::Id::new("export_textures"))
            .area(egui::Modal::default_area(egui::Id::new("export_textures")).fade_in(false))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(150))
            .show(ctx, |ui| {
                ui.set_width(760.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("EXPORT TEXTURES").size(12.0).color(Color32::WHITE));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if w::icon_button(ui, Icon::Close, 24.0, false, true).on_hover_text("Close (Esc)").clicked() {
                            close = true;
                        }
                    });
                });
                ui.label(RichText::new("WRITE THE TEXTURE SETS WITH AN OUTPUT TEMPLATE").size(8.0).color(theme::TEXT_DIM));
                ui.add_space(14.0);
                ui.horizontal_top(|ui| {
                    // ---- texture sets
                    ui.vertical(|ui| {
                        ui.set_width(220.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("TEXTURE SETS [{:02}]", self.stacks.len())).size(8.0).color(theme::TEXT_DIM));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("None").clicked() {
                                    self.export_sets.iter_mut().for_each(|v| *v = false);
                                }
                                if ui.small_button("All").clicked() {
                                    self.export_sets.iter_mut().for_each(|v| *v = true);
                                }
                            });
                        });
                        egui::Frame::new().fill(theme::WELL).stroke(Stroke::new(1.0, theme::BORDER)).corner_radius(0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical().id_salt("export_sets").max_height(330.0).show(ui, |ui| {
                                self.export_sets.resize(self.stacks.len(), true);
                                for (i, st) in self.stacks.iter().enumerate() {
                                    let size = self.scene.texs.get(i).map(|t| t.w).unwrap_or(0);
                                    ui.horizontal(|ui| {
                                        w::checkbox(ui, &mut self.export_sets[i], RichText::new(st.name.to_uppercase()).size(10.0));
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.label(RichText::new(format!("{size}")).size(10.0).color(theme::TEXT_DIM));
                                        });
                                    });
                                }
                            });
                        });
                    });
                    ui.add_space(18.0);
                    // ---- settings
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        let dir = self.config.export_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_else(|| "(choose a folder)".into());
                        settings_row(ui, "Output directory", &dir, |ui| {
                            if ui.button("Browse...").clicked() {
                                if let Some(d) = rfd::FileDialog::new().set_title("Export textures to").pick_folder() {
                                    self.config.export_dir = Some(d);
                                    self.config.save();
                                }
                            }
                        });
                        settings_divider(ui);
                        let names: Vec<&str> = all.iter().map(|t| t.name).collect();
                        if let Some(k) = w::form_combo(ui, "export_tpl", "Output template", names[tpl], &names, true) {
                            cfg_new[0] = k as i32;
                        }
                        let t = &all[tpl];
                        ui.label(RichText::new(t.description).size(10.0).color(theme::TEXT_DIM));
                        let files: Vec<String> = if t.outputs.is_empty() {
                            vec!["$set_BCR".into(), "$set_NMO".into()]
                        } else {
                            t.outputs.iter().map(|o| format!("{}{}", o.name, if o.optional { " (if any)" } else { "" })).collect()
                        };
                        ui.label(RichText::new(files.join("   ")).font(FontId::monospace(10.0)).color(theme::TEXT));
                        settings_divider(ui);
                        let arma = t.outputs.is_empty();
                        // templates that keep data in alpha need a format with alpha
                        let needs_alpha = arma || t.outputs.iter().any(|o| o.channels[3] != crate::export::Src::One);
                        let ft = FileType::ALL[(cfg[1].max(0) as usize).min(FileType::ALL.len() - 1)];
                        let types: Vec<(&str, bool, &str)> = FileType::ALL
                            .iter()
                            .map(|f| (f.label(), f.has_alpha() || !needs_alpha, "This template keeps data in the alpha channel"))
                            .collect();
                        ui.label(RichText::new("File type").size(10.0).color(theme::TEXT));
                        if let Some(k) = w::segmented(ui, &types, FileType::ALL.iter().position(|f| *f == ft).unwrap_or(0)) {
                            cfg_new[1] = k as i32;
                            cfg_new[5] = 0;
                        }
                        let depths = ft.depths();
                        let cur_depth = depths.get(cfg[5].max(0) as usize).copied().unwrap_or(depths[0]);
                        let labels: Vec<&str> = depths.iter().map(|d| d.label()).collect();
                        if let Some(k) = w::form_combo(ui, "export_depth", "Bit depth", cur_depth.label(), &labels, depths.len() > 1) {
                            cfg_new[5] = k as i32;
                        }
                        if cur_depth == BitDepth::F16 || cur_depth == BitDepth::F32 {
                            ui.label(RichText::new("Float files keep values above 1.").size(10.0).color(theme::TEXT_DIM));
                        }
                        let colours = self.colours();
                        let auto = colours.export_space(cur_depth.colour_depth());
                        let auto = format!("Project ({auto})");
                        let spaces = colours.spaces(true);
                        let mut items: Vec<&str> = vec![&auto];
                        items.extend(spaces.iter().map(String::as_str));
                        let cur = self.export_space.clone().filter(|s| spaces.contains(s)).unwrap_or_else(|| auto.clone());
                        if let Some(k) = w::form_combo(ui, "export_space", "Color space", &cur, &items, true) {
                            self.export_space = (k > 0).then(|| spaces[k - 1].clone());
                        }
                        colour::toggle(ui, "Color space in the file names", &mut self.export_name_space);
                        let sizes = [(0, "Each set's own"), (512, "512"), (1024, "1024"), (2048, "2048"), (4096, "4096")];
                        let cur = sizes.iter().find(|s| s.0 == cfg[2]).map(|s| s.1).unwrap_or("Each set's own");
                        let labels: Vec<&str> = sizes.iter().map(|s| s.1).collect();
                        if let Some(k) = w::form_combo(ui, "export_size", "Size", cur, &labels, true) {
                            cfg_new[2] = sizes[k].0;
                        }
                        let pads = [(-1, "Dilation infinite"), (32, "32 px"), (16, "16 px"), (8, "8 px"), (0, "None")];
                        let cur = pads.iter().find(|p| p.0 == cfg[3]).map(|p| p.1).unwrap_or("Dilation infinite");
                        let labels: Vec<&str> = pads.iter().map(|p| p.1).collect();
                        if let Some(k) = w::form_combo(ui, "export_pad", "Padding", cur, &labels, true) {
                            cfg_new[3] = pads[k].0;
                        }
                        let tpl_gl = matches!(t.normal, NormalFormat::OpenGl);
                        let from_tpl = format!("From template ({})", if tpl_gl { "OpenGL" } else { "DirectX" });
                        let normals = [from_tpl.as_str(), "OpenGL", "DirectX"];
                        let cur = normals[(cfg[4].clamp(0, 2)) as usize];
                        if let Some(k) = w::form_combo(ui, "export_nrm", "Normal map", cur, &normals, !arma) {
                            cfg_new[4] = k as i32;
                        }
                    });
                });
                ui.add_space(16.0);
                // while it writes: the kit's block bar, set by set
                if let Some(run) = &self.export_run {
                    let n = run.sets.len().max(1);
                    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 12.0), Sense::hover());
                    w::blocks(ui.painter(), bar, run.done as f32 / n as f32, theme::accent(), theme::SLIDER_TRACK);
                    let name = run.sets.get(run.done).and_then(|i| self.stacks.get(*i)).map(|s| s.name.to_uppercase()).unwrap_or_default();
                    ui.label(RichText::new(format!("WRITING SET {}/{}  ·  {name}  ·  {} FILE(S)", (run.done + 1).min(n), n, run.files)).size(8.0).color(theme::TEXT));
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    if let Some(r) = &self.export_result {
                        ui.add(egui::Label::new(RichText::new(r).size(10.0).color(theme::TEXT_DIM)).wrap());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let n = self.export_sets.iter().filter(|v| **v).count();
                        let ready = n > 0 && self.config.export_dir.is_some() && self.export_run.is_none();
                        let label = RichText::new(format!("EXPORT {n} SET(S)")).size(10.0).color(theme::on_accent());
                        // the primary action carries the kit's glow, under the button
                        let slot = ui.painter().add(egui::Shape::Noop);
                        let b = ui.add_enabled(ready, egui::Button::new(label).fill(theme::accent()).min_size(vec2(150.0, 30.0)));
                        if ready && !b.hovered() {
                            let [r, g, bl] = theme::accent_rgb();
                            let shadow = egui::epaint::Shadow { offset: [0, 0], blur: 12, spread: 3, color: Color32::from_rgba_unmultiplied(r, g, bl, 128) };
                            ui.painter().set(slot, shadow.as_shape(b.rect, 0.0));
                        }
                        if b.clicked() {
                            run = true;
                        }
                        if ui.add(egui::Button::new("Cancel").min_size(vec2(90.0, 30.0))).clicked() {
                            close = true;
                        }
                    });
                });
            });
        if cfg_new != cfg {
            self.config.export = cfg_new;
            self.config.save();
        }
        if run && self.export_run.is_none() {
            let c = self.config.export;
            let file_type = FileType::ALL[(c[1].max(0) as usize).min(FileType::ALL.len() - 1)];
            let opts = crate::export::ExportOptions {
                template: c[0].max(0) as usize,
                file_type,
                depth: file_type.depths().get(c[5].max(0) as usize).copied().unwrap_or(file_type.depths()[0]),
                size: (c[2] > 0).then_some(c[2] as u32),
                padding: (c[3] >= 0).then_some(c[3] as u32),
                normal: match c[4] {
                    1 => Some(NormalFormat::OpenGl),
                    2 => Some(NormalFormat::DirectX),
                    _ => None,
                },
                space: self.export_space.clone(),
                name_space: self.export_name_space,
            };
            let dir = self.config.export_dir.clone().unwrap_or_default();
            let sets: Vec<usize> = (0..self.stacks.len()).filter(|i| self.export_sets.get(*i).copied().unwrap_or(false)).collect();
            self.export_result = None;
            self.export_run = Some(ExportRun { sets, done: 0, files: 0, opts, dir, t0: std::time::Instant::now(), shown: false });
        }
        // one set per frame; the frame that starts it has already drawn the progress
        if let Some(mut run) = self.export_run.take() {
            if !run.shown {
                run.shown = true;
                self.export_run = Some(run);
                ctx.request_repaint();
            } else if run.done < run.sets.len() {
                match crate::export::export_template(self, run.sets[run.done], &run.dir, &run.opts) {
                    Ok(f) => {
                        run.files += f.len();
                        run.done += 1;
                        self.export_run = Some(run);
                        ctx.request_repaint();
                    }
                    Err(e) => {
                        let msg = format!("Export failed: {e}");
                        self.status = msg.clone();
                        self.export_result = Some(msg);
                    }
                }
            } else {
                let msg = format!("Exported {} file(s) to {} in {:.1} s", run.files, run.dir.display(), run.t0.elapsed().as_secs_f32());
                self.status = msg.clone();
                self.export_result = Some(msg);
            }
        }
        // the dialog stays while it writes (closing it would pause the export)
        if (close || modal.should_close()) && self.export_run.is_none() {
            self.export_open = false;
        }
    }

    /// Display Settings (Painter's dock panel): environment, camera, viewer, post effects.
    fn display_settings_pane(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().id_salt("display_settings").auto_shrink([false, false]).show(ui, |ui| {
            w::form_title(ui, "ENVIRONMENT SETTINGS", true, false);
            let names: Vec<String> = self
                .hdri_files
                .iter()
                .map(|p| p.file_stem().and_then(|s| s.to_str()).unwrap_or("?").replace('_', " "))
                .collect();
            let current = self.hdri_current.and_then(|i| names.get(i).cloned()).unwrap_or_else(|| self.env.name.clone());
            let items: Vec<&str> = names.iter().map(String::as_str).collect();
            if let Some(k) = w::form_combo(ui, "ds_hdri", "Environment map", &current, &items, !items.is_empty()) {
                self.load_hdri(k);
            }
            let mut deg = self.env_yaw.to_degrees().rem_euclid(360.0);
            if w::form_slider(ui, "Environment rotation", &mut deg, 0.0..=360.0, 0) {
                self.env_yaw = deg.to_radians();
            }
            w::form_slider(ui, "Environment exposure (EV)", &mut self.exposure_ev, -5.0..=5.0, 2);
            if w::form_toggle(ui, "Show environment", self.show_background) {
                self.show_background = !self.show_background;
            }
            w::form_title(ui, "CAMERA SETTINGS", false, false);
            w::form_slider(ui, "Field of view (deg)", &mut self.scene.cam.fov, 5.0..=120.0, 0);
            self.view_combo(ui, "ds_cs");
            w::form_title(ui, "VIEWER SETTINGS", false, false);
            w::form_slider(ui, "Ambient occlusion intensity", &mut self.ao_intensity, 0.0..=1.0, 2);
            let levels = [(1u32, "Off"), (2, "2x"), (4, "4x"), (8, "8x")];
            let items: Vec<(&str, bool, &str)> =
                levels.iter().map(|(n, l)| (*l, self.msaa_supported.contains(n), "Not supported by this GPU")).collect();
            let want = self.config.viewport_msaa;
            let cur = levels.iter().rposition(|(n, _)| *n <= want && self.msaa_supported.contains(n)).unwrap_or(0);
            ui.label(RichText::new("Antialiasing").size(10.0).color(theme::TEXT));
            if let Some(k) = w::segmented(ui, &items, cur) {
                self.config.viewport_msaa = levels[k].0;
                self.config.save();
            }
            ui.add_space(6.0);
            self.post_effects_ui(ui);
        });
    }

    /// Shader Settings: the shader of the project and its parameters.
    fn shader_settings_pane(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().id_salt("shader_settings").auto_shrink([false, false]).show(ui, |ui| {
            w::form_title(ui, "SHADER", true, false);
            w::form_combo(ui, "ss_shader", "Shader", "PBR Metal / Rough", &["PBR Metal / Rough"], false);
            // the details on hover; a short line under the field
            ui.label(RichText::new("GGX + LAMBERT  ·  IMAGE-BASED LIGHTING  ·  6 CHANNELS").size(8.0).color(theme::TEXT_DISABLED))
                .on_hover_text(
                    "PBR - Metallic Roughness: GGX specular with Smith visibility, Lambert diffuse, split-sum image-based lighting with \
                     spherical-harmonics irradiance. Channels: base color, roughness, metallic, normal, height, emissive.",
                );
            w::form_title(ui, "PARAMETERS", false, false);
            w::form_slider(ui, "AO intensity", &mut self.ao_intensity, 0.0..=1.0, 2);
            w::form_slider(ui, "Emissive intensity", &mut self.emissive_intensity, 0.0..=10.0, 2);
            ui.label(RichText::new("READ FROM THE PROJECT'S SHADER WHEN IT OPENS").size(8.0).color(theme::TEXT_DISABLED));
        });
    }

    /// History: every undoable step; a click goes back (or forward) to it.
    fn history_pane(&mut self, ui: &mut egui::Ui) {
        let done: Vec<String> = self.undo_stack.iter().map(|e| e.label().to_string()).collect();
        let undone: Vec<String> = self.redo_stack.iter().rev().map(|e| e.label().to_string()).collect();
        let n = done.len() as i64;
        let mut jump = 0i64;
        egui::ScrollArea::vertical().id_salt("history").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            let rows = std::iter::once(("Project opened".to_string(), false))
                .chain(done.iter().map(|l| (l.clone(), false)))
                .chain(undone.iter().map(|l| (l.clone(), true)));
            // the kit's rows: step number, what it did, the current one lit with an accent bar and NOW
            for (i, (label, is_undone)) in rows.enumerate() {
                // row i is the state after i steps
                let steps = n - i as i64;
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click());
                let cur = steps == 0;
                let s = ui.ctx().animate_bool_with_time(resp.id.with("cur"), cur, theme::anim(0.16));
                let h = ui.ctx().animate_bool_with_time(resp.id.with("h"), resp.hovered(), theme::anim(0.16));
                let p = ui.painter();
                p.rect_filled(r, 0.0, w::mix(w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, h), theme::SELECTED, s));
                p.rect_filled(Rect::from_min_size(r.min, vec2(2.0, r.height() * s)), 0.0, theme::accent());
                p.text(pos2(r.min.x + 10.0, r.center().y), Align2::LEFT_CENTER, format!("{i:02}"), FontId::proportional(8.0), theme::TEXT_DISABLED);
                let name = if is_undone { format!("{} (undone)", label.to_uppercase()) } else { label.to_uppercase() };
                let col = if is_undone { theme::TEXT_DISABLED } else { w::mix(theme::TEXT_DIM, Color32::WHITE, s.max(h)) };
                p.text(pos2(r.min.x + 34.0, r.center().y), Align2::LEFT_CENTER, name, FontId::proportional(10.0), col);
                if cur {
                    let t = p.text(pos2(r.max.x - 10.0, r.center().y), Align2::RIGHT_CENTER, "NOW", FontId::proportional(8.0), theme::accent());
                    p.rect_stroke(t.expand2(vec2(5.0, 3.0)), 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Outside);
                }
                if resp.on_hover_text("Return to this step").clicked() {
                    jump = steps;
                }
            }
        });
        for _ in 0..jump.max(0) {
            self.undo();
        }
        for _ in 0..(-jump).max(0) {
            self.redo();
        }
    }

    /// Log: the messages of the session (the history of the status line).
    fn log_pane(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(RichText::new(match self.log.len() { 1 => "1 LINE".to_string(), n => format!("{n} LINES") }).size(8.0).color(theme::TEXT_DISABLED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                if ui.small_button("Clear").clicked() {
                    self.log.clear();
                }
                if ui.small_button("Copy").clicked() {
                    let text: Vec<String> = self.log.iter().map(|(t, m)| format!("{t:>8.1}s  {m}")).collect();
                    ui.ctx().copy_text(text.join("
"));
                }
            });
        });
        w::separator(ui);
        // one row per line: the time in a dim right-aligned column, the message wrapping beside it;
        // errors and warnings take their colour
        const TIME_W: f32 = 52.0;
        egui::ScrollArea::vertical().id_salt("log").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            for (t, m) in &self.log {
                let low = m.to_lowercase();
                let color = if low.contains("error") || low.contains("failed") {
                    theme::ERROR
                } else if low.contains("warn") {
                    theme::WARNING
                } else {
                    theme::TEXT
                };
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.allocate_ui_with_layout(
                        egui::vec2(TIME_W, 12.0),
                        egui::Layout::right_to_left(egui::Align::Min),
                        |ui| {
                            ui.set_width(TIME_W);
                            ui.label(RichText::new(format!("{t:.1}s")).size(8.0).color(theme::TEXT_DISABLED));
                        },
                    );
                    ui.add(egui::Label::new(RichText::new(m).size(10.0).color(color)).wrap());
                });
            }
        });
    }

    // ------------------------------------------------------------ left dock

    fn properties_pane(&mut self, ui: &mut egui::Ui) {
        // the properties tab is universal: it follows the last thing the user picked (a tool or a layer /
        // effect) instead of keeping a stale selection
        if self.scene.tool != self.props_last_tool {
            self.props_last_tool = self.scene.tool;
            self.props_sel = None;
        }
        let info = if self.props_sel.is_some() {
            let r = self.props_panel();
            if r.is_none() {
                self.props_sel = None;
            }
            r
        } else {
            None
        };
        self.props_title = match (&info, self.scene.tool) {
            (Some((PanelKind::Fill, _)), _) => "Properties // Fill",
            (Some((PanelKind::Generator, _)), _) => "Properties // Generator",
            (Some((PanelKind::Filter, _)), _) => "Properties // Filter",
            (None, Tool::Paint) => "Properties // Paint",
            (None, Tool::Eraser) => "Properties // Eraser",
            (None, Tool::PolyFill) => "Properties // Polygon fill",
            (None, Tool::Smudge) => "Properties // Smudge",
            (None, Tool::Clone) => "Properties // Clone",
        };
        if let Some((kind, iface)) = info {
            if self.props_body(ui, kind, iface) {
                return;
            }
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.preview_row(ui);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (i, icon) in [Icon::Brush, Icon::Alpha, Icon::Stencil, Icon::Material].into_iter().enumerate() {
                    if w::icon_button(ui, icon, 28.0, self.props_tab == i, true).clicked() {
                        self.props_tab = i;
                    }
                }
            });
            ui.add_space(6.0);
            self.tool_section(ui);
            w::title_row(ui, "BRUSH", true);
            self.brush_sections(ui);
            w::separator(ui);
            w::title_row(ui, "ALPHA", false);
            self.alpha_section(ui);
            w::separator(ui);
            w::title_row(ui, "STENCIL", false);
            ui.add_enabled_ui(false, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Tiling mode");
                    egui::ComboBox::from_id_salt("stencil_tiling").icon(w::combo_icon).selected_text("No Tiling").show_ui(ui, |_| {});
                });
                resource_button(ui, "Stencil", "No Resource Selected");
            });
            w::separator(ui);
            w::title_row(ui, "MATERIAL", true);
            self.material_section(ui);
            ui.add_space(20.0);
        });
    }

    /// What the universal PROPERTIES tab shows for the selected effect (mask row or fill/filter layer
    /// content), like Painter: FILL (projection, UV transformations and the source parameters), GENERATOR
    /// (graph parameters) or FILTER. `None` = nothing selected (the tool's own properties are shown).
    fn props_panel(&mut self) -> Option<(PanelKind, Option<std::sync::Arc<shard_formats::sbsar::Interface>>)> {
        use shard_model::EffectKind as K;
        let (path, pos, in_mask) = self.props_sel.clone()?;
        let a = self.active();
        let (is_filter, is_fill, resource, graph) = {
            let e = props_effect_mut(&mut self.stacks[a].layers, &path, pos, in_mask)?;
            let (resource, graph) = match effect_procedural_mut(e) {
                Some(p) => (p.resource.clone(), p.graph_name().map(str::to_string)),
                None => (None, None),
            };
            (matches!(e.kind, K::Filter { .. }), matches!(e.kind, K::Fill(_)), resource, graph)
        };
        if !is_filter && !is_fill {
            return None;
        }
        let iface = resource.and_then(|r| {
            if !self.iface_cache.contains_key(&r) {
                let i = shard_compose::native::interface(&r)
                    .or_else(|| self.bitmaps.as_ref().and_then(|b| b.sbsar_interface(&r)))
                    .map(std::sync::Arc::new);
                self.iface_cache.insert(r.clone(), i);
            }
            self.iface_cache.get(&r).cloned().flatten()
        });
        // Painter: the mesh-aware "Generators" (mg_*) have their own tab; grunges and other procedural
        // textures are plain fills with a grayscale / material source
        let cat = iface.as_ref().map(|i| i.category.to_lowercase()).unwrap_or_default();
        let kind = if is_filter || cat.contains("filter") {
            PanelKind::Filter
        } else if graph.as_deref().is_some_and(|n| n.starts_with("mg_")) || cat == "generator" {
            PanelKind::Generator
        } else {
            PanelKind::Fill
        };
        Some((kind, iface))
    }

    /// Body of the properties tab for the selected effect. Returns whether anything was drawn.
    fn props_body(
        &mut self,
        ui: &mut egui::Ui,
        kind: PanelKind,
        iface: Option<std::sync::Arc<shard_formats::sbsar::Interface>>,
    ) -> bool {
        use shard_model::EffectKind as K;
        let Some((path, pos, in_mask)) = self.props_sel.clone() else { return false };
        let a = self.active();
        // previews of the resources of the fill's sources (resolved before the effect is borrowed)
        let resources: Vec<String> = match props_effect_mut(&mut self.stacks[a].layers, &path, pos, in_mask) {
            Some(Effect { kind: K::Fill(f), .. }) => f
                .sources
                .iter()
                .filter_map(|s| match s {
                    Source::Procedural { procedural, .. } if !shard_compose::penumbra::is_graph_source(procedural) => procedural.resource.clone(),
                    Source::Bitmap { resource, .. } => resource.clone(),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let slot_thumbs: std::collections::HashMap<String, egui::TextureHandle> =
            resources.into_iter().filter_map(|r| self.source_preview(&r).map(|t| (r, t))).collect();
        let ctx_res = self.scene.texs.get(a).map(|t| (t.w, t.h)).unwrap_or((1024, 1024));
        let mesh = self.mesh_box();
        let colours = self.colours();
        let Some(e) = props_effect_mut(&mut self.stacks[a].layers, &path, pos, in_mask) else { return false };
        let mut changed = false;
        let mut open_picker: Option<usize> = None;
        let mut graph_act: Option<graph::GraphAct> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            match (&mut e.kind, kind) {
                (K::Fill(f), PanelKind::Fill) => {
                    changed |= draw_fill_section(ui, f, mesh);
                    if f.graph.is_some() {
                        let (c, act) = graph::draw_graph_section(ui, f);
                        changed |= c;
                        graph_act = graph_act.or(act);
                    } else {
                        changed |= draw_fill_sources(ui, f, in_mask, iface.as_deref(), &slot_thumbs, ctx_res, &mut open_picker, &colours);
                    }
                }
                (K::Fill(f), _) => {
                    // generator: its graph parameters only
                    if let Some(proc_) = f.sources.iter_mut().find_map(|s| match s {
                        Source::Procedural { procedural, .. } => Some(procedural),
                        _ => None,
                    }) {
                        if let Some(i) = iface.as_deref() {
                            ui.label(RichText::new(&i.label).strong().size(12.0));
                            if !i.description.is_empty() {
                                ui.label(RichText::new(&i.description).color(theme::TEXT_DIM).size(10.0));
                            }
                            ui.add_space(4.0);
                            changed |= draw_interface_params(ui, i, proc_);
                        }
                        if shard_compose::native::is_native(proc_) {
                            changed |= draw_fill_section(ui, f, mesh);
                        }
                    }
                }
                (K::Filter { procedural: Some(proc_) }, _) => {
                    if let Some(i) = iface.as_deref() {
                        ui.label(RichText::new(&i.label).strong().size(12.0));
                        ui.add_space(4.0);
                        changed |= draw_interface_params(ui, i, proc_);
                    }
                }
                _ => {}
            }
            ui.add_space(20.0);
        });
        if changed {
            self.mark_recompose();
            self.mask_reeval = true;
        }
        if let (Some(act), Some(uid)) = (graph_act, shard_model::edit::uid_at(&self.stacks[a].layers, &path)) {
            match act {
                graph::GraphAct::Edit => self.open_layer_graph(a, uid),
                graph::GraphAct::SaveMaterial => self.ask_material_name(Some((a, uid))),
            }
        }
        if let Some(k) = open_picker {
            self.open_picker(path, pos, in_mask, k);
        }
        true
    }

    // ------------------------------------------------------------ resource picker

    /// Diagnostics: open the picker on the first source of the effect shown in PROPERTIES.
    pub fn open_picker_on_props(&mut self, tab: usize) {
        if let Some((path, pos, in_mask)) = self.props_sel.clone() {
            self.open_picker(path, pos, in_mask, 0);
            if let Some(p) = &mut self.picker {
                p.tab = tab;
            }
        }
    }

    /// Open the picker for source `source` of the fill at (`path`, `pos`, `in_mask`).
    fn open_picker(&mut self, path: Vec<usize>, pos: usize, in_mask: bool, source: usize) {
        let a = self.active();
        // resources already used by this document (they are embedded in the project)
        let mut items: Vec<PickItem> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        fn walk(ls: &[Layer], items: &mut Vec<PickItem>, seen: &mut std::collections::HashSet<String>) {
            fn eff(es: &[Effect], items: &mut Vec<PickItem>, seen: &mut std::collections::HashSet<String>) {
                for e in es {
                    let mut srcs: Vec<&Source> = Vec::new();
                    match &e.kind {
                        EffectKind::Fill(f) => srcs.extend(f.sources.iter()),
                        EffectKind::Group { children } => eff(children, items, seen),
                        _ => {}
                    }
                    for s in srcs {
                        match s {
                            Source::Procedural { procedural, .. } => {
                                if let (Some(r), Some(n)) = (&procedural.resource, procedural.graph_name()) {
                                    if seen.insert(r.clone()) {
                                        items.push(PickItem {
                                            name: n.to_string(),
                                            kind: PickKind::Procedural,
                                            path: None,
                                            resource: Some(r.clone()),
                                            origin: "This project".into(),
                                            outputs: procedural.outputs.clone(),
                                        });
                                    }
                                }
                            }
                            Source::Bitmap { resource: Some(r), .. } => {
                                if seen.insert(r.clone()) {
                                    let n = r.split('?').next().unwrap_or(r).trim_start_matches('/').to_string();
                                    items.push(PickItem {
                                        name: n,
                                        kind: PickKind::Texture,
                                        path: None,
                                        resource: Some(r.clone()),
                                        origin: "This project".into(),
                                        outputs: Vec::new(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            for l in ls {
                eff(&l.content, items, seen);
                if let Some(m) = &l.mask {
                    eff(&m.effects, items, seen);
                }
                walk(&l.children, items, seen);
            }
        }
        for st in &self.stacks {
            walk(&st.layers, &mut items, &mut seen);
        }
        // the shelf
        use crate::library::AssetKind;
        for asset in &self.assets {
            let kind = match asset.kind {
                AssetKind::Procedural => PickKind::Procedural,
                AssetKind::Texture => PickKind::Texture,
                AssetKind::Alpha => PickKind::Alpha,
                _ => continue,
            };
            let lib = self.config.libraries.get(asset.library).map(|l| l.name.clone()).unwrap_or_else(|| "Shelf".into());
            items.push(PickItem {
                name: asset.name.clone(),
                kind,
                path: Some(asset.path.clone()),
                resource: None,
                origin: lib,
                outputs: Vec::new(),
            });
        }
        let anchors = collect_anchors(&self.stacks[a].layers);
        self.picker = Some(Picker {
            target: (path, pos, in_mask, source),
            tab: 0,
            query: String::new(),
            kinds: [true; 3],
            origin_filter: None,
            selected: None,
            tile: 92.0,
            list_view: false,
            items,
            anchors,
        });
    }

    /// Replace the picked fill source (keeping its channels and opacity).
    fn apply_pick(&mut self, target: &(Vec<usize>, usize, bool, usize), choice: PickChoice) {
        let a = self.active();
        let (path, pos, in_mask, k) = target;
        let Some(e) = props_effect_mut(&mut self.stacks[a].layers, path, *pos, *in_mask) else { return };
        let EffectKind::Fill(f) = &mut e.kind else { return };
        let Some(src) = f.sources.get_mut(*k) else { return };
        let (channels, opacity) = match src {
            Source::Uniform { channels, opacity, .. }
            | Source::Bitmap { channels, opacity, .. }
            | Source::Procedural { channels, opacity, .. }
            | Source::Reference { channels, opacity, .. } => (*channels, *opacity),
            Source::Other(_) => return,
        };
        *src = match choice {
            PickChoice::Procedural { resource, outputs } => Source::Procedural {
                channels,
                procedural: shard_model::Procedural {
                    resource: Some(resource),
                    outputs,
                    ..Default::default()
                },
                opacity,
            },
            PickChoice::Texture { resource } => Source::Bitmap { channels, resource: Some(resource), opacity, space: None },
            PickChoice::Anchor { uid } => Source::Reference { channels, opacity, target: uid, levels: None },
        };
        self.mark_recompose();
        self.mask_reeval = true;
        self.status = "Fill source changed".into();
    }

    /// Preview texture of a shelf file / project resource. Loaded on background threads: returns
    /// `None` until it is ready (or when the asset has no embedded preview).
    fn preview_tex(&mut self, key: &str, make: impl FnOnce() -> crate::previews::PreviewSource) -> Option<egui::TextureHandle> {
        match self.thumbs.get(key) {
            Some(Thumb::Ready(t)) => return Some(t.clone()),
            Some(Thumb::Missing) => return None,
            Some(Thumb::Pending) => {
                self.previews.want(key, || unreachable!(), false);
                return None;
            }
            None => {}
        }
        self.thumbs.insert(key.to_string(), Thumb::Pending);
        self.previews.want(key, make, true);
        None
    }

    /// Preview of a fill source's resource (`file:<path>` from the shelf, or a project url).
    fn source_preview(&mut self, resource: &str) -> Option<egui::TextureHandle> {
        if let Some(p) = resource.strip_prefix("file:") {
            let path = PathBuf::from(p);
            return self.preview_tex(p, || crate::previews::PreviewSource::Shelf(path));
        }
        let project = self.project_path.clone()?;
        let key = format!("proj:{resource}");
        let res = resource.to_string();
        self.preview_tex(&key, || crate::previews::PreviewSource::Project { project, resource: res })
    }

    /// Hand finished previews to the GPU (a few per frame so scrolling stays fluid).
    fn pump_previews(&mut self, ctx: &egui::Context) {
        self.previews.next_frame();
        for (key, msg) in self.previews.poll(6) {
            match msg {
                crate::previews::Loaded::Skipped => {
                    self.thumbs.remove(&key);
                }
                crate::previews::Loaded::Ready(None) => {
                    self.thumbs.insert(key, Thumb::Missing);
                }
                crate::previews::Loaded::Ready(Some(p)) => {
                    let img = egui::ColorImage::from_rgba_unmultiplied([p.w, p.h], &p.rgba);
                    let tex = ctx.load_texture(format!("preview:{key}"), img, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(key, Thumb::Ready(tex));
                }
            }
            ctx.request_repaint();
        }
        if self.thumbs.values().any(|t| matches!(t, Thumb::Pending)) {
            ctx.request_repaint_after(std::time::Duration::from_millis(40));
        }
        // keep GPU memory bounded on huge shelves: forget the ready ones, they reload on demand
        if self.thumbs.len() > 900 {
            self.thumbs.retain(|_, t| matches!(t, Thumb::Pending));
        }
    }

    /// Thumbnail of a picker item.
    fn pick_thumb(&mut self, it: &PickItem) -> Option<egui::TextureHandle> {
        match (&it.path, &it.resource) {
            (Some(p), _) => {
                let key = p.to_string_lossy().into_owned();
                let path = p.clone();
                self.preview_tex(&key, || crate::previews::PreviewSource::Shelf(path))
            }
            (None, Some(r)) => self.source_preview(r),
            _ => None,
        }
    }

    /// The picker window: RESOURCES (project + shelf, filters, grid / list) and ANCHOR POINTS.
    fn picker_window(&mut self, ctx: &egui::Context) {
        let Some(mut pk) = self.picker.take() else { return };
        let mut keep = true;
        let mut chosen: Option<PickChoice> = None;
        egui::Window::new("Select a resource")
            .open(&mut keep)
            .default_size([840.0, 600.0])
            .min_size([600.0, 380.0])
            .max_size([1500.0, 1100.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                // every width below is derived from this one so the window can never grow by itself
                let full_w = ui.available_width();
                let t = w::tab_strip(ui, &[("RESOURCES", pk.tab == 0), ("ANCHOR POINTS", pk.tab == 1)], pk.tab);
                pk.tab = t.selected;
                ui.add_space(6.0);
                if pk.tab == 1 {
                    if pk.anchors.is_empty() {
                        ui.label(RichText::new("No anchor points in this texture set yet.").color(theme::TEXT_DIM));
                        ui.label(
                            RichText::new("Add one from a layer or mask effect (right-click > Add anchor point).")
                                .color(theme::TEXT_DIM)
                                .size(10.0),
                        );
                    }
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        for (uid, name, owner) in &pk.anchors {
                            let (rect, resp) = ui.allocate_exact_size(vec2(full_w - 24.0, 34.0), Sense::click());
                            let p = ui.painter();
                            if resp.hovered() {
                                p.rect_filled(rect, 0.0, theme::WIDGET);
                            }
                            crate::icons::draw(p, Rect::from_center_size(pos2(rect.min.x + 18.0, rect.center().y), vec2(20.0, 20.0)), Icon::Anchor, Color32::WHITE);
                            p.text(pos2(rect.min.x + 40.0, rect.center().y - 7.0), Align2::LEFT_CENTER, name, FontId::proportional(10.0), Color32::WHITE);
                            p.text(pos2(rect.min.x + 40.0, rect.center().y + 8.0), Align2::LEFT_CENTER, format!("on '{owner}'"), FontId::proportional(10.0), theme::TEXT_DIM);
                            if resp.clicked() || resp.double_clicked() {
                                chosen = Some(PickChoice::Anchor { uid: *uid });
                            }
                        }
                    });
                    return;
                }
                // search + view options
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut pk.query)
                            .hint_text("Search: name or type (procedural, texture, alpha)")
                            .desired_width((full_w - 270.0).max(120.0)),
                    );
                    ui.selectable_value(&mut pk.list_view, false, "Grid");
                    ui.selectable_value(&mut pk.list_view, true, "List");
                    ui.add(egui::Slider::new(&mut pk.tile, 56.0..=150.0).show_value(false));
                });
                ui.horizontal_wrapped(|ui| {
                    ui.set_max_width(full_w - 8.0);
                    for (i, k) in [PickKind::Procedural, PickKind::Texture, PickKind::Alpha].into_iter().enumerate() {
                        let n = pk.items.iter().filter(|it| it.kind == k).count();
                        ui.toggle_value(&mut pk.kinds[i], format!("{} ({n})", k.label()));
                    }
                    ui.separator();
                    let mut origins: Vec<String> = pk.items.iter().map(|i| i.origin.clone()).collect();
                    origins.sort();
                    origins.dedup();
                    if ui.selectable_label(pk.origin_filter.is_none(), "All sources").clicked() {
                        pk.origin_filter = None;
                    }
                    for o in origins {
                        if ui.selectable_label(pk.origin_filter.as_deref() == Some(o.as_str()), &o).clicked() {
                            pk.origin_filter = Some(o);
                        }
                    }
                });
                ui.separator();
                let q = pk.query.to_ascii_lowercase();
                let terms: Vec<&str> = q.split([' ', ',']).filter(|t| !t.is_empty()).collect();
                let shown: Vec<usize> = pk
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| pk.kinds[match it.kind { PickKind::Procedural => 0, PickKind::Texture => 1, PickKind::Alpha => 2 }])
                    .filter(|(_, it)| pk.origin_filter.as_ref().map_or(true, |o| *o == it.origin))
                    .filter(|(_, it)| {
                        let hay = format!("{} {}", it.name.to_ascii_lowercase(), it.kind.label().to_ascii_lowercase());
                        terms.iter().all(|t| hay.contains(t))
                    })
                    .map(|(i, _)| i)
                    .collect();
                // grid (left) + details (right): fixed widths, 40 px of slack for spacings and separator
                let detail_w = 220.0;
                let list_w = (full_w - detail_w - 40.0).max(260.0);
                let body_h = (ui.available_height() - 8.0).clamp(280.0, 900.0);
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(vec2(list_w, body_h), egui::Layout::top_down(Align::Min), |ui| {
                        let tile = pk.tile;
                        let cols = if pk.list_view { 1 } else { (((list_w - 18.0) / (tile + 8.0)).floor() as usize).max(1) };
                        let row_h = if pk.list_view { 30.0 } else { tile + 34.0 };
                        let rows = shown.len().div_ceil(cols);
                        egui::ScrollArea::vertical()
                            .id_salt("pick_grid")
                            .max_height(body_h)
                            .auto_shrink([false, false])
                            .show_rows(ui, row_h, rows, |ui, range| {
                                ui.set_max_width(list_w - 16.0);
                                for r in range {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        for c in 0..cols {
                                            let Some(&idx) = shown.get(r * cols + c) else { break };
                                            let it = pk.items[idx].clone();
                                            let sel = pk.selected == Some(idx);
                                            let size = if pk.list_view { vec2(list_w - 24.0, 28.0) } else { vec2(tile, row_h - 6.0) };
                                            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                                            if !ui.is_rect_visible(rect) {
                                                continue;
                                            }
                                            let thumb = self.pick_thumb(&it);
                                            let p = ui.painter();
                                            if sel {
                                                theme::glow(p, rect, theme::accent(), 0.4, 4);
                                                p.rect_filled(rect, 0.0, theme::SELECTED);
                                                p.rect_stroke(rect, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
                                            } else if resp.hovered() {
                                                p.rect_filled(rect, 0.0, theme::WIDGET_HOVER);
                                            }
                                            let art = if pk.list_view {
                                                Rect::from_min_size(rect.min + vec2(2.0, 2.0), vec2(24.0, 24.0))
                                            } else {
                                                Rect::from_min_size(rect.min + vec2(4.0, 4.0), vec2(tile - 8.0, tile - 8.0))
                                            };
                                            match &thumb {
                                                Some(t) => {
                                                    // keep the aspect ratio inside the square
                                                    let ts = t.size_vec2();
                                                    let k = (art.width() / ts.x).min(art.height() / ts.y);
                                                    let r = Rect::from_center_size(art.center(), ts * k);
                                                    p.rect_filled(art, 0.0, theme::WELL);
                                                    p.image(t.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                                }
                                                None => {
                                                    p.rect_filled(art, 0.0, it.kind.colour());
                                                    p.text(art.center(), Align2::CENTER_CENTER, it.kind.glyph(), FontId::proportional(if pk.list_view { 10.0 } else { 18.0 }), Color32::WHITE);
                                                }
                                            }
                                            if pk.list_view {
                                                p.text(pos2(art.max.x + 8.0, rect.center().y), Align2::LEFT_CENTER, &it.name, FontId::proportional(10.0), Color32::WHITE);
                                                p.text(pos2(rect.max.x - 8.0, rect.center().y), Align2::RIGHT_CENTER, &it.origin, FontId::proportional(10.0), theme::TEXT_DIM);
                                            } else {
                                                let mut name = it.name.clone();
                                                let max_chars = ((tile - 6.0) / 6.2) as usize;
                                                if name.chars().count() > max_chars {
                                                    name = format!("{}…", name.chars().take(max_chars.saturating_sub(1)).collect::<String>());
                                                }
                                                p.text(pos2(rect.center().x, art.max.y + 14.0), Align2::CENTER_CENTER, name, FontId::proportional(10.0), Color32::WHITE);
                                            }
                                            if resp.clicked() {
                                                pk.selected = Some(idx);
                                            }
                                            let used = resp.double_clicked();
                                            resp.on_hover_text(format!("{} — {}", it.name, it.origin));
                                            if used {
                                                chosen = Some(it.choice());
                                            }
                                        }
                                    });
                                }
                            });
                        if shown.is_empty() {
                            ui.label(RichText::new("Nothing matches. Add shelf folders in Edit > Settings > Libraries.").color(theme::TEXT_DIM));
                        }
                    });
                    ui.separator();
                    ui.allocate_ui_with_layout(vec2(detail_w, body_h), egui::Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(detail_w);
                        match pk.selected.and_then(|i| pk.items.get(i)).cloned() {
                            Some(it) => {
                                let side = detail_w - 12.0;
                                let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
                                let p = ui.painter();
                                p.rect_filled(rect, 0.0, theme::WELL);
                                match self.pick_thumb(&it) {
                                    Some(t) => {
                                        let ts = t.size_vec2();
                                        let k = ((rect.width() - 8.0) / ts.x).min((rect.height() - 8.0) / ts.y);
                                        let r = Rect::from_center_size(rect.center(), ts * k);
                                        p.image(t.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                    }
                                    None => {
                                        p.text(rect.center(), Align2::CENTER_CENTER, it.kind.glyph(), FontId::proportional(40.0), theme::TEXT_DIM);
                                    }
                                }
                                ui.add_space(6.0);
                                ui.add(egui::Label::new(RichText::new(&it.name).strong().size(12.0)).wrap());
                                ui.label(RichText::new(it.kind.label()).color(theme::TEXT_DIM));
                                ui.add_space(4.0);
                                ui.label(RichText::new(format!("Source: {}", it.origin)).color(theme::TEXT_DIM).size(10.0));
                                if let Some(pth) = &it.path {
                                    ui.add(egui::Label::new(RichText::new(pth.display().to_string()).color(theme::TEXT_DIM).size(10.0)).wrap());
                                    if let Ok(m) = std::fs::metadata(pth) {
                                        ui.label(RichText::new(format!("{:.1} KB", m.len() as f64 / 1024.0)).color(theme::TEXT_DIM).size(10.0));
                                    }
                                    let supported = match it.kind {
                                        PickKind::Texture | PickKind::Alpha => pth.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png")),
                                        PickKind::Procedural => true,
                                    };
                                    if !supported {
                                        ui.colored_label(theme::WARNING, "Only PNG textures can be loaded for now.");
                                    }
                                    ui.add_space(8.0);
                                    if ui.add_enabled(supported, egui::Button::new("Use this resource")).clicked() {
                                        chosen = Some(it.choice());
                                    }
                                } else {
                                    ui.add_space(8.0);
                                    if ui.button("Use this resource").clicked() {
                                        chosen = Some(it.choice());
                                    }
                                }
                            }
                            None => {
                                ui.label(RichText::new("Select a resource").color(theme::TEXT_DIM));
                                ui.label(RichText::new("Double-click to use it right away.").color(theme::TEXT_DIM).size(10.0));
                            }
                        }
                    });
                });
            });
        if let Some(c) = chosen {
            self.apply_pick(&pk.target, c);
            keep = false;
        }
        if keep {
            self.picker = Some(pk);
        }
    }

    /// Assets window (the shelf): a filter row of kind icons, search and a view button, then the assets as
    /// thumbnails (or a list) in sections. The view button opens the view options: grid / list, thumbnail size,
    /// grouping, sorting, names, which libraries show; they are saved in the configuration.
    fn assets_tab(&mut self, ui: &mut egui::Ui) {
        use crate::library::AssetKind;
        // ---- filter row: everything, then one icon per kind that has assets
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let total = self.assets.len();
            if w::icon_button(ui, Icon::Assets, 26.0, self.asset_filter.is_none(), true).on_hover_text(format!("Everything ({total})")).clicked() {
                self.asset_filter = None;
            }
            for k in AssetKind::ALL {
                let n = self.assets.iter().filter(|a| a.kind == k).count();
                if n == 0 {
                    continue;
                }
                if w::icon_button(ui, k.icon(), 26.0, self.asset_filter == Some(k), true).on_hover_text(format!("{} ({n})", k.label())).clicked() {
                    self.asset_filter = if self.asset_filter == Some(k) { None } else { Some(k) };
                }
            }
        });
        ui.add_space(4.0);
        // ---- search + view options
        let view_btn = ui
            .horizontal(|ui| {
                let wd = ui.available_width() - 36.0;
                ui.add(egui::TextEdit::singleline(&mut self.asset_query).hint_text("SEARCH ALL ASSETS").desired_width(wd));
                let (r, resp) = ui.allocate_exact_size(vec2(26.0, 22.0), Sense::click());
                w::paint_icon_button(ui, r, &resp, Icon::Sliders, self.assets_view_open, true);
                if resp.on_hover_text("View: grid or list, size, grouping, libraries").clicked() {
                    self.assets_view_open = !self.assets_view_open;
                }
                r
            })
            .inner;
        if self.assets_view_open {
            self.assets_view_popup(ui.ctx(), view_btn);
        }
        ui.add_space(6.0);
        if self.config.libraries.is_empty() {
            ui.label(RichText::new("NO LIBRARIES YET. ADD A FOLDER IN SETTINGS > LIBRARIES.").size(8.0).color(theme::TEXT_DIM));
            if ui.button("Libraries...").clicked() {
                self.settings_open = true;
                self.settings_tab = 3;
            }
            return;
        }
        let [grid, size, group, sort, names] = self.config.assets_view;
        let q = self.asset_query.to_ascii_lowercase();
        let mut idx: Vec<usize> = self
            .assets
            .iter()
            .enumerate()
            .filter(|(_, a)| self.asset_filter.map_or(true, |k| a.kind == k))
            .filter(|(_, a)| !self.assets_hidden_libs.contains(&a.library))
            .filter(|(_, a)| q.is_empty() || a.name.to_ascii_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect();
        let kind_pos = |k: AssetKind| AssetKind::ALL.iter().position(|x| *x == k).unwrap_or(0);
        idx.sort_by(|&a, &b| {
            let (x, y) = (&self.assets[a], &self.assets[b]);
            let by_kind = if sort == 1 { kind_pos(x.kind).cmp(&kind_pos(y.kind)) } else { std::cmp::Ordering::Equal };
            by_kind.then_with(|| x.name.to_ascii_lowercase().cmp(&y.name.to_ascii_lowercase()))
        });
        // sections
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for i in idx {
            let key = match group {
                0 => self.assets[i].kind.label().to_string(),
                1 => self.config.libraries.get(self.assets[i].library).map(|l| l.name.clone()).unwrap_or_default(),
                _ => String::new(),
            };
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, v)) => v.push(i),
                None => groups.push((key, vec![i])),
            }
        }
        if group == 0 {
            groups.sort_by_key(|(k, _)| AssetKind::ALL.iter().position(|x| x.label() == k).unwrap_or(99));
        }
        let mut to_use = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if groups.is_empty() {
                ui.label(RichText::new("NOTHING MATCHES").size(8.0).color(theme::TEXT_DISABLED));
            }
            for (title, items) in &groups {
                if !title.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("{}  [{}]", title.to_uppercase(), items.len())).size(8.0).color(theme::TEXT_DIM));
                    ui.add_space(2.0);
                }
                let wd = ui.available_width();
                let (cell, row_h, cols) = if grid == 1 {
                    // as many columns of the chosen size as fit, then widened to fill the row (no strip left over)
                    let gw = wd - 4.0; // a little air before the scroll bar
                    let cols = (((gw + 6.0) / (size as f32 + 6.0)) as usize).max(1);
                    let cell = ((gw + 6.0) / cols as f32 - 6.0).floor();
                    let row_h = cell + if names == 1 { 18.0 } else { 6.0 };
                    (cell, row_h, cols)
                } else {
                    (24.0, 28.0, 1)
                };
                let rows = items.len().div_ceil(cols);
                let (area, _) = ui.allocate_exact_size(vec2(wd, rows as f32 * row_h), Sense::hover());
                for (n, &i) in items.iter().enumerate() {
                    let (c, r) = (n % cols, n / cols);
                    let rect = if grid == 1 {
                        Rect::from_min_size(pos2(area.min.x + c as f32 * (cell + 6.0), area.min.y + r as f32 * row_h), vec2(cell, row_h - 4.0))
                    } else {
                        Rect::from_min_size(pos2(area.min.x, area.min.y + r as f32 * row_h), vec2(wd, row_h - 2.0))
                    };
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    // click picks, double-click uses, a drag carries it to the layer stack
                    let resp = ui.interact(rect, ui.id().with(("asset", i)), Sense::click_and_drag());
                    if Self::can_use_asset(self.assets[i].kind, &self.assets[i].path) {
                        resp.dnd_set_drag_payload(AssetDrag(i));
                    }
                    let picked = self.asset_picked == Some(i);
                    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), theme::anim(0.16));
                    let thumb_r = if grid == 1 { Rect::from_min_size(rect.min, vec2(cell, cell)) } else { Rect::from_min_size(rect.min + vec2(2.0, 2.0), vec2(cell, cell)) };
                    let a = &self.assets[i];
                    let (name, kind, path) = (a.name.clone(), a.kind, a.path.clone());
                    let key = path.to_string_lossy().into_owned();
                    let tex = self.preview_tex(&key, || crate::previews::PreviewSource::Shelf(path.clone()));
                    let p = ui.painter();
                    if grid == 0 {
                        p.rect_filled(rect, 0.0, w::mix(if picked { theme::SELECTED } else { Color32::TRANSPARENT }, theme::WIDGET_HOVER, h));
                    }
                    if picked && grid == 1 {
                        theme::glow(p, thumb_r, theme::accent(), 0.4, 4);
                    }
                    p.rect_filled(thumb_r, 0.0, Color32::BLACK);
                    match &tex {
                        Some(t) => {
                            egui::Image::new(egui::load::SizedTexture::new(t.id(), thumb_r.size())).paint_at(ui, thumb_r);
                        }
                        None => crate::icons::draw(ui.painter(), thumb_r.shrink(thumb_r.width() * 0.3), kind.icon(), theme::TEXT_DISABLED),
                    }
                    let p = ui.painter();
                    let line = if picked { theme::accent() } else { w::mix(theme::BORDER_STRONG, theme::TEXT, h) };
                    p.rect_stroke(thumb_r, 0.0, Stroke::new(if picked { 2.0 } else { 1.0 }, line), egui::StrokeKind::Inside);
                    let text_col = if picked { Color32::WHITE } else { w::mix(theme::TEXT_DIM, theme::TEXT, h) };
                    if grid == 1 && names == 1 {
                        let mut job = egui::text::LayoutJob::single_section(name.clone(), egui::TextFormat::simple(FontId::proportional(8.0), text_col));
                        job.wrap = egui::text::TextWrapping { max_width: cell, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        let g = p.layout_job(job);
                        p.galley(pos2(thumb_r.center().x - g.size().x * 0.5, thumb_r.max.y + 3.0), g, text_col);
                    } else if grid == 0 {
                        p.text(pos2(thumb_r.max.x + 10.0, rect.center().y), Align2::LEFT_CENTER, &name, FontId::proportional(10.0), text_col);
                        // USE at the right end (NOT YET where using it isn't built), the kind before it
                        let use_r = Rect::from_center_size(pos2(rect.max.x - 30.0, rect.center().y), vec2(48.0, 20.0));
                        if Self::can_use_asset(kind, &path) {
                            if ui.put(use_r, egui::Button::new(RichText::new("USE").size(8.0))).on_hover_text(format!("Use {name}")).clicked() {
                                to_use = Some(i);
                            }
                        } else {
                            ui.painter().text(use_r.center(), Align2::CENTER_CENTER, "NOT YET", FontId::proportional(8.0), theme::TEXT_DISABLED);
                        }
                        let p = ui.painter();
                        p.text(pos2(use_r.min.x - 10.0, rect.center().y), Align2::RIGHT_CENTER, kind.label().to_uppercase(), FontId::proportional(8.0), theme::TEXT_DISABLED);
                    }
                    if resp.clicked() {
                        self.asset_picked = Some(i);
                    }
                    if resp.double_clicked() {
                        to_use = Some(i);
                    }
                    resp.on_hover_text(format!("{}\n{}\n{}\nDouble-click to use, or drag it onto the layers", name, kind.label(), path.display()));
                }
            }
        });
        if let Some(i) = to_use {
            self.use_asset(i);
        }
    }

    /// The Assets window's view options, under its view button.
    fn assets_view_popup(&mut self, ctx: &egui::Context, anchor: Rect) {
        let r = Rect::from_min_size(pos2(anchor.max.x - 260.0, anchor.max.y + 4.0), vec2(260.0, 0.0));
        let mut close = false;
        let resp = egui::Area::new(egui::Id::new("assets_view")).order(egui::Order::Foreground).fixed_pos(r.min).fade_in(false).show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme::PANEL_ALT)
                .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(r.width() - 20.0);
                    let v = &mut self.config.assets_view;
                    let before = *v;
                    w::caption(ui, "VIEW");
                    if let Some(k) = w::segmented(ui, &[("Grid", true, ""), ("List", true, "")], (1 - v[0]) as usize) {
                        v[0] = 1 - k as u32;
                    }
                    if v[0] == 1 {
                        let mut s = v[1] as f32;
                        if w::slider(ui, "Thumbnail size", &mut s, 48.0..=192.0, 0, true) {
                            v[1] = s.round() as u32;
                        }
                        let mut names = v[4] == 1;
                        if w::checkbox(ui, &mut names, "Names under thumbnails").changed() {
                            v[4] = names as u32;
                        }
                    }
                    w::caption(ui, "GROUP BY");
                    if let Some(k) = w::segmented(ui, &[("Kind", true, ""), ("Library", true, ""), ("None", true, "")], v[2] as usize) {
                        v[2] = k as u32;
                    }
                    w::caption(ui, "SORT BY");
                    if let Some(k) = w::segmented(ui, &[("Name", true, ""), ("Kind", true, "")], v[3] as usize) {
                        v[3] = k as u32;
                    }
                    let changed = *v != before;
                    w::caption(ui, "LIBRARIES");
                    for (i, lib) in self.config.libraries.iter().enumerate() {
                        let mut on = !self.assets_hidden_libs.contains(&i);
                        let n = self.assets.iter().filter(|a| a.library == i).count();
                        if w::checkbox(ui, &mut on, format!("{}  ({n})", lib.name)).on_hover_text(lib.path.display().to_string()).changed() {
                            if on {
                                self.assets_hidden_libs.retain(|x| *x != i);
                            } else {
                                self.assets_hidden_libs.push(i);
                            }
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Libraries...").clicked() {
                            self.settings_open = true;
                            self.settings_tab = 3;
                            close = true;
                        }
                        if ui.button("Done").clicked() {
                            close = true;
                        }
                    });
                    if changed {
                        self.config.save();
                    }
                });
        });
        let area = resp.response.rect;
        let out = ctx.input(|i| i.pointer.any_click()) && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|q| !area.contains(q) && !anchor.contains(q));
        if close || out || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.assets_view_open = false;
        }
    }

    /// Brush preview of the kit: the stroke drawn in square dabs (pixel look) and the shaded sphere, in two wells
    /// with a faint dot grid and a caption each.
    fn preview_row(&mut self, ui: &mut egui::Ui) {
        let total = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(total, 76.0), Sense::hover());
        let p = ui.painter();
        let half = (total / 2.0).floor();
        let l = Rect::from_min_size(rect.min, vec2(half - 2.0, rect.height()));
        let r = Rect::from_min_size(pos2(rect.min.x + half + 2.0, rect.min.y), vec2(half - 2.0, rect.height()));
        for well in [l, r] {
            p.rect_filled(well, 0.0, theme::WELL);
            let mut y = well.min.y + 6.0;
            while y < well.max.y {
                let mut x = well.min.x + 6.0;
                while x < well.max.x {
                    p.rect_filled(Rect::from_min_size(pos2(x, y), vec2(1.0, 1.0)), 0.0, Color32::from_gray(34));
                    x += 12.0;
                }
                y += 12.0;
            }
            p.rect_stroke(well, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
        }
        // the stroke: always white (it shows the brush's shape, not its colour), its width from the size
        let b = &self.scene.brush;
        let width = (b.radius * 0.35).clamp(2.0, 14.0);
        let col = Color32::from_gray(232).gamma_multiply(0.55 + 0.45 * b.hardness.clamp(0.0, 1.0));
        let pts: Vec<egui::Pos2> = (0..64)
            .map(|i| {
                let t = i as f32 / 63.0;
                pos2(l.min.x + 16.0 + t * (l.width() - 32.0), l.center().y + 5.0 + (t * 6.3).sin() * l.height() * 0.2)
            })
            .collect();
        p.with_clip_rect(l.shrink(1.0)).add(egui::Shape::line(pts, Stroke::new(width, col)));
        // the material on a sphere
        w::paint_sphere(p, r.center() + vec2(0.0, 4.0), r.height() * 0.34, w::SphereKind::Raster, false);
        for (well, label) in [(l, "STROKE"), (r, "MATERIAL")] {
            p.text(well.min + vec2(6.0, 5.0), Align2::LEFT_TOP, label, FontId::proportional(8.0), theme::TEXT_DISABLED);
        }
    }

    fn brush_sections(&mut self, ui: &mut egui::Ui) {
        let b = &mut self.scene.brush;
        let (open, reset, _) = w::section(ui, "size", "Size", true);
        if reset {
            b.radius = 14.0;
            b.spacing = 20.0;
        }
        if open {
            w::slider(ui, "Size", &mut b.radius, 1.0..=200.0, 0, true);
            pen_toggle(ui, "Size pen pressure", &mut b.pressure_size);
            let mut min = b.size_min * 100.0;
            if w::slider(ui, "Minimum Size (%)", &mut min, 0.0..=100.0, 0, b.pressure_size) {
                b.size_min = min / 100.0;
            }
            w::slider(ui, "Spacing", &mut b.spacing, 1.0..=200.0, 0, true);
        }
        let (open, reset, _) = w::section(ui, "opacity", "Opacity", true);
        if reset {
            b.flow = 1.0;
            b.opacity = 1.0;
        }
        if open {
            let mut flow = b.flow * 100.0;
            if w::slider(ui, "Flow", &mut flow, 1.0..=100.0, 0, true) {
                b.flow = flow / 100.0;
            }
            pen_toggle(ui, "Flow pen pressure", &mut b.pressure_flow);
            let mut min = b.flow_min * 100.0;
            if w::slider(ui, "Minimum Flow (%)", &mut min, 0.0..=100.0, 0, b.pressure_flow) {
                b.flow_min = min / 100.0;
            }
            let mut op = b.opacity * 100.0;
            if w::slider(ui, "Stroke opacity", &mut op, 1.0..=100.0, 0, true) {
                b.opacity = op / 100.0;
            }
        }
        let (open, reset, _) = w::section(ui, "orientation", "Orientation", true);
        if reset {
            b.angle = 0.0;
            b.follow_path = false;
        }
        if open {
            w::slider(ui, "Angle", &mut b.angle, 0.0..=360.0, 0, true);
            ui.horizontal(|ui| {
                ui.label("Follow Path");
                let label = if b.follow_path { "On" } else { "Off" };
                if ui.add_sized([ui.available_width(), 20.0], egui::Button::new(label).selected(b.follow_path)).clicked() {
                    b.follow_path = !b.follow_path;
                }
            });
        }
        let (open, reset, _) = w::section(ui, "jitter", "Jitter", false);
        if reset {
            (b.size_jitter, b.flow_jitter, b.angle_jitter, b.position_jitter) = (0.0, 0.0, 0.0, 0.0);
        }
        if open {
            w::slider(ui, "Size Jitter", &mut b.size_jitter, 0.0..=1.0, 2, true);
            w::slider(ui, "Flow Jitter", &mut b.flow_jitter, 0.0..=1.0, 2, true);
            w::slider(ui, "Angle Jitter", &mut b.angle_jitter, 0.0..=180.0, 0, true);
            w::slider(ui, "Position Jitter", &mut b.position_jitter, 0.0..=1.0, 2, true);
        }
        let (open, reset, _) = w::section(ui, "stroke_aids", "Symmetry and lazy mouse", true);
        if reset {
            (self.scene.symmetry, self.scene.lazy, self.scene.lazy_distance) = (false, false, 25.0);
        }
        if open {
            let sc = &mut self.scene;
            pen_toggle(ui, "Symmetry (mirror X)", &mut sc.symmetry);
            pen_toggle(ui, "Lazy mouse", &mut sc.lazy);
            w::slider(ui, "Distance", &mut sc.lazy_distance, 1.0..=200.0, 0, sc.lazy);
        }
        let b = &mut self.scene.brush;
        let (open, _, _) = w::section(ui, "projection", "Projection", false);
        if open {
            ui.add_enabled_ui(false, |ui| {
                ui.label("Alignment: Tangent | Wrap");
                ui.label("Backface culling: On (90)");
                ui.label("Size Space: Object");
            });
        }
    }

    fn alpha_section(&mut self, ui: &mut egui::Ui) {
        let b = &mut self.scene.brush;
        let current = match b.alpha {
            Some(id) if id.starts_with("file:") => std::path::Path::new(&id[5..]).file_name().map_or(id.to_string(), |n| n.to_string_lossy().into_owned()),
            Some(id) => shard_compose::native::alphas().find(|a| a.0 == id).map_or(id, |a| a.1).to_string(),
            None => "Round (default)".to_string(),
        };
        let mut load = false;
        ui.horizontal(|ui| {
            ui.label("Alpha");
            egui::ComboBox::from_id_salt("brush_alpha").selected_text(current).width(ui.available_width()).show_ui(ui, |ui| {
                if ui.selectable_label(b.alpha.is_none(), "Round (default)").clicked() {
                    b.set_alpha(None);
                }
                for (id, label) in shard_compose::native::alphas() {
                    if ui.selectable_label(b.alpha == Some(id), label).clicked() {
                        b.set_alpha(Some(id));
                    }
                }
                ui.separator();
                load = ui.selectable_label(false, "Load image...").clicked();
            });
        });
        if load {
            let pick = rfd::FileDialog::new().add_filter("Image", &["png", "jpg", "jpeg", "tga", "bmp", "tif", "tiff", "exr"]).pick_file();
            if let Some(path) = pick {
                // a few bytes per picked file for the whole session: the brush stays `Copy`
                let id: &'static str = Box::leak(format!("file:{}", path.display()).into_boxed_str());
                b.set_alpha(Some(id));
            }
        }
        let (open, reset, _) = w::section(ui, "params", "Parameters", true);
        if reset {
            b.hardness = 0.5;
            b.set_alpha(b.alpha);
        }
        if open {
            let iface = b.alpha.and_then(|id| shard_compose::native::interface(&format!("{}{id}", shard_compose::native::SCHEME)));
            match iface {
                None => {
                    w::slider(ui, "Hardness", &mut b.hardness, 0.0..=1.0, 2, true);
                }
                Some(i) => {
                    for (param, v) in i.params.iter().zip(b.alpha_params.iter_mut()) {
                        if let shard_formats::sbsar::Widget::Slider { min, max, .. } = param.widget {
                            w::slider(ui, &param.label, v, min..=max, if param.ty == 4 { 0 } else { 2 }, true);
                        }
                    }
                }
            }
        }
        w::section(ui, "advblend", "Advanced Blending", false);
    }

    fn material_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
            let b = &mut self.scene.brush;
            for (i, c) in ["color", "height", "rough", "metal", "nrm", "op", "emiss"].iter().enumerate() {
                let on = match i {
                    0 => b.color_on,
                    1 => b.height.is_some(),
                    2 => b.roughness.is_some(),
                    3 => b.metallic.is_some(),
                    _ => false,
                };
                let chip = egui::Button::new(RichText::new(*c).size(10.0)).selected(on).min_size(vec2(0.0, 18.0));
                if ui.add_enabled(i < 4, chip).clicked() {
                    match i {
                        0 => b.color_on = !b.color_on,
                        1 => b.height = if on { None } else { Some(0.0) },
                        2 => b.roughness = if on { None } else { Some(0.5) },
                        3 => b.metallic = if on { None } else { Some(0.0) },
                        _ => {}
                    }
                }
            }
        });
        ui.add_enabled_ui(false, |ui| resource_button(ui, "Material mode", "No Resource Selected"));
        ui.vertical_centered(|ui| ui.label(RichText::new("Or").color(theme::TEXT_DIM)));
        resource_button(ui, "Base color", "uniform color");
        ui.horizontal(|ui| {
            // the colour bar is the colour picker: a click opens it under the bar
            let wd = (ui.available_width() - 32.0).max(40.0);
            let colours = self.colours();
            let mut linear = self.scene.brush.color.map(shard_compose::srgb_to_linear);
            if colour::colour_button(ui, "brush_colour", &mut linear, &colours, vec2(wd, 24.0)) {
                self.scene.brush.color = linear.map(shard_compose::linear_to_srgb);
            }
            if w::icon_button(ui, Icon::Dropper, 22.0, self.quick.picking, true).on_hover_text("Eyedropper: click the model to pick its colour").clicked() {
                self.quick.picking = !self.quick.picking;
            }
        });
        let b = &mut self.scene.brush;
        for (l, v, range) in [("Height", &mut b.height, -1.0..=1.0), ("Roughness", &mut b.roughness, 0.0..=1.0), ("Metallic", &mut b.metallic, 0.0..=1.0)] {
            match v {
                Some(x) => {
                    w::slider(ui, l, x, range, 2, true);
                }
                None => {
                    ui.add_enabled_ui(false, |ui| resource_button(ui, l, "off"));
                }
            }
        }
        ui.add_enabled_ui(false, |ui| resource_button(ui, "Normal", "uniform color"));
    }

    // ------------------------------------------------------------ viewport toolbar / overlay

    /// Quickbar of the selected tool: the tool's name, then its sliders, each a fixed 190 px block. It keeps its
    /// width (never stretched to the viewport); a narrow viewport drops sliders from the right, size stays.
    fn quickbar(&mut self, ctx: &egui::Context, room: Rect) {
        const HEAD: f32 = 118.0;
        const SLOT: f32 = 190.0;
        let (name, icon) = match self.scene.tool {
            Tool::Paint => ("PAINT", Icon::Brush),
            Tool::Eraser => ("ERASER", Icon::Eraser),
            Tool::PolyFill => ("POLYGON", Icon::PolyFill),
            Tool::Smudge => ("SMUDGE", Icon::Smudge),
            Tool::Clone => ("CLONE", Icon::Clone),
        };
        let fits = (((room.width() - HEAD - 8.0) / SLOT) as usize).clamp(1, 4);
        let w = HEAD + fits as f32 * SLOT + 6.0;
        let cx = room.center().x.max(room.min.x + w * 0.5).min(room.max.x - w * 0.5);
        let ax = ctx.animate_value_with_time(egui::Id::new("qb_x"), cx, theme::anim(0.2));
        let aw = ctx.animate_value_with_time(egui::Id::new("qb_w"), w, theme::anim(0.2));
        let bar = Rect::from_center_size(pos2(ax, room.min.y + 19.0), vec2(aw, 34.0));
        egui::Area::new(egui::Id::new("vp_toolbar")).order(egui::Order::Middle).fade_in(false).fixed_pos(bar.min).show(ctx, |ui| {
            let (_, _) = ui.allocate_exact_size(bar.size(), Sense::hover());
            let p = ui.painter().clone();
            p.rect_filled(bar, 0.0, theme::PANEL);
            p.rect_stroke(bar, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
            let p = p.with_clip_rect(bar);
            let head = Rect::from_min_size(bar.min, vec2(HEAD, bar.height()));
            p.rect_filled(head.shrink(1.0), 0.0, theme::PANEL_ALT);
            p.vline(head.max.x, head.y_range(), Stroke::new(1.0, theme::BORDER));
            crate::icons::draw(&p, Rect::from_center_size(pos2(head.min.x + 18.0, head.center().y), vec2(16.0, 16.0)), icon, theme::accent());
            p.text(pos2(head.min.x + 34.0, head.center().y), Align2::LEFT_CENTER, name, FontId::proportional(10.0), theme::TEXT);
            let b = &mut self.scene.brush;
            let mut flow = b.flow * 100.0;
            let mut op = b.opacity * 100.0;
            let mut changed = [false; 4];
            let slots: [(&str, &mut f32, f32, f32); 4] =
                [("SIZE", &mut b.radius, 1.0, 200.0), ("FLOW", &mut flow, 1.0, 100.0), ("OPACITY", &mut op, 1.0, 100.0), ("SPACING", &mut b.spacing, 1.0, 200.0)];
            for (i, (label, v, lo, hi)) in slots.into_iter().enumerate().take(fits) {
                let r = Rect::from_min_size(pos2(head.max.x + 4.0 + i as f32 * SLOT, bar.min.y + 4.0), vec2(SLOT - 4.0, 26.0));
                changed[i] = quick_slider(ui, &p, r, label, v, lo, hi);
            }
            if changed[1] {
                b.flow = flow / 100.0;
            }
            if changed[2] {
                b.opacity = op / 100.0;
            }
        });
    }

    /// The viewport's own controls, floating over the free area: Painter's brush toolbar along the top and
    /// the display controls (colour profile, post-processing, channel) below its right end.
    fn viewport_chrome(&mut self, ctx: &egui::Context) {
        let free = self.views;
        let card = |fill_alpha: bool| {
            egui::Frame::new()
                .fill(if fill_alpha { theme::card() } else { theme::PANEL })
                .stroke(Stroke::new(1.0, theme::BORDER))
                .corner_radius(theme::radius_card())
                .inner_margin(egui::Margin::symmetric(6, 3))
        };
        // the display controls are their own group in the top-right corner; the tool's quickbar is centred on
        // the viewport in the room left of them
        let pill_w = self.display_pill_w;
        self.quickbar(ctx, Rect::from_min_max(pos2(free.min.x + 4.0, free.min.y), pos2(free.max.x - pill_w - 12.0, free.max.y)));
        let bar = Rect::from_min_size(free.min + vec2(0.0, 2.0), vec2(free.width(), 34.0));
        // display controls: render mode spheres + the shading menu, post effects, channel
        let mut picked: Option<ViewKind> = None;
        let pos = pos2(free.max.x - pill_w - 4.0, free.min.y + 2.0);
        let mut menu_btn = Rect::NOTHING;
        let mut bake = false;
        let pill = egui::Area::new(egui::Id::new("vp_display")).order(egui::Order::Middle).fade_in(false).fixed_pos(pos).show(ctx, |ui| {
            card(true).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if w::sphere_button(ui, w::SphereKind::Raster, 26.0, !self.path_trace, true).on_hover_text("Real-time render (rasterized)").clicked() {
                        self.path_trace = false;
                    }
                    let pt_ok = self.path_trace_supported;
                    let tip = if pt_ok {
                        "Path tracing: full ray traced render, refines while the view is still"
                    } else {
                        "Path tracing needs texture binding arrays, which this GPU / driver does not offer"
                    };
                    if w::sphere_button(ui, w::SphereKind::PathTrace, 26.0, self.path_trace, pt_ok).on_hover_text(tip).clicked() {
                        self.path_trace = true;
                    }
                    let (r, resp) = ui.allocate_exact_size(vec2(18.0, 26.0), Sense::click());
                    let p = ui.painter();
                    if self.shading_open {
                        p.rect_filled(r, theme::radius() as f32, theme::accent_soft());
                    } else if resp.hovered() {
                        p.rect_filled(r, theme::radius() as f32, theme::WIDGET_HOVER);
                    }
                    crate::icons::draw(p, r.shrink2(vec2(2.0, 6.0)), Icon::ChevronDown, if self.shading_open { theme::accent_hover() } else { theme::TEXT });
                    if resp.on_hover_text("Viewport shading: environment, color, antialiasing").clicked() {
                        self.shading_open = !self.shading_open;
                    }
                    menu_btn = r;
                    ui.add_space(6.0);
                    let (sep, _) = ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
                    ui.painter().rect_filled(sep, 0.0, theme::BORDER);
                    ui.add_space(6.0);
                    // post effects (tone mapping + colour correction) on / off: stays at hand
                    if w::icon_button(ui, Icon::PostFx, 26.0, self.post.enabled, true)
                        .on_hover_text(if self.post.enabled { "Post effects: on" } else { "Post effects: off" })
                        .clicked()
                    {
                        self.post.enabled = !self.post.enabled;
                    }
                    ui.add_space(6.0);
                    let cur = VIEW_CHOICES.iter().find(|(k, _)| *k == self.view).map(|(_, l)| *l).unwrap_or("Material");
                    egui::ComboBox::from_id_salt("chan").icon(w::combo_icon).width(150.0).selected_text(cur).show_ui(ui, |ui| {
                        for (k, label) in VIEW_CHOICES {
                            if ui.selectable_label(self.view == k, label).clicked() {
                                picked = Some(k);
                            }
                        }
                    });
                    ui.add_space(6.0);
                    bake = w::icon_button(ui, Icon::Bake, 26.0, false, true).on_hover_text("Bake mesh maps (F8)").clicked();
                });
            });
        });
        if bake {
            self.open_bake();
        }
        self.display_pill_w = pill.response.rect.width();
        if self.config.show_stats {
            let s = self.stats.shown();
            let usage = self.stats.usage();
            let pct = |v: Option<f32>| v.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "-".into());
            let ms = |v: Option<f32>, digits: usize| v.map(|m| format!("{m:.digits$} ms")).unwrap_or_else(|| "-".into());
            let lines = [
                format!("{} FPS   {} / frame", s.fps, ms(s.frame_ms, 1)),
                format!("Frame  CPU {}   GPU {}", ms(s.cpu_ms, 1), ms(s.gpu_ms, 2)),
                format!("Usage  CPU {}   GPU {}", pct(usage.cpu), pct(usage.gpu)),
            ];
            egui::Area::new(egui::Id::new("vp_stats"))
                .order(egui::Order::Middle)
                .fade_in(false)
                .fixed_pos(pos2(free.min.x + 10.0, bar.max.y + 8.0))
                .show(ctx, |ui| {
                    card(true).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for (k, l) in lines.iter().enumerate() {
                            let col = if k == 0 { Color32::WHITE } else { theme::TEXT };
                            ui.add(egui::Label::new(RichText::new(l).font(FontId::monospace(10.0)).color(col)).extend());
                        }
                    });
                });
        }
        if let (true, Some(n)) = (self.path_trace, self.path_trace_samples) {
            let done = n >= crate::pathtrace::MAX_SAMPLES;
            egui::Area::new(egui::Id::new("vp_pt_samples"))
                .order(egui::Order::Middle)
                .fade_in(false)
                .fixed_pos(pos2(free.min.x + 10.0, free.max.y - 34.0))
                .show(ctx, |ui| {
                    card(true).show(ui, |ui| {
                        let mut text = if done {
                            format!("Path tracing  {n} samples (done)")
                        } else {
                            format!("Path tracing  {n} / {} samples", crate::pathtrace::MAX_SAMPLES)
                        };
                        if let Some(a) = self.path_trace_ai {
                            text.push_str(&format!("   AI denoised at {a}"));
                        }
                        ui.label(RichText::new(text).size(10.0).color(if done { theme::accent_hover() } else { theme::TEXT }));
                    });
                });
        }
        if let Some(k) = picked {
            self.set_view(k);
        }
        if self.shading_open {
            let anchor = pill.response.rect;
            self.shading_popover(ctx, anchor, menu_btn);
        }
    }

    /// The environment in use, as a picture with its name: clicking it opens the environment picker.
    fn hdri_banner(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let ctx = ui.ctx().clone();
        let width = ui.available_width();
        let (banner, resp) = ui.allocate_exact_size(vec2(width, (width * 0.36).round()), Sense::click());
        self.hdri_banner_rect = banner;
        ui.painter().rect_filled(banner, 0.0, theme::WELL);
        let cur_path = self.hdri_current.and_then(|i| self.hdri_files.get(i).cloned());
        match cur_path.as_ref().map(|p| self.hdri_thumb(&ctx, p)) {
            Some(Some(t)) => paint_hdri_thumb(ui, &t, banner, 8),
            Some(None) => egui::Spinner::new().size(14.0).paint_at(ui, Rect::from_center_size(banner.center(), vec2(18.0, 18.0))),
            None => {}
        }
        let name = cur_path
            .as_ref()
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(|s| s.replace('_', " ")))
            .unwrap_or_else(|| self.env.name.clone());
        let band = Rect::from_min_max(pos2(banner.min.x, banner.max.y - 24.0), banner.max);
        ui.painter().rect_filled(band, egui::CornerRadius { nw: 0, ne: 0, sw: 8, se: 8 }, Color32::from_black_alpha(160));
        ui.painter().text(pos2(band.min.x + 9.0, band.center().y), Align2::LEFT_CENTER, &name, theme::semibold(10.0), Color32::WHITE);
        let open = self.hdri_picker_open;
        if resp.hovered() || open {
            ui.painter().rect_stroke(banner, 0.0, Stroke::new(if open { 2.0 } else { 1.0 }, if open { theme::accent() } else { theme::TEXT_DIM }), egui::StrokeKind::Inside);
            ui.painter().text(pos2(band.max.x - 9.0, band.center().y), Align2::RIGHT_CENTER, "Change", theme::semibold(10.0), theme::accent_hover());
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.on_hover_text("Pick an environment")
    }

    /// Floating environment picker beside the shading menu (`menu`), level with the banner: a search field and every
    /// HDRI found (HDRI folder and libraries) as a grid of previews. Returns the one clicked.
    fn hdri_picker(&mut self, ctx: &egui::Context, menu: Rect, banner: Rect) -> Option<usize> {
        const W: f32 = 380.0;
        const COLS: usize = 3;
        const GAP: f32 = 8.0;
        const LABEL_H: f32 = 16.0;
        let x = (menu.min.x - 8.0 - W).max(self.views.min.x + 4.0);
        let pos = pos2(x, banner.min.y.max(menu.min.y));
        let max_h = (ctx.screen_rect().max.y - pos.y - 60.0).max(200.0);
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(14))
            .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(140) });
        let names: Vec<String> =
            self.hdri_files.iter().map(|p| p.file_stem().and_then(|s| s.to_str()).unwrap_or("?").replace('_', " ")).collect();
        let mut pick = None;
        egui::Area::new(egui::Id::new("hdri_picker")).order(egui::Order::Foreground).fade_in(false).fixed_pos(pos).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(W - 28.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Environment").font(theme::semibold(12.0)).color(Color32::WHITE));
                    ui.label(RichText::new(format!("{} HDRI", names.len())).size(10.0).color(theme::TEXT_DIM));
                });
                ui.add_space(8.0);
                // search by name (focused when the picker opens)
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.hdri_query)
                        .hint_text("Search HDRI...")
                        .desired_width(f32::INFINITY)
                        .margin(egui::Margin::symmetric(8, 5)),
                );
                if std::mem::take(&mut self.hdri_picker_focus) {
                    search.request_focus();
                }
                ui.add_space(8.0);
                let words: Vec<String> = self.hdri_query.to_lowercase().split_whitespace().map(str::to_string).collect();
                let shown: Vec<usize> = (0..names.len())
                    .filter(|&i| {
                        let n = names[i].to_lowercase();
                        words.iter().all(|w| n.contains(w.as_str()))
                    })
                    .collect();
                if names.is_empty() {
                    ui.label(RichText::new("No .exr found in Documents/HDRI or in the libraries.").size(10.0).color(theme::TEXT_DIM));
                    return;
                }
                egui::ScrollArea::vertical().id_salt("hdri_picker_grid").max_height(max_h).min_scrolled_height(max_h.min(560.0)).auto_shrink([false, true]).show(ui, |ui| {
                    let width = ui.available_width();
                    let cell_w = ((width - GAP * (COLS - 1) as f32) / COLS as f32).floor();
                    let cell = vec2(cell_w, (cell_w * 0.5).round());
                    if shown.is_empty() {
                        ui.label(RichText::new("No HDRI matches the search.").size(10.0).color(theme::TEXT_DIM));
                    }
                    for chunk in shown.chunks(COLS) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = GAP;
                            for &idx in chunk {
                                let path = self.hdri_files[idx].clone();
                                let (rect, resp) = ui.allocate_exact_size(vec2(cell.x, cell.y + LABEL_H), Sense::click());
                                let img = Rect::from_min_size(rect.min, cell);
                                ui.painter().rect_filled(img, 0.0, theme::WELL);
                                match self.hdri_thumb(ctx, &path) {
                                    Some(t) => paint_hdri_thumb(ui, &t, img, 6),
                                    None => egui::Spinner::new().size(10.0).paint_at(ui, Rect::from_center_size(img.center(), vec2(12.0, 12.0))),
                                }
                                let sel = self.hdri_current == Some(idx);
                                if sel {
                                    ui.painter().rect_stroke(img, 0.0, Stroke::new(2.0, theme::accent()), egui::StrokeKind::Inside);
                                } else if resp.hovered() {
                                    ui.painter().rect_stroke(img, 0.0, Stroke::new(1.0, theme::TEXT_DIM), egui::StrokeKind::Inside);
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let label = names[idx].clone();
                                ui.painter().with_clip_rect(rect).text(
                                    pos2(rect.min.x + 1.0, img.max.y + 3.0),
                                    Align2::LEFT_TOP,
                                    &label,
                                    FontId::proportional(10.0),
                                    if sel { Color32::WHITE } else { theme::TEXT_DIM },
                                );
                                if resp.on_hover_text(&label).clicked() {
                                    pick = Some(idx);
                                }
                            }
                        });
                        ui.add_space(GAP);
                    }
                });
            });
        });
        pick
    }

    /// The post effects of the viewport (Painter's): a master switch, then each effect with its settings when on;
    /// those that need image passes are listed as not rendered yet (flagged when the project turns them on).
    fn post_effects_ui(&mut self, ui: &mut egui::Ui) {
        // header: the section's caption with the master switch
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("POST EFFECTS").font(theme::semibold(10.0)).color(theme::TEXT_DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::switch(ui, self.post.enabled, true).on_hover_text("All post effects").clicked() {
                    self.post.enabled = !self.post.enabled;
                }
            });
        });
        ui.add_space(4.0);
        if !self.post.enabled {
            ui.label(RichText::new("Off: the shaded view goes to the screen as it is.").size(10.0).color(theme::TEXT_DISABLED));
            return;
        }
        let p = &mut self.post;
        effect_category(ui, "TONE & COLOR");
        effect_box(ui, "Tone mapping", "ACES filmic", &mut p.tone_mapping, |_| {});
        effect_box(ui, "Color correction", "", &mut p.color_correction, |ui| {
            w::form_slider(ui, "Brightness", &mut p.brightness, -1.0..=1.0, 2);
            w::form_slider(ui, "Contrast", &mut p.contrast, 0.0..=2.0, 2);
            w::form_slider(ui, "Gamma", &mut p.gamma, 0.2..=3.0, 2);
            w::form_slider(ui, "Saturation", &mut p.saturation, -1.0..=1.0, 2);
            w::form_slider(ui, "Temperature", &mut p.temperature, -1.0..=1.0, 2);
            w::form_slider(ui, "Magenta - green", &mut p.magenta_green, -1.0..=1.0, 2);
        });
        effect_category(ui, "LIGHT & LENS");
        effect_box(ui, "Bloom", "glow of bright and emissive areas", &mut p.bloom, |ui| {
            w::form_slider(ui, "Strength", &mut p.bloom_level, 0.0..=10.0, 2);
            w::form_slider(ui, "Threshold", &mut p.bloom_threshold, 0.0..=5.0, 2);
            w::form_slider(ui, "Falloff", &mut p.bloom_falloff, 0.0..=1.0, 2);
        });
        effect_box(ui, "Vignette", "", &mut p.vignette, |ui| {
            w::form_slider(ui, "Strength", &mut p.vignette_level, 0.0..=1.0, 2);
            w::form_slider(ui, "Radius", &mut p.vignette_radius, 0.0..=1.0, 2);
            w::form_slider(ui, "Feather", &mut p.vignette_feather, 0.0..=1.0, 2);
            w::form_slider(ui, "Ratio", &mut p.vignette_ratio, 0.5..=3.0, 2);
        });
        effect_category(ui, "FILM");
        effect_box(ui, "Film grain", "", &mut p.grain, |ui| {
            w::form_slider(ui, "Amount", &mut p.grain_level, 0.0..=0.1, 3);
        });
        effect_category(ui, "NOT RENDERED YET");
        egui::Frame::new()
            .fill(theme::WELL)
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for (_, name) in UNRENDERED_POST {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).size(10.0).color(theme::TEXT_DISABLED));
                        if self.post_unrendered.contains(&name) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("on in this project").size(10.0).color(theme::WARNING));
                            });
                        }
                    });
                }
            });
    }

    /// Blender-style "Viewport Shading" popover under the display pill: render mode, environment, colour,
    /// antialiasing. Closes on a click outside it or Escape.
    fn shading_popover(&mut self, ctx: &egui::Context, anchor: Rect, toggle: Rect) {
        const W: f32 = 312.0;
        let pos = pos2((anchor.max.x - W).max(self.views.min.x + 4.0), anchor.max.y + 6.0);
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(14))
            .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(140) });
        let max_h = (ctx.screen_rect().max.y - pos.y - 70.0).max(220.0);
        let area = egui::Area::new(egui::Id::new("vp_shading")).order(egui::Order::Foreground).fade_in(false).fixed_pos(pos).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(W - 28.0);
                // two tabs, as in the design: the viewport's shading, and its post effects
                if let Some(k) = w::segmented(ui, &[("Viewport shading", true, ""), ("Post effects", true, "")], self.shading_tab) {
                    self.shading_tab = k;
                }
                ui.add_space(2.0);
                egui::ScrollArea::vertical().id_salt("vp_shading_scroll").max_height(max_h).min_scrolled_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
                    ui.set_width(W - 28.0 - 10.0);
                    if self.shading_tab == 1 {
                        self.post_effects_ui(ui);
                        return;
                    }
                    w::caption(ui, "RENDER");
                    let pt_ok = self.path_trace_supported;
                    if let Some(k) = w::segmented(
                        ui,
                        &[("Real-time", true, ""), ("Path tracing", pt_ok, "Needs texture binding arrays (not offered by this GPU / driver)")],
                        self.path_trace as usize,
                    ) {
                        self.path_trace = k == 1;
                    }
                    w::caption(ui, "ENVIRONMENT");
                    if self.hdri_banner(ui).clicked() {
                        self.hdri_picker_open = !self.hdri_picker_open;
                        self.hdri_picker_focus = self.hdri_picker_open;
                    }
                    let mut deg = self.env_yaw.to_degrees().rem_euclid(360.0);
                    if w::form_slider(ui, "Rotation", &mut deg, 0.0..=360.0, 0) {
                        self.env_yaw = deg.to_radians();
                    }
                    w::form_slider(ui, "Exposure (EV)", &mut self.exposure_ev, -5.0..=5.0, 2);
                    if w::form_toggle(ui, "Background", self.show_background) {
                        self.show_background = !self.show_background;
                    }
                    w::caption(ui, "COLOR");
                    self.view_combo(ui, "vp_cs");
                    w::caption(ui, "ANTIALIASING");
                    let levels = [(1u32, "Off"), (2, "2x"), (4, "4x"), (8, "8x")];
                    let items: Vec<(&str, bool, &str)> =
                        levels.iter().map(|(n, l)| (*l, self.msaa_supported.contains(n), "Not supported by this GPU")).collect();
                    let want = self.config.viewport_msaa;
                    let cur = levels.iter().rposition(|(n, _)| *n <= want && self.msaa_supported.contains(n)).unwrap_or(0);
                    if let Some(k) = w::segmented(ui, &items, cur) {
                        self.config.viewport_msaa = levels[k].0;
                        self.config.save();
                        self.status = format!("Viewport antialiasing: {}", levels[k].1);
                    }
                    w::caption(ui, "SHADING");
                    w::form_slider(ui, "AO intensity", &mut self.ao_intensity, 0.0..=1.0, 2);
                });
            });
        });
        let rect = area.response.rect;
        let (pressed, origin, escape) = ctx.input(|i| (i.pointer.any_pressed(), i.pointer.press_origin(), i.key_pressed(egui::Key::Escape)));
        // the environment picker floats beside the menu, level with the banner
        if self.hdri_picker_open {
            if let Some(k) = self.hdri_picker(ctx, rect, self.hdri_banner_rect) {
                self.load_hdri(k);
                self.hdri_picker_open = false;
            }
        }
        if escape {
            // Esc closes the picker first, then the menu
            if self.hdri_picker_open {
                self.hdri_picker_open = false;
            } else {
                self.shading_open = false;
            }
            return;
        }
        // A click outside closes them. "Outside" is decided by the layer under the press (the menu's, the picker's,
        // a combo list's own popup layer...), not by this frame's rectangles: the frame can be laid out twice, and a
        // picker closed by the pick in the first pass would make the same press read as "outside" in the second
        // (choosing an HDRI closed the whole menu).
        let in_popup = ctx.memory(|m| m.any_popup_open());
        if let (true, false, Some(p)) = (pressed, in_popup, origin) {
            let layer = ctx.layer_id_at(p).map(|l| l.id);
            let on_menu = layer == Some(egui::Id::new("vp_shading"));
            let on_picker = layer == Some(egui::Id::new("hdri_picker"));
            let on_pill = layer == Some(egui::Id::new("vp_display"));
            if !on_menu && !on_picker && !on_pill && !toggle.contains(p) {
                self.shading_open = false;
                self.hdri_picker_open = false;
            } else if on_menu && self.hdri_picker_open && !self.hdri_banner_rect.contains(p) {
                self.hdri_picker_open = false;
            }
        }
    }

    // ------------------------------------------------------------ right dock

    fn texture_set_list(&mut self, ui: &mut egui::Ui) {
        let n = self.scene.texs.len();
        let all: u32 = if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            if w::icon_button(ui, Icon::EyeOff, 20.0, self.scene.isolated.is_some(), n > 0)
                .on_hover_text("Isolate the selected texture set (Alt+Q)")
                .clicked()
            {
                self.toggle_isolate();
            }
            if w::icon_button(ui, Icon::Eye, 20.0, false, self.scene.hidden_sets != 0).on_hover_text("Show all").clicked() {
                self.scene.hidden_sets = 0;
            }
            let shown = n - (self.scene.hidden_sets & all).count_ones() as usize;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(6.0);
                match self.scene.isolated {
                    Some(_) => ui.label(RichText::new("ISOLATED").size(8.0).color(theme::accent_hover())),
                    None => ui.label(RichText::new(format!("{shown} / {n} SHOWN")).size(8.0).color(theme::TEXT_DISABLED)),
                };
            });
        });
        let f = FontId::proportional(10.0);
        let loading = self.loading_sets();
        if loading != 0 {
            ui.ctx().request_repaint(); // the spinners turn
        }
        egui::ScrollArea::vertical().id_salt("sets").auto_shrink([false, false]).max_height((ui.available_height() - 16.0).max(20.0)).show(ui, |ui| {
            for i in 0..n {
                let name = self.scene.mesh.set_names.get(i).cloned().unwrap_or_else(|| self.doc_name.clone());
                let (row, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
                if resp.clicked() {
                    self.selected_set = i;
                    // while isolating, picking another set isolates that one instead
                    if self.scene.isolated.is_some() {
                        self.scene.isolated = Some(i);
                        self.status = format!("Isolated texture set: {name} (Alt+Q to restore)");
                    } else {
                        self.status = format!("Active texture set: {name}");
                    }
                }
                let sel = self.selected_set == i;
                // isolation: the isolated set is tagged, the others read as out of the viewport
                let isolated = self.scene.isolated == Some(i);
                let out = self.scene.isolated.is_some() && !isolated;
                // kit list selection: lighter grey with an accent bar on the left
                let s = ui.ctx().animate_bool_with_time(resp.id.with("sel"), sel, theme::anim(0.16));
                let h = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), theme::anim(0.16));
                ui.painter().rect_filled(row, 0.0, w::mix(w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, h), theme::SELECTED, s));
                ui.painter().rect_filled(Rect::from_min_size(row.min, vec2(2.0, row.height() * s)), 0.0, theme::accent());
                // the eye hides the set in the viewport (sets past the 32nd can't be hidden)
                let hidden = i < 32 && (self.scene.hidden_sets >> i) & 1 == 1;
                let eye = Rect::from_center_size(pos2(row.min.x + 12.0, row.center().y), vec2(18.0, 18.0));
                let eye_resp = ui.interact(eye, resp.id.with("eye"), if i < 32 { Sense::click() } else { Sense::hover() });
                if let Some(show) = w::drag_toggle(ui, "set_eye", &eye_resp, !hidden).filter(|_| i < 32) {
                    self.scene.hidden_sets = if show { self.scene.hidden_sets & !(1 << i) } else { self.scene.hidden_sets | (1 << i) };
                }
                let eye_color = if eye_resp.hovered() {
                    theme::accent_hover()
                } else if hidden || out {
                    theme::TEXT_DISABLED
                } else {
                    Color32::WHITE
                };
                crate::icons::draw(ui.painter(), eye.shrink(2.0), if hidden || out { Icon::EyeOff } else { Icon::Eye }, eye_color);
                // the shader name goes first when the window is narrow, then the size
                let (show_shader, show_size) = (row.width() > 380.0, row.width() > 250.0);
                let mut right = row.max.x - 6.0;
                if isolated {
                    let g = ui.painter().layout_no_wrap("ISOLATED".to_string(), FontId::proportional(8.0), Color32::WHITE);
                    let tag = Rect::from_min_size(pos2(right - g.size().x - 8.0, row.center().y - 7.0), vec2(g.size().x + 8.0, 14.0));
                    ui.painter().rect_filled(tag, 0.0, theme::accent());
                    ui.painter().galley(tag.center() - g.size() / 2.0, g, Color32::WHITE);
                    right = tag.min.x - 8.0;
                }
                if show_shader {
                    ui.painter().text(pos2(right, row.center().y), Align2::RIGHT_CENTER, "Main shader", f.clone(), theme::TEXT_DIM);
                    right -= 74.0;
                }
                if show_size {
                    ui.painter().text(
                        pos2(right, row.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{}x{}", self.scene.texs[i].w, self.scene.texs[i].h),
                        f.clone(),
                        theme::TEXT_DIM,
                    );
                    right -= 70.0;
                }
                // a set whose composition is on its way: grey name and a turning spinner after it
                let is_loading = (loading >> i) & 1 == 1;
                let clip = Rect::from_min_max(pos2(row.min.x + 26.0, row.min.y), pos2(right.max(row.min.x + 30.0), row.max.y));
                let text_rect = ui.painter().with_clip_rect(clip).text(
                    pos2(row.min.x + 26.0, row.center().y),
                    Align2::LEFT_CENTER,
                    &name,
                    f.clone(),
                    if is_loading || out { theme::TEXT_DIM } else { Color32::WHITE },
                );
                if is_loading {
                    // a COMPOSING tag after the name: accent stripes (moving at the advanced level) under the word
                    let painter = ui.painter().with_clip_rect(clip.expand(80.0).intersect(row));
                    let g = painter.layout_no_wrap("COMPOSING".to_string(), FontId::proportional(8.0), Color32::WHITE);
                    let tag = Rect::from_min_size(pos2(text_rect.max.x + 8.0, row.center().y - 7.0), vec2(g.size().x + 10.0, 14.0));
                    if tag.max.x < right {
                        let sp = painter.with_clip_rect(tag.intersect(painter.clip_rect()));
                        sp.rect_filled(tag, 0.0, theme::BG_VIEWPORT);
                        let t = if theme::heavy() { ui.input(|inp| inp.time) as f32 } else { 0.0 };
                        let mut sx = tag.min.x - 20.0 + (t * 20.0).rem_euclid(10.0);
                        let stripe = theme::accent().gamma_multiply(0.55);
                        while sx < tag.max.x {
                            sp.add(egui::Shape::convex_polygon(
                                vec![pos2(sx, tag.max.y), pos2(sx + 5.0, tag.max.y), pos2(sx + 19.0, tag.min.y), pos2(sx + 14.0, tag.min.y)],
                                stripe,
                                Stroke::NONE,
                            ));
                            sx += 10.0;
                        }
                        sp.galley(tag.center() - g.size() / 2.0, g, Color32::WHITE);
                    }
                }
            }
        });
        // the active set, under the list
        let a = self.active();
        let name = self.scene.mesh.set_names.get(a).cloned().unwrap_or_else(|| self.doc_name.clone());
        ui.label(RichText::new(format!("ACTIVE TEXTURE SET: {}", name.to_uppercase())).size(8.0).color(theme::TEXT_DISABLED));
    }

    // ------------------------------------------------------------ dock windows

    /// Content of one window of the dock.
    fn pane_ui(&mut self, ui: &mut egui::Ui, pane: Pane) {
        match pane {
            Pane::Properties => self.properties_pane(ui),
            Pane::Assets => self.assets_tab(ui),
            Pane::TextureSetList => self.texture_set_list(ui),
            Pane::Layers => self.layers_panel(ui),
            Pane::TextureSetSettings => self.texture_set_settings(ui),
            Pane::DisplaySettings => self.display_settings_pane(ui),
            Pane::ShaderSettings => self.shader_settings_pane(ui),
            Pane::History => self.history_pane(ui),
            Pane::Log => self.log_pane(ui),
            Pane::Nodes => self.nodes_pane(ui),
            Pane::NodeProperties => self.node_props_pane(ui),
            Pane::Preview3d => self.preview3d_pane(ui),
            Pane::GraphParameters => self.graph_params_pane(ui),
            Pane::Outputs => self.outputs_pane(ui),
            Pane::View2d => self.view2d_pane(ui),
            Pane::BakeTextureSets => self.bake_sets_pane(ui),
            Pane::MeshMapBakers => self.mesh_map_bakers_pane(ui),
            Pane::BakeCommonSettings | Pane::MeshMapSettings => self.bake_settings_pane(ui),
            Pane::BakingLog => self.baking_log_pane(ui),
        }
    }

    /// Bring a window to front: select its tab, or re-open it when it was closed.
    fn show_pane(&mut self, pane: Pane) {
        self.dock.show(pane);
    }

    /// Persist the arrangement once a drag / resize has finished.
    fn save_layout_when_idle(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.pointer.any_released()) && !self.layout_saved.is_empty() {
            return;
        }
        if let Some(json) = dock::layout_json(&self.dock) {
            if json != self.layout_saved {
                dock::save_layout_json(&json);
                self.layout_saved = json;
            }
        }
        if let Some(json) = dock::layout_json(&self.dock_mat) {
            if json != self.material_saved && !self.material_saved.is_empty() {
                dock::save_material_layout_json(&json);
            }
            self.material_saved = json;
        }
        if let Some(json) = dock::layout_json(&self.dock_bake) {
            if json != self.bake_saved && !self.bake_saved.is_empty() {
                dock::save_layout_to(dock::LayoutKind::Bake, &json);
            }
            self.bake_saved = json;
        }
    }

    fn texture_set_settings(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            w::form_title(ui, "GENERAL PROPERTIES", true, false);
            // texture size of the active set (enabled): paint of the set is discarded on change
            const SIZES: [u32; 6] = [128, 256, 512, 1024, 2048, 4096];
            let set = self.active();
            if let Some(t) = self.scene.texs.get(set) {
                let cur = t.w;
                let items: Vec<String> = SIZES.iter().map(|s| s.to_string()).collect();
                let items: Vec<&str> = items.iter().map(|s| s.as_str()).collect();
                let mut size = cur;
                if let Some(k) = w::form_combo(ui, "tssize", "Size", &cur.to_string(), &items, true) {
                    size = SIZES[k];
                }
                if size != cur || self.scene.texs[set].h != cur {
                    self.resize_set(set, size, size);
                }
            }
            let a = self.selected_set.min(self.stacks.len().saturating_sub(1));
            let name = self.stacks[a].name.clone();
            w::form_row(ui, "Name", |ui| ui.label(RichText::new(name).color(theme::TEXT_DIM)));
            w::form_combo(ui, "tsshader", "Shader instance", "Main shader", &["Main shader"], false);
            w::form_title(ui, "CHANNELS", false, false);
            w::form_row(ui, "Channels", |ui| {
                let width = ui.available_width() - 4.0;
                ui.add_enabled(false, egui::Button::new("Add or remove channels").min_size(egui::vec2(width, 0.0)))
            });
            for (l, v) in [
                ("Normal mixing", "Replace"),
                ("Height to normal", "Smooth (Sobel)"),
                ("AO mixing", "Replace"),
                ("UV padding", "UV Space Neighbor"),
            ] {
                w::form_combo(ui, l, l, v, &[v], false);
            }
            w::form_title(ui, "MESH MAPS", false, false);
            let mut bake = false;
            w::form_row(ui, "Mesh maps", |ui| {
                let width = ui.available_width() - 4.0;
                let b = ui.add(egui::Button::new(RichText::new("Bake mesh maps").color(theme::accent_hover())).min_size(egui::vec2(width, 0.0)));
                bake = b.on_hover_text("Open BAKE mode (F8)").clicked();
            });
            if bake {
                self.open_bake();
            }
        });
    }

    fn layers_panel(&mut self, ui: &mut egui::Ui) {
        // toolbar: channel combo + icons
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            egui::ComboBox::from_id_salt("channel").icon(w::combo_icon)
                .width(110.0)
                .selected_text(channel_label(self.active_channel))
                .show_ui(ui, |ui| {
                    for c in CHANNEL_CHOICES {
                        ui.selectable_value(&mut self.active_channel, c, channel_label(c));
                    }
                });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::icon_button(ui, Icon::Trash, 24.0, false, true).on_hover_text("Delete layer").clicked() {
                    self.layer_action(LayerAction::Delete);
                }
                if w::icon_button(ui, Icon::Folder, 24.0, false, true).on_hover_text("Add group").clicked() {
                    self.layer_action(LayerAction::AddGroup);
                }
                w::icon_button(ui, Icon::Sphere, 24.0, false, false).on_hover_text("Add smart material");
                if w::icon_button(ui, Icon::Shader, 24.0, false, true).on_hover_text("Add procedural layer").clicked() {
                    self.add_procedural_layer();
                }
                if w::icon_button(ui, Icon::Bucket, 24.0, false, true).on_hover_text("Add fill layer").clicked() {
                    self.add_fill_layer();
                }
                if w::icon_button(ui, Icon::Brush, 24.0, false, true).on_hover_text("Add paint layer").clicked() {
                    self.add_paint_layer();
                }
                if w::icon_button(ui, Icon::Mask, 24.0, false, true).on_hover_text("Add white mask").clicked() {
                    self.layer_action(LayerAction::AddMask(true));
                }
                let resp = w::icon_button(ui, Icon::Wand, 24.0, false, true).on_hover_text("Add filter");
                let popup = resp.id.with("add_filter");
                if resp.clicked() {
                    ui.memory_mut(|m| m.toggle_popup(popup));
                }
                egui::popup::popup_below_widget(ui, popup, &resp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                    ui.set_min_width(200.0);
                    for (id, label) in shard_compose::native::filters() {
                        if ui.button(label).clicked() {
                            self.layer_action(LayerAction::AddFilter(id));
                        }
                    }
                });
            });
        });
        ui.add_space(4.0);
        let ch = self.active_channel;
        let mut changed = false;
        let mut mask_click: Option<Vec<usize>> = None;
        let mut mask_open = self.mask_open_ui.clone();
        let mut effect_sel = self.props_sel.clone();
        let a = self.active();
        let mut sel = self.stacks[a].selected.clone();
        let mut collapsed = std::mem::take(&mut self.stacks[a].collapsed);
        let mut content_open = std::mem::take(&mut self.stacks[a].content_open);
        let mut action: Option<(LayerAction, Vec<usize>)> = None;
        let mut dropped: Option<(Vec<usize>, Vec<usize>, usize)> = None;
        let mut asset_drop: Option<(usize, Vec<usize>, usize)> = None;
        let mut renaming = self.renaming.take();
        let picked = self.picked_layers();
        let parts = self.set_parts();
        let mut extend: Option<(u64, bool)> = None;
        self.thumbs_wanted = std::time::Instant::now();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.stacks[a].layers.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("'{}' has no layers. Add a fill layer.", self.stacks[a].name))
                        .color(theme::TEXT_DIM),
                );
            } else {
                let mut path = Vec::new();
                let colours = self.colours();
                let mut lc = LayerCtx {
                    colours: &colours,
                    ch,
                    set: a,
                    thumbs: &self.thumb_tex,
                    selected: &mut sel,
                    collapsed: &mut collapsed,
                    content_open: &mut content_open,
                    changed: &mut changed,
                    mask_click: &mut mask_click,
                    mask_open: &mut mask_open,
                    effect_sel: &mut effect_sel,
                    action: &mut action,
                    drop: &mut dropped,
                    asset_drop: &mut asset_drop,
                    renaming: &mut renaming,
                    picked: &picked,
                    extend: &mut extend,
                    parts: &parts,
                };
                layer_rows(ui, &mut self.stacks[a].layers, 0, &mut path, &mut lc);
            }
            // the room under the rows takes an asset dropped there: it goes to the bottom of the stack
            let rest = ui.available_rect_before_wrap();
            if rest.height() > 4.0 {
                let (r, resp) = ui.allocate_exact_size(rest.size(), Sense::hover());
                if resp.dnd_hover_payload::<AssetDrag>().is_some() {
                    ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(2.0, theme::accent()));
                }
                if let Some(d) = resp.dnd_release_payload::<AssetDrag>() {
                    asset_drop = Some((d.0, Vec::new(), self.stacks[a].layers.len()));
                }
            }
        });
        if let Some((i, parent, index)) = asset_drop {
            self.insert_asset(i, Some((parent, index)));
        }
        // one selection in the stack: an open mask belongs to the selected layer, so picking another layer (by
        // a click, an undo or an action) closes the previous one's mask
        if mask_open.is_some() && mask_open != sel {
            mask_open = None;
        }
        self.stacks[a].selected = sel;
        self.stacks[a].collapsed = collapsed;
        self.stacks[a].content_open = content_open;
        self.renaming = renaming;
        if let Some((from, parent, index)) = dropped {
            let st = &mut self.stacks[a];
            let moved = shard_model::edit::uid_at(&st.layers, &from);
            if picked.len() > 1 && moved.is_some_and(|u| picked.contains(&u)) {
                if shard_model::edit::move_all(&mut st.layers, &picked, &parent, index) {
                    self.pick_layers(picked.clone());
                    changed = true;
                }
            } else if let Some(np) = shard_model::edit::move_to(&mut st.layers, &from, &parent, index) {
                st.selected = Some(np);
                changed = true;
            }
        }
        if let Some((uid, range)) = extend {
            self.extend_pick(uid, range);
        }
        if let Some((act, path)) = action {
            self.stacks[a].selected = Some(path);
            self.layer_action(act);
        }
        if changed {
            self.mark_recompose();
            self.mask_reeval = true;
        }
        self.mask_open_ui = mask_open;
        if effect_sel != self.props_sel {
            self.props_sel = effect_sel;
            self.pending_focus = Some(Pane::Properties);
        }
        if let Some(p) = mask_click {
            self.toggle_mask_preview(p);
        }
    }

    /// Diagnostic: show the properties of effect `idx` of the layer called `name` (mask or content).
    pub fn select_effect(&mut self, name: &str, idx: usize, in_mask: bool) -> Result<(), String> {
        let path = self.find_layer_path(name).ok_or("layer not found")?;
        self.props_sel = Some((path, idx, in_mask));
        Ok(())
    }

    /// Select the active texture set (headless checks / future shortcuts).
    pub fn set_active_set(&mut self, i: usize) {
        self.selected_set = i;
        self.sync_stacks();
        self.scene.active_set = self.active();
    }

    /// Same as the "+ Fill layer" button (used by headless checks).
    pub fn add_fill_layer_public(&mut self) {
        self.add_fill_layer();
        self.do_recompose(None);
    }

    /// Add a fill layer on top of the **active texture set's** stack.
    fn add_paint_layer(&mut self) {
        self.sync_stacks();
        let a = self.active();
        let st = &mut self.stacks[a];
        let n = st.layers.len() + 1;
        st.layers.insert(0, new_paint_layer(&format!("Paint layer {n}")));
        st.session_layers += 1;
        st.selected = Some(vec![0]);
        self.mark_recompose();
    }

    fn add_fill_layer(&mut self) {
        self.sync_stacks();
        let c = self.scene.brush.color;
        let colours = self.colours();
        let a = self.active();
        let st = &mut self.stacks[a];
        let n = st.layers.len() + 1;
        st.layers.insert(0, new_fill_layer(&format!("Fill layer {n}"), c, &colours));
        st.session_layers += 1;
        st.selected = Some(vec![0]);
        self.mark_recompose();
    }

    /// Run `act` on the selected layer of the active set (context menu, toolbar and Painter's shortcuts:
    /// Ctrl+D duplicate, Ctrl+G group, Del delete, Ctrl+C / Ctrl+X / Ctrl+V clipboard).
    pub fn layer_action(&mut self, act: LayerAction) {
        use shard_model::edit as ed;
        let a = self.active();
        if act == LayerAction::EditGraph {
            if let Some(uid) = self.stacks[a].selected.as_ref().and_then(|p| ed::uid_at(&self.stacks[a].layers, p)) {
                self.open_layer_graph(a, uid);
            }
            return;
        }
        let picked = self.picked_layers();
        let st = &mut self.stacks[a];
        let copies = |st: &SetStack| -> Vec<Layer> { picked.iter().filter_map(|u| ed::layer_at(&st.layers, &ed::path_of_uid(&st.layers, *u)?)).map(ed::clone_fresh).collect() };
        match act {
            LayerAction::SmartMaterial | LayerAction::SmartMask => {
                self.save_smart(act == LayerAction::SmartMask);
                return;
            }
            LayerAction::Copy if !picked.is_empty() => {
                self.layer_clipboard = copies(st);
                self.status = if picked.len() == 1 { "Layer copied".into() } else { format!("{} layers copied", picked.len()) };
                return;
            }
            LayerAction::Cut | LayerAction::Delete if !picked.is_empty() => {
                if act == LayerAction::Cut {
                    self.layer_clipboard = copies(st);
                }
                let above = st.layers.iter().take(st.session_layers).filter(|l| picked.contains(&l.uid)).count();
                st.session_layers -= above;
                ed::remove_all(&mut st.layers, &picked);
                (st.selected, st.picked) = (None, Vec::new());
                self.mark_recompose();
                self.mask_reeval = true;
                return;
            }
            LayerAction::Duplicate | LayerAction::Paste => {
                let mut new = if act == LayerAction::Duplicate { copies(st) } else { self.layer_clipboard.iter().map(ed::clone_fresh).collect() };
                if new.is_empty() {
                    self.status = "Nothing to paste".into();
                    return;
                }
                new.iter_mut().for_each(|l| shard_model::penumbra::rekey(l, act == LayerAction::Duplicate));
                st.selected = picked.first().and_then(|u| ed::path_of_uid(&st.layers, *u)).or(st.selected.take());
                self.put_layers(new, None);
                return;
            }
            LayerAction::Group if !picked.is_empty() => {
                if let Some(g) = ed::group_all(&mut st.layers, &picked) {
                    self.pick_layers(vec![g]);
                }
                self.mark_recompose();
                self.mask_reeval = true;
                return;
            }
            _ => {}
        }
        let sel = st.selected.clone();
        let mut done = true;
        match (act, sel) {
            (LayerAction::Ungroup, Some(p)) => st.selected = ed::ungroup(&mut st.layers, &p).or(Some(p)),
            (LayerAction::AddGroup, sel) => {
                let g = ed::new_group("Group", Vec::new());
                let (parent, idx) = match sel {
                    Some(p) => (p[..p.len() - 1].to_vec(), *p.last().unwrap_or(&0)),
                    None => (Vec::new(), 0),
                };
                st.selected = ed::insert(&mut st.layers, &parent, idx, g);
            }
            (LayerAction::AddMask(white), Some(p)) => match ed::layer_at_mut(&mut st.layers, &p) {
                // a layer "without mask" is one with no mask object or with the empty white placeholder
                Some(l) if l.mask.as_ref().map(|m| m.effects.is_empty() && !m.explicit && m.initial != 0).unwrap_or(true) => {
                    ed::add_mask(l, white)
                }
                _ => {
                    self.status = "This layer already has a mask".into();
                    done = false
                }
            },
            (LayerAction::RemoveMask, Some(p)) => match ed::layer_at_mut(&mut st.layers, &p) {
                Some(l) if l.mask.is_some() => l.mask = None,
                _ => done = false,
            },
            (LayerAction::ToggleMask, Some(p)) => match ed::layer_at_mut(&mut st.layers, &p).and_then(|l| l.mask.as_mut()) {
                Some(m) => m.enabled = !m.enabled,
                None => done = false,
            },
            (LayerAction::InvertMask, Some(p)) => match ed::layer_at_mut(&mut st.layers, &p).and_then(|l| l.mask.as_mut()) {
                Some(m) => {
                    // the effects are stored bottom to top: the inversion goes last, a second one cancels it
                    if m.effects.last().is_some_and(is_invert) {
                        m.effects.pop();
                    } else {
                        m.effects.push(invert_levels());
                    }
                    m.explicit = true;
                }
                None => done = false,
            },
            (LayerAction::InvertMaskBackground, Some(p)) => match ed::layer_at_mut(&mut st.layers, &p).and_then(|l| l.mask.as_mut()) {
                Some(m) => {
                    m.initial = if m.initial != 0 { 0 } else { 1 };
                    m.explicit = true;
                }
                None => done = false,
            },
            (LayerAction::AddFilter(id), sel) => {
                let Some(proc_) = shard_compose::native::procedural(id) else { return };
                let all = ChannelSet(u128::MAX);
                let effect = Effect {
                    uid: shard_model::next_uid(),
                    visible: true,
                    channels: all,
                    label: None,
                    blend: vec![ChannelBlend { mode: BlendMode::NORMAL, channels: all, opacity: 1.0 }],
                    kind: EffectKind::Filter { procedural: Some(proc_) },
                };
                let into_mask = sel.is_some() && self.mask_open_ui == sel;
                let picked = match sel {
                    Some(p) => ed::layer_at_mut(&mut st.layers, &p).map(|l| match l.mask.as_mut().filter(|_| into_mask) {
                        Some(m) => {
                            m.effects.push(effect);
                            m.explicit = true;
                            (p.clone(), m.effects.len() - 1, true)
                        }
                        None => {
                            l.content.push(effect);
                            (p.clone(), l.content.len() - 1, false)
                        }
                    }),
                    None => {
                        let n = st.layers.len() + 1;
                        st.layers.insert(
                            0,
                            Layer {
                                uid: shard_model::next_uid(),
                                kind: LayerKind::Layer,
                                name: format!("Filter layer {n}"),
                                visible: true,
                                blend: vec![],
                                content: vec![effect],
                                mask: None,
                                children: vec![],
                                excluded_parts: Vec::new(),
                            },
                        );
                        st.session_layers += 1;
                        st.selected = Some(vec![0]);
                        Some((vec![0], 0, false))
                    }
                };
                match picked {
                    Some(sel) => {
                        self.props_sel = Some(sel);
                        self.pending_focus = Some(Pane::Properties);
                    }
                    None => done = false,
                }
            }
            (LayerAction::AddGenerator(id), Some(p)) => {
                let Some(proc_) = shard_compose::native::procedural(id) else { return };
                let all = ChannelSet(u128::MAX);
                let effect = Effect {
                    uid: shard_model::next_uid(),
                    visible: true,
                    channels: all,
                    label: None,
                    blend: vec![ChannelBlend { mode: BlendMode::NORMAL, channels: all, opacity: 1.0 }],
                    kind: EffectKind::Fill(Fill {
                        projection: Projection::Uv,
                        filtering: 2,
                        uv: UvTransform::default(),
                        sources: vec![Source::Procedural { channels: all, procedural: proc_, opacity: 1.0 }],
                        projector: None,
                        graph: None,
                    }),
                };
                match ed::layer_at_mut(&mut st.layers, &p) {
                    Some(l) => {
                        if l.mask.as_ref().map(|m| m.effects.is_empty() && !m.explicit && m.initial != 0).unwrap_or(true) {
                            ed::add_mask(l, false);
                        }
                        let m = l.mask.as_mut().expect("mask just added");
                        m.effects.push(effect);
                        m.explicit = true;
                        self.props_sel = Some((p.clone(), m.effects.len() - 1, true));
                        self.mask_open_ui = Some(p);
                        self.pending_focus = Some(Pane::Properties);
                    }
                    None => done = false,
                }
            }
            (LayerAction::ClearMask, Some(p)) => match ed::layer_at_mut(&mut st.layers, &p).and_then(|l| l.mask.as_mut()) {
                Some(m) if !m.effects.is_empty() => {
                    m.effects.clear();
                    m.explicit = true;
                }
                _ => done = false,
            },
            _ => done = false,
        }
        if done {
            self.mark_recompose();
            self.mask_reeval = true;
        }
    }

    /// The picked layers of the active set, top first, without those inside another picked one.
    fn picked_layers(&self) -> Vec<u64> {
        use shard_model::edit as ed;
        let st = &self.stacks[self.active()];
        let Some(uid) = st.selected.as_ref().and_then(|p| ed::uid_at(&st.layers, p)) else { return Vec::new() };
        if st.picked.contains(&uid) { ed::outermost(&st.layers, &st.picked) } else { vec![uid] }
    }

    fn pick_layers(&mut self, uids: Vec<u64>) {
        let a = self.active();
        let st = &mut self.stacks[a];
        st.selected = uids.first().and_then(|u| shard_model::edit::path_of_uid(&st.layers, *u));
        st.picked = if uids.len() > 1 { uids } else { Vec::new() };
    }

    /// A click on a layer with Ctrl (adds it to the picked ones or takes it out) or Shift (picks the rows between).
    fn extend_pick(&mut self, uid: u64, range: bool) {
        use shard_model::edit as ed;
        let a = self.active();
        let st = &self.stacks[a];
        let Some(first) = st.selected.as_ref().and_then(|p| ed::uid_at(&st.layers, p)) else {
            self.pick_layers(vec![uid]);
            return;
        };
        let mut now = if st.picked.contains(&first) { st.picked.clone() } else { vec![first] };
        if range {
            fn rows(ls: &[Layer], path: &mut Vec<usize>, closed: &HashSet<Vec<usize>>, out: &mut Vec<u64>) {
                for (i, l) in ls.iter().enumerate() {
                    path.push(i);
                    out.push(l.uid);
                    if !closed.contains(path) {
                        rows(&l.children, path, closed, out);
                    }
                    path.pop();
                }
            }
            let mut all = Vec::new();
            rows(&st.layers, &mut Vec::new(), &st.collapsed, &mut all);
            if let (Some(i), Some(k)) = (all.iter().position(|u| *u == first), all.iter().position(|u| *u == uid)) {
                now = all[i.min(k)..=i.max(k)].to_vec();
                now.retain(|u| *u != first);
                now.insert(0, first);
            }
        } else if let Some(k) = now.iter().position(|u| *u == uid) {
            now.remove(k);
        } else {
            now.push(uid);
        }
        self.pick_layers(now);
    }

    /// Mesh parts of the active set, by name.
    fn set_parts(&mut self) -> std::sync::Arc<Vec<String>> {
        let key = (std::sync::Arc::as_ptr(&self.scene.mesh) as usize, self.active());
        if self.parts.0 != key {
            let m = &self.scene.mesh;
            let used: std::collections::BTreeSet<&str> = (0..m.tri_part.len()).filter(|t| m.tri_mat.get(*t).copied() == Some(key.1 as u32)).filter_map(|t| m.part_names.get(m.tri_part[t] as usize)).map(String::as_str).collect();
            self.parts = (key, std::sync::Arc::new(used.into_iter().map(str::to_string).collect()));
        }
        self.parts.1.clone()
    }
}


// ---------------------------------------------------------------- small helpers

fn resource_button(ui: &mut egui::Ui, title: &str, sub: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, 0.0, theme::WIDGET);
    p.rect_stroke(rect, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
    p.text(pos2(rect.center().x, rect.min.y + 12.0), Align2::CENTER_CENTER, title, FontId::proportional(10.0), theme::TEXT);
    p.text(pos2(rect.center().x, rect.min.y + 26.0), Align2::CENTER_CENTER, sub, FontId::proportional(10.0), theme::TEXT_DIM);
}

/// Toolbar slider: `label [track] value` in ~200 px.
/// Quickbar slider: label, block bar, value, in a fixed rect; drag or click sets the value.
fn quick_slider(ui: &mut egui::Ui, p: &egui::Painter, r: Rect, label: &str, v: &mut f32, lo: f32, hi: f32) -> bool {
    let id = ui.id().with(("qb", label));
    let resp = ui.interact(r, id, Sense::click_and_drag());
    let hov = ui.ctx().animate_bool_with_time(id.with("h"), resp.hovered() || resp.dragged(), theme::anim(0.16));
    p.rect_filled(r, 0.0, w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, hov));
    let lw = label.len() as f32 * 10.0 + 14.0;
    let bar = Rect::from_min_max(pos2(r.min.x + lw, r.center().y - 5.0), pos2(r.max.x - 40.0, r.center().y + 5.0));
    let mut changed = false;
    if resp.dragged() || resp.clicked() {
        if let Some(q) = resp.interact_pointer_pos() {
            let nv = lo + ((q.x - bar.min.x) / bar.width().max(1.0)).clamp(0.0, 1.0) * (hi - lo);
            if (nv - *v).abs() > f32::EPSILON {
                *v = nv;
                changed = true;
            }
        }
    }
    let t = ((*v - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
    let shown = ui.ctx().animate_value_with_time(id.with("v"), t, if resp.dragged() { 0.0 } else { theme::anim(0.12) });
    let drag = ui.ctx().animate_bool_with_time(id.with("d"), resp.dragged(), theme::anim(0.16));
    p.text(pos2(r.min.x + 6.0, r.center().y), Align2::LEFT_CENTER, label, FontId::proportional(10.0), w::mix(theme::TEXT_DIM, theme::TEXT, hov));
    w::blocks(p, bar, shown, w::mix(theme::TEXT, theme::accent(), drag), theme::SLIDER_TRACK);
    p.text(pos2(r.max.x - 6.0, r.center().y), Align2::RIGHT_CENTER, format!("{:.0}", *v), FontId::proportional(10.0), theme::VALUE);
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    changed
}

#[allow(dead_code)]
fn inline_slider(ui: &mut egui::Ui, label: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>, dec: usize, enabled: bool) -> bool {
    let galley = ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(10.0), theme::TEXT);
    let lw = galley.size().x;
    // room for the value (up to 4 digits) and a gap before the next control
    let (rect, _) = ui.allocate_exact_size(vec2(lw + 6.0 + 56.0 + 8.0 + 30.0 + 12.0, 22.0), Sense::hover());
    let p = ui.painter().clone();
    let dim = if enabled { theme::TEXT } else { theme::TEXT_DISABLED };
    p.text(pos2(rect.min.x, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(10.0), dim);
    let (lo, hi) = (*range.start(), *range.end());
    let x0 = rect.min.x + lw + 6.0;
    let x1 = x0 + 56.0;
    let y = rect.center().y;
    let id = ui.id().with(("inl", label));
    let resp = ui.interact(
        Rect::from_min_max(pos2(x0 - 5.0, y - 9.0), pos2(x1 + 5.0, y + 9.0)),
        id,
        if enabled { Sense::click_and_drag() } else { Sense::hover() },
    );
    let mut changed = false;
    if enabled && (resp.dragged() || resp.clicked()) {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = ((pos.x - x0) / (x1 - x0)).clamp(0.0, 1.0);
            let nv = lo + t * (hi - lo);
            if (nv - *v).abs() > f32::EPSILON {
                *v = nv;
                changed = true;
            }
        }
    }
    // the kit's block bar: light fill gliding to the value, accent while dragging
    let t = ((*v - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
    let shown = ui.ctx().animate_value_with_time(id.with("shown"), t, if resp.dragged() { 0.0 } else { theme::anim(0.12) });
    let drag = ui.ctx().animate_bool_with_time(id.with("drag"), resp.dragged(), theme::anim(0.16));
    let track = if enabled { theme::SLIDER_TRACK } else { theme::SLIDER_TRACK_OFF };
    let fill = if enabled { w::mix(theme::TEXT, theme::accent(), drag) } else { theme::SLIDER_FILL_OFF };
    w::blocks(&p, Rect::from_min_max(pos2(x0, y - 5.0), pos2(x1, y + 5.0)), shown, fill, track);
    p.text(
        pos2(x1 + 8.0, y),
        Align2::LEFT_CENTER,
        format!("{:.*}", dec, *v),
        FontId::proportional(10.0),
        if enabled { theme::VALUE } else { theme::TEXT_DISABLED },
    );
    changed
}

fn channel_label(bit: u32) -> String {
    match bit {
        0 => "Base color".into(),
        1 => "Height".into(),
        4 => "Emissive".into(),
        7 => "Roughness".into(),
        13 => "Metallic".into(),
        22 => "Normal".into(),
        b => format!("Channel {b}"),
    }
}

fn new_fill_layer(name: &str, color: [f32; 3], m: &shard_color::Manager) -> Layer {
    let all = ChannelSet(1);
    Layer {
        uid: shard_model::next_uid(),
        kind: LayerKind::Layer,
        name: name.to_string(),
        visible: true,
        blend: vec![],
        content: vec![Effect {
            uid: shard_model::next_uid(),
            visible: true,
            channels: all,
            label: None,
            blend: vec![],
            kind: EffectKind::Fill(Fill {
                projection: Projection::Uv,
                filtering: 2,
                uv: UvTransform::default(),
                sources: vec![Source::Uniform {
                    channels: all,
                    color: Some(m.enter(color.map(shard_compose::srgb_to_linear))),
                    opacity: 1.0,
                }],
                projector: None,
                graph: None,
            }),
        }],
        mask: None,
        children: vec![],
        excluded_parts: Vec::new(),
    }
}

fn short_blend(name: &str) -> &str {
    match name {
        "Normal" => "Norm",
        "Multiply" => "Mul",
        "Passthrough" => "Pthr",
        "LinearDodge" => "Add",
        "NormalMapCombine" => "NMC",
        "SoftLight" => "SLight",
        n => n,
    }
}

fn blend_of(l: &Layer, ch: u32) -> (u8, f32) {
    for b in &l.blend {
        if b.channels.contains(ch) {
            return (b.mode.0, b.opacity);
        }
    }
    (BlendMode::NORMAL.0, 1.0)
}

fn set_blend(l: &mut Layer, ch: u32, mode: u8, opacity: f32) {
    for b in &mut l.blend {
        if b.channels.contains(ch) {
            b.mode = BlendMode(mode);
            b.opacity = opacity;
            return;
        }
    }
    l.blend.push(ChannelBlend { mode: BlendMode(mode), channels: ChannelSet(1u128 << ch), opacity });
}

fn thumb_color(l: &Layer, m: &shard_color::Manager) -> Option<Color32> {
    for e in &l.content {
        if let EffectKind::Fill(f) = &e.kind {
            for s in &f.sources {
                if let Source::Uniform { channels, color: Some(c), .. } = s {
                    if channels.contains(0) {
                        return Some(colour::color32(colour::to8(m.leave(*c).map(shard_compose::linear_to_srgb))));
                    }
                }
            }
        }
    }
    None
}

/// Drag payload of an asset taken from the Assets window (its index in `assets`).
#[derive(Clone, Copy)]
struct AssetDrag(usize);

struct LayerCtx<'a> {
    colours: &'a shard_color::Manager,
    ch: u32,
    /// Texture set shown and the pictures of its layers.
    set: usize,
    thumbs: &'a std::collections::HashMap<(usize, u64, bool), egui::TextureHandle>,
    selected: &'a mut Option<Vec<usize>>,
    collapsed: &'a mut HashSet<Vec<usize>>,
    content_open: &'a mut HashSet<Vec<usize>>,
    changed: &'a mut bool,
    /// Path of the layer whose mask thumbnail was Alt+clicked.
    mask_click: &'a mut Option<Vec<usize>>,
    /// Layer whose mask content list is expanded (plain click on the mask thumbnail).
    mask_open: &'a mut Option<Vec<usize>>,
    /// Mask effect row clicked: (layer path, position) -> properties dock.
    effect_sel: &'a mut Option<(Vec<usize>, usize, bool)>,
    /// Context-menu action requested on a layer.
    action: &'a mut Option<(LayerAction, Vec<usize>)>,
    /// Drag and drop result: (from path, parent path, index in parent).
    drop: &'a mut Option<(Vec<usize>, Vec<usize>, usize)>,
    /// An asset dropped on the stack: (asset, parent, index).
    asset_drop: &'a mut Option<(usize, Vec<usize>, usize)>,
    renaming: &'a mut Option<(Vec<usize>, String)>,
    picked: &'a [u64],
    /// Ctrl (false) or Shift (true) + click on a layer.
    extend: &'a mut Option<(u64, bool)>,
    parts: &'a [String],
}

/// Operations on a layer of the stack (context menu and Painter's shortcuts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerAction {
    Duplicate,
    Group,
    Ungroup,
    Delete,
    Copy,
    Cut,
    Paste,
    AddGroup,
    SmartMaterial,
    SmartMask,
    AddMask(bool),
    RemoveMask,
    ToggleMask,
    /// Inverts what the mask holds (an "Invert" levels on top of its content; again removes it).
    InvertMask,
    /// Swaps the mask's background between black and white.
    InvertMaskBackground,
    /// Empties the mask (its background stays).
    ClearMask,
    /// A native filter on top of the open mask, else of the layer's content (a new filter layer without a selection).
    AddFilter(&'static str),
    /// A native generator as a fill on top of the layer's mask (a black mask is added first when it has none).
    AddGenerator(&'static str),
    /// Open a procedural layer's graph in MATERIAL.
    EditGraph,
}

/// The levels effect "Invert mask" puts on top of a mask: input 0..1 to output 1..0.
fn invert_levels() -> Effect {
    Effect {
        uid: shard_model::next_uid(),
        visible: true,
        channels: ChannelSet(u128::MAX),
        label: Some("Invert".into()),
        blend: vec![ChannelBlend { mode: BlendMode(2), channels: ChannelSet(u128::MAX), opacity: 1.0 }],
        kind: EffectKind::Levels(shard_model::Levels { clamp: true, out_min: [1.0; 3], out_max: [0.0; 3], ..Default::default() }),
    }
}

fn is_invert(e: &Effect) -> bool {
    e.label.as_deref() == Some("Invert") && matches!(&e.kind, EffectKind::Levels(l) if l.out_min[0] > l.out_max[0])
}

const ROW_H: f32 = 46.0;

/// Debug aid: log who switches the viewport (set `SHARD_TRACE_VIEW`).
fn trace_view(what: &str) {
    if std::env::var_os("SHARD_TRACE_VIEW").is_some() {
        eprintln!("[view] {what}\n{}", std::backtrace::Backtrace::force_capture());
    }
}

/// State of a preview texture.
enum Thumb {
    Pending,
    Ready(egui::TextureHandle),
    /// The asset has no preview (placeholder glyph).
    Missing,
}

/// Kinds of resources the picker offers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PickKind {
    Procedural,
    Texture,
    Alpha,
}

impl PickKind {
    fn label(self) -> &'static str {
        match self {
            PickKind::Procedural => "Procedural",
            PickKind::Texture => "Texture",
            PickKind::Alpha => "Alpha",
        }
    }
    fn glyph(self) -> &'static str {
        match self {
            PickKind::Procedural => "fx",
            PickKind::Texture => "img",
            PickKind::Alpha => "a",
        }
    }
    fn colour(self) -> Color32 {
        match self {
            PickKind::Procedural => Color32::from_gray(66),
            PickKind::Texture => Color32::from_gray(54),
            PickKind::Alpha => Color32::from_gray(78),
        }
    }
}

#[derive(Clone)]
struct PickItem {
    name: String,
    kind: PickKind,
    /// Shelf file.
    path: Option<PathBuf>,
    /// Resource of this project (`/name?version=...`).
    resource: Option<String>,
    origin: String,
    outputs: Vec<shard_model::ProceduralOutput>,
}

impl PickItem {
    fn choice(&self) -> PickChoice {
        let res = match (&self.resource, &self.path) {
            (Some(r), _) => r.clone(),
            (None, Some(p)) => format!("file:{}", p.display()),
            (None, None) => String::new(),
        };
        match self.kind {
            PickKind::Procedural => PickChoice::Procedural { resource: res, outputs: self.outputs.clone() },
            PickKind::Texture | PickKind::Alpha => PickChoice::Texture { resource: res },
        }
    }
}

enum PickChoice {
    Procedural { resource: String, outputs: Vec<shard_model::ProceduralOutput> },
    Texture { resource: String },
    Anchor { uid: u64 },
}

/// State of the resource picker window.
struct Picker {
    /// (layer path, effect position, in mask, source index) of the slot that opened it.
    target: (Vec<usize>, usize, bool, usize),
    tab: usize,
    query: String,
    kinds: [bool; 3],
    origin_filter: Option<String>,
    selected: Option<usize>,
    tile: f32,
    list_view: bool,
    items: Vec<PickItem>,
    /// (uid, name, owner layer)
    anchors: Vec<(u64, String, String)>,
}

/// Every anchor point of a stack: (uid, name, owner layer).
fn collect_anchors(layers: &[Layer]) -> Vec<(u64, String, String)> {
    fn eff(es: &[Effect], owner: &str, out: &mut Vec<(u64, String, String)>) {
        for e in es {
            match &e.kind {
                EffectKind::Anchor { name } if e.uid != 0 => {
                    let n = name.clone().or_else(|| e.label.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "Anchor point".into());
                    out.push((e.uid, n, owner.to_string()));
                }
                EffectKind::Group { children } => eff(children, owner, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    fn walk(ls: &[Layer], out: &mut Vec<(u64, String, String)>) {
        for l in ls {
            eff(&l.content, &l.name, out);
            if let Some(m) = &l.mask {
                eff(&m.effects, &l.name, out);
            }
            walk(&l.children, out);
        }
    }
    walk(layers, &mut out);
    out
}

/// What the properties tab shows for an effect.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelKind {
    Fill,
    Generator,
    Filter,
}

fn projection_label(p: Projection) -> &'static str {
    match p {
        Projection::Uv => "UV projection",
        Projection::Planar => "Planar projection",
        Projection::Triplanar => "Tri-planar projection",
        Projection::Spherical => "Spherical projection",
        Projection::Cylindrical => "Cylindrical projection",
        Projection::UvSetToUvSet => "UV set to UV set",
        Projection::Fill => "Fill (mesh data)",
        Projection::Warp => "Warp",
        Projection::Unknown(_) => "Unknown projection",
    }
}

/// A projector around the whole mesh.
fn mesh_projector((centre, half): (glam::Vec3, f32)) -> Projector {
    Projector { position: centre.to_array(), euler: [0.0; 3], size: [half; 3], wrap: 1 }
}

/// "FILL" section of Painter's properties: projection, filtering, wrap, UV transformations, symmetry note.
fn draw_fill_section(ui: &mut egui::Ui, f: &mut Fill, mesh: (glam::Vec3, f32)) -> bool {
    let mut changed = false;
    w::form_title(ui, "FILL", true, false);
    const PROJECTIONS: [Projection; 5] = [Projection::Uv, Projection::Planar, Projection::Triplanar, Projection::Spherical, Projection::Cylindrical];
    if let Some(k) = w::form_combo(ui, "fill_proj", "Projection", projection_label(f.projection), &PROJECTIONS.map(projection_label), true) {
        let was_3d = shard_compose::is_3d(f.projection) && f.projector.is_some();
        f.projection = PROJECTIONS[k];
        if shard_compose::is_3d(f.projection) && !was_3d {
            f.projector = Some(mesh_projector(mesh));
        }
        changed = true;
    }
    let filt = match f.filtering {
        0 => "Nearest",
        1 => "Bilinear",
        _ => "Bilinear | HQ",
    };
    if let Some(k) = w::form_combo(ui, "fill_filter", "Filtering", filt, &["Nearest", "Bilinear", "Bilinear | HQ"], true) {
        f.filtering = k as i32;
        changed = true;
    }
    let wrap = match f.uv.wrap {
        0 => "Clamp to edge",
        1 => "Clamp to border",
        2 => "Mirror repeat",
        _ => "Repeat",
    };
    if let Some(k) = w::form_combo(ui, "fill_wrap", "UV Wrap", wrap, &["Clamp to edge", "Clamp to border", "Mirror repeat", "Repeat"], true) {
        f.uv.wrap = k as i32;
        changed = true;
    }
    ui.add_space(4.0);
    if w::form_sub(ui, "uv_transform", "UV transformations", true) {
        w::form_indent(ui, |ui| {
            w::form_combo(
                ui,
                "fill_scale_mode",
                "Scale",
                if f.uv.scale_mode == 0 { "Tiling" } else { "Physical size" },
                &["Tiling"],
                false,
            );
            let id = ui.id().with("tiling_lock");
            let mut lock = ui.ctx().data_mut(|d| *d.get_persisted_mut_or(id, true));
            let mut sc = f.uv.scale.unwrap_or([1.0, 1.0]);
            let (mut x, mut y) = (sc[0], sc[1]);
            if w::form_pair(ui, "Tiling", &mut x, &mut y, 0.0..=20.0, 2, Some(&mut lock)) {
                sc = [x, y];
                f.uv.scale = Some(sc);
                changed = true;
            }
            ui.ctx().data_mut(|d| d.insert_persisted(id, lock));
            // stored in radians, shown in degrees like Painter's panel
            let mut rot = f.uv.rotation.unwrap_or(0.0).to_degrees().rem_euclid(360.0);
            if w::form_slider(ui, "Rotation", &mut rot, 0.0..=360.0, 0) {
                f.uv.rotation = Some(rot.to_radians());
                changed = true;
            }
            let off = f.uv.position.unwrap_or([0.0, 0.0]);
            let (mut x, mut y) = (off[0], off[1]);
            if w::form_pair(ui, "Offset", &mut x, &mut y, -1.0..=1.0, 2, None) {
                f.uv.position = Some([x, y]);
                changed = true;
            }
        });
    }
    if shard_compose::is_3d(f.projection) {
        let pr = f.projector.get_or_insert_with(|| mesh_projector(mesh));
        ui.add_space(4.0);
        if w::form_sub(ui, "projector", "3D projection settings", true) {
            w::form_indent(ui, |ui| {
                if f.projection == Projection::Planar {
                    let now = if pr.wrap == 0 { "None (decal)" } else { "Repeat" };
                    if let Some(k) = w::form_combo(ui, "projector_wrap", "Tiling", now, &["None (decal)", "Repeat"], true) {
                        pr.wrap = k as i32;
                        changed = true;
                    }
                }
                let reach = 1.5 * mesh.1;
                for (k, axis) in ["X", "Y", "Z"].into_iter().enumerate() {
                    let c = mesh.0[k];
                    changed |= w::form_slider(ui, &format!("Offset {axis}"), &mut pr.position[k], c - reach..=c + reach, 3);
                }
                for (k, axis) in ["X", "Y", "Z"].into_iter().enumerate() {
                    let mut deg = pr.euler[k].to_degrees();
                    if w::form_slider(ui, &format!("Rotation {axis}"), &mut deg, -180.0..=180.0, 0) {
                        pr.euler[k] = deg.to_radians();
                        changed = true;
                    }
                }
                for (k, axis) in ["X", "Y", "Z"].into_iter().enumerate() {
                    changed |= w::form_slider(ui, &format!("Scale {axis}"), &mut pr.size[k], 0.01 * mesh.1..=2.0 * mesh.1, 3);
                }
                if ui.button("Reset").clicked() {
                    *pr = Projector { wrap: pr.wrap, ..mesh_projector(mesh) };
                    changed = true;
                }
            });
        }
    }
    w::form_title(ui, "SYMMETRY", false, false);
    let note = if matches!(f.projection, Projection::Uv) {
        "Fill layer symmetry options are not available with the current projection method: UV projection"
    } else {
        "Symmetry is not evaluated yet."
    };
    ui.horizontal(|ui| {
        ui.add_space(w::FORM_PAD);
        ui.add(egui::Label::new(RichText::new(note).color(theme::TEXT_DIM).size(10.0)).wrap());
    });
    changed
}

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Idle,
    Pick,
    Clear,
}

/// The uniform values a source leaves when its resource is removed: one per channel, white in a mask.
fn cleared_source(src: &Source, in_mask: bool) -> Vec<Source> {
    let (channels, opacity) = match src {
        Source::Uniform { channels, opacity, .. }
        | Source::Bitmap { channels, opacity, .. }
        | Source::Procedural { channels, opacity, .. }
        | Source::Reference { channels, opacity, .. } => (*channels, *opacity),
        Source::Other(_) => return vec![src.clone()],
    };
    if in_mask {
        return vec![Source::Uniform { channels, color: Some([1.0; 3]), opacity }];
    }
    (0..128u32)
        .filter(|b| channels.contains(*b))
        .map(|b| {
            let d = shard_compose::default_value(b);
            Source::Uniform { channels: ChannelSet(1u128 << b), color: Some(std::array::from_fn(|i| d[i.min(d.len() - 1)])), opacity }
        })
        .collect()
}

/// Resource slot like Painter's: thumbnail, kind on top, name below, remove button (`clearable`).
fn resource_slot(ui: &mut egui::Ui, kind: &str, name: &str, thumb: Option<&egui::TextureHandle>, clearable: bool) -> Slot {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width() - 4.0, 44.0), Sense::click());
    let rect = rect.shrink2(vec2(w::FORM_PAD, 0.0));
    let p = ui.painter();
    p.rect_filled(rect, 0.0, if resp.hovered() { theme::WIDGET_HOVER } else { theme::WIDGET });
    p.rect_stroke(rect, 0.0, Stroke::new(1.0, if resp.hovered() { theme::accent() } else { theme::BORDER }), egui::StrokeKind::Inside);
    let th = Rect::from_center_size(pos2(rect.min.x + 24.0, rect.center().y), vec2(30.0, 30.0));
    match thumb {
        Some(t) => {
            p.image(t.id(), th, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            p.circle_filled(th.center(), 14.0, Color32::from_gray(70));
            p.circle_stroke(th.center(), 14.0, Stroke::new(1.0, theme::TEXT_DISABLED));
        }
    }
    p.text(pos2(rect.min.x + 48.0, rect.center().y - 8.0), Align2::LEFT_CENTER, kind, FontId::proportional(10.0), Color32::WHITE);
    p.text(pos2(rect.min.x + 48.0, rect.center().y + 9.0), Align2::LEFT_CENTER, name, FontId::proportional(10.0), theme::TEXT_DIM);
    if clearable {
        let close = Rect::from_center_size(pos2(rect.max.x - 14.0, rect.center().y), vec2(24.0, 24.0));
        let c = ui.interact(close, resp.id.with("clear"), Sense::click());
        crate::icons::draw(ui.painter(), close.shrink(5.0), Icon::Close, if c.hovered() { Color32::WHITE } else { theme::TEXT_DIM });
        if c.on_hover_text("Remove the resource").clicked() {
            return Slot::Clear;
        }
    }
    if resp.on_hover_text("Click to pick another resource or an anchor point").clicked() {
        Slot::Pick
    } else {
        Slot::Idle
    }
}

/// The sources of a fill: GRAYSCALE for a mask fill, MATERIAL (one entry per channel) for layer content.
fn draw_fill_sources(
    ui: &mut egui::Ui,
    f: &mut Fill,
    in_mask: bool,
    iface: Option<&shard_formats::sbsar::Interface>,
    thumbs: &std::collections::HashMap<String, egui::TextureHandle>,
    ctx_res: (u32, u32),
    open_picker: &mut Option<usize>,
    colours: &shard_color::Manager,
) -> bool {
    use colour::{space_combo, Holds};
    let mut changed = false;
    let mut cleared = None;
    w::form_title(ui, if in_mask { "GRAYSCALE" } else { "MATERIAL" }, false, true);
    ui.add_space(4.0);
    let chan_name = |channels: &shard_model::ChannelSet| -> (u32, String) {
        let bit = (0..64u32).find(|b| channels.contains(*b)).unwrap_or(0);
        (bit, shard_formats::enums::channel_name(bit).unwrap_or_else(|| format!("channel {bit}")))
    };
    for (k, src) in f.sources.iter_mut().enumerate() {
        match src {
            Source::Uniform { channels, color, .. } => {
                let (bit, name) = chan_name(channels);
                let c = color.unwrap_or([0.0; 3]);
                if in_mask {
                    if resource_slot(ui, "grayscale", "Uniform color", None, false) == Slot::Pick {
                        *open_picker = Some(k);
                    }
                    ui.add_space(4.0);
                }
                w::form_row(ui, &name, |ui| {
                    if shard_compose::is_colour(bit) {
                        let mut linear = colours.leave(c);
                        if colour::colour_button(ui, ("uniform", k), &mut linear, colours, vec2(64.0, 20.0)) {
                            *color = Some(colours.enter(linear));
                            changed = true;
                        }
                    } else if bit == 22 {
                        // normal: raw vector colour, no gamma
                        let mut raw = c;
                        if ui.color_edit_button_rgb(&mut raw).changed() {
                            *color = Some(raw);
                            changed = true;
                        }
                    } else {
                        let mut v = c[0];
                        if ui.add(egui::DragValue::new(&mut v).range(0.0..=1.0).speed(0.005).max_decimals(3)).changed() {
                            *color = Some([v; 3]);
                            changed = true;
                        }
                    }
                    ui.add_space(6.0);
                    if !in_mask && ui.button("Resource…").on_hover_text("Fill this channel with a resource or an anchor point").clicked() {
                        *open_picker = Some(k);
                    }
                });
            }
            Source::Bitmap { channels, resource, space, .. } => {
                let (_, name) = chan_name(channels);
                let holds = Holds::of(channels, in_mask);
                let auto = match holds {
                    Holds::Colour => {
                        let stored = resource.as_deref().map(crate::bitmaps::stored).unwrap_or_default();
                        let name = shard_compose::resource_name(resource.as_deref().unwrap_or(""));
                        colours.picture_space(None, name, stored.depth, stored.icc.is_some()).unwrap_or_else(|| "its ICC profile".into())
                    }
                    h => h.auto().into(),
                };
                let r = resource
                    .as_deref()
                    .map(|r| r.trim_start_matches("file:").split('?').next().unwrap_or(r).rsplit(['/', '\\']).next().unwrap_or(r).to_string());
                let th = resource.as_deref().and_then(|r| thumbs.get(r));
                match resource_slot(ui, if in_mask { "grayscale" } else { name.as_str() }, &format!("Texture: {}", r.unwrap_or_else(|| "none".into())), th, true) {
                    Slot::Pick => *open_picker = Some(k),
                    Slot::Clear => cleared = Some(k),
                    Slot::Idle => {}
                }
                ui.add_space(4.0);
                changed |= space_combo(ui, &format!("src_{k}_space"), "Color space", space, holds, &auto, colours);
            }
            Source::Reference { channels, target, .. } => {
                let (_, name) = chan_name(channels);
                match resource_slot(ui, if in_mask { "grayscale" } else { name.as_str() }, &format!("Anchor point #{target}"), None, true) {
                    Slot::Pick => *open_picker = Some(k),
                    Slot::Clear => cleared = Some(k),
                    Slot::Idle => {}
                }
            }
            Source::Procedural { channels, procedural, .. } => {
                let (_, chan) = chan_name(channels);
                let title = iface
                    .map(|i| i.label.clone())
                    .or_else(|| procedural.graph_name().map(str::to_string))
                    .unwrap_or_else(|| "procedural".into());
                // resource slot like Painter's (click: pick another resource or an anchor point)
                let th = procedural.resource.as_deref().and_then(|r| thumbs.get(r));
                match resource_slot(ui, if in_mask { "grayscale" } else { chan.as_str() }, &title, th, true) {
                    Slot::Pick => *open_picker = Some(k),
                    Slot::Clear => cleared = Some(k),
                    Slot::Idle => {}
                }
                ui.add_space(6.0);
                // Attributes (collapsed), Color Spaces and Resolution, like Painter's FILL panel
                if w::form_sub(ui, &format!("src_{k}_attr"), "Attributes", false) {
                    w::form_indent(ui, |ui| {
                        ui.label(RichText::new("No attributes for this resource.").color(theme::TEXT_DIM).size(10.0));
                    });
                }
                if w::form_sub(ui, &format!("src_{k}_cs"), "Color Spaces", true) {
                    w::form_indent(ui, |ui| {
                        ui.label(RichText::new("Output color spaces").color(theme::TEXT_DIM).size(10.0));
                        for (oi, o) in procedural.outputs.iter_mut().enumerate() {
                            let holds = Holds::of(&o.channels, in_mask);
                            let auto = match holds {
                                Holds::Colour => colours.procedural_space(),
                                h => h.auto().into(),
                            };
                            changed |= space_combo(ui, &format!("src_{k}_cs_{oi}"), &o.id, &mut o.space, holds, &auto, colours);
                        }
                    });
                }
                if w::form_sub(ui, &format!("src_{k}_res"), "Resolution", true) {
                    w::form_indent(ui, |ui| {
                        const MODES: [&str; 4] = ["Auto", "Texture Set", "UV Tile", "Custom"];
                        const FACTORS: [i32; 7] = [0, -3, -2, -1, 1, 2, 3];
                        let r = &mut procedural.resolution;
                        r.mode = r.mode.clamp(0, 3);
                        if let Some(i) = w::form_combo(ui, &format!("src_{k}_res_mode"), "Resolution", MODES[r.mode as usize], &MODES, true) {
                            r.mode = i as i32;
                            changed = true;
                        }
                        let custom = r.mode == 3;
                        let same = format!("Same as context ({})", if r.mode == 2 { "UV Tile" } else { "Texture Set" });
                        let names = [same.as_str(), "1/8", "1/4", "1/2", "x2", "x4", "x8"];
                        let cur = FACTORS.iter().position(|f| *f == r.log2_offset).unwrap_or(0);
                        if let Some(i) = w::form_combo(ui, &format!("src_{k}_res_factor"), "Factor", names[cur], &names, !custom) {
                            r.log2_offset = FACTORS[i];
                            changed = true;
                        }
                        if custom {
                            w::form_row(ui, "Size", |ui| {
                                let (mut cw, mut ch) = (r.manual[0], r.manual[1]);
                                let a = ui.add(egui::DragValue::new(&mut cw).range(16..=8192).speed(8.0));
                                ui.label("x");
                                let b = ui.add(egui::DragValue::new(&mut ch).range(16..=8192).speed(8.0));
                                if a.changed() || b.changed() {
                                    r.manual = [cw, ch];
                                    changed = true;
                                }
                            });
                        }
                        let (ow, oh) = r.target(ctx_res.0, ctx_res.1);
                        w::form_row(ui, "Output size", |ui| {
                            ui.label(RichText::new(format!("{ow}x{oh}")).color(theme::TEXT_DIM));
                        });
                    });
                }
                if w::form_sub(ui, &format!("src_{k}_params"), "Parameters", true) {
                    w::form_indent(ui, |ui| {
                        // seed: stored as `$randomseed`; 0 = "Random"
                        let seed = match procedural.tweaks.get("$randomseed") {
                            Some(shard_model::Tweak::Int(i)) => *i,
                            _ => 0,
                        };
                        let edit_id = ui.id().with(("seed_edit", k));
                        let mut editing = ui.ctx().data_mut(|d| *d.get_persisted_mut_or(edit_id, false));
                        w::form_row(ui, "Seed", |ui| {
                            let wd = ui.available_width() - 34.0;
                            if editing {
                                let mut sv = seed;
                                if ui.add_sized([wd, 22.0], egui::DragValue::new(&mut sv).speed(1.0)).changed() {
                                    procedural.tweaks.insert("$randomseed".into(), shard_model::Tweak::Int(sv));
                                    changed = true;
                                }
                            } else {
                                let text = if seed == 0 { "Random".to_string() } else { format!("{seed}") };
                                if ui.add_sized([wd, 22.0], egui::Button::new(text)).clicked() {
                                    let t = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.subsec_nanos())
                                        .unwrap_or(1);
                                    procedural
                                        .tweaks
                                        .insert("$randomseed".into(), shard_model::Tweak::Int((t % 100_000) as i32 + 1));
                                    changed = true;
                                }
                            }
                            if w::icon_button(ui, Icon::Brush, 22.0, editing, true).on_hover_text("Type a seed").clicked() {
                                editing = !editing;
                            }
                        });
                        ui.ctx().data_mut(|d| d.insert_persisted(edit_id, editing));
                        if let Some(i) = iface {
                            changed |= draw_interface_params(ui, i, procedural);
                        }
                    });
                }
            }
            Source::Other(_) => {}
        }
    }
    if let Some(k) = cleared {
        let uniform = cleared_source(&f.sources[k], in_mask);
        f.sources.splice(k..=k, uniform);
        changed = true;
    }
    changed
}

/// Parameters of a graph interface (groups, sliders, toggles, combos, colours, image pins) edited into
/// `proc_`'s tweaks, plus "Restore defaults". Returns true when something changed.
fn draw_interface_params(ui: &mut egui::Ui, iface: &shard_formats::sbsar::Interface, proc_: &mut shard_model::Procedural) -> bool {
    use shard_formats::sbsar::{DefaultValue, Widget};
    use shard_model::Tweak;
    let mut changed = false;
    // current numeric value of an input: tweak, else interface default
    let value_of = |proc_: &shard_model::Procedural, id: &str| -> f32 {
        match proc_.tweaks.get(id) {
            Some(Tweak::Float(f)) => *f,
            Some(Tweak::Int(i)) => *i as f32,
            Some(Tweak::Bool(b)) => *b as i32 as f32,
            _ => iface.values.iter().find(|(k, _)| k == id).and_then(|(_, v)| v.first().copied()).unwrap_or(0.0),
        }
    };
    let visible = |proc_: &shard_model::Procedural, expr: &Option<String>| -> bool {
        let Some(e) = expr else { return true };
        // `input["x"]`, `!input["x"]`, `input["x"]==2`, joined by && / ||
        let term = |t: &str| -> bool {
            let t = t.trim();
            let (neg, t) = match t.strip_prefix('!') {
                Some(r) => (true, r.trim()),
                None => (false, t),
            };
            let Some(a) = t.find("input[\"") else { return true };
            let rest = &t[a + 7..];
            let Some(b) = rest.find('"') else { return true };
            let id = &rest[..b];
            let tail = rest[b + 1..].trim_start_matches(']').trim();
            let v = value_of(proc_, id);
            let r = if let Some(n) = tail.strip_prefix("==") {
                n.trim().parse::<f32>().map_or(true, |n| (v - n).abs() < 1e-4)
            } else if let Some(n) = tail.strip_prefix("!=") {
                n.trim().parse::<f32>().map_or(true, |n| (v - n).abs() >= 1e-4)
            } else {
                v != 0.0
            };
            r != neg
        };
        e.split("||").any(|or| or.split("&&").all(term))
    };
    let mut groups: Vec<(String, String)> = vec![(String::new(), String::new())];
    groups.extend(iface.groups.iter().cloned());
    for (gid, glabel) in &groups {
        let params: Vec<&shard_formats::sbsar::Param> = iface
            .params
            .iter()
            .filter(|p| !matches!(p.widget, Widget::Image))
            .filter(|p| p.group.clone().unwrap_or_default() == *gid)
            .filter(|p| visible(proc_, &p.visible_if))
            .collect();
        if params.is_empty() {
            continue;
        }
        if !gid.is_empty() {
            ui.add_space(4.0);
            w::form_title(ui, &glabel.to_uppercase(), false, false);
        }
        for prm in params {
            let id = prm.identifier.as_str();
            match &prm.widget {
                Widget::Slider { min, max, step, .. } => {
                    let dec = if *step >= 1.0 { 0 } else if *step >= 0.1 { 1 } else { 2 };
                    let n = prm.comps.clamp(1, 4);
                    let is_int = matches!(prm.ty, 4 | 8);
                    let mut vals: Vec<f32> = match (proc_.tweaks.get(id), &prm.default) {
                        (Some(Tweak::Float(f)), _) => vec![*f],
                        (Some(Tweak::Int(i)), _) => vec![*i as f32],
                        (Some(Tweak::Float2(v)), _) => v.to_vec(),
                        (Some(Tweak::Float3(v)), _) => v.to_vec(),
                        (Some(Tweak::Float4(v)), _) => v.to_vec(),
                        (Some(Tweak::Int2(v)), _) => v.iter().map(|x| *x as f32).collect(),
                        (_, DefaultValue::Float(v)) => v.clone(),
                        (_, DefaultValue::Int(v)) => v.iter().map(|x| *x as f32).collect(),
                        _ => vec![0.0],
                    };
                    vals.resize(n, 0.0);
                    let mut any = false;
                    if n == 2 {
                        let (mut x, mut y) = (vals[0], vals[1]);
                        any |= w::form_pair(ui, &prm.label, &mut x, &mut y, *min..=*max, dec, None);
                        vals[0] = x;
                        vals[1] = y;
                    } else {
                        for (k, v) in vals.iter_mut().enumerate() {
                            let lab = if n > 1 { format!("{} {}", prm.label, ["X", "Y", "Z", "W"][k]) } else { prm.label.clone() };
                            any |= w::form_slider(ui, &lab, v, *min..=*max, dec);
                        }
                    }
                    if any {
                        let t = match (n, is_int) {
                            (1, true) => Tweak::Int(vals[0].round() as i32),
                            (1, false) => Tweak::Float(vals[0]),
                            (2, true) => Tweak::Int2([vals[0].round() as i32, vals[1].round() as i32]),
                            (2, false) => Tweak::Float2([vals[0], vals[1]]),
                            (3, _) => Tweak::Float3([vals[0], vals[1], vals[2]]),
                            _ => Tweak::Float4([vals[0], vals[1], vals[2], vals[3]]),
                        };
                        proc_.tweaks.insert(id.to_string(), t);
                        changed = true;
                    }
                }
                Widget::Toggle => {
                    let on = value_of(proc_, id) != 0.0;
                    if w::form_toggle(ui, &prm.label, on) {
                        proc_.tweaks.insert(id.to_string(), Tweak::Bool(!on));
                        changed = true;
                    }
                }
                Widget::Combo(items) => {
                    let cur = value_of(proc_, id).round() as i32;
                    let names: Vec<&str> = items.iter().map(|(_, t)| t.as_str()).collect();
                    let text = items.iter().find(|(v, _)| *v == cur).map(|(_, t)| t.as_str()).unwrap_or("?");
                    if let Some(k) = w::form_combo(ui, &format!("prop_combo_{id}"), &prm.label, text, &names, true) {
                        proc_.tweaks.insert(id.to_string(), Tweak::Int(items[k].0));
                        changed = true;
                    }
                }
                Widget::Color => {
                    let cur: [f32; 3] = match proc_.tweaks.get(id) {
                        Some(Tweak::Float3(v)) => *v,
                        Some(Tweak::Float4(v)) => [v[0], v[1], v[2]],
                        Some(Tweak::Float(f)) => [*f; 3],
                        _ => match &prm.default {
                            DefaultValue::Float(v) if v.len() >= 3 => [v[0], v[1], v[2]],
                            DefaultValue::Float(v) if v.len() == 1 => [v[0]; 3],
                            _ => [0.5; 3],
                        },
                    };
                    // graph colours are sRGB fractions; the compositor reads them as given
                    let mut linear = cur.map(shard_compose::srgb_to_linear);
                    w::form_row(ui, &prm.label, |ui| {
                        if colour::colour_button(ui, ("graph_colour", id), &mut linear, &shard_color::Manager::legacy(), vec2(64.0, 20.0)) {
                            let c = linear.map(shard_compose::linear_to_srgb);
                            let t = if prm.ty == 0 {
                                Tweak::Float(c[0])
                            } else if prm.ty == 3 {
                                Tweak::Float4([c[0], c[1], c[2], 1.0])
                            } else {
                                Tweak::Float3(c)
                            };
                            proc_.tweaks.insert(id.to_string(), t);
                            changed = true;
                        }
                    });
                }
                Widget::Image => {}
            }
        }
    }
    // image inputs (mesh maps, anchors, bitmaps)
    let pins: Vec<&shard_formats::sbsar::Param> = iface.params.iter().filter(|p| matches!(p.widget, Widget::Image)).collect();
    let pins: Vec<&&shard_formats::sbsar::Param> = pins.iter().filter(|p| visible(proc_, &p.visible_if)).collect();
    if !pins.is_empty() {
        w::form_title(ui, "IMAGE INPUTS", false, false);
        for prm in pins {
            let what = match prm.group.as_deref() {
                Some("Mesh Data") => "Mesh map",
                _ => "Not connected",
            };
            w::form_row(ui, &prm.label, |ui| {
                ui.label(RichText::new(what).color(theme::TEXT_DIM).size(10.0));
            });
        }
    }
    ui.add_space(10.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.add_space(8.0);
        if ui.add_sized([120.0, 24.0], egui::Button::new("Restore defaults")).clicked() {
            for prm in &iface.params {
                if !matches!(prm.widget, Widget::Image) {
                    proc_.tweaks.remove(&prm.identifier);
                }
            }
            changed = true;
        }
    });
    changed
}

/// Layer at `path` (indices from the root list).
fn layer_at_mut<'a>(layers: &'a mut [Layer], path: &[usize]) -> Option<&'a mut Layer> {
    let (first, rest) = path.split_first()?;
    let l = layers.get_mut(*first)?;
    if rest.is_empty() {
        Some(l)
    } else {
        layer_at_mut(&mut l.children, rest)
    }
}

/// Effect `pos` of the layer's mask (`in_mask`) or content.
fn props_effect_mut<'a>(layers: &'a mut [Layer], path: &[usize], pos: usize, in_mask: bool) -> Option<&'a mut Effect> {
    let l = layer_at_mut(layers, path)?;
    if in_mask {
        l.mask.as_mut()?.effects.get_mut(pos)
    } else {
        l.content.get_mut(pos)
    }
}

/// The procedural graph an effect evaluates (generator fill or filter), if any.
fn effect_procedural_mut(e: &mut Effect) -> Option<&mut shard_model::Procedural> {
    match &mut e.kind {
        EffectKind::Fill(f) => f.sources.iter_mut().find_map(|s| match s {
            Source::Procedural { procedural, .. } => Some(procedural),
            _ => None,
        }),
        EffectKind::Filter { procedural } => procedural.as_mut(),
        _ => None,
    }
}

/// Display name of a mask effect (Painter lists the graph / tool name).
fn effect_label(e: &Effect) -> String {
    if let Some(l) = e.label.as_ref().filter(|l| !l.is_empty()) {
        return l.clone();
    }
    match &e.kind {
        EffectKind::Fill(f) => f
            .sources
            .iter()
            .find_map(|s| match s {
                Source::Procedural { procedural, .. } => {
                    shard_compose::native::label(procedural).or_else(|| procedural.graph_name()).map(str::to_string)
                }
                Source::Bitmap { .. } => Some("Bitmap".into()),
                Source::Reference { .. } => Some("Reference".into()),
                Source::Uniform { .. } => Some("Fill".into()),
                _ => None,
            })
            .unwrap_or_else(|| "Fill".into()),
        EffectKind::Paint(a) => format!("Paint ({})", a.strokes.len()),
        EffectKind::Eraser(a) => format!("Eraser ({})", a.strokes.len()),
        EffectKind::Smudge(a) => format!("{} ({})", if matches!(a.pull, Some(shard_model::Pull::Clone { .. })) { "Clone" } else { "Smudge" }, a.strokes.len()),
        EffectKind::Group { children } => format!("Paint group ({})", children.len()),
        EffectKind::Filter { procedural } => procedural
            .as_ref()
            .and_then(|p| shard_compose::native::label(p).or_else(|| p.graph_name()))
            .unwrap_or("Filter")
            .to_string(),
        EffectKind::Levels(_) => "Levels".into(),
        EffectKind::Anchor { name } => name.clone().unwrap_or_else(|| "Anchor point".into()),
        EffectKind::Decal(h) => format!("Polygon fill ({})", h.len()),
        EffectKind::Other(s) => s.clone(),
    }
}

/// Rows listing a stack of effects: a mask's (`in_mask`) or a layer's own content. Top of the list = last applied
/// effect, each with visibility, blend mode, opacity and a remove button (like Painter's stacks).
fn effect_rows(ui: &mut egui::Ui, effects: &mut Vec<Effect>, in_mask: bool, depth: usize, path: &[usize], lc: &mut LayerCtx) {
    const H: f32 = 28.0;
    let n = effects.len();
    let mut remove: Option<usize> = None;
    for pos in (0..n).rev() {
        // empty paint groups are placeholders in the file, not something a user sees
        if matches!(&effects[pos].kind, EffectKind::Group { children } if children.is_empty()) {
            continue;
        }
        let (rect, row) = ui.allocate_exact_size(vec2(ui.available_width(), H), Sense::click());
        let p = ui.painter().clone();
        let picked = lc.effect_sel.as_ref().is_some_and(|(pp, k, m)| *m == in_mask && pp.as_slice() == path && *k == pos);
        p.rect_filled(rect, 0.0, if picked { theme::SELECTED } else { theme::WELL });
        if row.clicked() {
            *lc.effect_sel = Some((path.to_vec(), pos, in_mask));
            // the effect's layer is the one selection; a content effect leaves any open mask
            *lc.selected = Some(path.to_vec());
            if !in_mask {
                *lc.mask_open = None;
            }
        }
        p.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, theme::BORDER));
        let cy = rect.center().y;
        let mut x = rect.min.x + 18.0 + depth as f32 * 14.0;
        let id = ui.id().with(("mfx", path.to_vec(), pos, in_mask));
        let eye = Rect::from_center_size(pos2(x + 8.0, cy), vec2(18.0, 18.0));
        let vis = effects[pos].visible;
        let er = ui.interact(eye, id.with("eye"), Sense::click());
        crate::icons::draw(&p, eye, if vis { Icon::Eye } else { Icon::EyeOff }, if vis { theme::TEXT } else { theme::TEXT_DISABLED });
        if let Some(v) = w::drag_toggle(ui, "layer_eye", &er, vis) {
            effects[pos].visible = v;
            lc_changed(lc.changed);
        }
        x += 24.0;
        let icon = match &effects[pos].kind {
            EffectKind::Paint(_) | EffectKind::Eraser(_) | EffectKind::Smudge(_) | EffectKind::Group { .. } => Icon::Brush,
            EffectKind::Fill(f) => {
                let generator = f.sources.iter().any(|s| match s {
                    Source::Procedural { procedural, .. } => procedural.graph_name().is_some_and(|n| n.starts_with("mg_")),
                    _ => false,
                });
                if generator { Icon::Wand } else { Icon::Bucket }
            }
            EffectKind::Filter { .. } | EffectKind::Levels(_) => Icon::Wand,
            EffectKind::Decal(_) => Icon::PolyFill,
            _ => Icon::Mask,
        };
        crate::icons::draw(&p, Rect::from_center_size(pos2(x + 7.0, cy), vec2(14.0, 14.0)), icon, Color32::from_gray(200));
        x += 22.0;
        let label = effect_label(&effects[pos]);
        let col = if effects[pos].visible { Color32::WHITE } else { theme::TEXT_DIM };
        p.text(pos2(x, cy), Align2::LEFT_CENTER, label, FontId::proportional(10.0), col);
        // blend, opacity, remove (right)
        let (mut mode, op) = effects[pos].blend.first().map(|b| (b.mode.0, b.opacity)).unwrap_or((2, 1.0));
        let mut opacity = op * 100.0;
        let before = (mode, opacity);
        let right = Rect::from_min_size(pos2(rect.max.x - 150.0, rect.min.y + 2.0), vec2(146.0, H - 4.0));
        let mut child = ui.new_child(UiBuilder::new().max_rect(right).layout(Layout::right_to_left(Align::Center)));
        let vis_style = child.visuals_mut();
        for ws in [&mut vis_style.widgets.inactive, &mut vis_style.widgets.hovered, &mut vis_style.widgets.active, &mut vis_style.widgets.open] {
            ws.weak_bg_fill = Color32::TRANSPARENT;
            ws.bg_fill = Color32::TRANSPARENT;
            ws.bg_stroke = Stroke::NONE;
        }
        if child.small_button("x").on_hover_text(if in_mask { "Remove from the mask" } else { "Remove from the layer" }).clicked() {
            remove = Some(pos);
        }
        child.add(egui::DragValue::new(&mut opacity).range(0.0..=100.0).speed(1.0).max_decimals(0));
        egui::ComboBox::from_id_salt(id.with("blend")).icon(w::combo_icon)
            .width(58.0)
            .selected_text(RichText::new(short_blend(BLEND_NAMES[mode as usize & 31])).size(10.0))
            .show_ui(&mut child, |ui| {
                for (k, nme) in BLEND_NAMES.iter().enumerate() {
                    ui.selectable_value(&mut mode, k as u8, *nme);
                }
            });
        if mode != before.0 || (opacity - before.1).abs() > 0.01 {
            let e = &mut effects[pos];
            match e.blend.first_mut() {
                Some(b) => {
                    b.mode = BlendMode(mode);
                    b.opacity = opacity / 100.0;
                }
                None => e.blend.push(ChannelBlend {
                    mode: BlendMode(mode),
                    channels: ChannelSet(u128::MAX),
                    opacity: opacity / 100.0,
                }),
            }
            lc_changed(lc.changed);
        }
    }
    if let Some(pos) = remove {
        effects.remove(pos);
        lc_changed(lc.changed);
    }
}

/// Mark the layers panel as changed (SHARD_TRACE logs which control did it).
#[track_caller]
fn lc_changed(flag: &mut bool) {
    if std::env::var_os("SHARD_TRACE").is_some() && !*flag {
        eprintln!("[layers changed] by {}", std::panic::Location::caller());
    }
    *flag = true;
}

/// "Geometry mask": which mesh parts the layer reaches.
fn geometry_menu(ui: &mut egui::Ui, l: &mut Layer, lc: &mut LayerCtx) {
    let parts = lc.parts;
    let on = parts.iter().filter(|p| !l.excluded_parts.contains(p)).count();
    let title = if parts.len() < 2 { "Geometry mask".to_string() } else { format!("Geometry mask   {on}/{}", parts.len()) };
    if parts.len() < 2 {
        ui.add_enabled(false, egui::Button::new(title)).on_disabled_hover_text("This texture set has a single mesh part");
        return;
    }
    ui.menu_button(title, |ui| {
        let mut set: Option<Vec<String>> = None;
        ui.horizontal(|ui| {
            if ui.button("Include all").clicked() {
                set = Some(Vec::new());
            }
            if ui.button("Exclude all").clicked() {
                set = Some(parts.to_vec());
            }
        });
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for p in parts {
                let mut inside = !l.excluded_parts.contains(p);
                if ui.checkbox(&mut inside, p).clicked() {
                    let mut now = l.excluded_parts.clone();
                    if inside {
                        now.retain(|x| x != p);
                    } else {
                        now.push(p.clone());
                    }
                    set = Some(now);
                }
            }
        });
        if let Some(v) = set {
            l.excluded_parts = v;
            lc_changed(lc.changed);
        }
    });
}

fn layer_rows(ui: &mut egui::Ui, layers: &mut [Layer], depth: usize, path: &mut Vec<usize>, lc: &mut LayerCtx) {
    for i in 0..layers.len() {
        path.push(i);
        let is_group = layers[i].kind == LayerKind::Group;
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click_and_drag());
        let sel = lc.selected.as_ref() == Some(path) || (lc.picked.len() > 1 && lc.picked.contains(&layers[i].uid));
        let p = ui.painter().clone();
        let row = rect.shrink2(vec2(0.0, 1.0));
        // selected: a lighter grey; the picked thumbnail (layer or mask) carries the white outline
        let sel_k = ui.ctx().animate_bool_with_time(ui.id().with(("row_sel", path.clone())), sel, theme::anim(0.16));
        let hov_k = ui.ctx().animate_bool_with_time(ui.id().with(("row_hov", path.clone())), resp.hovered(), theme::anim(0.16));
        p.rect_filled(row, 0.0, w::mix(w::mix(Color32::TRANSPARENT, theme::WIDGET_HOVER, hov_k * 0.7), theme::SELECTED, sel_k));
        // drag and drop: a drop on the top / bottom quarter goes before / after the row, on the middle of a group inside
        resp.dnd_set_drag_payload(path.clone());
        let place = |ptr_y: f32| -> (Vec<usize>, usize, u8) {
            let rel = ((ptr_y - rect.min.y) / rect.height()).clamp(0.0, 1.0);
            let parent: Vec<usize> = path[..path.len() - 1].to_vec();
            let me = *path.last().unwrap_or(&0);
            if is_group && rel > 0.25 && rel < 0.75 {
                (path.clone(), 0, 2)
            } else if rel < 0.5 {
                (parent, me, 0)
            } else {
                (parent, me + 1, 1)
            }
        };
        if let Some(from) = resp.dnd_hover_payload::<Vec<usize>>() {
            if *from != *path {
                if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) {
                    let (_, _, kind) = place(ptr.y);
                    let c = theme::accent();
                    match kind {
                        0 => {
                            p.line_segment([rect.left_top(), rect.right_top()], Stroke::new(2.0, c));
                        }
                        1 => {
                            p.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(2.0, c));
                        }
                        _ => {
                            p.rect_stroke(rect.shrink(1.0), 0.0, Stroke::new(2.0, c), egui::StrokeKind::Inside);
                        }
                    }
                }
            }
        }
        // an asset dragged from the Assets window: the same guide, inserted where it lands
        if resp.dnd_hover_payload::<AssetDrag>().is_some() {
            if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) {
                let c = theme::accent();
                match place(ptr.y).2 {
                    0 => p.line_segment([rect.left_top(), rect.right_top()], Stroke::new(2.0, c)),
                    1 => p.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(2.0, c)),
                    _ => p.rect_stroke(rect.shrink(1.0), 0.0, Stroke::new(2.0, c), egui::StrokeKind::Inside),
                };
            }
        }
        if let Some(d) = resp.dnd_release_payload::<AssetDrag>() {
            if let Some(ptr) = ui.input(|i| i.pointer.latest_pos()) {
                let (parent, index, _) = place(ptr.y);
                *lc.asset_drop = Some((d.0, parent, index));
            }
        }
        if let Some(from) = resp.dnd_release_payload::<Vec<usize>>() {
            if *from != *path {
                if let Some(ptr) = ui.input(|i| i.pointer.latest_pos()) {
                    let (parent, index, _) = place(ptr.y);
                    *lc.drop = Some(((*from).clone(), parent, index));
                }
            }
        }
        if resp.secondary_clicked() {
            *lc.selected = Some(path.clone());
        }
        resp.context_menu(|ui| {
            let has_mask = layers[i].mask.is_some();
            let mut act: Option<LayerAction> = None;
            if graph::has_editor(&layers[i]) {
                if ui.button("Edit graph").clicked() {
                    act = Some(LayerAction::EditGraph);
                }
                ui.separator();
            }
            if ui.button("Duplicate   Ctrl+D").clicked() {
                act = Some(LayerAction::Duplicate);
            }
            if ui.button("Group   Ctrl+G").clicked() {
                act = Some(LayerAction::Group);
            }
            if is_group && ui.button("Ungroup").clicked() {
                act = Some(LayerAction::Ungroup);
            }
            if ui.button("Rename").clicked() {
                *lc.renaming = Some((path.clone(), layers[i].name.clone()));
                ui.close_menu();
            }
            ui.separator();
            if !has_mask {
                if ui.button("Add white mask").clicked() {
                    act = Some(LayerAction::AddMask(true));
                }
                if ui.button("Add black mask").clicked() {
                    act = Some(LayerAction::AddMask(false));
                }
            } else {
                let on = layers[i].mask.as_ref().map(|m| m.enabled).unwrap_or(true);
                if ui.button(if on { "Disable mask" } else { "Enable mask" }).clicked() {
                    act = Some(LayerAction::ToggleMask);
                }
                if ui.button("Remove mask").clicked() {
                    act = Some(LayerAction::RemoveMask);
                }
            }
            if has_mask {
                if ui.button("Invert mask background").clicked() {
                    act = Some(LayerAction::InvertMaskBackground);
                }
                if ui.button("Invert mask").clicked() {
                    act = Some(LayerAction::InvertMask);
                }
                if ui.button("Clear mask").clicked() {
                    act = Some(LayerAction::ClearMask);
                }
            }
            ui.menu_button("Add filter", |ui| {
                for (id, label) in shard_compose::native::filters() {
                    if ui.button(label).clicked() {
                        act = Some(LayerAction::AddFilter(id));
                    }
                }
            });
            ui.menu_button("Add generator", |ui| {
                for (id, label) in shard_compose::native::generators() {
                    if ui.button(label).clicked() {
                        act = Some(LayerAction::AddGenerator(id));
                    }
                }
            });
            geometry_menu(ui, &mut layers[i], lc);
            ui.add_enabled(false, egui::Button::new("Add anchor point   MISSING"));
            ui.separator();
            if ui.button("Create smart material").on_hover_text("The picked layers go to the shelf").clicked() {
                act = Some(LayerAction::SmartMaterial);
            }
            if has_mask && ui.button("Create smart mask").clicked() {
                act = Some(LayerAction::SmartMask);
            }
            ui.separator();
            if ui.button("Copy   Ctrl+C").clicked() {
                act = Some(LayerAction::Copy);
            }
            if ui.button("Cut   Ctrl+X").clicked() {
                act = Some(LayerAction::Cut);
            }
            if ui.button("Paste   Ctrl+V").clicked() {
                act = Some(LayerAction::Paste);
            }
            ui.separator();
            if ui.button(RichText::new("Delete   Del").color(theme::ERROR)).clicked() {
                act = Some(LayerAction::Delete);
            }
            if let Some(a) = act {
                *lc.action = Some((a, path.clone()));
                ui.close_menu();
            }
        });
        if resp.double_clicked() {
            *lc.renaming = Some((path.clone(), layers[i].name.clone()));
        }
        let mods = ui.input(|i| i.modifiers);
        if resp.clicked() && (mods.command || mods.shift) {
            *lc.extend = Some((layers[i].uid, mods.shift));
        } else if resp.clicked() {
            *lc.selected = Some(path.clone());
            // a click on the layer (not on its mask thumbnail) picks the layer itself: its own mask stops being
            // the pick, so the outline moves from the mask to the layer's thumbnail
            if lc.mask_open.as_ref() == Some(path) {
                *lc.mask_open = None;
            }
            // a fill layer with a procedural / a filter layer shows its parameters
            let first = layers[i].content.iter().position(|e| match &e.kind {
                EffectKind::Fill(_) => true,
                EffectKind::Filter { procedural } => procedural.is_some(),
                _ => false,
            });
            *lc.effect_sel = first.map(|k| (path.clone(), k, false));
        }
        let indent = depth as f32 * 14.0;
        let mut x = rect.min.x + 6.0 + indent;
        let cy = rect.center().y;
        // eye
        let eye = Rect::from_center_size(pos2(x + 9.0, cy), vec2(22.0, 22.0));
        // the eye takes drags too: a stroke over the eyes would otherwise start moving the row under it
        let er = ui.interact(eye, ui.id().with(("eye", path.clone())), Sense::click_and_drag());
        let vis = layers[i].visible;
        let eh = ui.ctx().animate_bool_with_time(er.id, er.hovered(), theme::anim(0.16));
        p.circle_filled(eye.center(), 11.0, w::mix(Color32::TRANSPARENT, Color32::from_rgba_unmultiplied(226, 226, 226, 22), eh));
        crate::icons::draw(&p, eye, if vis { Icon::Eye } else { Icon::EyeOff }, w::mix(if vis { theme::TEXT } else { theme::TEXT_DISABLED }, Color32::WHITE, eh));
        if let Some(v) = w::drag_toggle(ui, "layer_eye", &er, vis) {
            layers[i].visible = v;
            lc_changed(lc.changed);
        }
        x += 24.0;
        // a layer with several effects can list them under it (closed by default)
        if !is_group && layers[i].content.len() > 1 {
            let cr = Rect::from_center_size(pos2(x + 6.0, cy), vec2(14.0, 14.0));
            let cresp = ui.interact(cr, ui.id().with(("content_chev", path.clone())), Sense::click());
            let open = lc.content_open.contains(path);
            crate::icons::draw(&p, cr, if open { Icon::ChevronDown } else { Icon::ChevronRight }, theme::TEXT_DIM);
            if cresp.on_hover_text(if open { "Hide the effects" } else { "Show the effects" }).clicked() {
                if open {
                    lc.content_open.remove(path);
                } else {
                    lc.content_open.insert(path.clone());
                }
            }
        }
        // group chevron
        if is_group {
            let cr = Rect::from_center_size(pos2(x + 6.0, cy), vec2(14.0, 14.0));
            let cresp = ui.interact(cr, ui.id().with(("chev", path.clone())), Sense::click());
            let closed = lc.collapsed.contains(path);
            crate::icons::draw(&p, cr, if closed { Icon::ChevronRight } else { Icon::ChevronDown }, theme::TEXT_DIM);
            if cresp.clicked() {
                if closed {
                    lc.collapsed.remove(path);
                } else {
                    lc.collapsed.insert(path.clone());
                }
            }
        }
        // every row keeps the chevron's room, so the thumbnails line up
        x += 14.0;
        // thumbnail: what the layer writes on the shown channel (a picture), else its flat colour / an icon
        let th = Rect::from_min_size(pos2(x, cy - 19.0), vec2(38.0, 38.0));
        let round = egui::CornerRadius::same(0);
        let picture = |tex: &egui::TextureHandle, r: Rect, ui: &egui::Ui| {
            egui::Image::new(egui::load::SizedTexture::new(tex.id(), r.size())).corner_radius(round).paint_at(ui, r);
        };
        match (is_group, lc.thumbs.get(&(lc.set, layers[i].uid, false)), thumb_color(&layers[i], lc.colours)) {
            (true, _, _) => {
                p.rect_filled(th, 0.0, theme::PANEL_ALT);
                crate::icons::draw(&p, th.shrink(9.0), Icon::Folder, theme::TEXT_DIM);
            }
            (false, Some(tex), _) => picture(tex, th, ui),
            (false, None, Some(c)) => {
                p.rect_filled(th, 0.0, c);
            }
            (false, None, None) => {
                p.rect_filled(th, 0.0, theme::PANEL_ALT);
                crate::icons::draw(&p, th.shrink(9.0), Icon::Brush, theme::TEXT_DIM);
            }
        }
        p.rect_stroke(th, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
        let mask_picked = lc.mask_open.as_ref() == Some(path);
        // one lit item: the layer's thumbnail, unless its mask or one of its listed effects is the pick
        let effect_picked = lc.content_open.contains(path) && lc.effect_sel.as_ref().is_some_and(|(pp, _, m)| !*m && pp == path);
        let layer_line =
            ui.ctx().animate_bool_with_time(ui.id().with(("th_sel", path.clone())), sel && !mask_picked && !effect_picked, theme::anim(0.16));
        if layer_line > 0.01 {
            p.rect_stroke(th.expand(1.0), 0.0, Stroke::new(2.0, w::mix(Color32::TRANSPARENT, theme::selection_outline(), layer_line)), egui::StrokeKind::Inside);
        }
        if !layers[i].excluded_parts.is_empty() {
            let r = Rect::from_center_size(th.right_bottom() - vec2(7.0, 7.0), vec2(14.0, 14.0));
            p.rect_filled(r, 0.0, theme::PANEL_ALT);
            crate::icons::draw(&p, r.shrink(1.0), Icon::PolyFill, theme::accent());
        }
        x += 42.0;
        if layers[i].mask.as_ref().map(|m| m.explicit || (m.enabled && !m.effects.is_empty())).unwrap_or(false) {
            let m = Rect::from_min_size(pos2(x, cy - 16.0), vec2(32.0, 32.0));
            let enabled = layers[i].mask.as_ref().map(|m| m.enabled).unwrap_or(true);
            match lc.thumbs.get(&(lc.set, layers[i].uid, true)) {
                Some(tex) if enabled => picture(tex, m, ui),
                _ => {
                    let swatch = match layers[i].mask.as_ref() {
                        Some(mk) if mk.effects.is_empty() && mk.initial == 0 => Color32::from_gray(20),
                        _ => Color32::from_gray(210),
                    };
                    p.rect_filled(m, 0.0, if enabled { swatch } else { Color32::from_gray(60) });
                }
            }
            p.rect_stroke(m, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
            // Painter: Alt+click on a mask thumbnail previews the mask in the viewport
            let mr = ui.interact(m, ui.id().with(("maskthumb", path.clone())), Sense::click());
            let mresp = mr.on_hover_text("Click: show what the mask is made of. Alt+click: edit it in the viewport");
            if mresp.clicked() {
                if ui.input(|i| i.modifiers.alt) {
                    *lc.mask_click = Some(path.clone());
                } else {
                    *lc.mask_open = if lc.mask_open.as_ref() == Some(path) { None } else { Some(path.clone()) };
                    // the mask belongs to this layer: it becomes the one selection (no effect picked inside it yet)
                    *lc.selected = Some(path.clone());
                    *lc.effect_sel = None;
                }
            }
            let mask_effect_picked = lc.effect_sel.as_ref().is_some_and(|(pp, _, m)| *m && pp == path);
            let mask_line = ui.ctx().animate_bool_with_time(
                ui.id().with(("mask_sel", path.clone())),
                lc.mask_open.as_ref() == Some(path) && !mask_effect_picked,
                theme::anim(0.16),
            );
            if mask_line > 0.01 {
                p.rect_stroke(m.expand(1.0), 0.0, Stroke::new(2.0, w::mix(Color32::TRANSPARENT, theme::selection_outline(), mask_line)), egui::StrokeKind::Inside);
            }
            x += 36.0;
        }
        let name = if layers[i].name.is_empty() { "(unnamed)" } else { layers[i].name.as_str() };
        let name_col = if layers[i].visible { theme::TEXT } else { theme::TEXT_DISABLED };
        let renaming_here = lc.renaming.as_ref().map(|(rp, _)| rp == path).unwrap_or(false);
        if renaming_here {
            let r = Rect::from_min_size(pos2(x, cy - 10.0), vec2((rect.max.x - 90.0 - x).max(60.0), 20.0));
            let mut commit = false;
            let mut cancel = false;
            if let Some((_, text)) = lc.renaming.as_mut() {
                let te = ui.put(r, egui::TextEdit::singleline(text).font(FontId::proportional(10.0)));
                if !te.has_focus() && !te.lost_focus() {
                    te.request_focus();
                }
                if te.lost_focus() {
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        cancel = true;
                    } else {
                        commit = true;
                    }
                }
            }
            if commit {
                if let Some((_, text)) = lc.renaming.take() {
                    if text != layers[i].name {
                        layers[i].name = text;
                        lc_changed(lc.changed);
                    }
                }
            } else if cancel {
                *lc.renaming = None;
            }
        } else {
            // a name that does not fit ends in an ellipsis and shows in full on hover
            let room = (rect.max.x - 84.0 - x - 2.0 - if graph::has_editor(&layers[i]) { 38.0 } else { 0.0 }).max(24.0);
            let mut job = egui::text::LayoutJob::single_section(
                name.to_string(),
                egui::TextFormat::simple(FontId::proportional(10.0), name_col),
            );
            job.wrap = egui::text::TextWrapping {
                max_width: room,
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let galley = p.layout_job(job);
            let shortened = galley.text() != name;
            let at = pos2(x + 2.0, cy - galley.size().y * 0.5);
            p.galley(at, galley, name_col);
            if shortened {
                resp.clone().on_hover_text(name);
            }
        }

        if graph::has_editor(&layers[i]) && !renaming_here {
            let er = Rect::from_min_size(pos2(rect.max.x - 84.0 - 36.0, cy - 9.0), vec2(32.0, 18.0));
            let eresp = ui.interact(er, ui.id().with(("edit_graph", path.clone())), Sense::click());
            let on = ui.ctx().animate_bool_with_time(eresp.id, eresp.hovered(), theme::anim(0.16));
            p.rect_filled(er, 0.0, w::mix(theme::WELL, theme::TEXT, on));
            p.rect_stroke(er, 0.0, Stroke::new(1.0, w::mix(theme::accent(), theme::TEXT, on)), egui::StrokeKind::Inside);
            p.text(er.center(), Align2::CENTER_CENTER, "EDIT", FontId::proportional(8.0), w::mix(theme::accent(), theme::BG_VIEWPORT, on));
            if eresp.on_hover_text("Open this layer's graph").clicked() {
                *lc.action = Some((LayerAction::EditGraph, path.clone()));
            }
        }
        // blend + opacity (stacked, right)
        let (mut mode, op) = blend_of(&layers[i], lc.ch);
        let mut opacity = op * 100.0;
        let before = (mode, opacity);
        let right = Rect::from_min_size(pos2(rect.max.x - 78.0, rect.min.y + 4.0), vec2(74.0, ROW_H - 8.0));
        {
            let mut child = ui.new_child(UiBuilder::new().max_rect(right).layout(Layout::top_down(Align::Max)));
            child.spacing_mut().item_spacing.y = 0.0;
            // compact controls: two of them have to fit the row (the theme's 24 px height overflowed it)
            child.spacing_mut().interact_size.y = 18.0;
            child.spacing_mut().button_padding.y = 1.0;
            let vis = child.visuals_mut();
            for ws in [&mut vis.widgets.inactive, &mut vis.widgets.hovered, &mut vis.widgets.active, &mut vis.widgets.open] {
                ws.weak_bg_fill = Color32::TRANSPARENT;
                ws.bg_fill = Color32::TRANSPARENT;
                ws.bg_stroke = Stroke::NONE;
            }
            egui::ComboBox::from_id_salt(("blend", path.clone()))
                .icon(w::combo_icon)
                .width(60.0)
                .selected_text(RichText::new(short_blend(BLEND_NAMES[mode as usize & 31])).size(10.0))
                .show_ui(&mut child, |ui| {
                    for (m, n) in BLEND_NAMES.iter().enumerate() {
                        ui.selectable_value(&mut mode, m as u8, *n);
                    }
                });
            let dv = child.add(egui::DragValue::new(&mut opacity).range(0.0..=100.0).speed(1.0).max_decimals(0));
            // while it is dragged sideways a thin accent bar shows the value
            let k = child.ctx().animate_bool_with_time(dv.id.with("bar"), dv.dragged() || dv.hovered(), theme::anim(0.16));
            if k > 0.01 {
                let bar = Rect::from_min_size(pos2(dv.rect.min.x, dv.rect.max.y - 2.0), vec2(dv.rect.width() * (opacity / 100.0).clamp(0.0, 1.0), 2.0));
                child.painter().rect_filled(bar, 0.0, w::mix(Color32::TRANSPARENT, theme::accent(), k));
            }
        }
        // a real change only: the opacity field clamps a stored 100.00001 % to 100 just by being drawn, which read
        // as an edit dropped Painter's cached picture and recomposed the set (at 4K) right after opening
        if mode != before.0 || (opacity - before.1).abs() > 0.01 {
            set_blend(&mut layers[i], lc.ch, mode, opacity / 100.0);
            lc_changed(lc.changed);
        }

        if lc.mask_open.as_ref() == Some(path) {
            if let Some(m) = layers[i].mask.as_mut() {
                effect_rows(ui, &mut m.effects, true, depth, path, lc);
            }
        }
        if !is_group && lc.content_open.contains(path) {
            effect_rows(ui, &mut layers[i].content, false, depth, path, lc);
        }

        if is_group && !lc.collapsed.contains(path) {
            let mut kids = std::mem::take(&mut layers[i].children);
            layer_rows(ui, &mut kids, depth + 1, path, lc);
            layers[i].children = kids;
        }
        path.pop();
    }
}

// ---------------------------------------------------------------- settings window building blocks

/// A titled card of the settings window.
fn settings_card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::PANEL_ALT)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(0)
        .inner_margin(egui::Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).font(theme::semibold(12.0)).color(Color32::WHITE));
            ui.add_space(8.0);
            add(ui);
        });
    ui.add_space(12.0);
}

/// One setting: name and description on the left, its control right-aligned.
fn settings_row(ui: &mut egui::Ui, label: &str, desc: &str, control: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width();
    ui.horizontal(|ui| {
        let text_w = (w - 250.0).max(180.0);
        ui.vertical(|ui| {
            ui.set_width(text_w);
            ui.label(RichText::new(label).size(10.0).color(theme::TEXT));
            if !desc.is_empty() {
                ui.add(egui::Label::new(RichText::new(desc).size(10.0).color(theme::TEXT_DIM)).wrap());
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), control);
    });
}

fn settings_divider(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, 0.0, theme::BORDER);
    ui.add_space(4.0);
}

/// Small print under a card.
fn settings_note(ui: &mut egui::Ui, text: &str) {
    ui.add_space(-4.0);
    ui.add(egui::Label::new(RichText::new(text).size(10.0).color(theme::TEXT_DIM)).wrap());
    ui.add_space(12.0);
}

/// The shortcuts that work today (Substance 3D Painter's keys: ShardStroke uses no keys of its own).
fn settings_shortcuts(ui: &mut egui::Ui) {
    const GROUPS: [(&str, &[(&str, &str)]); 4] = [
        (
            "Edit",
            &[
                ("Ctrl+Z", "Undo"),
                ("Ctrl+Y", "Redo"),
                ("Ctrl+S", "Save"),
                ("Ctrl+Shift+S", "Save as"),
            ],
        ),
        (
            "Layers",
            &[
                ("Ctrl+D", "Duplicate"),
                ("Ctrl+G", "Group"),
                ("Del", "Delete"),
                ("Ctrl+C / Ctrl+X / Ctrl+V", "Copy / cut / paste"),
            ],
        ),
        ("Painting", &[("1", "Paint"), ("2", "Eraser"), ("[  ]", "Brush size")]),
        (
            "Viewport",
            &[
                ("Alt + LMB", "Orbit"),
                ("Alt + RMB / wheel", "Zoom"),
                ("Alt + MMB", "Pan"),
                ("Shift + RMB", "Rotate the environment"),
                ("C / Shift+C", "Next / previous channel"),
                ("B / Shift+B", "Next / previous mesh map"),
                ("M", "Material"),
                ("Alt+Q", "Isolate the texture set"),
            ],
        ),
    ];
    for (title, keys) in GROUPS {
        settings_card(ui, title, |ui| {
            for (k, (key, action)) in keys.iter().enumerate() {
                if k > 0 {
                    settings_divider(ui);
                }
                settings_row(ui, action, "", |ui| {
                    for part in key.split(" / ").collect::<Vec<_>>().into_iter().rev() {
                        let galley = ui.painter().layout_no_wrap(part.to_string(), theme::semibold(10.0), theme::TEXT);
                        let (r, _) = ui.allocate_exact_size(galley.size() + vec2(14.0, 8.0), Sense::hover());
                        ui.painter().rect_filled(r, 0.0, theme::WIDGET);
                        ui.painter().rect_stroke(r, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
                        ui.painter().galley(r.center() - galley.size() * 0.5, galley, theme::TEXT);
                    }
                });
            }
        });
    }
    settings_note(ui, "These are the industry-standard shortcuts. Changing them is not available yet.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use shard_model::{PaintAction, Stroke, StrokeKey};

    fn painted_layer(strokes: usize) -> Layer {
        let stroke = Stroke {
            keys: (0..64).map(|i| StrokeKey { pos: [i as f32 / 64.0, 0.5], time: i as f32, kind: 0 }).collect(),
            view: [0.0; 16],
            projection: [0.0; 16],
            seed: 1,
            view_type: 0,
            lazy_distance: 0.0,
            pressure: Vec::new(),
            duplicate_count: 0,
            duplicate_matrix: None,
        };
        let mut l = new_fill_layer("Painted", [0.2, 0.3, 0.4], &shard_color::Manager::legacy());
        l.content.push(Effect {
            uid: shard_model::next_uid(),
            visible: true,
            channels: ChannelSet(1),
            label: None,
            blend: vec![],
            kind: EffectKind::Paint(PaintAction { strokes: vec![stroke; strokes].into(), ..Default::default() }),
        });
        l
    }

    /// Pressing one eye and dragging over the next ones gives them all the state the first one took; the
    /// items not passed over and a second stroke starting elsewhere behave on their own.
    #[test]
    fn eyes_toggle_along_a_drag() {
        let ctx = egui::Context::default();
        let mut on = [true, false, true, true];
        let mut time = 0.0f64;
        let mut frame = |on: &mut [bool; 4], events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 400.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    for (k, v) in on.iter_mut().enumerate() {
                        let r = Rect::from_min_size(pos2(20.0, 20.0 + k as f32 * 30.0), vec2(20.0, 20.0));
                        let resp = ui.interact(r, egui::Id::new(("eye", k)), Sense::click());
                        if let Some(n) = w::drag_toggle(ui, "test_eye", &resp, *v) {
                            *v = n;
                        }
                    }
                });
            });
        };
        let at = |k: usize| pos2(30.0, 30.0 + k as f32 * 30.0);
        let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        // press the first eye (on -> off) and drag over the second and third, not the fourth
        frame(&mut on, vec![egui::Event::PointerMoved(at(0))]);
        frame(&mut on, vec![btn(at(0), true)]);
        for k in 1..=2 {
            frame(&mut on, vec![egui::Event::PointerMoved(at(k))]);
            frame(&mut on, vec![]);
        }
        frame(&mut on, vec![btn(at(2), false)]);
        frame(&mut on, vec![]);
        assert_eq!(on, [false, false, false, true]);
        // a new stroke from the fourth (on -> off) is its own action
        frame(&mut on, vec![egui::Event::PointerMoved(at(3))]);
        frame(&mut on, vec![btn(at(3), true)]);
        frame(&mut on, vec![btn(at(3), false)]);
        frame(&mut on, vec![]);
        assert_eq!(on, [false, false, false, false]);
        // a stroke turning them back on, dragged up over all of them
        frame(&mut on, vec![btn(at(3), true)]);
        for k in (0..3).rev() {
            frame(&mut on, vec![egui::Event::PointerMoved(at(k))]);
        }
        frame(&mut on, vec![btn(at(0), false)]);
        frame(&mut on, vec![]);
        assert_eq!(on, [true; 4]);
    }

    fn state_with(layers: Vec<Layer>) -> (AppState, usize) {
        let mut st = AppState::new();
        st.sync_stacks();
        let a = st.active();
        st.stacks[a].layers = layers.clone();
        st.stacks[a].committed = layers;
        (st, a)
    }

    /// Drive `draw` with synthetic pointer input at 60 fps: press on `from` and hold still past the half second
    /// that loosens a window, move to `to`, hover there a moment and release.
    fn drag(st: &mut AppState, ctx: &egui::Context, from: egui::Pos2, to: egui::Pos2) {
        let mut time = 10.0f64;
        let mut frame = |st: &mut AppState, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        };
        let btn = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(st, vec![egui::Event::PointerMoved(from)]);
        frame(st, vec![btn(from, true)]);
        for _ in 0..40 {
            frame(st, vec![]);
        }
        for i in 1..=24 {
            let t = i as f32 / 24.0;
            frame(st, vec![egui::Event::PointerMoved(from + (to - from) * t)]);
        }
        for _ in 0..6 {
            frame(st, vec![]);
        }
        frame(st, vec![btn(to, false)]);
        for _ in 0..4 {
            frame(st, vec![]);
        }
    }

    fn window_rect(st: &AppState, pane: Pane) -> Rect {
        st.dock.rect_of(pane).expect("pane is in the layout")
    }

    fn settled(ctx: &egui::Context) -> AppState {
        let mut st = AppState::new();
        st.sync_stacks();
        st.dock = dock::default_layout();
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        }
        st
    }

    /// A window held by its title docks as a tab when dropped on another window's title, floats when dropped in
    /// the middle of the viewport, and a quick click on a title moves nothing.
    #[test]
    fn windows_tab_and_float_by_holding_their_title() {
        // tab: Properties (first tab on the left) onto the Texture Set List title
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let from = window_rect(&st, Pane::Properties).min + vec2(30.0, 15.0);
        let to = window_rect(&st, Pane::TextureSetList).min + vec2(60.0, 15.0);
        drag(&mut st, &ctx, from, to);
        assert!(
            st.dock.sides.iter().flatten().any(|s| s.tabs.contains(&Pane::Properties) && s.tabs.contains(&Pane::TextureSetList)),
            "Properties should be a tab of the Texture Set List window"
        );
        // float: the Texture Set List into the middle of the viewport
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let from = window_rect(&st, Pane::TextureSetList).min + vec2(60.0, 15.0);
        drag(&mut st, &ctx, from, pos2(800.0, 450.0));
        assert!(st.dock.floats.iter().any(|f| f.pane == Pane::TextureSetList), "should float");
        assert!(st.free_area.width() > 100.0, "the viewport keeps its area");
    }

    /// In the real Layers window: pressing a layer eye and dragging down over the next two hides all three as
    /// one undo step, and moves no layer (the row under the eyes is draggable too).
    #[test]
    fn dragging_over_layer_eyes_in_the_window() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let a = st.active();
        let layers: Vec<Layer> = ["One", "Two", "Three"].iter().map(|n| new_fill_layer(n, [0.1; 3], &shard_color::Manager::legacy())).collect();
        st.stacks[a].layers = layers.clone();
        st.stacks[a].committed = layers;
        st.show_pane(Pane::Layers);
        let mut time = 10.0f64;
        let mut frame = |st: &mut AppState, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        };
        for _ in 0..4 {
            frame(&mut st, vec![]);
        }
        // the eyes: the 22 x 22 clickable widgets of the Layers window, top to bottom
        let win = window_rect(&st, Pane::Layers);
        let mut eyes: Vec<Rect> = ctx.viewport(|v| {
            v.prev_pass
                .widgets
                .layers()
                .flat_map(|(_, ws)| ws.iter())
                .filter(|w| w.sense.senses_click() && (w.rect.size() - vec2(22.0, 22.0)).length() < 0.5 && win.contains(w.rect.center()))
                .map(|w| w.rect)
                .collect()
        });
        eyes.sort_by(|p, q| p.min.y.total_cmp(&q.min.y));
        eyes.dedup_by(|p, q| (p.min - q.min).length() < 0.5);
        assert_eq!(eyes.len(), 3, "one eye per layer");
        let before = st.undo_stack.len();
        let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let (first, last) = (eyes[0].center(), eyes[2].center());
        frame(&mut st, vec![egui::Event::PointerMoved(first)]);
        frame(&mut st, vec![btn(first, true)]);
        for k in 1..=20 {
            frame(&mut st, vec![egui::Event::PointerMoved(first + (last - first) * (k as f32 / 20.0))]);
        }
        frame(&mut st, vec![btn(last, false)]);
        for _ in 0..3 {
            frame(&mut st, vec![]);
        }
        let names: Vec<&str> = st.stacks[a].layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["One", "Two", "Three"], "no layer moved");
        assert!(st.stacks[a].layers.iter().all(|l| !l.visible), "all three hidden");
        assert_eq!(st.undo_stack.len(), before + 1, "one undo step");
    }

    /// A layer with several effects lists them under it when its chevron is clicked, each with its own eye.
    #[test]
    fn a_layer_lists_its_effects_under_it() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let a = st.active();
        let layers = vec![painted_layer(1)];
        assert_eq!(layers[0].content.len(), 2, "a fill and a paint");
        st.stacks[a].layers = layers.clone();
        st.stacks[a].committed = layers;
        st.show_pane(Pane::Layers);
        let mut time = 10.0f64;
        let mut frame = |st: &mut AppState, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        };
        for _ in 0..4 {
            frame(&mut st, vec![]);
        }
        let win = window_rect(&st, Pane::Layers);
        let widgets = |size: f32| -> Vec<Rect> {
            let mut v: Vec<Rect> = ctx.viewport(|vp| {
                vp.prev_pass
                    .widgets
                    .layers()
                    .flat_map(|(_, ws)| ws.iter())
                    .filter(|w| w.sense.senses_click() && (w.rect.size() - vec2(size, size)).length() < 0.5 && win.contains(w.rect.center()))
                    .map(|w| w.rect)
                    .collect()
            });
            v.dedup_by(|p, q| (p.min - q.min).length() < 0.5);
            v
        };
        let eyes_before = widgets(18.0).len();
        let chev = widgets(14.0);
        assert_eq!(chev.len(), 1, "one chevron");
        let c = chev[0].center();
        let btn = |pressed| egui::Event::PointerButton { pos: c, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        frame(&mut st, vec![egui::Event::PointerMoved(c)]);
        frame(&mut st, vec![btn(true)]);
        frame(&mut st, vec![btn(false)]);
        frame(&mut st, vec![]);
        frame(&mut st, vec![]);
        assert!(st.stacks[a].content_open.contains(&vec![0]), "opened");
        assert_eq!(widgets(18.0).len(), eyes_before + 2, "two effect rows, each with an eye");
    }

    /// A smart material from the Assets goes into the stack as one group, above the selected layer (double-click)
    /// or where it is dropped, and keeps the rest of the stack (using it used to replace the whole stack).
    #[test]
    fn a_smart_material_is_inserted_into_the_stack() {
        let file = std::path::PathBuf::from("C:/Program Files/Adobe/Adobe Substance 3D Painter/resources/starter_assets/smart-materials/Effect/Dust.spsm");
        if !file.is_file() {
            return;
        }
        let (mut st, a) = state_with(vec![new_fill_layer("One", [0.1; 3], &shard_color::Manager::legacy()), new_fill_layer("Two", [0.2; 3], &shard_color::Manager::legacy())]);
        st.assets = vec![crate::library::Asset { name: "Dust".into(), path: file, kind: crate::library::AssetKind::SmartMaterial, library: 0 }];
        st.stacks[a].selected = Some(vec![1]);
        st.insert_asset(0, None);
        let names: Vec<&str> = st.stacks[a].layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names.len(), 3, "added, not replaced: {names:?}");
        assert_eq!((names[0], names[2]), ("One", "Two"), "above the selected layer");
        assert_eq!(st.stacks[a].selected, Some(vec![1]), "the new one is selected");
        // dropped at the bottom
        st.insert_asset(0, Some((Vec::new(), 3)));
        assert_eq!(st.stacks[a].layers.len(), 4);
        assert_eq!(st.stacks[a].layers[2].name, "Two");
        assert_ne!(st.stacks[a].layers[1].uid, st.stacks[a].layers[3].uid, "each insert has its own ids");
    }

    /// Clicking a layer's mask picks the mask; clicking the layer's own thumbnail then picks the layer again (the
    /// outline used to stay on the mask).
    #[test]
    fn clicking_the_layer_after_its_mask_picks_the_layer() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let a = st.active();
        let mut masked = new_fill_layer("Masked", [0.5; 3], &shard_color::Manager::legacy());
        shard_model::edit::add_mask(&mut masked, true);
        st.stacks[a].layers = vec![masked.clone()];
        st.stacks[a].committed = vec![masked];
        st.show_pane(Pane::Layers);
        let mut time = 10.0f64;
        let mut frame = |st: &mut AppState, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        };
        for _ in 0..4 {
            frame(&mut st, vec![]);
        }
        let win = window_rect(&st, Pane::Layers);
        let mask: Vec<Rect> = ctx.viewport(|vp| {
            vp.prev_pass
                .widgets
                .layers()
                .flat_map(|(_, ws)| ws.iter())
                .filter(|w| w.sense.senses_click() && (w.rect.size() - vec2(32.0, 32.0)).length() < 0.5 && win.contains(w.rect.center()))
                .map(|w| w.rect)
                .collect()
        });
        let m = mask.first().copied().expect("the mask thumbnail");
        let mut click = |st: &mut AppState, at: egui::Pos2| {
            let btn = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(st, vec![egui::Event::PointerMoved(at)]);
            frame(st, vec![btn(true)]);
            frame(st, vec![btn(false)]);
            frame(st, vec![]);
        };
        click(&mut st, m.center());
        assert_eq!(st.mask_open_ui, Some(vec![0]), "the mask is the pick");
        // the layer's own thumbnail sits 42 px left of the mask's
        click(&mut st, pos2(m.min.x - 42.0 + 19.0, m.center().y));
        assert_eq!(st.mask_open_ui, None, "the layer is the pick again");
        assert_eq!(st.stacks[a].selected, Some(vec![0]));
    }

    /// One selection in the layer stack: selecting another layer closes the mask that was open on the previous
    /// one, so a layer and someone else's mask are never lit together.
    #[test]
    fn selecting_a_layer_closes_another_layers_mask() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let a = st.active();
        let mut masked = new_fill_layer("Masked", [0.5; 3], &shard_color::Manager::legacy());
        shard_model::edit::add_mask(&mut masked, true);
        let layers = vec![new_fill_layer("Plain", [0.2; 3], &shard_color::Manager::legacy()), masked];
        st.stacks[a].layers = layers.clone();
        st.stacks[a].committed = layers;
        st.show_pane(Pane::Layers);
        let run = |st: &mut AppState| {
            for _ in 0..3 {
                let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))), ..Default::default() };
                let _ = ctx.run(raw, |c| st.draw(c));
            }
        };
        // the mask of "Masked" open with its layer selected: both stay
        st.stacks[a].selected = Some(vec![1]);
        st.mask_open_ui = Some(vec![1]);
        run(&mut st);
        assert_eq!(st.mask_open_ui, Some(vec![1]), "the selected layer's own mask stays open");
        // "Plain" selected: the other layer's mask closes
        st.stacks[a].selected = Some(vec![0]);
        run(&mut st);
        assert_eq!(st.mask_open_ui, None, "another layer's mask is not lit with the selection");
    }

    /// Add filter puts a native filter on top of the open mask, else of the selected layer's content, else in a new
    /// filter layer; the properties tab follows it with the filter's own parameters.
    #[test]
    fn add_filter_targets_mask_content_or_new_layer() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = settled(&ctx);
        let a = st.active();
        let mut masked = new_fill_layer("Masked", [0.5; 3], &shard_color::Manager::legacy());
        shard_model::edit::add_mask(&mut masked, true);
        st.stacks[a].layers = vec![masked];
        let native = |e: &Effect| matches!(&e.kind, EffectKind::Filter { procedural: Some(p) } if shard_compose::native::is_native(p));
        st.stacks[a].selected = Some(vec![0]);
        st.mask_open_ui = Some(vec![0]);
        st.layer_action(LayerAction::AddFilter("blur"));
        assert!(st.stacks[a].layers[0].mask.as_ref().unwrap().effects.last().is_some_and(native), "into the open mask");
        assert_eq!(st.props_sel, Some((vec![0], 0, true)));
        assert!(matches!(st.props_panel(), Some((PanelKind::Filter, Some(i))) if i.params.len() == 1));
        st.mask_open_ui = None;
        st.layer_action(LayerAction::AddFilter("sharpen"));
        assert!(st.stacks[a].layers[0].content.last().is_some_and(native), "into the layer content");
        st.stacks[a].selected = None;
        st.layer_action(LayerAction::AddFilter("hsl"));
        assert_eq!(st.stacks[a].layers.len(), 2, "a new filter layer");
        assert_eq!(effect_label(&st.stacks[a].layers[0].content[0]), "Hue / saturation / lightness");
        st.stacks[a].selected = Some(vec![0]);
        st.layer_action(LayerAction::AddGenerator("clouds"));
        let m = st.stacks[a].layers[0].mask.as_ref().expect("a mask for the generator");
        assert_eq!(m.initial, 0, "on a black mask");
        assert_eq!(effect_label(m.effects.last().unwrap()), "Clouds");
        assert_eq!(st.mask_open_ui, Some(vec![0]));
        assert!(matches!(st.props_panel(), Some((PanelKind::Generator, Some(i))) if i.params.len() == 4));
    }

    /// Invert mask toggles an inversion on top of the mask, Invert mask background swaps black and white,
    /// Clear mask empties it and keeps the mask.
    #[test]
    fn mask_invert_and_clear() {
        let mut l = new_fill_layer("Base", [0.5; 3], &shard_color::Manager::legacy());
        shard_model::edit::add_mask(&mut l, true);
        let (mut st, a) = state_with(vec![l]);
        st.stacks[a].selected = Some(vec![0]);
        let mask = |st: &AppState| st.stacks[a].layers[0].mask.clone().unwrap();
        st.layer_action(LayerAction::InvertMask);
        assert!(mask(&st).effects.last().is_some_and(is_invert), "inverted");
        st.layer_action(LayerAction::InvertMask);
        assert!(mask(&st).effects.is_empty(), "a second inversion cancels the first");
        st.layer_action(LayerAction::InvertMaskBackground);
        assert_eq!(mask(&st).initial, 0, "white background became black");
        st.layer_action(LayerAction::InvertMask);
        st.layer_action(LayerAction::ClearMask);
        let m = mask(&st);
        assert!(m.effects.is_empty() && m.initial == 0, "cleared, background kept");
    }

    #[test]
    fn layer_undo_roundtrip_names_the_edit_and_shares_strokes() {
        let (mut st, a) = state_with(vec![painted_layer(2000), new_fill_layer("Base", [0.5; 3], &shard_color::Manager::legacy())]);
        let original = st.stacks[a].layers.clone();

        // hide a layer: one entry, named, and the snapshot shares the strokes with the live stack
        st.stacks[a].layers[1].visible = false;
        st.record_layer_change(a);
        assert_eq!(st.undo_labels(), vec!["Hide layer 'Base'".to_string()]);
        let shared = match st.undo_stack.last() {
            Some(UndoEntry::Layers { layers, .. }) => match (&layers[0].content[1].kind, &st.stacks[a].layers[0].content[1].kind) {
                (EffectKind::Paint(x), EffectKind::Paint(y)) => x.strokes.ptr_eq(&y.strokes),
                _ => false,
            },
            _ => false,
        };
        assert!(shared, "undo snapshot must share stroke storage, not copy it");

        st.undo();
        assert_eq!(st.stacks[a].layers, original);
        assert!(st.status.starts_with("Undo: Hide layer"));
        st.redo();
        assert!(!st.stacks[a].layers[1].visible);
        assert!(st.status.starts_with("Redo: Hide layer"));
    }

    /// A stroke on a paint layer is stored in it with the brush material: colour and every channel switched on.
    #[test]
    fn stroke_on_a_paint_layer_keeps_the_brush_material() {
        let mut st = AppState::new();
        st.add_paint_layer();
        st.scene.brush.roughness = Some(0.3);
        st.scene.brush.metallic = None;
        (st.scene.brush.angle, st.scene.brush.angle_jitter, st.scene.brush.follow_path) = (90.0, 30.0, true);
        (st.scene.brush.size_jitter, st.scene.brush.flow_jitter, st.scene.brush.position_jitter) = (0.4, 0.2, 0.5);
        let a = st.active();
        st.paint_begin(1.0, (800.0, 800.0), glam::Vec2::new(0.0, 0.0));
        st.paint_move(1.0, (800.0, 800.0), glam::Vec2::new(0.05, 0.02), Some(glam::Vec2::new(0.0, 0.0)));
        st.end_stroke();
        let l = &st.stacks[a].layers[0];
        let Some(EffectKind::Paint(act)) = l.content.last().map(|e| &e.kind) else { panic!("paint action") };
        assert_eq!(act.strokes.len(), 1);
        assert_eq!(act.strokes[0].keys.len(), 2);
        let b = &act.brush;
        assert!((b.rotation - std::f32::consts::FRAC_PI_2).abs() < 1e-5 && (b.rotation_jitter - 30f32.to_radians()).abs() < 1e-5);
        assert!(b.follow_path && b.size_jitter == 0.4 && b.flow_jitter == 0.2 && b.position_jitter == 0.5);
        let value = |bit: u32| act.color.iter().find_map(|s| match s {
            Source::Uniform { channels, color: Some(c), .. } if channels.contains(bit) => Some(c[0]),
            _ => None,
        });
        assert!(value(0).is_some(), "colour");
        assert_eq!(value(7), Some(0.3), "roughness");
        assert_eq!(value(13), None, "metallic switched off");
        assert!(st.overlay_clear.contains_key(&a), "the live preview waits for the composition");
        st.layer_action(LayerAction::Duplicate);
        st.scene.tool = Tool::Eraser;
        st.stacks[a].selected = Some(vec![0]);
        st.paint_begin(1.0, (800.0, 800.0), glam::Vec2::new(0.0, 0.0));
        st.end_stroke();
        assert!(matches!(st.stacks[a].layers[0].content.last().map(|e| &e.kind), Some(EffectKind::Eraser(_))));
    }

    /// What a stroke shows while painting (the colour overlay) is where the composition puts it afterwards: the
    /// stored stroke replayed on the mesh covers the same texels, so the picture does not jump at mouse up.
    #[test]
    fn painted_layer_matches_the_live_stroke() {
        let mut st = AppState::blank();
        st.add_paint_layer();
        st.scene.brush.color = [1.0, 0.0, 0.0];
        st.scene.brush.radius = 20.0;
        st.scene.brush.hardness = 1.0;
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let full = live_and_composed(&mut st, 0.05, -0.25);
        assert!(full.0 > 200 && full.1 > 0.8, "round brush: live {} IoU {:.3}", full.0, full.1);
        st.scene.pressure = 0.3;
        let light = live_and_composed(&mut st, -0.25, -0.25);
        assert!(light.0 < full.0 * 6 / 10 && light.1 > 0.75, "light pen: live {} IoU {:.3}", light.0, light.1);
        let Some(EffectKind::Paint(a)) = st.stacks[0].layers[0].content.last().map(|e| &e.kind) else { panic!() };
        assert!(a.strokes.last().is_some_and(|s| s.pressure.iter().all(|p| (*p - 0.3).abs() < 1e-6) && !s.pressure.is_empty()));
        st.scene.pressure = 1.0;
        st.scene.brush.set_alpha(Some("alpha_ellipse"));
        st.scene.brush.alpha_params = [1.0, 0.25, 0.0];
        st.scene.brush.angle = 90.0;
        let across = live_and_composed(&mut st, 0.3, -0.25);
        st.scene.brush.angle = 0.0;
        let along = live_and_composed(&mut st, -0.45, -0.25);
        assert!(across.1 > 0.8 && along.1 > 0.75, "ellipse across {across:?} along {along:?}");
        assert!(along.0 * 2 < across.0, "the angle turns the alpha: across {across:?} along {along:?}");
        let png = std::env::temp_dir().join(format!("shard_alpha_bar_{}.png", std::process::id()));
        let side = 64u32;
        let bar: Vec<u8> = (0..side * side).map(|i| if (i / side).abs_diff(side / 2) < 8 { 255 } else { 0 }).collect();
        crate::paint::save_png(&png, side, side, &bar.iter().flat_map(|v| [*v, *v, *v, 255]).collect::<Vec<u8>>()).unwrap();
        st.scene.brush.alpha = Some(Box::leak(format!("file:{}", png.display()).into_boxed_str()));
        st.scene.brush.angle = 0.0;
        let picture = live_and_composed(&mut st, 0.18, -0.25);
        let _ = std::fs::remove_file(&png);
        assert!(picture.1 > 0.75 && picture.0 * 2 < across.0, "picture alpha {picture:?} against the ellipse across {across:?}");
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("round {full:?}, pen 0.3 {light:?}, ellipse across {across:?} along {along:?}, picture bar {picture:?}");
        }
    }

    #[test]
    fn alpha_outline_follows_the_shape() {
        let mut b = crate::paint::Brush::default();
        b.set_alpha(Some("alpha_ellipse"));
        b.alpha_params = [1.0, 0.5, 0.0];
        let (img, n) = crate::scene::preview_alpha_image(&b).unwrap();
        let segs = alpha_outline(&img, n, 48);
        assert!(segs.len() > 40, "{} segments", segs.len());
        for (x, y) in segs.iter().flatten() {
            let r = (x * x + (y / 0.5) * (y / 0.5)).sqrt();
            assert!((r - 1.0).abs() < 0.1, "({x:.2}, {y:.2}) is off the ellipse: {r:.3}");
        }
    }

    /// A height stroke shows its relief while it paints: the live normal map bends where the composed one does,
    /// the same way.
    #[test]
    fn height_stroke_shows_relief_live() {
        let mut st = AppState::blank();
        st.add_paint_layer();
        let b = &mut st.scene.brush;
        (b.color_on, b.height, b.radius, b.hardness) = (false, Some(1.0), 20.0, 0.3);
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let pts: Vec<glam::Vec2> = (0..=20).map(|i| glam::Vec2::new(-0.25 + 0.025 * i as f32, 0.05)).collect();
        let t = std::time::Instant::now();
        st.paint_begin(aspect, vp, pts[0]);
        for w in pts.windows(2) {
            st.paint_move(aspect, vp, w[1], Some(w[0]));
            st.scene.texs[0].update_relief_normal(&shard_compose::NormalMix::default());
        }
        let live_time = t.elapsed();
        st.end_stroke();
        let tex = &st.scene.texs[0];
        let n = tex.normal.as_ref().expect("live normal map");
        let comp = st.approx_normal(0, n.w).expect("composed normal");
        let (mut both, mut live, mut composed, mut agree) = (0usize, 0usize, 0usize, 0usize);
        for i in 0..(n.w * n.h) as usize {
            let l = [n.live[i * 4] as f32 / 255.0 - 0.5, n.live[i * 4 + 1] as f32 / 255.0 - 0.5];
            let c = [comp.data[i * comp.n] - 0.5, comp.data[i * comp.n + 1] - 0.5];
            let (lb, cb) = (l[0].abs().max(l[1].abs()) > 0.04, c[0].abs().max(c[1].abs()) > 0.04);
            both += (lb && cb) as usize;
            live += lb as usize;
            composed += cb as usize;
            agree += (lb && cb && l[0] * c[0] + l[1] * c[1] > 0.0) as usize;
        }
        let iou = both as f32 / (live + composed - both).max(1) as f32;
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("relief live {live} composed {composed} IoU {iou:.3}, same direction {agree}/{both}; 21 moves in {live_time:?}");
        }
        assert!(live > 200 && iou > 0.7 && agree as f32 > 0.95 * both as f32, "live {live} composed {composed} IoU {iou:.3} agree {agree}/{both}");
    }

    /// Symmetry (L) lays every stamp again mirrored through x = 0, live and in the stored stroke (the replay mirrors
    /// through `duplicate_matrix`): the two agree, and twice the texels are painted.
    #[test]
    fn symmetry_mirrors_live_and_composed() {
        let run = |sym: bool| {
            let mut st = AppState::blank();
            st.scene.brush.color = [1.0, 0.0, 0.0];
            (st.scene.brush.radius, st.scene.brush.hardness) = (20.0, 1.0);
            st.scene.symmetry = sym;
            let r = live_and_composed(&mut st, 0.05, 0.05);
            let Some(EffectKind::Paint(a)) = st.stacks[0].layers[0].content.last().map(|e| &e.kind) else { panic!() };
            (r, a.strokes[0].duplicate_count)
        };
        let ((plain, _), n0) = run(false);
        let ((mirrored, iou), n1) = run(true);
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("symmetry: {plain} texels alone, {mirrored} mirrored, IoU {iou:.3}");
        }
        assert_eq!((n0, n1), (0, 1));
        assert!(iou > 0.8, "mirrored live and composed: IoU {iou:.3}");
        assert!(mirrored as f32 > 1.8 * plain as f32, "{mirrored} texels mirrored against {plain}");
    }

    /// A stroke is stored with the camera it was painted through, field of view included.
    #[test]
    fn strokes_keep_the_field_of_view() {
        for fov in [25.0f32, 45.0, 80.0] {
            let mut st = AppState::blank();
            (st.scene.brush.color, st.scene.brush.radius, st.scene.brush.hardness) = ([1.0, 0.0, 0.0], 20.0, 1.0);
            st.scene.cam.fov = fov;
            let (live, iou) = live_and_composed(&mut st, 0.02, -0.25);
            eprintln!("field of view {fov}: live {live} IoU {iou:.3}");
            assert!(live > 200 && iou > 0.8, "field of view {fov}: live {live} IoU {iou:.3}");
        }
    }

    #[test]
    fn several_layers_are_picked_and_edited_together() {
        let mut st = AppState::blank();
        for _ in 0..4 {
            st.add_fill_layer();
        }
        let names = |st: &AppState| st.stacks[0].layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>();
        let id = |st: &AppState, i: usize| st.stacks[0].layers[i].uid;
        let first = names(&st);
        st.stacks[0].selected = Some(vec![0]);
        let u = id(&st, 2);
        st.extend_pick(u, false);
        assert_eq!(st.picked_layers(), vec![id(&st, 0), u]);
        st.layer_action(LayerAction::Copy);
        st.layer_action(LayerAction::Paste);
        assert_eq!(st.stacks[0].layers.len(), 6);
        assert_eq!(st.picked_layers().len(), 2, "what was pasted is picked");
        st.layer_action(LayerAction::Delete);
        assert_eq!(names(&st), first);
        st.stacks[0].selected = Some(vec![1]);
        let u = id(&st, 3);
        st.extend_pick(u, true);
        assert_eq!(st.picked_layers().len(), 3, "a range");
        st.layer_action(LayerAction::Group);
        assert_eq!(st.stacks[0].layers.len(), 2);
        assert_eq!(st.stacks[0].layers[1].children.iter().map(|l| l.name.clone()).collect::<Vec<_>>(), first[1..].to_vec());
        st.stacks[0].selected = Some(vec![0]);
        assert_eq!(st.picked_layers().len(), 1, "a plain selection forgets the others");
    }

    /// Saved to the shelf and placed again: fills and masks come back, strokes and part names do not.
    #[test]
    fn smart_materials_and_masks_go_through_the_shelf() {
        let dir = std::env::temp_dir().join(format!("shard_smart_{}", std::process::id()));
        let mut st = AppState::blank();
        st.config.libraries = vec![crate::config::Library { name: "t".into(), path: dir.clone(), default: true }];
        st.bitmaps = Some(crate::bitmaps::ProjectBitmaps::detached(64));
        st.bake_urls = shard_engine::compose::assignment_records("Other", &[(2, "/curvature Other?version=1".into())]);
        st.bake_urls.extend(shard_engine::compose::assignment_records(&st.stacks[0].name, &[(2, "/curvature Mine?version=2".into())]));
        st.add_paint_layer();
        st.paint_begin(1.0, (800.0, 800.0), glam::Vec2::ZERO);
        st.end_stroke();
        st.add_fill_layer();
        st.layer_action(LayerAction::AddGenerator("cells"));
        let all = ChannelSet(u128::MAX);
        let l = &mut st.stacks[0].layers[0];
        (l.name, l.excluded_parts) = ("Rust".into(), vec!["bolt".into()]);
        if let EffectKind::Fill(f) = &mut l.content[0].kind {
            f.sources.push(Source::Bitmap { channels: all, resource: Some("/curvature Other?version=1".into()), opacity: 1.0, space: None });
        }
        let u = st.stacks[0].layers[1].uid;
        st.extend_pick(u, false);
        st.layer_action(LayerAction::SmartMaterial);
        st.stacks[0].selected = Some(vec![0]);
        st.layer_action(LayerAction::SmartMask);
        let file = |sub: &str, ext: &str| dir.join(sub).join(format!("Rust.{ext}"));
        st.insert_smart(&file("smart-materials", "shardsmart"), None);
        assert_eq!(st.stacks[0].layers.len(), 4);
        let l = &st.stacks[0].layers[0];
        assert!(l.name == "Rust" && l.excluded_parts.is_empty() && l.mask.as_ref().is_some_and(|m| m.effects.len() == 1));
        let EffectKind::Fill(f) = &l.content[0].kind else { panic!() };
        assert!(matches!(f.sources.last(), Some(Source::Bitmap { resource: Some(r), .. }) if r == "/curvature Mine?version=2"), "the set's own map");
        assert!(is_paint_layer(&st.stacks[0].layers[1]), "still a paint layer");
        assert!(matches!(&st.stacks[0].layers[1].content[..], [Effect { kind: EffectKind::Paint(a), .. }] if a.strokes.is_empty()), "no strokes of another mesh");
        st.stacks[0].selected = Some(vec![1]);
        st.insert_smart(&file("smart-masks", "shardmask"), None);
        assert!(st.stacks[0].layers[1].mask.as_ref().is_some_and(|m| m.effects.len() == 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_geometry_mask_keeps_the_layer_off_the_parts() {
        let mut st = AppState::blank();
        st.bitmaps = Some(crate::bitmaps::ProjectBitmaps::detached(64));
        let mut m = (*st.scene.mesh).clone();
        let half = m.tri_mat.len() / 2;
        m.tri_part = (0..m.tri_mat.len()).map(|t| (t >= half) as u32).collect();
        m.part_names = vec!["top".into(), "bottom".into()];
        st.scene.mesh = std::sync::Arc::new(m);
        assert_eq!(st.set_parts().len(), 2);
        st.scene.brush.color = [1.0; 3];
        st.add_fill_layer();
        st.scene.brush.color = [0.0; 3];
        st.add_fill_layer();
        st.stacks[0].layers[0].excluded_parts = vec!["bottom".into()];
        let c = st.approx_compose(0, &[0], 128);
        let at = |y: u32| c.channels[&0].pixel(64, y)[0];
        assert!(at(20) < 0.01 && at(108) > 0.99, "top {} bottom {}", at(20), at(108));
        assert!(has_procedural_source(&st.stacks[0].layers), "never shown as one flat colour");
    }

    /// A layer saved from one project keeps its procedural in a project that never had it.
    #[test]
    fn a_smart_material_carries_its_resources() {
        let spp = std::env::var("SHARD_CORPUS").map(|d| std::path::PathBuf::from(d).join("board.spp")).unwrap_or_default();
        if !spp.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("shard_carry_{}", std::process::id()));
        let mut a = AppState::new();
        a.config.libraries = vec![crate::config::Library { name: "t".into(), path: dir.clone(), default: true }];
        a.open_document(&spp);
        let set = a.active();
        let p = a.find_layer_path("Fill layer 1").unwrap();
        a.stacks[set].selected = Some(p);
        a.layer_action(LayerAction::SmartMaterial);
        assert!(a.status.starts_with("Saved") && !a.status.contains("not found"), "{}", a.status);
        let mut b = AppState::blank();
        b.bitmaps = Some(crate::bitmaps::ProjectBitmaps::detached(1024));
        b.insert_smart(&dir.join("smart-materials").join("Fill layer 1.shardsmart"), None);
        let m = b.stacks[0].layers[0].mask.as_ref().unwrap();
        let r = m.effects.iter().find_map(|e| match &e.kind {
            EffectKind::Fill(f) => f.sources.iter().find_map(|s| match s {
                Source::Procedural { procedural, .. } => procedural.resource.clone(),
                _ => None,
            }),
            _ => None,
        });
        assert!(b.bitmaps.as_ref().unwrap().sbsar_bytes(&r.unwrap()).is_some_and(|x| x.len() > 1000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lazy mouse (D): the brush trails the pointer by the distance, so a pointer shaking within it does not
    /// move the brush; a straight line (Shift + click) starts where the last stroke ended.
    #[test]
    fn lazy_mouse_and_straight_lines() {
        let mut st = AppState::blank();
        st.add_paint_layer();
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        st.scene.lazy = true;
        st.scene.lazy_distance = 40.0;
        st.paint_begin(aspect, vp, glam::Vec2::new(0.0, 0.0));
        let mut prev = Some(glam::Vec2::new(0.0, 0.0));
        for i in 0..20 {
            let j = glam::Vec2::new(if i % 2 == 0 { 0.06 } else { -0.06 }, 0.03);
            prev = st.paint_move(aspect, vp, j, prev);
        }
        prev = st.paint_move(aspect, vp, glam::Vec2::new(0.3, 0.0), prev);
        assert!(prev.is_some());
        st.end_stroke();
        let keys = |st: &AppState| match st.stacks[0].layers[0].content.last().map(|e| &e.kind) {
            Some(EffectKind::Paint(a)) => a.strokes.last().map(|s| s.keys.clone()).unwrap_or_default(),
            _ => Vec::new(),
        };
        let k = keys(&st);
        assert_eq!(k.len(), 2, "shaking within 40 px kept the brush still: {} keys", k.len());
        let end = st.last_stroke_end.expect("the stroke's end");
        st.scene.lazy = false;
        assert!(st.paint_line(aspect, vp, glam::Vec2::new(0.0, -0.3), false));
        let c = st.scene.cam.view_proj(aspect) * end.extend(1.0);
        let from = glam::Vec2::new(c.x, c.y) / c.w;
        let l = keys(&st);
        let first = glam::Vec2::new(l[0].pos[0] * 2.0 - 1.0, l[0].pos[1] * 2.0 - 1.0);
        assert!((first - from).length() < 0.02, "the line starts at the last stroke's end: {first:?} vs {from:?}");
        let last = l.last().unwrap();
        assert!((glam::Vec2::new(last.pos[0] * 2.0 - 1.0, last.pos[1] * 2.0 - 1.0) - glam::Vec2::new(0.0, -0.3)).length() < 0.02);
    }

    /// A stroke painted in the 2D view lands under the pointer, shows live where the composition puts it, and is
    /// stored as a 2D stroke.
    #[test]
    fn strokes_in_the_2d_view() {
        for (pressure, zoom) in [(1.0f32, 1.0f32), (0.4, 1.0), (1.0, 2.0)] {
            let mut st = AppState::blank();
            st.add_paint_layer();
            (st.scene.brush.color, st.scene.brush.radius, st.scene.brush.hardness) = ([1.0, 0.0, 0.0], 20.0, 1.0);
            st.scene.pressure = pressure;
            let half = 0.5 * zoom;
            st.scene.flat = Some(crate::scene::Flat { min: glam::Vec2::splat(-half), max: glam::Vec2::splat(half) });
            let (vp, aspect) = ((1000.0, 1000.0), 1.0);
            let mut prev = st.paint_begin(aspect, vp, glam::Vec2::new(-0.3, 0.1));
            for i in 1..=20 {
                prev = st.paint_move(aspect, vp, glam::Vec2::new(-0.3 + 0.03 * i as f32, 0.1), prev);
            }
            st.end_stroke();
            st.scene.flat = None;
            let Some(EffectKind::Paint(a)) = st.stacks[0].layers[0].content.last().map(|e| &e.kind) else { panic!() };
            assert_eq!(a.strokes[0].view_type, 0);
            let (ov, w, h) = { let (o, w, h) = st.scene.texs[0].overlay(); (o.to_vec(), w, h) };
            let at = |u: f32, v: f32| ov[(((v * h as f32) as u32 * w + (u * w as f32) as u32) * 4 + 3) as usize];
            assert!(at(0.5, 0.5 - 0.1 / (2.0 * half)) > 200, "under the pointer");
            let c = st.approx_compose(0, &[0], w);
            let img = &c.channels[&0];
            let (mut both, mut live, mut composed) = (0, 0, 0);
            for i in 0..(w * h) as usize {
                let (l, c) = (ov[i * 4 + 3] > 128, img.data[i * img.n] > 0.75 && img.data[i * img.n + 1] < 0.25);
                both += (l && c) as usize;
                live += l as usize;
                composed += c as usize;
            }
            let iou = both as f32 / (live + composed - both).max(1) as f32;
            eprintln!("2D pressure {pressure} zoom {zoom}: live {live} composed {composed} IoU {iou:.3}");
            assert!(live > 500 && iou > 0.93, "live {live} composed {composed} IoU {iou:.3}");
        }
    }

    /// Red paint on a grey model, shown live as composed, under a new paint layer. Returns the picture.
    fn red_backdrop(flat: bool) -> (AppState, shard_compose::Image) {
        let mut st = AppState::blank();
        st.add_paint_layer();
        (st.scene.brush.color, st.scene.brush.radius, st.scene.brush.hardness, st.scene.brush.flow) = ([1.0, 0.0, 0.0], 40.0, 1.0, 1.0);
        if flat {
            st.scene.flat = Some(crate::scene::Flat { min: glam::Vec2::splat(-0.9), max: glam::Vec2::splat(0.9) });
        }
        pull_drag(&mut st, glam::Vec2::new(-0.2, 0.05), glam::Vec2::new(-0.05, 0.05));
        let w = st.scene.texs[0].w;
        let before = st.approx_compose(0, &[0], w).channels.remove(&0).unwrap();
        st.scene.texs[0].clear_paint();
        st.scene.texs[0].set_base_image(before.w, before.h, before.n, &before.data);
        st.add_paint_layer();
        (st.scene.brush.color, st.scene.brush.radius) = ([0.0, 0.0, 1.0], 25.0);
        (st, before)
    }

    fn pull_drag(st: &mut AppState, a: glam::Vec2, b: glam::Vec2) {
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let mut prev = st.paint_begin(aspect, vp, a);
        for i in 1..=20 {
            prev = st.paint_move(aspect, vp, a + (b - a) * (i as f32 / 20.0), prev);
        }
        st.end_stroke();
    }

    /// Texels the live picture changed, their overlap with those the composed one changed, and the mean colour
    /// difference between the two over both.
    fn pull_agreement(st: &AppState, before: &shard_compose::Image) -> (usize, f32, f32) {
        let t = &st.scene.texs[0];
        let after = &st.approx_compose(0, &[0], t.w).channels[&0];
        let (mut live, mut both, mut any, mut diff) = (0usize, 0usize, 0usize, 0.0f32);
        for i in 0..(t.w * t.h) as usize {
            let l = t.composite(i as u32 % t.w, i as u32 / t.w);
            let px = |img: &shard_compose::Image| [0, 1, 2].map(|c| img.data[i * img.n + c.min(img.n - 1)]);
            let (b, c) = (px(before), px(after));
            let far = |a: [f32; 3], b: [f32; 3]| (0..3).map(|k| (a[k] - b[k]).abs()).fold(0.0, f32::max);
            let (dl, dc) = (far(l, b) > 0.15, far(c, b) > 0.15);
            live += dl as usize;
            both += (dl && dc) as usize;
            if dl || dc {
                any += 1;
                diff += far(l, c);
            }
        }
        (live, both as f32 / any.max(1) as f32, diff / any.max(1) as f32)
    }

    /// Cost of the tools on a real project: SHARD_TOOL_PROJECT=<file>.
    #[test]
    #[ignore]
    fn tool_timing_on_a_project() {
        let Ok(file) = std::env::var("SHARD_TOOL_PROJECT") else { return };
        for tool in [Tool::Paint, Tool::Clone, Tool::Smudge, Tool::PolyFill] {
            let mut st = AppState::blank();
            st.open_document(&PathBuf::from(&file));
            st.wait_jobs();
            let v = glam::Vec2::new;
            let grid = (-8..=8).flat_map(|y| (-8..=8).map(move |x| v(x as f32 * 0.05, y as f32 * 0.05)));
            let hits: Vec<_> = grid.filter_map(|p| { let (o, d) = st.scene.cam.ray(1.0, p); st.scene.hit(o, d).map(|h| (p, h.tri)) }).collect();
            let (at, tri) = *hits.iter().min_by(|a, b| a.0.length().total_cmp(&b.0.length())).expect("the mesh is in view");
            st.scene.active_set = st.scene.mesh.tri_mat[tri as usize] as usize;
            st.add_paint_layer();
            (st.scene.tool, st.scene.brush.radius) = (tool, 30.0);
            st.set_clone_source(1.0, at + v(0.05, 0.0));
            let t = std::time::Instant::now();
            let mut prev = st.paint_begin(1.0, (900.0, 900.0), at);
            let begin = t.elapsed();
            let mut moves = Vec::new();
            for i in 1..=40 {
                let t = std::time::Instant::now();
                prev = st.paint_move(1.0, (900.0, 900.0), at + v(0.1, 0.05) * (i as f32 / 40.0), prev);
                moves.push(t.elapsed().as_secs_f32() * 1000.0);
            }
            st.end_stroke();
            let (first, worst) = (moves[0], moves[1..].iter().cloned().fold(0.0, f32::max));
            let mean = moves[1..].iter().sum::<f32>() / 39.0;
            let t = std::time::Instant::now();
            let _ = st.approx_compose(st.active(), &[0, 7, 13], 1024);
            eprintln!("{tool:?}: texture {} begin {begin:?} first move {first:.1} ms mean {mean:.1} ms worst {worst:.1} ms compose 1K {:?}", st.scene.texs[st.active()].w, t.elapsed());
        }
    }

    #[test]
    fn clone_and_smudge_compose_as_they_were_painted() {
        for flat in [false, true] {
            let v = glam::Vec2::new;
            let (mut st, before) = red_backdrop(flat);
            st.scene.tool = Tool::Clone;
            pull_drag(&mut st, v(0.1, 0.05), v(0.25, 0.05));
            assert!(st.stacks[0].layers[0].content.iter().all(|e| !matches!(e.kind, EffectKind::Smudge(_))), "no source yet");
            st.set_clone_source(1.0, v(-0.2, 0.05));
            pull_drag(&mut st, v(0.1, 0.05), v(0.25, 0.05));
            let Some(EffectKind::Smudge(a)) = st.stacks[0].layers[0].content.last().map(|e| &e.kind) else { panic!("clone recorded") };
            assert!(matches!(a.pull, Some(shard_model::Pull::Clone { .. })) && a.strokes.len() == 1);
            let (live, iou, diff) = pull_agreement(&st, &before);
            eprintln!("clone flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");
            assert!(live > 300 && iou > 0.85 && diff < 0.08, "clone flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");

            let (mut st, before) = red_backdrop(flat);
            st.scene.tool = Tool::Smudge;
            st.scene.brush.flow = 0.9;
            pull_drag(&mut st, v(-0.08, 0.05), v(0.2, 0.05));
            let (live, iou, diff) = pull_agreement(&st, &before);
            eprintln!("smudge flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");
            assert!(live > 300 && iou > 0.85 && diff < 0.08, "smudge flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");
        }
    }

    #[test]
    fn polygon_fill_composes_as_it_was_clicked() {
        for flat in [false, true] {
            let mut live_of = Vec::new();
            for granularity in [0, 2, 3] {
                let (mut st, before) = red_backdrop(flat);
                st.scene.tool = Tool::PolyFill;
                st.tools.granularity = granularity;
                let at = glam::Vec2::new(0.11, 0.07);
                st.paint_begin(1.0, (800.0, 800.0), at);
                st.end_stroke();
                let Some(EffectKind::Paint(a)) = st.stacks[0].layers[0].content.last().map(|e| &e.kind) else { panic!() };
                assert_eq!((a.hits.len(), a.strokes.len()), (1, 0));
                let (live, iou, diff) = pull_agreement(&st, &before);
                eprintln!("polygon {granularity} flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");
                assert!(live > 20 && iou > 0.98 && diff < 0.02, "polygon {granularity} flat {flat}: live {live} IoU {iou:.3} difference {diff:.3}");
                live_of.push(live);
            }
            assert!(live_of[0] < live_of[2], "a triangle is smaller than its island: {live_of:?}");
        }
    }

    /// On a mask the tools show as they compose: a click hides an island, a smudge moves the edge.
    #[test]
    fn mask_tools_compose_as_they_were_painted() {
        let reopen = |st: &mut AppState| {
            let path = st.stacks[0].selected.clone().unwrap();
            if st.mask_edit.is_some() {
                st.toggle_mask_preview(path.clone());
            }
            st.mask_cache.clear();
            st.toggle_mask_preview(path);
            st.wait_jobs();
        };
        for tool in [Tool::PolyFill, Tool::Smudge, Tool::Clone] {
            let mut st = AppState::blank();
            st.add_fill_layer();
            st.layer_action(LayerAction::AddMask(false));
            reopen(&mut st);
            (st.scene.brush.color, st.scene.brush.radius, st.scene.brush.hardness, st.scene.brush.flow) = ([1.0; 3], 40.0, 1.0, 1.0);
            let v = glam::Vec2::new;
            pull_drag(&mut st, v(-0.2, 0.05), v(-0.05, 0.05));
            reopen(&mut st);
            st.scene.tool = tool;
            st.set_clone_source(1.0, v(-0.2, 0.05));
            pull_drag(&mut st, v(-0.08, 0.05), v(0.2, 0.05));
            let me = st.mask_edit.as_ref().unwrap();
            let (w, h) = (me.tex.w, me.tex.h);
            let live: Vec<f32> = (0..w * h).map(|i| me.tex.composite(i % w, i / w)[0]).collect();
            reopen(&mut st);
            let me = st.mask_edit.as_ref().unwrap();
            let (mut on, mut diff) = (0usize, 0.0f32);
            for (i, l) in live.iter().enumerate() {
                let c = me.tex.composite(i as u32 % w, i as u32 / w)[0];
                if *l > 0.1 || c > 0.1 {
                    on += 1;
                    diff += (l - c).abs();
                }
            }
            let diff = diff / on.max(1) as f32;
            eprintln!("mask {tool:?}: {on} texels, difference {diff:.3}");
            assert!(on > 300 && diff < 0.08, "mask {tool:?}: {on} texels, difference {diff:.3}");
        }
    }

    /// The brush paints only on a paint layer or an open mask: on a fill layer, or with nothing selected, a
    /// stroke leaves no paint and changes no layer.
    #[test]
    fn painting_needs_a_paint_layer_or_a_mask() {
        let mut st = AppState::blank();
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let stroke = |st: &mut AppState| {
            st.paint_begin(aspect, vp, glam::Vec2::new(0.0, 0.0));
            st.paint_move(aspect, vp, glam::Vec2::new(0.1, 0.0), Some(glam::Vec2::new(0.0, 0.0)));
            st.end_stroke();
        };
        st.stacks[0].selected = None;
        assert!(!st.can_paint());
        stroke(&mut st);
        assert!(!st.scene.texs[0].has_paint(), "nothing selected: no paint");
        st.add_fill_layer();
        let before = format!("{:?}", st.stacks[0].layers);
        assert!(!st.can_paint());
        stroke(&mut st);
        assert!(!st.scene.texs[0].has_paint(), "a fill layer is not painted on");
        assert_eq!(format!("{:?}", st.stacks[0].layers), before, "no layer changed");
        st.add_paint_layer();
        assert!(st.can_paint());
        stroke(&mut st);
        assert!(st.scene.texs[0].has_paint(), "a paint layer takes the stroke");
    }

    /// An edit never puts a set that shows a composition back to "loading": no stripes, no grey placeholder, no
    /// status message, whatever the stack held before (a constant stack shows a solid colour, not an image).
    #[test]
    fn an_edit_does_not_reload_the_set() {
        let mut st = AppState::blank();
        st.add_paint_layer();
        st.do_recompose(None);
        assert!(st.scene.texs[0].shown, "the constant stack is shown at once");
        let before = st.scene.texs[0].color_at_uv([0.9, 0.9]);
        let status = st.status.clone();
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        st.paint_begin(aspect, vp, glam::Vec2::new(0.0, 0.0));
        st.paint_move(aspect, vp, glam::Vec2::new(0.1, 0.0), Some(glam::Vec2::new(0.0, 0.0)));
        st.end_stroke();
        st.do_recompose(None);
        assert_eq!(st.loading_sets(), 0, "an edit is not a load");
        assert_eq!(st.scene.texs[0].color_at_uv([0.9, 0.9]), before, "what is shown stays until the result replaces it");
        assert_eq!(st.status, status, "no message for an edit");
    }

    /// A brush without colour shows its roughness while it paints (the shading map is written live), where the
    /// composition puts it afterwards; the colour overlay stays empty.
    #[test]
    fn roughness_stroke_shows_live() {
        let mut st = AppState::blank();
        st.add_paint_layer();
        let b = &mut st.scene.brush;
        (b.color_on, b.roughness, b.radius, b.hardness) = (false, Some(0.9), 20.0, 1.0);
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let pts: Vec<glam::Vec2> = (0..=20).map(|i| glam::Vec2::new(-0.25 + 0.025 * i as f32, 0.05)).collect();
        let t = std::time::Instant::now();
        st.paint_begin(aspect, vp, pts[0]);
        for w in pts.windows(2) {
            st.paint_move(aspect, vp, w[1], Some(w[0]));
        }
        let live_time = t.elapsed();
        st.end_stroke();
        let tex = &st.scene.texs[0];
        assert!(!tex.has_paint(), "no colour painted");
        let aux = tex.aux.as_ref().expect("live shading map");
        let w = tex.w;
        let comp = st.approx_compose(0, &[7], w);
        let r = &comp.channels[&7];
        let (mut both, mut live, mut composed) = (0usize, 0usize, 0usize);
        for i in 0..(w * tex.h) as usize {
            let l = aux.data[i * 4 + 1] > 200;
            let c = r.data[i * r.n] > 0.8;
            both += (l && c) as usize;
            live += l as usize;
            composed += c as usize;
        }
        let iou = both as f32 / (live + composed - both).max(1) as f32;
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("roughness live {live} composed {composed} IoU {iou:.3}; 21 moves in {live_time:?}");
        }
        assert!(live > 200 && iou > 0.8, "live {live} composed {composed} IoU {iou:.3}");
    }

    /// Paint a horizontal stroke at height `y` from `x0` on a fresh paint layer; texels the live preview painted and
    /// the overlap (IoU) with the composed layer.
    fn live_and_composed(st: &mut AppState, y: f32, x0: f32) -> (usize, f32) {
        st.add_paint_layer();
        st.scene.texs[0].clear_paint();
        let (vp, aspect) = ((800.0, 800.0), 1.0);
        let red = |img: &shard_compose::Image, i: usize| img.data[i * img.n] > 0.5 && img.data[i * img.n + 1] < 0.3;
        let w0 = st.scene.texs[0].w;
        let before = st.approx_compose(0, &[0], w0).channels[&0].clone();
        let pts: Vec<glam::Vec2> = (0..=20).map(|i| glam::Vec2::new(x0 + 0.025 * i as f32, y)).collect();
        st.paint_begin(aspect, vp, pts[0]);
        for w in pts.windows(2) {
            st.paint_move(aspect, vp, w[1], Some(w[0]));
        }
        st.end_stroke();
        let (ov, w, h) = { let (o, w, h) = st.scene.texs[0].overlay(); (o.to_vec(), w, h) };
        let comp = st.approx_compose(0, &[0], w);
        let img = &comp.channels[&0];
        let (mut both, mut live, mut composed) = (0usize, 0usize, 0usize);
        for i in 0..(w * h) as usize {
            let l = ov[i * 4 + 3] > 128;
            let c = red(img, i) && !red(&before, i);
            both += (l && c) as usize;
            live += l as usize;
            composed += c as usize;
        }
        let iou = both as f32 / (live + composed - both).max(1) as f32;
        if std::env::var_os("SHARD_TRACE_STROKES").is_some() {
            eprintln!("live {live} composed {composed} both {both}");
        }
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() && st.scene.brush.alpha.is_none() && st.scene.pressure == 1.0 {
            for res in [512u32, 1024] {
                let _ = st.approx_compose(0, &[0, 7, 13], res);
            }
            let pts2: Vec<glam::Vec2> = (0..=20).map(|i| glam::Vec2::new(-0.25 + 0.025 * i as f32, -0.1)).collect();
            st.paint_begin(aspect, vp, pts2[0]);
            for w in pts2.windows(2) {
                st.paint_move(aspect, vp, w[1], Some(w[0]));
            }
            st.end_stroke();
            for res in [512u32, 1024] {
                let t = std::time::Instant::now();
                let _ = st.approx_compose(0, &[0, 7, 13], res);
                eprintln!("compose after a new stroke at {res}: {:?}", t.elapsed());
            }
        }
        (live, iou)
    }

    #[test]
    fn project_round_trips_through_a_shard_file() {
        let spp = std::env::var("SHARD_CORPUS").map(|d| std::path::PathBuf::from(d).join("screen.spp")).unwrap_or_default();
        if !spp.exists() {
            return; // corpus file not present on this machine
        }
        let mut a = AppState::new();
        a.open_document(&spp);
        assert!(!a.status.starts_with("Open failed"), "{}", a.status);
        let n0 = a.stacks[0].layers.len();
        a.add_fill_layer();
        let (w, h) = (a.scene.texs[0].w, a.scene.texs[0].h);
        let mut ov = vec![0u8; (w * h * 4) as usize];
        ov[0..4].copy_from_slice(&[255, 0, 0, 255]);
        a.scene.texs[0].set_overlay(w, h, &ov);
        let file = std::env::temp_dir().join(format!("shard_roundtrip_{}.shard", std::process::id()));
        a.save_project(&file).unwrap();

        let mut b = AppState::new();
        b.open_document(&file);
        assert!(!b.status.starts_with("Open failed"), "{}", b.status);
        assert_eq!(b.stacks[0].layers.len(), n0 + 1);
        assert_eq!(b.stacks[0].layers, a.stacks[0].layers);
        assert!(b.scene.texs[0].has_paint());
        assert_eq!(&b.scene.texs[0].overlay().0[0..4], &[255, 0, 0, 255]);
        std::fs::remove_file(&file).ok();
    }

    /// Baked mesh maps assigned in a session come back when the saved project is opened again.
    #[test]
    fn baked_maps_survive_save_and_open() {
        let spp = std::env::var("SHARD_CORPUS").map(|d| std::path::PathBuf::from(d).join("screen.spp")).unwrap_or_default();
        if !spp.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("shard_baked_rt_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bakes")).unwrap();
        let png = dir.join("bakes").join("ao.png");
        shard_engine::oracle::write_png16(&png, &shard_compose::Image::filled(8, 8, &[0.25])).unwrap();
        let mut a = AppState::new();
        a.open_document(&spp);
        let set = a.stacks[0].name.clone();
        a.assign_baked(&set, 1, &png);
        let file = dir.join("p.shard");
        a.save_project(&file).unwrap();

        let mut b = AppState::new();
        b.open_document(&file);
        assert!(!b.status.starts_with("Open failed"), "{}", b.status);
        let url = b.bake_url(0, Bake::AmbientOcclusion).map(str::to_string).unwrap();
        assert!(url.starts_with(shard_engine::bake::BAKED) && url.ends_with("ao.png"), "{url}");
        let img = b.bake_image(0, Bake::AmbientOcclusion).unwrap();
        assert!((img.data[0] - 0.25).abs() < 1e-3);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_imported_mesh_bakes_without_a_project() {
        let dir = std::env::temp_dir().join(format!("shard_mesh_bake_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj = dir.join("plane.obj");
        std::fs::write(&obj, "v -1 0 -1
v 1 0 -1
v 1 0 1
v -1 0 1
vt 0 0
vt 1 0
vt 1 1
vt 0 1
vn 0 1 0
usemtl Plane
f 1/1/1 3/3/1 2/2/1
f 1/1/1 4/4/1 3/3/1
").unwrap();
        let mut a = AppState::new();
        a.scene.load_mesh(&obj).unwrap();
        a.mesh_imported();
        a.open_bake();
        assert!(a.baking, "{}", a.status);
        a.bake.set_settings[0].common.resolution = shard_engine::bake::types::BakeResolution::from_pixels(256).unwrap();
        a.bake.set_maps[0] = [false, false, false, true, false, false, false, false, false, false];
        a.start_bake();
        let ctx = egui::Context::default();
        let t0 = std::time::Instant::now();
        while a.bake.job.is_some() && t0.elapsed().as_secs() < 120 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            a.bake_window(&ctx);
        }
        assert!(a.status.starts_with("Baked 1 map"), "{}", a.status);
        let img = a.bake_image(0, Bake::AmbientOcclusion).expect("baked AO is assigned");
        let mid = img.data[(img.h / 2 * img.w + img.w / 2) as usize * img.n as usize];
        assert!(mid > 0.9, "an open plane is unoccluded: {mid}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_drag_over_layer_eyes_is_one_undo_step() {
        let names = ["One", "Two", "Three"];
        let (mut st, a) = state_with(names.iter().map(|n| new_fill_layer(n, [0.1; 3], &shard_color::Manager::legacy())).collect());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 10.0f64;
        let mut frame = |st: &mut AppState, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |c| st.draw(c));
        };
        let btn = |pressed| egui::Event::PointerButton {
            pos: pos2(800.0, 400.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut st, vec![egui::Event::PointerMoved(pos2(800.0, 400.0))]);
        frame(&mut st, vec![btn(true)]);
        let before = st.undo_stack.len();
        // a slow stroke: an eye every 0.8 s, past the window that merges quick edits
        for k in 0..3 {
            ctx.data_mut(|d| d.insert_temp(egui::Id::new(("drag_toggle", "layer_eye")), false));
            st.stacks[a].layers[k].visible = false;
            st.recompose = true;
            frame(&mut st, vec![]);
            st.last_layer_undo = st.last_layer_undo.map(|t| t - std::time::Duration::from_millis(800));
        }
        assert_eq!(st.undo_stack.len(), before, "nothing is recorded while the button is held");
        frame(&mut st, vec![btn(false)]);
        frame(&mut st, vec![]);
        assert_eq!(st.undo_stack.len(), before + 1);
        st.undo();
        assert!(st.stacks[a].layers.iter().all(|l| l.visible));
    }

    #[test]
    fn layer_actions_edit_the_stack_and_undo() {
        let (mut st, a) = state_with(vec![new_fill_layer("One", [0.1; 3], &shard_color::Manager::legacy()), new_fill_layer("Two", [0.2; 3], &shard_color::Manager::legacy())]);
        st.stacks[a].selected = Some(vec![1]);
        let original = st.stacks[a].layers.clone();

        st.layer_action(LayerAction::Duplicate);
        st.record_layer_change(a);
        assert_eq!(st.stacks[a].layers.len(), 3);
        assert_eq!(st.stacks[a].layers[1].name, "Two");
        assert_ne!(st.stacks[a].layers[1].uid, st.stacks[a].layers[2].uid);
        assert_eq!(st.undo_labels().last().map(String::as_str), Some("Add layer 'Two'"));

        st.layer_action(LayerAction::Group);
        st.record_layer_change(a);
        assert_eq!(st.stacks[a].layers[1].kind, LayerKind::Group);

        st.layer_action(LayerAction::AddMask(false));
        st.record_layer_change(a);
        assert!(st.stacks[a].layers[1].mask.is_some());

        st.undo();
        st.undo();
        st.undo();
        assert_eq!(st.stacks[a].layers, original);
    }

    #[test]
    fn selection_follows_the_layer_across_undo() {
        let (mut st, a) = state_with(vec![new_fill_layer("One", [0.1; 3], &shard_color::Manager::legacy()), new_fill_layer("Two", [0.2; 3], &shard_color::Manager::legacy())]);
        // add a layer on top: "Two" (selected) moves from index 1 to index 2
        st.stacks[a].layers.insert(0, new_fill_layer("Top", [0.9; 3], &shard_color::Manager::legacy()));
        st.stacks[a].selected = Some(vec![2]);
        st.record_layer_change(a);
        assert_eq!(st.undo_labels(), vec!["Add layer 'Top'".to_string()]);
        st.undo();
        // back to two layers: "Two" is selected again at index 1
        assert_eq!(st.stacks[a].layers.len(), 2);
        assert_eq!(st.stacks[a].selected, Some(vec![1]));
    }

    #[test]
    fn autosave_writes_only_after_an_edit_and_is_offered_when_newer() {
        let dir = std::env::temp_dir().join(format!("shard_autosave_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("job.shard");
        let (mut st, a) = state_with(vec![new_fill_layer("One", [0.1; 3], &shard_color::Manager::legacy())]);
        st.shard_path = Some(file.clone());
        st.config.autosave_secs = 1;
        st.last_autosave = std::time::Instant::now() - std::time::Duration::from_secs(10);

        // nothing edited: no backup
        st.autosave_tick();
        assert!(!dir.join("job_autosave_0.shard").exists());

        // an edit: the first slot is written, the next one alternates
        st.stacks[a].layers.insert(0, new_fill_layer("Two", [0.2; 3], &shard_color::Manager::legacy()));
        st.record_layer_change(a);
        st.autosave_tick();
        for _ in 0..200 {
            if !st.autosave_busy.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let first = dir.join("job_autosave_0.shard");
        assert!(first.exists(), "autosave file written");
        let pf = shard_engine::persist::load(&first).unwrap();
        assert_eq!(pf.sets[0].layers.len(), 2);
        assert_eq!(st.autosave_slot, 1);

        // the project file itself is older than its backup: recovery is offered
        std::fs::write(&file, b"old").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
        assert_eq!(AppState::newer_autosave(&file), Some(first));
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Diagnostic note on stderr (the in-app log arrives with the Log panel).
fn log_note(msg: &str) {
    eprintln!("[shard] {msg}");
}

/// Whether a layer (its children included) varies across the surface: a procedural source, or a fill placed in 3D.
fn has_procedural_source(layers: &[Layer]) -> bool {
    fn placed(es: &[Effect]) -> bool {
        es.iter().any(|e| match &e.kind {
            EffectKind::Fill(f) => shard_compose::is_3d(f.projection),
            EffectKind::Group { children } => placed(children),
            _ => false,
        })
    }
    layers.iter().any(|l| {
        l.content.iter().any(|e| matches!(&e.kind, EffectKind::Fill(f) if f.sources.iter().any(|s| matches!(s, shard_model::Source::Procedural { .. }))))
            || placed(&l.content)
            || !l.excluded_parts.is_empty()
            || l.mask.as_ref().is_some_and(|m| placed(&m.effects))
            || has_procedural_source(&l.children)
    })
}
