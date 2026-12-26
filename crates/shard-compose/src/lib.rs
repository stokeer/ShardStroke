//! CPU reference compositor (v0).
//!
//! Evaluates the layer stack of a [`shard_model::Document`] per channel, bottom to top
//! (the model lists layers top-first). Purpose: a simple, testable ground truth to validate the
//! GPU compositor against.
//!
//! Supported: uniform-colour fills, UV-projected bitmap fills (via a [`BitmapProvider`]), per-channel
//! blend modes (see [`blend`]), layer/source opacity, uniform/bitmap masks, nested groups
//! (Passthrough and flattened). Not yet: procedural sources, other mask effects, filters, levels,
//! paint strokes, non-UV projections. Everything skipped is reported in [`Composite::unsupported`];
//! with [`Options::skip_unsupported`] a layer that hits an unsupported construct is left out entirely.

use std::collections::BTreeMap;
use std::sync::Arc;

mod procedural;
pub mod graph;
pub mod native;
pub mod penumbra;
pub use procedural::{is_3d, projector_rotation, MeshMap, MeshMaps, NoMaps, render_size, Surface, ProjSpec, UvXform, project_sample};

use shard_color::{Depth, Manager};
use shard_model::*;

/// Float image with `n` interleaved components per pixel.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub n: usize,
    pub data: Vec<f32>,
}

impl Image {
    pub fn filled(w: u32, h: u32, v: &[f32]) -> Self {
        let n = v.len();
        let mut data = Vec::with_capacity((w * h) as usize * n);
        for _ in 0..(w * h) {
            data.extend_from_slice(v);
        }
        Self { w, h, n, data }
    }
    pub fn pixel(&self, x: u32, y: u32) -> &[f32] {
        let i = ((y * self.w + x) as usize) * self.n;
        &self.data[i..i + self.n]
    }
}

#[derive(Debug, Default)]
pub struct Composite {
    /// Result per channel bit index.
    pub channels: BTreeMap<u32, Image>,
    /// Human readable notes about skipped constructs.
    pub unsupported: Vec<String>,
    /// Procedurals/filters evaluated by an approximation (only with [`Options::allow_approx`]).
    pub approximated: Vec<String>,
}

/// Channel bits with a 3-component representation.
fn components(bit: u32) -> usize {
    match bit {
        0 | 22 | 4 | 45 | 41 | 30 | 47 | 48 => 3, // BaseColor, Normal, Emissive, Scattering/Coat/Sheen/Specular colours
        _ => 1,
    }
}

/// What a texel no layer writes shows on channel `bit` (linear).
pub fn default_value(bit: u32) -> Vec<f32> {
    match bit {
        22 => vec![0.5, 0.5, 1.0],
        7 => vec![0.3], // Painter's default roughness when no layer writes the channel
        // Painter's default base colour: mid grey, linear 0.5 (sRGB 188), what a texel no layer writes shows. Measured on
        // a test screen's ladder (steps 0-14, everything outside the polymer keys: 179 -> 0.6 of error).
        0 => vec![0.5; 3],
        b => vec![0.0; components(b)],
    }
}

/// Blend a single component: `b` = backdrop, `s` = source. Returns the blended value
/// (before opacity interpolation). Implemented: the common separable modes.
pub fn blend(mode: BlendMode, b: f32, s: f32) -> f32 {
    if mode == BlendMode::OPEN_ADD {
        return b + s;
    }
    match mode.name() {
        "Normal" | "Replace" | "Passthrough" => s,
        "Multiply" => b * s,
        "Divide" => {
            if s <= 1e-6 {
                1.0
            } else {
                (b / s).min(1.0)
            }
        }
        "InverseDivide" => {
            if b <= 1e-6 {
                1.0
            } else {
                (s / b).min(1.0)
            }
        }
        "Darken" => b.min(s),
        "Lighten" => b.max(s),
        "LinearDodge" => (b + s).min(1.0),
        "Subtract" => (b - s).max(0.0),
        "InverseSubtract" => (s - b).max(0.0),
        "Difference" => (b - s).abs(),
        "Exclusion" => b + s - 2.0 * b * s,
        "Screen" => 1.0 - (1.0 - b) * (1.0 - s),
        "Overlay" => {
            if b < 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        "HardLight" => {
            if s < 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        // Painter's Soft Light is Photoshop's: sqrt(b) for the whole range. The W3C cubic below 0.25 (the usual
        // formula) made the `highpass` layer of a test vehicle interior too weak: fitted on the ladder export,
        // linear space + this formula reproduces it (MAE 2.6 against 3.7), SHARD_SOFTLIGHT_W3C=1 brings it back.
        "SoftLight" => {
            if s < 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                static W3C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let d = if b <= 0.25 && *W3C.get_or_init(|| std::env::var_os("SHARD_SOFTLIGHT_W3C").is_some()) {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }
        "ColorBurn" => {
            if s <= 1e-6 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }
        "ColorDodge" => {
            if s >= 1.0 - 1e-6 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }
        "LinearBurn" => (b + s - 1.0).max(0.0),
        "LinearLight" => (b + 2.0 * s - 1.0).clamp(0.0, 1.0),
        "VividLight" => {
            if s < 0.5 {
                let s2 = 2.0 * s;
                if s2 <= 1e-6 { 0.0 } else { 1.0 - ((1.0 - b) / s2).min(1.0) }
            } else {
                let s2 = 2.0 * (s - 0.5);
                if s2 >= 1.0 - 1e-6 { 1.0 } else { (b / (1.0 - s2)).min(1.0) }
            }
        }
        "PinLight" => {
            if s < 0.5 {
                b.min(2.0 * s)
            } else {
                b.max(2.0 * (s - 0.5))
            }
        }
        _ => s, // unknown/not-yet-implemented: treated as Normal
    }
}

/// Is the mode implemented (not falling back to Normal)?
pub fn is_blend_implemented(mode: BlendMode) -> bool {
    !matches!(
        mode.name(),
        "Tint" | "Saturation" | "Color" | "Value" | "NormalMapCombine" | "NormalMapDetail"
            | "NormalMapInverseDetail" | "SignedAddition" | "Disable"
    )
}

/// Colours in Painter documents (uniform fills) are linear; display/8-bit sRGB textures need encoding.
pub fn linear_to_srgb(v: f32) -> f32 {
    lut_lookup(&LINEAR_TO_SRGB, v)
}

pub fn srgb_to_linear(v: f32) -> f32 {
    lut_lookup(&SRGB_TO_LINEAR, v)
}

fn linear_to_srgb_exact(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_linear_exact(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// The transfer curves go through a 4096-cell table (linear interpolation, error below 2e-5): they run for
/// every texel and component of a colour layer and `powf` dominated the blend of a stack.
const LUT_CELLS: usize = 4096;
static SRGB_TO_LINEAR: std::sync::LazyLock<Vec<f32>> =
    std::sync::LazyLock::new(|| (0..=LUT_CELLS + 1).map(|i| srgb_to_linear_exact(i as f32 / LUT_CELLS as f32)).collect());
static LINEAR_TO_SRGB: std::sync::LazyLock<Vec<f32>> =
    std::sync::LazyLock::new(|| (0..=LUT_CELLS + 1).map(|i| linear_to_srgb_exact(i as f32 / LUT_CELLS as f32)).collect());

#[inline]
fn lut_lookup(table: &[f32], v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0) * LUT_CELLS as f32;
    // NaN casts to 0
    let i = (x as usize).min(LUT_CELLS);
    let t = x - i as f32;
    table[i] + (table[i + 1] - table[i]) * t
}

/// Pseudo channel bit under which mask-stack anchors are stored.
const MASK_ANCHOR: u32 = 1000;

/// Side (px) a textured brush's alpha graph is rendered at: the stamp is resampled from it.
pub const BRUSH_SHAPE_SIDE: u32 = 512;

/// A brush whose alpha is a graph of its own (`knife_01`, `alpha_dirt_03`, `shape`...), not the round `shape_v2`
/// whose hardness profile is evaluated analytically.
pub fn brush_shape_is_textured(p: &Procedural) -> bool {
    p.resource.is_some() && p.graph_name() != Some("shape_v2")
}

/// A brush alpha that is a picture file (`file:<path>.png`...): its luminance times its alpha, made square.
pub fn is_image_alpha(resource: &str) -> bool {
    resource.strip_prefix("file:").is_some_and(|p| {
        let e = p.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        matches!(e.as_str(), "png" | "jpg" | "jpeg" | "tga" | "bmp" | "tif" | "tiff" | "exr")
    })
}

/// The alpha of a textured brush, rendered once per action (the plain round brush is analytic).
fn brush_shape(b: &shard_model::Brush, ctx: &Ctx) -> Option<Arc<Image>> {
    let p = b.shape.as_ref().filter(|p| brush_shape_is_textured(p))?;
    if std::env::var_os("SHARD_BRUSH_ANALYTIC").is_some() {
        return None;
    }
    if let Some(data) = native::alpha(p, BRUSH_SHAPE_SIDE) {
        return Some(Arc::new(Image { w: BRUSH_SHAPE_SIDE, h: BRUSH_SHAPE_SIDE, n: 1, data }));
    }
    if let Some(r) = p.resource.as_deref().filter(|r| is_image_alpha(r)) {
        return ctx.opts.bitmaps.bitmap(r).map(|b| Arc::new(stencil_square(&b)));
    }
    ctx.opts.maps.render_graph(p, None, BRUSH_SHAPE_SIDE, BRUSH_SHAPE_SIDE, None)
}

/// A texel that takes `a` of the colour at `uv` (0..1, v down).
#[derive(Clone, Copy, Debug)]
pub struct Pulled {
    pub texel: u32,
    pub uv: [f32; 2],
    pub a: f32,
}

/// Replays recorded paint strokes of a texture set into a single-channel texture-space buffer.
pub trait StrokeRaster: Sync {
    /// Blend every stroke of `action` into `buf` (`w * h`): towards `value` for painting, or towards
    /// `revert` when erasing. `stencil` is the rendered image of a procedural stencil (a symbol, a noise):
    /// its first channel limits where the strokes show. `shape` is the rendered alpha of the brush when it is not
    /// the plain round one (`knife_01`, `alpha_dirt_03`...): a square image spanning the brush diameter.
    fn paint(
        &self,
        action: &shard_model::PaintAction,
        buf: &mut [f32],
        w: u32,
        h: u32,
        value: f32,
        revert: Option<f32>,
        stencil: Option<&Image>,
        shape: Option<&Image>,
    );

    /// Set `buf` to `value` over the geometry selected by the decal / polygon-fill `hits`.
    fn decal(&self, _hits: &[shard_model::DecalHit], _buf: &mut [f32], _w: u32, _h: u32, _value: f32) -> bool {
        false
    }

    /// The texels of a clone or smudge action and where each takes its colour, in batches applied one after another.
    fn pull(&self, _a: &shard_model::PaintAction, _w: u32, _h: u32, _shape: Option<&Image>, _emit: &mut dyn FnMut(Vec<Pulled>)) {}

    /// Identity of the mesh and settings the replay depends on (see [`MeshMaps::cache_token`]).
    fn cache_token(&self) -> Option<u64> {
        None
    }

}

/// Supplies decoded bitmap resources by the URL stored in the document.
pub trait BitmapProvider: Sync {
    fn bitmap(&self, resource: &str) -> Option<Arc<Image>>;

    /// How the picture is stored: its depth and ICC profile say what color space it is in. (Known after `bitmap`.)
    fn stored(&self, _resource: &str) -> Stored {
        Stored::default()
    }
}

#[derive(Debug, Clone)]
pub struct Stored {
    pub depth: Depth,
    pub icc: Option<Arc<Vec<u8>>>,
}

impl Default for Stored {
    fn default() -> Self {
        Stored { depth: Depth::Int8, icc: None }
    }
}

/// The name of a resource as its author wrote it: what color space detection reads.
pub fn resource_name(resource: &str) -> &str {
    let base = resource.split('?').next().unwrap_or(resource);
    base.rsplit(['/', '\\']).next().unwrap_or(base)
}

/// Channels that hold -1..1.
pub fn is_signed(bit: u32) -> bool {
    matches!(bit, 1 | 5)
}

/// Channels whose values are colors, held in the project's working space.
pub fn is_colour(bit: u32) -> bool {
    matches!(bit, 0 | 4 | 45 | 41 | 30 | 47 | 48)
}

pub struct NoBitmaps;

impl BitmapProvider for NoBitmaps {
    fn bitmap(&self, _: &str) -> Option<Arc<Image>> {
        None
    }
}

pub struct Options<'a> {
    /// Blend leaf layers on the GPU (the accumulator stays there between layers); `None`: CPU only.
    pub gpu: Option<&'a dyn GpuCompositor>,
    pub bitmaps: &'a dyn BitmapProvider,
    /// Baked mesh maps of the texture set (inputs of curvature/occlusion generators).
    pub maps: &'a dyn MeshMaps,
    /// Stroke replay (needs the mesh); without it painted strokes are ignored.
    pub strokes: Option<&'a dyn StrokeRaster>,
    /// Leave out any layer that contains an unsupported construct (instead of applying it partially).
    pub skip_unsupported: bool,
    /// Evaluate known procedurals/filters with approximations instead of reporting them unsupported.
    pub allow_approx: bool,
    /// The color management of the project: uniform colours are in its working space, bitmaps and graph outputs are
    /// brought into it, the stack is blended there and the colour channels leave in linear sRGB like the rest of
    /// ShardStroke (a test tank in ACEScg: +26 base colour MAE read as linear sRGB).
    pub colour: Arc<Manager>,
}

/// Apply a colour matrix to the first three components of every pixel of `img` (n >= 3).
pub fn convert_colour(img: &mut Image, m: &[[f32; 3]; 3]) {
    if img.n < 3 {
        return;
    }
    let n = img.n;
    for px in img.data.chunks_exact_mut(n) {
        let (r, g, b) = (px[0], px[1], px[2]);
        for (k, row) in m.iter().enumerate() {
            px[k] = row[0] * r + row[1] * g + row[2] * b;
        }
    }
}

/// Grow the covered texels of an interleaved float image (`n` components, `w` x `h`) outwards by up to `iters`
/// texels: every newly reached texel takes the average of its already filled 4-neighbours. Only the moving border
/// is visited, so padding the whole texture costs one visit per texel.
pub fn dilate(px: &mut [f32], n: usize, cov: &[bool], w: u32, h: u32, iters: u32) {
    // the order texels are reached in and the neighbours each one averages depend only on the coverage: that
    // plan is worked out once per surface and replayed (a filter pads its input on every edit below it)
    let plan = dilate_plan(cov, w, h, iters);
    for (k, &t) in plan.targets.iter().enumerate() {
        let nbs = &plan.nbs[k];
        let cnt = nbs.iter().filter(|&&j| j != u32::MAX).count() as f32;
        let t = t as usize;
        for ch in 0..n {
            let mut v = 0f32;
            for &j in nbs.iter().filter(|&&j| j != u32::MAX) {
                v += px[j as usize * n + ch];
            }
            px[t * n + ch] = v / cnt.max(1.0);
        }
    }
}

/// Texels a dilation reaches, in order, with their already filled 4-neighbours (unused slots `u32::MAX`).
struct DilatePlan {
    targets: Vec<u32>,
    nbs: Vec<[u32; 4]>,
}

fn dilate_plan(cov: &[bool], w: u32, h: u32, iters: u32) -> Arc<DilatePlan> {
    use std::hash::{Hash, Hasher};
    type Memo = std::sync::Mutex<Vec<((u64, u32, u32, u32), Arc<DilatePlan>)>>;
    static MEMO: std::sync::OnceLock<Memo> = std::sync::OnceLock::new();
    let mut hs = std::collections::hash_map::DefaultHasher::new();
    // the coverage packed into 64-bit words keeps the key cheap next to the plan
    let words: Vec<u64> = cov.chunks(64).map(|c| c.iter().enumerate().fold(0u64, |a, (i, &b)| a | ((b as u64) << i))).collect();
    words.hash(&mut hs);
    let key = (hs.finish(), w, h, iters);
    let memo = MEMO.get_or_init(Default::default);
    if let Some(p) = memo.lock().ok().and_then(|m| m.iter().find(|(k, _)| *k == key).map(|(_, p)| p.clone())) {
        return p;
    }
    let (wi, hi) = (w as usize, h as usize);
    let mut filled = cov.to_vec();
    let nb = |i: usize| -> [Option<usize>; 4] {
        let (x, y) = (i % wi, i / wi);
        [(x + 1 < wi).then(|| i + 1), (x > 0).then(|| i - 1), (y + 1 < hi).then(|| i + wi), (y > 0).then(|| i - wi)]
    };
    let mut frontier: Vec<usize> = (0..filled.len()).filter(|&i| filled[i] && nb(i).iter().flatten().any(|&j| !filled[j])).collect();
    let mut mark = vec![false; filled.len()];
    let mut plan = DilatePlan { targets: Vec::new(), nbs: Vec::new() };
    for _ in 0..iters {
        let mut cand: Vec<usize> = Vec::new();
        for &i in &frontier {
            for j in nb(i).into_iter().flatten() {
                if !filled[j] && !mark[j] {
                    mark[j] = true;
                    cand.push(j);
                }
            }
        }
        if cand.is_empty() {
            break;
        }
        // within one step every texel reads only texels filled by earlier steps
        for &c in &cand {
            let mut slots = [u32::MAX; 4];
            for (s, j) in nb(c).into_iter().flatten().filter(|&j| filled[j]).enumerate() {
                slots[s] = j as u32;
            }
            plan.targets.push(c as u32);
            plan.nbs.push(slots);
        }
        for &c in &cand {
            filled[c] = true;
            mark[c] = false;
        }
        frontier = cand;
    }
    let plan = Arc::new(plan);
    if let Ok(mut m) = memo.lock() {
        if m.len() >= 8 {
            m.remove(0);
        }
        m.push((key, plan.clone()));
    }
    plan
}

/// What a layer writes, as the GPU compositor takes it.
pub enum GpuSrc<'a> {
    Const(&'a [f32]),
    Map(&'a Image),
}

/// A layer's per-texel strength (its mask), as the GPU compositor takes it.
pub enum GpuWeight<'a> {
    Const(f32),
    Map(&'a [f32]),
}

/// A GPU compositor (implemented in `shard-gpu`, which this crate does not depend on).
pub trait GpuCompositor: Sync {
    /// A session for one channel pass; `None` when the GPU is not available.
    fn session(&self) -> Option<Box<dyn GpuSession + '_>>;
}

/// One channel pass: the accumulator is uploaded at `begin`, layers are blended onto it, `end` brings it back.
/// Keys identify content and masks between edits (resident uploads); `None` uploads every time.
pub trait GpuSession {
    /// `cover`: coverage of the isolated group being composed (kept on the GPU with the accumulator).
    fn begin(&mut self, acc: &Image, cover: Option<&[f32]>);
    /// False when the mode is not on the GPU path (the caller then blends on the CPU).
    fn blend(&mut self, src: GpuSrc, src_key: Option<u64>, mask: GpuWeight, mask_key: Option<u64>, mode: BlendMode, op: f32) -> bool;
    fn end(&mut self, acc: &mut Image, cover: Option<&mut Vec<f32>>);
}

/// Bring the accumulator back from the GPU when its value lives only there (before anything reads it on the CPU).
fn gpu_sync(acc: &mut Image, ctx: &mut Ctx) {
    if ctx.gpu_dirty {
        let t = std::time::Instant::now();
        if let Some(g) = ctx.gpu.as_mut() {
            g.end(acc, ctx.alpha.as_mut());
        }
        ctx.gpu_dirty = false;
        prof::add(&prof::GPUSYNC, t);
    }
}

/// A layer whose filters process the stack below it (no fill of its own): its content reads the accumulator.
fn layer_reads_stack(l: &Layer) -> bool {
    has_pull(&l.content) || (std::env::var_os("SHARD_FILTER_ON_ACC").is_some() || !effects_have_fill(&l.content)) && effects_read_stack(&l.content)
}

fn effects_read_stack(es: &[Effect]) -> bool {
    es.iter().any(|e| match &e.kind {
        EffectKind::Filter { .. } | EffectKind::Levels(_) => true,
        EffectKind::Group { children } => effects_read_stack(children),
        _ => false,
    })
}

impl Default for Options<'static> {
    fn default() -> Self {
        Options { gpu: None, bitmaps: &NoBitmaps, maps: &NoMaps, strokes: None, skip_unsupported: false, allow_approx: false, colour: Manager::legacy() }
    }
}

struct Ctx<'a> {
    /// GPU session of this channel, and whether the accumulator's current value is on the GPU only.
    gpu: Option<Box<dyn GpuSession + 'a>>,
    gpu_dirty: bool,
    w: u32,
    h: u32,
    notes: &'a mut Vec<String>,
    approx: &'a mut Vec<String>,
    opts: &'a Options<'a>,
    /// Evaluated masks by layer address, with the notes/approximations they produced (masks do not
    /// depend on the channel, so several channels of one document share them).
    masks: &'a std::sync::Mutex<std::collections::HashMap<usize, (Scalar, Vec<String>, Vec<String>, bool)>>,
    /// Anchor point snapshots by `(anchor uid, channel bit)`; mask values use [`MASK_ANCHOR`].
    anchors: &'a std::sync::Mutex<std::collections::HashMap<(u64, u32), Arc<Image>>>,
    /// Keys of the anchor points written by this pass, in order (a checkpoint carries those of its layers).
    anchor_log: Vec<(u64, u32)>,
    /// Coverage (0..1 per texel) of the isolated group whose children are being composed: what its layers
    /// blend against where nothing was written yet is empty, not the backdrop below the group.
    alpha: Option<Vec<f32>>,
    /// Set while evaluating a mask that contains something the evaluator does not reproduce.
    unreliable: bool,
    /// Replay the polygon-fill clicks of a group whose mask is made only of them (otherwise such a group is
    /// shown everywhere). Set for the channels where the group blends as an isolated group.
    replay_group_decals: bool,
    /// Document name (for diagnostics).
    name: &'a str,
    /// Checkpoint bookkeeping (see [`checkpoints`]): hashes of every layer of the stack by address, when the
    /// stack qualifies.
    ck: Option<&'a std::collections::HashMap<usize, u64>>,
    /// Key of the accumulator before the layer being applied.
    ck_cur: u64,
    /// Base key and "is the top level" flag handed to the next `apply_layers` call (a group's children).
    ck_next: Option<(u64, bool)>,
}

/// Time spent per kind of work in a composition (SHARD_TRACE_TIMING prints it per channel).
mod prof {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub static MASK: AtomicU64 = AtomicU64::new(0);
    pub static CONTENT: AtomicU64 = AtomicU64::new(0);
    pub static BLEND: AtomicU64 = AtomicU64::new(0);
    pub static GROUP: AtomicU64 = AtomicU64::new(0);
    pub static CKPT: AtomicU64 = AtomicU64::new(0);
    pub static RESTORE: AtomicU64 = AtomicU64::new(0);
    pub static HIT: AtomicU64 = AtomicU64::new(0);
    pub static HIDDEN: AtomicU64 = AtomicU64::new(0);
    pub static GPUSYNC: AtomicU64 = AtomicU64::new(0);
    pub fn add(c: &AtomicU64, t: std::time::Instant) {
        c.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    pub fn take() -> [u64; 9] {
        [&MASK, &CONTENT, &BLEND, &GROUP, &CKPT, &RESTORE, &HIT, &HIDDEN, &GPUSYNC].map(|c| c.swap(0, Ordering::Relaxed) / 1000)
    }
}

/// Publish an anchor point (and remember that this pass wrote it).
fn set_anchor(ctx: &mut Ctx, key: (u64, u32), img: Arc<Image>) {
    ctx.anchors.lock().unwrap().insert(key, img);
    ctx.anchor_log.push(key);
}

pub fn compose(doc: &Document, w: u32, h: u32, channel_bits: &[u32]) -> Composite {
    compose_with(doc, w, h, channel_bits, &Options::default())
}

pub fn compose_with(doc: &Document, w: u32, h: u32, channel_bits: &[u32], opts: &Options) -> Composite {
    let mut notes = Vec::new();
    let mut approx = Vec::new();
    let masks = std::sync::Mutex::new(std::collections::HashMap::new());
    let anchors = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut out = Composite::default();
    let layer_hashes = layer_hash_map(&doc.layers, opts);
    // the diagnostics that read the accumulator after every layer keep the CPU path and one channel at a time
    let diag = ["SHARD_PROBE_LAYERS", "SHARD_PROBE_PIXEL", "SHARD_TRACE_LAYERS"].iter().any(|v| std::env::var_os(v).is_some());
    let channel = |bit: u32| -> (u32, Image, Vec<String>, Vec<String>) {
        let (mut notes, mut approx) = (Vec::new(), Vec::new());
        let mut acc = Image::filled(w, h, &default_value(bit));
        let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: layer_hashes.as_ref(), ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
        ctx.gpu = if diag { None } else { opts.gpu.and_then(|g| g.session()) };
        let t_bit = std::time::Instant::now();
        ctx.ck_next = top_level_base(&ctx, bit, &acc);
        apply_layers(&doc.layers, bit, &mut acc, &mut ctx);
        drop(ctx);
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            let [m, c, b, g, k, r, hh, hid, gs] = prof::take();
            eprintln!("[time] channel {bit}: {:?}  (mask {m} ms, content {c} ms [hits {hh}], blend {b} ms, group copy+merge {g} ms, ckpt put {k} ms, ckpt restore {r} ms, hidden anchor layers {hid} ms, gpu up/down {gs} ms; summed over the channels running at the same time)", t_bit.elapsed());
        }
        leave_working_space(&mut acc, bit, opts);
        (bit, acc, notes, approx)
    };
    // Channels run side by side unless a mask reads an anchor point: the anchors masks read (their own, or the base
    // colour's) are written while another channel's pass evaluates them, so those stacks keep the order (base colour
    // first). SHARD_SERIAL_CHANNELS=1: always one after the other.
    use rayon::prelude::*;
    let done: Vec<(u32, Image, Vec<String>, Vec<String>)> = if diag || std::env::var_os("SHARD_SERIAL_CHANNELS").is_some() {
        let (first, rest): (Vec<u32>, Vec<u32>) = channel_bits.iter().partition(|b| **b == 0);
        first.into_iter().chain(rest).map(&channel).collect()
    } else if masks_read_anchors(&doc.layers) {
        // the base colour first (masks read its anchors), then every mask the other channels can ask for, in the
        // order of the stack, so that their passes only read finished masks and anchors
        let (first, rest): (Vec<u32>, Vec<u32>) = channel_bits.iter().partition(|b| **b == 0);
        let mut done: Vec<_> = first.into_iter().map(&channel).collect();
        let (mut notes, mut approx) = (Vec::new(), Vec::new());
        let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: layer_hashes.as_ref(), ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
        let t = std::time::Instant::now();
        prefetch_masks(&doc.layers, &mut ctx);
        drop(ctx);
        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
            eprintln!("[time] masks for the other channels: {:?}", t.elapsed());
        }
        done.extend(rest.into_par_iter().map(&channel).collect::<Vec<_>>());
        done
    } else {
        channel_bits.par_iter().map(|b| channel(*b)).collect()
    };
    for (bit, acc, n, a) in done {
        notes.extend(n);
        approx.extend(a);
        out.channels.insert(bit, acc);
    }
    notes.sort();
    notes.dedup();
    approx.sort();
    approx.dedup();
    out.unsupported = notes;
    out.approximated = approx;
    out
}

/// A colour channel composed in the working space goes back to linear sRGB.
fn leave_working_space(acc: &mut Image, bit: u32, opts: &Options) {
    if let Some(m) = opts.colour.from_working().filter(|_| is_colour(bit)) {
        convert_colour(acc, m);
    }
}

/// Does any visible layer of `doc` write channel `bit` (a fill source or paint strokes aimed at it)? A stack
/// that does not has a flat result there, so the channel need not be evaluated.
pub fn writes_channel(doc: &Document, bit: u32) -> bool {
    fn eff(es: &[Effect], bit: u32) -> bool {
        es.iter().filter(|e| e.visible).any(|e| match &e.kind {
            EffectKind::Fill(f) => f.sources.iter().any(|s| match s {
                Source::Uniform { channels, .. }
                | Source::Bitmap { channels, .. }
                | Source::Procedural { channels, .. }
                | Source::Reference { channels, .. } => channels.contains(bit),
                _ => false,
            }),
            EffectKind::Paint(a) => !a.is_blank() && (e.channels.is_empty() || e.channels.contains(bit)),
            EffectKind::Group { children } => eff(children, bit),
            _ => false,
        })
    }
    fn layers(ls: &[Layer], bit: u32) -> bool {
        ls.iter().filter(|l| l.visible).any(|l| {
            let (mode, op) = blend_for(&l.blend, bit, l.kind == LayerKind::Group);
            (mode.name() != "Disable" && op > 0.0 && eff(&l.content, bit)) || layers(&l.children, bit)
        })
    }
    layers(&doc.layers, bit)
}

/// How the final tangent-space normal map of a texture set is put together (Painter's "Normal mixing").

#[derive(Clone, Copy, Debug)]
pub struct NormalMix {
    /// Slope per UV unit for a height of 1.0 (the height channel is turned into a normal with a Sobel
    /// filter and combined into the normal channel).
    pub height_strength: f32,
    /// Invert the green component of the height-derived normal.
    pub flip_y: bool,
    /// Combine with reoriented normal mapping instead of adding slopes.
    pub reoriented: bool,
}

impl Default for NormalMix {
    fn default() -> Self {
        let f = |k: &str, d: f32| std::env::var(k).ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(d);
        NormalMix {
            // Painter's shader API (`lib-normal.glsl`, normalFromHeight): slope = height_force / 100 per UV unit of
            // height gradient (Sobel weights 4, offsets of one texel, z = HEIGHT_FACTOR 400) -> 1e-2 at the default
            // force. The least-squares fits on a test vehicle exports gave 4.5e-3 .. 5.9e-3 with low correlation (which
            // biases a fitted slope down); a test pistol's relief looked half as strong as Painter's at 5e-3.
            height_strength: f("SHARD_H2N", 1.0e-2),
            flip_y: std::env::var_os("SHARD_H2N_FLIPY").is_some(),
            reoriented: std::env::var_os("SHARD_N_RNM").is_some(),
        }
    }
}

/// Tangent-space normal (0..1 encoded RGB) of a height field, 3x3 Sobel with wrapping borders.
pub fn normal_from_height(h: &Image, strength: f32, flip_y: bool) -> Image {
    let (w, hh) = (h.w as i32, h.h as i32);
    // slope per UV unit: height difference per texel times the number of texels across
    let k = strength * h.w as f32;
    let at = |x: i32, y: i32| h.data[(y.rem_euclid(hh) * w + x.rem_euclid(w)) as usize * h.n];
    let mut data = Vec::with_capacity((h.w * h.h) as usize * 3);
    for y in 0..hh {
        for x in 0..w {
            let gx = (at(x + 1, y - 1) + 2.0 * at(x + 1, y) + at(x + 1, y + 1)
                - at(x - 1, y - 1)
                - 2.0 * at(x - 1, y)
                - at(x - 1, y + 1))
                / 8.0;
            let gy = (at(x - 1, y + 1) + 2.0 * at(x, y + 1) + at(x + 1, y + 1)
                - at(x - 1, y - 1)
                - 2.0 * at(x, y - 1)
                - at(x + 1, y - 1))
                / 8.0;
            let (nx, mut ny) = (-gx * k, -gy * k);
            if flip_y {
                ny = -ny;
            }
            let l = (nx * nx + ny * ny + 1.0).sqrt();
            data.extend_from_slice(&[nx / l * 0.5 + 0.5, ny / l * 0.5 + 0.5, 1.0 / l * 0.5 + 0.5]);
        }
    }
    Image { w: h.w, h: h.h, n: 3, data }
}

/// Combine two tangent-space normal maps (0..1 encoded): `detail` over `base`.
pub fn combine_normals(base: &Image, detail: &Image, reoriented: bool) -> Image {
    let n = (base.w * base.h) as usize;
    let mut data = Vec::with_capacity(n * 3);
    for i in 0..n {
        let b = [base.data[i * base.n] * 2.0 - 1.0, base.data[i * base.n + 1] * 2.0 - 1.0, base.data[i * base.n + 2] * 2.0 - 1.0];
        let d = [detail.data[i * 3] * 2.0 - 1.0, detail.data[i * 3 + 1] * 2.0 - 1.0, detail.data[i * 3 + 2] * 2.0 - 1.0];
        let r = if reoriented {
            // reoriented normal mapping (Barre-Brisebois / Hill)
            let t = [b[0], b[1], b[2] + 1.0];
            let u = [-d[0], -d[1], d[2]];
            let dot = t[0] * u[0] + t[1] * u[1] + t[2] * u[2];
            let tz = if t[2].abs() < 1e-6 { 1e-6 } else { t[2] };
            [t[0] * dot / tz - u[0], t[1] * dot / tz - u[1], t[2] * dot / tz - u[2]]
        } else {
            // slopes add (whiteout): xy summed, z multiplied
            [b[0] + d[0], b[1] + d[1], b[2] * d[2]]
        };
        // keep the length of the base vector: a map that was averaged down (shorter than 1) stays as short as
        // the export of the full resolution map averaged down would be, instead of being stretched back to 1
        let lb = (b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt().clamp(1e-6, 1.0);
        let l = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt().max(1e-6) / lb;
        data.extend_from_slice(&[r[0] / l * 0.5 + 0.5, r[1] / l * 0.5 + 0.5, r[2] / l * 0.5 + 0.5]);
    }
    Image { w: base.w, h: base.h, n: 3, data }
}

/// Final normal map of a set: the mesh normal map with the stack's Height (as a normal) and Normal channels
/// combined over it. `mesh` may be absent (flat), `height` / `stack` come from [`compose`].
pub fn assemble_normal(mesh: Option<&Image>, height: Option<&Image>, stack: Option<&Image>, w: u32, h: u32, mix: &NormalMix) -> Image {
    let flat = Image::filled(w, h, &[0.5, 0.5, 1.0]);
    // stack normal = (height-derived) over (normal channel)
    let mut cur = match stack {
        Some(s) if s.w == w && s.h == h => s.clone(),
        _ => flat.clone(),
    };
    if let Some(hf) = height {
        if hf.w == w && hf.h == h && hf.data.iter().any(|v| *v != hf.data[0]) {
            let nh = normal_from_height(hf, mix.height_strength, mix.flip_y);
            cur = combine_normals(&cur, &nh, mix.reoriented);
        }
    }
    match mesh {
        Some(m) if m.w == w && m.h == h => combine_normals(m, &cur, mix.reoriented),
        Some(m) => {
            // resample the mesh normal map to the compose size (box average when shrinking, like the
            // export of the full resolution map averaged down)
            let chans: Vec<Vec<f32>> = (0..3)
                .map(|c| {
                    let src: Vec<f32> = (0..(m.w * m.h) as usize).map(|i| m.data[i * m.n + c.min(m.n - 1)] * 2.0 - 1.0).collect();
                    procedural::resample_map(&src, m.w as usize, m.h as usize, w as usize, h as usize)
                })
                .collect();
            let mut d = Vec::with_capacity((w * h * 3) as usize);
            for i in 0..(w * h) as usize {
                for ch in &chans {
                    d.push(ch[i] * 0.5 + 0.5);
                }
            }
            combine_normals(&Image { w, h, n: 3, data: d }, &cur, mix.reoriented)
        }
        None => cur,
    }
}

/// Blend mode/opacity of a layer for channel `bit`. Stored entries are overrides: a channel without
/// an entry uses the default of the layer kind (Passthrough for groups, Normal for layers).
/// A layer's mask as evaluated by this compositor, for inspection (Alt+click on a mask thumbnail).
pub struct MaskPreview {
    pub values: Vec<f32>,
    /// False when the mask contains something that is approximated or not reproduced.
    pub reliable: bool,
    /// Why the mask is not exact (unsupported constructs, approximations, replayed strokes).
    pub notes: Vec<String>,
}

/// Anchor uids read by the effects (`Reference` sources, also as procedural inputs).
fn effect_refs(effects: &[Effect], out: &mut Vec<u64>) {
    fn src(s: &Source, out: &mut Vec<u64>) {
        match s {
            Source::Reference { target, .. } => out.push(*target),
            Source::Procedural { procedural, .. } => procedural.input_sources.iter().for_each(|x| src(x, out)),
            _ => {}
        }
    }
    for e in effects {
        match &e.kind {
            EffectKind::Fill(f) => f.sources.iter().for_each(|s| src(s, out)),
            EffectKind::Filter { procedural } => {
                if let Some(p) = procedural {
                    p.input_sources.iter().for_each(|s| src(s, out));
                }
            }
            EffectKind::Group { children } => effect_refs(children, out),
            _ => {}
        }
    }
}

/// Evaluate the masks that write anchor points (what other masks read), in the order the channel passes reach them
/// (a layer's mask, then its children, from the bottom of the stack up); click-mask groups in both variants. Masks
/// that only read are then safe to evaluate from any channel.
fn prefetch_masks(layers: &[Layer], ctx: &mut Ctx) {
    fn writes(es: &[Effect]) -> bool {
        es.iter().any(|e| match &e.kind {
            EffectKind::Anchor { .. } => e.uid != 0,
            EffectKind::Group { children } => writes(children),
            _ => false,
        })
    }
    for l in layers.iter().rev().filter(|l| l.visible) {
        if l.mask.as_ref().is_some_and(|m| writes(&m.effects)) {
            let click = l.kind == LayerKind::Group && l.mask.as_ref().is_some_and(|k| !has_generators(&k.effects) && k.enabled);
            for replay in [false, true].into_iter().take(1 + click as usize) {
                let key = l as *const Layer as usize + replay as usize;
                if !ctx.masks.lock().unwrap().contains_key(&key) {
                    ctx.replay_group_decals = replay;
                    let _ = mask_value(l, ctx);
                    ctx.replay_group_decals = false;
                }
            }
        }
        prefetch_masks(&l.children, ctx);
    }
}

/// Does any mask of the stack read an anchor point?
fn masks_read_anchors(layers: &[Layer]) -> bool {
    layers.iter().any(|l| {
        let mut refs = Vec::new();
        if let Some(m) = &l.mask {
            effect_refs(&m.effects, &mut refs);
        }
        !refs.is_empty() || masks_read_anchors(&l.children)
    })
}

/// Does the effect list define anchor `uid` (also inside groups)?
fn defines_anchor(effects: &[Effect], uid: u64) -> bool {
    effects.iter().any(|e| match &e.kind {
        EffectKind::Anchor { .. } => e.uid == uid,
        EffectKind::Group { children } => defines_anchor(children, uid),
        _ => false,
    })
}

/// Evaluate (in dependency order) only the layer masks that define the anchors `target`'s mask reads.
/// Returns false when an anchor cannot be produced that way (defined in layer content, or missing).
fn eval_anchor_holders(doc: &Document, target: &Layer, ctx: &mut Ctx) -> bool {
    fn flat<'a>(ls: &'a [Layer], out: &mut Vec<&'a Layer>) {
        for l in ls {
            out.push(l);
            flat(&l.children, out);
        }
    }
    let mut all = Vec::new();
    flat(&doc.layers, &mut all);
    let mut needed: Vec<u64> = Vec::new();
    if let Some(m) = &target.mask {
        effect_refs(&m.effects, &mut needed);
    }
    let mut holders: Vec<&Layer> = Vec::new();
    let mut k = 0;
    while k < needed.len() {
        let uid = needed[k];
        k += 1;
        if uid == 0 {
            continue; // unset reference: nothing to evaluate
        }
        if all.iter().any(|l| defines_anchor(&l.content, uid)) {
            if std::env::var_os("SHARD_TRACE").is_some() {
                eprintln!("[anchors] uid {uid} is defined in layer content -> full walk");
            }
            return false;
        }
        let Some(h) = all.iter().find(|l| l.mask.as_ref().is_some_and(|m| defines_anchor(&m.effects, uid))) else {
            if std::env::var_os("SHARD_TRACE").is_some() {
                eprintln!("[anchors] uid {uid} not defined anywhere -> full walk");
            }
            return false;
        };
        if !holders.iter().any(|x| std::ptr::eq(*x, *h)) {
            holders.push(h);
            if let Some(m) = &h.mask {
                effect_refs(&m.effects, &mut needed);
            }
        }
    }
    // lower layers first: their anchors feed the ones above
    let pos = |l: &Layer| all.iter().position(|x| std::ptr::eq(*x, l)).unwrap_or(0);
    holders.sort_by_key(|l| std::cmp::Reverse(pos(l)));
    for h in holders {
        let _ = mask_value(h, ctx);
    }
    true
}

/// Does any effect read an anchor point (a `Reference` source, also as a procedural input)?
fn effects_need_anchors(effects: &[Effect]) -> bool {
    fn src(s: &Source) -> bool {
        match s {
            Source::Reference { .. } => true,
            Source::Procedural { procedural, .. } => procedural.input_sources.iter().any(src),
            _ => false,
        }
    }
    effects.iter().any(|e| match &e.kind {
        EffectKind::Fill(f) => f.sources.iter().any(src),
        EffectKind::Filter { procedural } => procedural.as_ref().is_some_and(|p| p.input_sources.iter().any(src)),
        EffectKind::Group { children } => effects_need_anchors(children),
        EffectKind::Anchor { .. } => false,
        _ => false,
    })
}

/// Evaluate the mask of the layer at `path` (top-first indices through the groups). The whole stack
/// is walked first so anchors referenced by the mask exist; the mask itself comes from that pass.
pub fn layer_mask(doc: &Document, path: &[usize], w: u32, h: u32, opts: &Options) -> Option<MaskPreview> {
    let mut layers = &doc.layers;
    let mut target = None;
    for (k, &i) in path.iter().enumerate() {
        let l = layers.get(i)?;
        if k + 1 == path.len() {
            target = Some(l);
        } else {
            layers = &l.children;
        }
    }
    let target = target?;
    let (mut notes, mut approx) = (Vec::new(), Vec::new());
    let masks = std::sync::Mutex::new(std::collections::HashMap::new());
    let anchors = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: None, ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
    // Anchors only exist once the layers that define them were evaluated. Evaluate just those
    // (transitively), not the whole stack; fall back to the full walk when an anchor lives in layer
    // content. This keeps interactive previews fast.
    if target.mask.as_ref().is_some_and(|m| effects_need_anchors(&m.effects)) {
        if !eval_anchor_holders(doc, target, &mut ctx) {
            let mut acc = Image::filled(w, h, &default_value(0));
            apply_layers(&doc.layers, 0, &mut acc, &mut ctx);
        }
    }
    // showing a mask is showing what its clicks select, also for a group (whose clicks are otherwise left out
    // on the channels where it passes through)
    ctx.replay_group_decals = target.kind == LayerKind::Group;
    let (m, unreliable) = mask_value(target, &mut ctx);
    ctx.replay_group_decals = false;
    let npx = (w * h) as usize;
    let values = match m {
        Scalar::Const(c) => vec![c; npx],
        Scalar::Map(v) => v,
    };
    let mut why: Vec<String> = Vec::new();
    // notes/approximations that mention this layer
    let key = format!("'{}'", target.name);
    for n in ctx.notes.iter().chain(ctx.approx.iter()) {
        if n.contains(&key) && !why.contains(n) {
            why.push(n.clone());
        }
    }
    Some(MaskPreview { values, reliable: !unreliable && why.is_empty(), notes: why })
}

/// Like [`compose_with`], and also returns the evaluated mask of every layer that has one
/// (`path`, values), harvested from the pass so showing a mask afterwards costs nothing.
pub fn compose_with_masks(
    doc: &Document,
    w: u32,
    h: u32,
    channel_bits: &[u32],
    opts: &Options,
) -> (Composite, Vec<(Vec<usize>, Vec<f32>)>) {
    let mut notes = Vec::new();
    let mut approx = Vec::new();
    let masks = std::sync::Mutex::new(std::collections::HashMap::new());
    let anchors = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut out = Composite::default();
    let mut harvested = Vec::new();
    let layer_hashes = layer_hash_map(&doc.layers, opts);
    for (k, &bit) in channel_bits.iter().enumerate() {
        let mut acc = Image::filled(w, h, &default_value(bit));
        let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: layer_hashes.as_ref(), ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
        ctx.ck_next = top_level_base(&ctx, bit, &acc);
        apply_layers(&doc.layers, bit, &mut acc, &mut ctx);
        if k == 0 {
            fn walk(ls: &[Layer], path: &mut Vec<usize>, ctx: &mut Ctx, out: &mut Vec<(Vec<usize>, Vec<f32>)>) {
                for (i, l) in ls.iter().enumerate() {
                    path.push(i);
                    if l.mask.as_ref().is_some_and(|m| m.enabled && !m.effects.is_empty()) {
                        ctx.replay_group_decals = l.kind == LayerKind::Group;
                        let (m, _) = mask_value(l, ctx);
                        ctx.replay_group_decals = false;
                        let npx = (ctx.w * ctx.h) as usize;
                        out.push((
                            path.clone(),
                            match m {
                                Scalar::Const(c) => vec![c; npx],
                                Scalar::Map(v) => v,
                            },
                        ));
                    }
                    walk(&l.children, path, ctx, out);
                    path.pop();
                }
            }
            walk(&doc.layers, &mut Vec::new(), &mut ctx, &mut harvested);
        }
        leave_working_space(&mut acc, bit, opts);
        out.channels.insert(bit, acc);
    }
    notes.sort();
    notes.dedup();
    approx.sort();
    approx.dedup();
    out.unsupported = notes;
    out.approximated = approx;
    (out, harvested)
}

/// Every mask of the stack (one pass): `(path, layer name, preview)` in top-first tree order.
pub fn all_masks(doc: &Document, w: u32, h: u32, opts: &Options) -> Vec<(Vec<usize>, String, MaskPreview)> {
    let (mut notes, mut approx) = (Vec::new(), Vec::new());
    let masks = std::sync::Mutex::new(std::collections::HashMap::new());
    let anchors = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: None, ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
    let mut acc = Image::filled(w, h, &default_value(0));
    apply_layers(&doc.layers, 0, &mut acc, &mut ctx);
    let mut out = Vec::new();
    fn walk(
        ls: &[Layer],
        path: &mut Vec<usize>,
        ctx: &mut Ctx,
        out: &mut Vec<(Vec<usize>, String, MaskPreview)>,
    ) {
        for (i, l) in ls.iter().enumerate() {
            path.push(i);
            if l.mask.as_ref().is_some_and(|m| m.enabled && !m.effects.is_empty()) {
                let n0 = ctx.notes.len();
                let (m, unreliable) = mask_value(l, ctx);
                let _ = n0;
                let npx = (ctx.w * ctx.h) as usize;
                let values = match m {
                    Scalar::Const(c) => vec![c; npx],
                    Scalar::Map(v) => v,
                };
                let key = format!("'{}'", l.name);
                let mut why: Vec<String> = Vec::new();
                for n in ctx.notes.iter().chain(ctx.approx.iter()) {
                    if n.contains(&key) && !why.contains(n) {
                        why.push(n.clone());
                    }
                }
                out.push((path.clone(), l.name.clone(), MaskPreview { values, reliable: !unreliable && why.is_empty(), notes: why }));
            }
            walk(&l.children, path, ctx, out);
            path.pop();
        }
    }
    walk(&doc.layers, &mut Vec::new(), &mut ctx, &mut out);
    out
}

/// What the thumbnails of a layer stack show on one channel (see [`thumbnails`]).
#[derive(Default)]
pub struct Thumbnails {
    /// Content of each layer on its own: `(path, image)`. Groups, layers made only of filters or of paint
    /// strokes, and layers that do not write the channel have none.
    pub contents: Vec<(Vec<usize>, Image)>,
    /// Evaluated mask of each layer that has generators / clicks / strokes in it: `(path, values)`.
    pub masks: Vec<(Vec<usize>, Vec<f32>)>,
}

fn effects_have_fill(es: &[Effect]) -> bool {
    es.iter().any(|e| match &e.kind {
        EffectKind::Fill(_) => true,
        EffectKind::Group { children } => effects_have_fill(children),
        _ => false,
    })
}

/// Contents and masks of every layer for the thumbnails of the layers panel: one pass that first composes the
/// stack (so anchor points and masks exist) and then asks each layer for what it writes on `bit`, alone.
pub fn thumbnails(doc: &Document, w: u32, h: u32, bit: u32, opts: &Options) -> Thumbnails {
    let (mut notes, mut approx) = (Vec::new(), Vec::new());
    let masks = std::sync::Mutex::new(std::collections::HashMap::new());
    let anchors = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut ctx = Ctx { w, h, notes: &mut notes, approx: &mut approx, opts, masks: &masks, anchors: &anchors, unreliable: false, replay_group_decals: false, name: &doc.name, ck: None, ck_cur: 0, ck_next: None, anchor_log: Vec::new(), alpha: None, gpu: None, gpu_dirty: false };
    let mut acc = Image::filled(w, h, &default_value(bit));
    apply_layers(&doc.layers, bit, &mut acc, &mut ctx);
    let base = Image::filled(w, h, &default_value(bit));
    let n = base.n;
    let npx = (w * h) as usize;
    fn walk(ls: &[Layer], path: &mut Vec<usize>, base: &Image, n: usize, bit: u32, npx: usize, ctx: &mut Ctx, out: &mut Thumbnails) {
        for (i, l) in ls.iter().enumerate() {
            path.push(i);
            if l.kind != LayerKind::Group && effects_have_fill(&l.content) {
                if let Some((content, _)) = content_value(l, bit, n, base, ctx) {
                    let mut img = match content {
                        Content::Map(img) | Content::Covered(img, _) => img,
                        Content::Const(v) => {
                            let mut data = Vec::with_capacity(npx * v.len());
                            for _ in 0..npx {
                                data.extend_from_slice(&v);
                            }
                            Image { w: ctx.w, h: ctx.h, n: v.len(), data }
                        }
                    };
                    leave_working_space(&mut img, bit, ctx.opts);
                    out.contents.push((path.clone(), img));
                }
            }
            if l.mask.as_ref().is_some_and(|m| m.enabled && !m.effects.is_empty()) {
                ctx.replay_group_decals = l.kind == LayerKind::Group;
                let (m, _) = mask_value(l, ctx);
                ctx.replay_group_decals = false;
                let values = match m {
                    Scalar::Const(c) => vec![c; npx],
                    Scalar::Map(v) => v,
                };
                out.masks.push((path.clone(), values));
            }
            walk(&l.children, path, base, n, bit, npx, ctx, out);
            path.pop();
        }
    }
    let mut out = Thumbnails::default();
    walk(&doc.layers, &mut Vec::new(), &base, n, bit, npx, &mut ctx, &mut out);
    out
}

fn blend_for(layer_blend: &[ChannelBlend], bit: u32, is_group: bool) -> (BlendMode, f32) {
    match listed_blend(layer_blend, bit, is_group) {
        (BlendMode::LINEAR_DODGE, op) if is_signed(bit) => (BlendMode::OPEN_ADD, op),
        found => found,
    }
}

fn listed_blend(layer_blend: &[ChannelBlend], bit: u32, is_group: bool) -> (BlendMode, f32) {
    for b in layer_blend {
        if b.channels.contains(bit) {
            return (b.mode, b.opacity);
        }
    }
    // A group channel without an entry composes isolated with a Normal blend, not as Passthrough: in a test vehicle
    // interior the `Overlay` of `Fill layer 5` over Roughness behaves as a plain replace, which is what Overlay
    // over an empty group does (interior set roughness MAE 25.2 -> 11.0), and the filter stack group, which
    // does want Passthrough, lists it explicitly for every channel. SHARD_GROUP_DEFAULT=passthrough restores the
    // old default.
    // Height adds by default (the Painter API reports LinearDodge on the Height of every layer and group that lists
    // nothing for it): read as Normal, a test pistol's grip fill -- a fill of every channel with height 0 -- wiped
    // the engravings of the grip and slide under it. SHARD_HEIGHT_DEFAULT_NORMAL=1 restores the old reading.
    if bit == 1 && std::env::var_os("SHARD_HEIGHT_DEFAULT_NORMAL").is_none() {
        return (BlendMode::LINEAR_DODGE, 1.0);
    }
    let mode_knob = std::env::var("SHARD_GROUP_DEFAULT").ok();
    let group_default = if is_group
        && match mode_knob.as_deref() {
            Some("passthrough") => false,
            // experiments: only the groups that list some channels / only scalar channels
            Some("listed_all_channels") => !layer_blend.is_empty(),
            Some("scalar_if_listed") => !layer_blend.is_empty() && !matches!(bit, 1 | 22),
            _ => true,
        }
    {
        BlendMode::NORMAL
    } else if is_group {
        BlendMode::PASSTHROUGH
    } else {
        BlendMode::NORMAL
    };
    (group_default, 1.0)
}

/// Run `f(texel index, components, coverage)` over every texel of `acc` (and of `alpha`, when there is one),
/// rows in parallel.
fn for_texels(acc: &mut Image, alpha: Option<&mut Vec<f32>>, f: impl Fn(usize, &mut [f32], Option<&mut f32>) + Sync) {
    use rayon::prelude::*;
    let (w, n) = (acc.w as usize, acc.n);
    match alpha {
        Some(al) => {
            acc.data.par_chunks_mut(w * n).zip(al.par_chunks_mut(w)).enumerate().for_each(|(y, (prow, arow))| {
                for x in 0..w {
                    f(y * w + x, &mut prow[x * n..(x + 1) * n], Some(&mut arow[x]));
                }
            });
        }
        None => {
            acc.data.par_chunks_mut(w * n).enumerate().for_each(|(y, prow)| {
                for x in 0..w {
                    f(y * w + x, &mut prow[x * n..(x + 1) * n], None);
                }
            });
        }
    }
}

/// One component of a source `s` with blend `mode` and strength `a` over the colour `d` of a buffer that is
/// `pa` covered: the standard compositing of a layer onto a group that may be partly empty. Returns the new
/// colour and coverage.
#[inline]
pub fn composite_px(mode: BlendMode, d: f32, s: f32, a: f32, pa: f32) -> (f32, f32) {
    if pa >= 1.0 {
        return (d + (blend(mode, d, s) - d) * a, 1.0);
    }
    let ar = a + pa * (1.0 - a);
    if ar <= 0.0 {
        return (d, pa);
    }
    let mixed = (1.0 - pa) * s + pa * blend(mode, d, s);
    (d + (mixed - d) * (a / ar), ar)
}

/// Accumulators of the top-level pass kept between compositions ("checkpoints"): after an edit, the layers
/// below the edited one are not applied again; the pass resumes from the picture the unchanged prefix of the
/// stack produced. A checkpoint is found by a hash chain over the layers from the bottom, so any change to a
/// layer (or one below it) changes every key above it and nothing stale can match.
mod checkpoints {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::Image;

    /// Budget in bytes of float data (`SHARD_CKPT_MB`, default 1024). Anchor images are shared between
    /// checkpoints and counted once: counted per checkpoint, a test pistol's ~30 mask anchors filled the old 384 MB
    /// with the five channels of one composition and evicted the stack before the next edit could resume from it
    /// (hiding the top group recomposed everything).
    fn budget() -> usize {
        static B: OnceLock<usize> = OnceLock::new();
        *B.get_or_init(|| std::env::var("SHARD_CKPT_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(1024) << 20)
    }

    pub type Anchors = Vec<((u64, u32), Arc<Image>)>;

    pub struct Entry {
        pub image: Arc<Image>,
        /// Notes / approximations the layers up to this point produced on this channel.
        pub notes: Vec<String>,
        pub approx: Vec<String>,
        /// Anchor points the layers of the level wrote up to this point.
        pub anchors: Anchors,
        /// Coverage of the isolated group being composed (None outside one).
        pub alpha: Option<Arc<Vec<f32>>>,
        tick: u64,
    }

    #[derive(Default)]
    struct Store {
        map: HashMap<u64, Entry>,
        bytes: usize,
        tick: u64,
        /// Anchor images held by the entries: address -> (entries holding it, bytes).
        anchor_refs: HashMap<usize, (usize, usize)>,
    }

    impl Store {
        fn add(&mut self, e: &Entry) {
            self.bytes += own_size(e);
            for (_, a) in &e.anchors {
                let r = self.anchor_refs.entry(Arc::as_ptr(a) as usize).or_insert((0, a.data.len() * 4));
                if r.0 == 0 {
                    self.bytes += r.1;
                }
                r.0 += 1;
            }
        }

        fn remove(&mut self, e: &Entry) {
            self.bytes -= own_size(e);
            for (_, a) in &e.anchors {
                let k = Arc::as_ptr(a) as usize;
                if let Some(r) = self.anchor_refs.get_mut(&k) {
                    r.0 -= 1;
                    if r.0 == 0 {
                        self.bytes -= r.1;
                        self.anchor_refs.remove(&k);
                    }
                }
            }
        }
    }

    fn store() -> &'static Mutex<Store> {
        static S: OnceLock<Mutex<Store>> = OnceLock::new();
        S.get_or_init(Default::default)
    }

    pub type Hit = (Arc<Image>, Vec<String>, Vec<String>, Anchors, Option<Arc<Vec<f32>>>);

    pub fn get(key: u64) -> Option<Hit> {
        let mut s = store().lock().ok()?;
        s.tick += 1;
        let t = s.tick;
        let e = s.map.get_mut(&key)?;
        e.tick = t;
        Some((e.image.clone(), e.notes.clone(), e.approx.clone(), e.anchors.clone(), e.alpha.clone()))
    }

    /// Bytes of an entry without its anchors (those are counted once in the store).
    fn own_size(e: &Entry) -> usize {
        e.image.data.len() * 4 + e.alpha.as_ref().map_or(0, |a| a.len() * 4)
    }

    pub fn put(
        key: u64,
        image: Arc<Image>,
        notes: Vec<String>,
        approx: Vec<String>,
        anchors: Anchors,
        alpha: Option<Arc<Vec<f32>>>,
    ) {
        // pictures past 2048 x 2048 are not kept: a 4K one (and its 4K anchors) evicted the 1024 checkpoints the
        // next edit resumes from (SHARD_CKPT_MAX_PX raises the cap)
        static MAX_PX: OnceLock<usize> = OnceLock::new();
        let max_px = *MAX_PX.get_or_init(|| std::env::var("SHARD_CKPT_MAX_PX").ok().and_then(|v| v.parse().ok()).unwrap_or(2048 * 2048));
        if image.data.len() * 4 > budget() / 3 || (image.w as usize) * (image.h as usize) > max_px {
            return;
        }
        let Ok(mut s) = store().lock() else { return };
        s.tick += 1;
        let tick = s.tick;
        let entry = Entry { image, notes, approx, anchors, alpha, tick };
        s.add(&entry);
        if let Some(old) = s.map.insert(key, entry) {
            s.remove(&old);
        }
        while s.bytes > budget() {
            let Some((&oldest, _)) = s.map.iter().min_by_key(|(_, e)| e.tick) else { break };
            if let Some(e) = s.map.remove(&oldest) {
                s.remove(&e);
            }
        }
    }

    pub fn clear() {
        if let Ok(mut s) = store().lock() {
            s.map.clear();
            s.bytes = 0;
        }
    }
}

/// Forget the checkpoints kept between compositions.
pub fn clear_checkpoints() {
    checkpoints::clear();
    content_store::clear();
}

/// Hash of every layer of the tree by address, or `None` when checkpoints do not apply to this stack (no
/// identity for the mesh maps, or `SHARD_NO_CHECKPOINT`).
fn layer_hash_map(layers: &[Layer], opts: &Options) -> Option<std::collections::HashMap<usize, u64>> {
    if std::env::var_os("SHARD_NO_CHECKPOINT").is_some()
        || opts.maps.cache_token().is_none()
        || opts.strokes.is_some_and(|s| s.cache_token().is_none())
    {
        return None;
    }
    fn walk(ls: &[Layer], out: &mut std::collections::HashMap<usize, u64>) {
        for l in ls {
            // the hash covers the layer and everything below it (children, content, mask)
            out.insert(l as *const Layer as usize, debug_hash(l));
            walk(&l.children, out);
        }
    }
    let mut map = std::collections::HashMap::new();
    walk(layers, &mut map);
    Some(map)
}

/// Key of the empty accumulator of channel `bit`: everything the result depends on besides the layers.
fn top_level_base(ctx: &Ctx, bit: u32, acc: &Image) -> Option<(u64, bool)> {
    use std::hash::{Hash, Hasher};
    ctx.ck?;
    let maps = ctx.opts.maps.cache_token()?;
    let strokes = ctx.opts.strokes.and_then(|s| s.cache_token()).unwrap_or(0);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (0xC4EC_0002u32, maps, strokes, ctx.w, ctx.h, bit, ctx.opts.allow_approx, ctx.opts.skip_unsupported, acc.n).hash(&mut h);
    // what changes the result besides the layers: the working space, the diagnostic that hides layers by name
    (ctx.opts.colour.key(), std::env::var("SHARD_HIDE_LAYER").unwrap_or_default()).hash(&mut h);
    Some((h.finish(), true))
}

/// The children of a group continue from the accumulator at the group (either straight into it or into a copy
/// that is blended afterwards): their chain starts from the key of the accumulator before the group.
fn group_children_base(ctx: &Ctx, from_default: bool) -> Option<(u64, bool)> {
    use std::hash::{Hash, Hasher};
    ctx.ck?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (ctx.ck_cur, 0x6772_6F75u32 + from_default as u32).hash(&mut h);
    Some((h.finish(), false))
}

/// A list of layers on `acc`, resuming from the highest checkpoint whose layers are all unchanged and leaving
/// new ones behind.
fn apply_layers_chained(layers: &[Layer], bit: u32, acc: &mut Image, ctx: &mut Ctx, base: u64, top: bool) {
    use std::hash::{Hash, Hasher};
    let info = ctx.ck.unwrap();
    let order: Vec<&Layer> = layers.iter().rev().collect();
    let mut chain = Vec::with_capacity(order.len() + 1);
    chain.push(base);
    for l in &order {
        let lh = info.get(&(*l as *const Layer as usize)).copied().unwrap_or_else(|| debug_hash(*l));
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (chain[chain.len() - 1], lh).hash(&mut h);
        chain.push(h.finish());
    }
    let (notes0, approx0, log0) = (ctx.notes.len(), ctx.approx.len(), ctx.anchor_log.len());
    let mut start = 0;
    let t_restore = std::time::Instant::now();
    for i in (1..chain.len()).rev() {
        if let Some((img, n, a, anchors, alpha)) = checkpoints::get(chain[i]) {
            if img.w == acc.w && img.h == acc.h && img.n == acc.n && alpha.is_some() == ctx.alpha.is_some() {
                *acc = (*img).clone();
                if let Some(al) = alpha {
                    ctx.alpha = Some((*al).clone());
                }
                ctx.notes.extend(n);
                ctx.approx.extend(a);
                // the anchor points the skipped layers wrote
                for (key, img) in anchors {
                    set_anchor(ctx, key, img);
                }
                start = i;
                break;
            }
        }
    }
    prof::add(&prof::RESTORE, t_restore);
    let timing = std::env::var_os("SHARD_TRACE_TIMING").is_some();
    if timing && (top || start > 0) {
        eprintln!("[time] bit {bit:2} {} resumes after {start} of {} layers", if top { "stack" } else { "group" }, order.len());
    }
    // SHARD_CKPT_MS: work (ms) between two intermediate checkpoints of a 4 MB picture (bigger ones: longer)
    let unit: f64 = std::env::var("SHARD_CKPT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(25.0);
    let gap = unit * (acc.data.len() as f64 * 4.0 / (4.0 * 1024.0 * 1024.0)).max(1.0);
    let mut last_store = std::time::Instant::now();
    for i in start..order.len() {
        ctx.ck_cur = chain[i];
        apply_layer(order[i], bit, acc, ctx);
        probe_layer(order[i], bit, acc);
        let last = i + 1 == order.len();
        // the finished stack, and the pictures where about `gap` ms of work piled up since the previous one
        // a short top-level stack (groups, usually) keeps every boundary: on a fast channel no `gap` of work piles
        // up, nothing was left behind, and an edit of the top layer recomposed that whole channel
        let boundary = top && order.len() <= 16;
        if (last && top) || boundary || last_store.elapsed().as_secs_f64() * 1000.0 >= gap {
            gpu_sync(acc, ctx);
            // the last value of every anchor point this level wrote so far
            let mut seen = std::collections::HashSet::new();
            let anchors: checkpoints::Anchors = ctx.anchor_log[log0..]
                .iter()
                .rev()
                .filter(|k| seen.insert(**k))
                .filter_map(|k| ctx.anchors.lock().unwrap().get(k).map(|a| (*k, a.clone())))
                .collect();
            let t_ck = std::time::Instant::now();
            checkpoints::put(
                chain[i + 1],
                std::sync::Arc::new(acc.clone()),
                ctx.notes[notes0..].to_vec(),
                ctx.approx[approx0..].to_vec(),
                anchors,
                ctx.alpha.as_ref().map(|a| std::sync::Arc::new(a.clone())),
            );
            prof::add(&prof::CKPT, t_ck);
            last_store = std::time::Instant::now();
        }
    }
    gpu_sync(acc, ctx);
}

/// Layers are stored top-first: apply bottom (last) to top (first).
/// Diagnostic, SHARD_PROBE_LAYERS="u,v": the value of the stack at that texel (fraction of the texture, y down) after
/// every layer, base colour only -- which layer puts a mark somewhere. (A group prints its own children first, on the
/// picture of the group.)
/// A bitmap as a square grey stencil (alpha times luminance), stretched over the stencil's unit square.
pub fn stencil_square(b: &Image) -> Image {
    let side = b.w.max(b.h).clamp(16, 1024);
    let mut data = Vec::with_capacity((side * side) as usize);
    for y in 0..side {
        for x in 0..side {
            let (u, v) = ((x as f32 + 0.5) / side as f32, (y as f32 + 0.5) / side as f32);
            let c = |k: usize| sample(b, u, v, k.min(b.n - 1), b.n);
            let lum = if b.n >= 3 { 0.2126 * c(0) + 0.7152 * c(1) + 0.0722 * c(2) } else { c(0) };
            let alpha = if b.n == 4 || b.n == 2 { c(b.n - 1) } else { 1.0 };
            data.push((lum * alpha).clamp(0.0, 1.0));
        }
    }
    Image { w: side, h: side, n: 1, data }
}

/// Coverage (0 / 1 per texel) of a non-repeating planar projector; `None` when the surface is unknown (the
/// fill then covers everything, as before).
fn planar_footprint(f: &shard_model::Fill, ctx: &Ctx) -> Option<Vec<f32>> {
    let spec = procedural::ProjSpec::of(f);
    let prep = procedural::ProjPrep::new(&spec)?;
    let s = ctx.opts.maps.surface(ctx.w, ctx.h)?;
    let fp: Vec<f32> = (0..(ctx.w * ctx.h) as usize).map(|i| if s.covered[i] && prep.inside(&s, i) { 1.0 } else { 0.0 }).collect();
    if std::env::var_os("SHARD_TRACE_ANCHOR").is_some() {
        eprintln!("[planar] footprint {:.4} of the texture", fp.iter().sum::<f32>() / fp.len().max(1) as f32);
    }
    Some(fp)
}

fn probe_layer(l: &Layer, bit: u32, acc: &Image) {
    static P: std::sync::OnceLock<Option<(f32, f32)>> = std::sync::OnceLock::new();
    let p = P.get_or_init(|| {
        let v = std::env::var("SHARD_PROBE_LAYERS").ok()?;
        let c: Vec<f32> = v.split(',').filter_map(|t| t.trim().parse().ok()).collect();
        (c.len() == 2).then(|| (c[0], c[1]))
    });
    let Some((u, v)) = *p else { return };
    // SHARD_PROBE_BIT=n: probe that channel instead of the base colour (1 = height)
    static PB: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let want = *PB.get_or_init(|| std::env::var("SHARD_PROBE_BIT").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    if bit != want || acc.w == 0 {
        return;
    }
    if want != 0 {
        let (x, y) = (((u * acc.w as f32) as u32).min(acc.w - 1), ((v * acc.h as f32) as u32).min(acc.h - 1));
        let i = ((y * acc.w + x) as usize) * acc.n;
        let maxabs = acc.data.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        let mean = acc.data.iter().sum::<f32>() / acc.data.len().max(1) as f32;
        eprintln!("[probe-layer] bit {want} {}x{} {:<28} -> {:.4}  (mean {mean:.4}, max |x| {maxabs:.4})", acc.w, acc.h, l.name, acc.data[i]);
        return;
    }
    let (x, y) = (((u * acc.w as f32) as u32).min(acc.w - 1), ((v * acc.h as f32) as u32).min(acc.h - 1));
    let i = ((y * acc.w + x) as usize) * acc.n;
    let s = |c: usize| (linear_to_srgb(acc.data[i + c.min(acc.n - 1)].clamp(0.0, 1.0)) * 255.0).round();
    eprintln!("[probe-layer] {}x{} {:<28} -> ({:.0}, {:.0}, {:.0})", acc.w, acc.h, l.name, s(0), s(1), s(2));
}

fn apply_layers(layers: &[Layer], bit: u32, acc: &mut Image, ctx: &mut Ctx) {
    if let Some((base, top)) = ctx.ck_next.take() {
        if ctx.ck.is_some() && !layers.is_empty() {
            return apply_layers_chained(layers, bit, acc, ctx, base, top);
        }
    }
    let timing = std::env::var_os("SHARD_TRACE_TIMING").is_some();
    for l in layers.iter().rev() {
        let t0 = std::time::Instant::now();
        apply_layer(l, bit, acc, ctx);
        probe_layer(l, bit, acc);
        if timing {
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if ms >= 20.0 {
                eprintln!("[time] bit {bit:2} {:>8.0} ms  {}{}", ms, if l.kind == LayerKind::Group { "group " } else { "" }, l.name);
            }
        }
    }
    gpu_sync(acc, ctx);
}

/// Per-pixel scalar (mask) or constant.
#[derive(Clone)]
enum Scalar {
    Const(f32),
    Map(Vec<f32>),
}

impl Scalar {
    fn at(&self, i: usize) -> f32 {
        match self {
            Scalar::Const(v) => *v,
            Scalar::Map(m) => m[i],
        }
    }
}

/// Blend the content of a fill effect (`new`) over the content built by the effects below it (`prev`), with
/// the effect's own blend mode and opacity for this channel, like the effect stack of a Painter layer.
fn stack_effects(prev: (Content, f32), new: (Content, f32), e: &Effect, bit: u32, n: usize) -> (Content, f32) {
    let (mode, eop) = blend_for(&e.blend, bit, false);
    let plain = mode == BlendMode::NORMAL || mode.name() == "Replace";
    if let Content::Covered(s, sc) = &new.0 {
        // the new fill only exists where it covers: elsewhere what is below stays as it was
        let (bi, bc) = match &prev.0 {
            Content::Covered(i, c) => (i.clone(), Some(c.clone())),
            Content::Map(i) => (i.clone(), None),
            Content::Const(v) => (Image::filled(s.w, s.h, v), None),
        };
        let op = (eop * new.1).clamp(0.0, 1.0);
        let mut out = Image { w: s.w, h: s.h, n, data: vec![0.0; sc.len() * n] };
        let mut cover = vec![1.0f32; sc.len()];
        for i in 0..sc.len() {
            let (a, below) = (sc[i] * op, bc.as_ref().map_or(1.0, |c| c[i]));
            let total = below + a - below * a;
            for c in 0..n {
                let (b, v) = (bi.data[i * bi.n + c.min(bi.n - 1)], s.data[i * s.n + c.min(s.n - 1)]);
                let v = if plain { v } else { v + (blend(mode, b, v) - v) * below };
                out.data[i * n + c] = if total > 0.0 { (b * below * (1.0 - a) + v * a) / total } else { v };
            }
            cover[i] = total;
        }
        return (if bc.is_some() { Content::Covered(out, Arc::new(cover)) } else { Content::Map(out) }, prev.1);
    }
    if plain && eop >= 1.0 {
        return new;
    }
    let op = (eop * new.1).clamp(0.0, 1.0);
    let (pop, content) = (prev.1, (prev.0, new.0));
    let mix = |b: f32, s: f32| -> f32 {
        let r = if plain { s } else { blend(mode, b, s) };
        b + (r - b) * op
    };
    let out = match content {
        (Content::Const(b), Content::Const(s)) => {
            Content::Const(b.iter().enumerate().map(|(c, bv)| mix(*bv, s[c.min(s.len() - 1)])).collect())
        }
        (b, s) => {
            let get = |c: &Content, w: usize, h: usize| -> Image {
                match c {
                    Content::Map(i) | Content::Covered(i, _) => i.clone(),
                    Content::Const(v) => {
                        let mut d = Vec::with_capacity(w * h * v.len());
                        for _ in 0..w * h {
                            d.extend_from_slice(v);
                        }
                        Image { w: w as u32, h: h as u32, n: v.len(), data: d }
                    }
                }
            };
            let (w, h) = match (&b, &s) {
                (Content::Map(i) | Content::Covered(i, _), _) | (_, Content::Map(i) | Content::Covered(i, _)) => (i.w as usize, i.h as usize),
                _ => (1, 1),
            };
            let (bi, si) = (get(&b, w, h), get(&s, w, h));
            let nn = n.max(1);
            let mut data = Vec::with_capacity(w * h * nn);
            for i in 0..w * h {
                for c in 0..nn {
                    let bv = bi.data[i * bi.n + c.min(bi.n - 1)];
                    let sv = si.data[i * si.n + c.min(si.n - 1)];
                    data.push(mix(bv, sv));
                }
            }
            Content::Map(Image { w: w as u32, h: h as u32, n: nn, data })
        }
    };
    (out, pop)
}

/// Source pixels for a layer: one constant value per component, or a full image.
#[derive(Clone)]
enum Content {
    Const(Vec<f32>),
    Map(Image),
    /// Painted content: values where strokes went and their coverage (0..1 per texel); elsewhere the layer is
    /// transparent.
    Covered(Image, Arc<Vec<f32>>),
}

/// Bilinear sample of `img` at normalised `(u, v)` (v = 0 at the top row), wrapping, component `c`
/// of `n` requested components (1-component bitmaps replicate; RGB(A) -> 1 takes the mean).
pub(crate) fn sample(img: &Image, u: f32, v: f32, c: usize, n: usize) -> f32 {
    let fx = u.rem_euclid(1.0) * img.w as f32 - 0.5;
    let fy = v.rem_euclid(1.0) * img.h as f32 - 0.5;
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let wrap = |v: f32, m: u32| (v as i32).rem_euclid(m as i32) as u32;
    let (xa, xb) = (wrap(x0, img.w), wrap(x0 + 1.0, img.w));
    let (ya, yb) = (wrap(y0, img.h), wrap(y0 + 1.0, img.h));
    let comp = |x: u32, y: u32| -> f32 {
        let p = img.pixel(x, y);
        if n == 1 {
            if img.n >= 3 {
                (p[0] + p[1] + p[2]) / 3.0
            } else {
                p[0]
            }
        } else if img.n == 1 {
            p[0]
        } else {
            p[c.min(img.n - 1)]
        }
    };
    let top = comp(xa, ya) * (1.0 - tx) + comp(xb, ya) * tx;
    let bot = comp(xa, yb) * (1.0 - tx) + comp(xb, yb) * tx;
    top * (1.0 - ty) + bot * ty
}

/// Bitmap resampled to the compose resolution through the fill's UV transform (UV projection only).
fn can_lay(f: &Fill) -> bool {
    matches!(f.projection, Projection::Uv | Projection::Fill) || (procedural::is_3d(f.projection) && f.projector.is_some())
}

/// A picture laid on the texture as the fill places it: through its projector on the surface, or its UV transform.
fn lay(img: &Image, f: &Fill, n: usize, ctx: &Ctx) -> Image {
    let (w, h) = (ctx.w, ctx.h);
    let xf = procedural::UvXform::new(&f.uv);
    let prep = procedural::ProjPrep::new(&procedural::ProjSpec::of(f));
    let surface = prep.as_ref().and_then(|_| ctx.opts.maps.surface(w, h));
    let same = surface.is_none() && (img.w, img.h) == (w, h) && f.uv == UvTransform::default();
    let mut data = vec![0.0f32; (w * h) as usize * n];
    procedural::par_rows(&mut data, w as usize * n, |y, row| {
        for (x, out) in row.chunks_exact_mut(n).enumerate() {
            let i = y * w as usize + x;
            if same {
                let px = img.pixel(x as u32, y as u32);
                for (c, o) in out.iter_mut().enumerate() {
                    *o = if n == 1 && img.n >= 3 { (px[0] + px[1] + px[2]) / 3.0 } else { px[c.min(img.n - 1)] };
                }
            } else if let (Some(p), Some(s)) = (&prep, surface.as_ref().filter(|s| s.covered[i])) {
                let taps = p.taps(s, i, &xf, img.w, img.h);
                out.iter_mut().enumerate().for_each(|(c, o)| *o = taps.sample(img, c, n));
            } else {
                let (u, v) = xf.map((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                out.iter_mut().enumerate().for_each(|(c, o)| *o = sample(img, u, v, c, n));
            }
        }
    });
    Image { w, h, n, data }
}

/// `space`: the color space chosen for the bitmap. `bit`: the channel it fills ([`MASK_ANCHOR`] for a mask).
fn bitmap_map(f: &Fill, resource: &str, space: Option<&str>, bit: u32, n: usize, name: &str, ctx: &mut Ctx) -> Option<Image> {
    if !can_lay(f) {
        ctx.notes.push(format!("bitmap with {:?} projection on '{name}'", f.projection));
        return None;
    }
    let Some(img) = ctx.opts.bitmaps.bitmap(resource) else {
        ctx.notes.push(format!("bitmap resource not available on '{name}'"));
        return None;
    };
    let mut out = lay(&img, f, n, ctx);
    let stored = ctx.opts.bitmaps.stored(resource);
    let raw = space == Some(shard_color::choice::RAW);
    // a grey picture is no vector: its value goes to the three components as it is
    let space = if bit == 22 && img.n == 1 { Some(shard_color::choice::RAW) } else { space };
    if n >= 3 && img.n >= 3 && (bit == 22 || raw && ctx.opts.colour.settings.engine == shard_color::Engine::Legacy) {
        unpacked_normal(&mut out, stored.depth);
    }
    if is_colour(bit) && n >= 3 {
        ctx.opts.colour.picture(space, resource_name(resource), stored.depth, stored.icc.as_ref().map(|i| &i[..])).apply(&mut out.data, n);
    } else {
        data_space(&mut out, space, bit);
    }
    Some(out)
}

/// The reference software reads a normal picture, and without OpenColorIO any picture taken as raw values, as a vector
/// that never points into the surface (measured: blue stops at 127/255 in 8 bits, 32767/65535 in 16, 0.5..1 in float).
fn unpacked_normal(img: &mut Image, depth: shard_color::Depth) {
    let (low, high) = match depth {
        shard_color::Depth::Int8 => (127.0 / 255.0, 1.0),
        shard_color::Depth::Int16 => (32767.0 / 65535.0, 1.0),
        shard_color::Depth::Float => (0.5, 1.0),
    };
    let n = img.n;
    img.data.chunks_exact_mut(n).for_each(|p| p[2] = p[2].clamp(low, high));
}

/// What a color space choice does to values that are not colors.
fn data_space(img: &mut Image, space: Option<&str>, bit: u32) {
    match space {
        Some(shard_color::choice::DATA_SIGNED) if !is_signed(bit) => img.data.iter_mut().for_each(|v| *v = *v * 2.0 - 1.0),
        // the channel holds green down
        Some(shard_color::choice::NORMAL_GL | shard_color::choice::RAW) if bit == 22 && img.n >= 3 => {
            let n = img.n;
            img.data.chunks_exact_mut(n).for_each(|p| p[1] = 1.0 - p[1]);
        }
        _ => {}
    }
}

/// Channel `bit` of a procedural layer: its graph's output, laid on the texture through the fill's UV transform
/// like a bitmap (the base colour is sRGB-encoded, as a graph holds colours).
fn penumbra_map(f: &Fill, bit: u32, n: usize, name: &str, ctx: &mut Ctx) -> Option<Image> {
    if !can_lay(f) {
        ctx.notes.push(format!("procedural layer with {:?} projection on '{name}'", f.projection));
        return None;
    }
    let g = f.graph.as_ref()?;
    let img = match penumbra::channel_image(g, bit, ctx.opts.maps, ctx.opts.bitmaps)? {
        Ok(img) => img,
        Err(e) => {
            ctx.notes.push(format!("graph of '{name}': {e}"));
            return None;
        }
    };
    let mut out = lay(&img, f, n, ctx);
    if is_colour(bit) && n >= 3 {
        out.data.iter_mut().for_each(|v| *v = v.clamp(0.0, 1.0));
        ctx.opts.colour.decode(shard_color::choice::SRGB).apply(&mut out.data, n);
    }
    Some(out)
}

/// Blend `src` over `dst` with `mode`, scaled by `op`.
fn combine(dst: Scalar, src: &Scalar, mode: BlendMode, op: f32, npx: usize) -> Scalar {
    if let (Scalar::Const(d), Scalar::Const(s)) = (&dst, src) {
        return Scalar::Const(d + (blend(mode, *d, *s) - d) * op);
    }
    let mut out = vec![0.0f32; npx];
    // rows of 1024 when the image is a multiple of that (one serial row otherwise)
    let width = if npx % 1024 == 0 { 1024 } else { npx.max(1) };
    procedural::par_rows(&mut out, width, |y, row| {
        for (x, o) in row.iter_mut().enumerate() {
            let i = y * width + x;
            let d = dst.at(i);
            *o = d + (blend(mode, d, src.at(i)) - d) * op;
        }
    });
    Scalar::Map(out)
}

/// Evaluated masks kept between compositions. Editing a colour or a slider leaves every mask as it was, and
/// evaluating them (generators, strokes, clicks, blurs) is most of what a recomposition costs. An entry is
/// found by a hash of the mask definition and of everything its evaluation reads (see [`persist_key`]);
/// values are kept as 16-bit levels.
mod mask_store {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    /// Budget in bytes of mask data.
    const BUDGET: usize = 384 << 20;

    pub enum Value {
        Const(f32),
        Map(std::sync::Arc<Vec<u16>>),
    }

    pub struct Entry {
        pub value: Value,
        pub notes: Vec<String>,
        pub approx: Vec<String>,
        pub unreliable: bool,
        /// Anchor points the mask writes (uid, values 0..1 in 16 bits).
        pub anchors: Vec<(u64, std::sync::Arc<Vec<u16>>)>,
        tick: u64,
    }

    #[derive(Default)]
    struct Store {
        map: HashMap<u64, Entry>,
        bytes: usize,
        tick: u64,
    }

    fn store() -> &'static Mutex<Store> {
        static S: OnceLock<Mutex<Store>> = OnceLock::new();
        S.get_or_init(Default::default)
    }

    fn size(v: &Value) -> usize {
        match v {
            Value::Const(_) => 8,
            Value::Map(m) => m.len() * 2,
        }
    }

    fn entry_size(e: &Entry) -> usize {
        size(&e.value) + e.anchors.iter().map(|(_, a)| a.len() * 2).sum::<usize>()
    }

    pub type Hit = (Value, Vec<String>, Vec<String>, bool, Vec<(u64, std::sync::Arc<Vec<u16>>)>);

    pub fn get(key: u64) -> Option<Hit> {
        let mut s = store().lock().ok()?;
        s.tick += 1;
        let t = s.tick;
        let e = s.map.get_mut(&key)?;
        e.tick = t;
        let v = match &e.value {
            Value::Const(c) => Value::Const(*c),
            Value::Map(m) => Value::Map(m.clone()),
        };
        Some((v, e.notes.clone(), e.approx.clone(), e.unreliable, e.anchors.clone()))
    }

    pub fn put(
        key: u64,
        value: Value,
        notes: Vec<String>,
        approx: Vec<String>,
        unreliable: bool,
        anchors: Vec<(u64, std::sync::Arc<Vec<u16>>)>,
    ) {
        let Ok(mut s) = store().lock() else { return };
        s.tick += 1;
        let tick = s.tick;
        let entry = Entry { value, notes, approx, unreliable, anchors, tick };
        let add = entry_size(&entry);
        if let Some(old) = s.map.insert(key, entry) {
            s.bytes -= entry_size(&old);
        }
        s.bytes += add;
        while s.bytes > BUDGET {
            let Some((&oldest, _)) = s.map.iter().min_by_key(|(_, e)| e.tick) else { break };
            if let Some(e) = s.map.remove(&oldest) {
                s.bytes -= entry_size(&e);
            }
        }
    }

    /// Drop everything (a project was closed, or after a settings change that alters results).
    pub fn clear() {
        if let Ok(mut s) = store().lock() {
            s.map.clear();
            s.bytes = 0;
        }
    }
}

/// Forget the masks kept between compositions.
pub fn clear_mask_cache() {
    mask_store::clear();
}

/// Hash of a value's `Debug` text without building the string.
fn debug_hash<T: std::fmt::Debug>(v: &T) -> u64 {
    use std::fmt::Write;
    use std::hash::Hasher;
    struct HashWriter(std::collections::hash_map::DefaultHasher);
    impl Write for HashWriter {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.write(s.as_bytes());
            Ok(())
        }
    }
    let mut w = HashWriter(std::collections::hash_map::DefaultHasher::new());
    let _ = write!(w, "{v:?}");
    w.0.finish()
}

/// Anchor points a mask writes and anchor points its references read, in effect order.
fn mask_context(es: &[Effect], writes: &mut Vec<u64>, reads: &mut Vec<u64>) {
    for e in es {
        match &e.kind {
            EffectKind::Anchor { .. } if e.uid != 0 => writes.push(e.uid),
            EffectKind::Fill(f) => {
                for s in &f.sources {
                    if let Source::Reference { target, .. } = s {
                        reads.push(*target);
                    }
                }
            }
            EffectKind::Group { children } => mask_context(children, writes, reads),
            _ => {}
        }
    }
}

/// Hash of every value of an image (anchor points feed the masks that reference them).
fn image_fingerprint(img: &Image) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ ((img.w as u64) << 32 | img.h as u64) ^ img.n as u64;
    for v in &img.data {
        h = (h ^ v.to_bits() as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Key under which the mask of `l` is kept between compositions, with the anchor points it writes; `None` when
/// it cannot be kept (a provider without identity cannot be matched). A mask that references anchor points is
/// keyed by their values too, so it follows the layers that feed them.
fn persist_key(l: &Layer, ctx: &Ctx) -> Option<(u64, Vec<u64>)> {
    use std::hash::{Hash, Hasher};
    let m = l.mask.as_ref().filter(|m| m.enabled && !m.effects.is_empty())?;
    let maps = ctx.opts.maps.cache_token()?;
    let strokes = match ctx.opts.strokes {
        Some(s) => s.cache_token()?,
        None => 0,
    };
    let (mut writes, mut reads) = (Vec::new(), Vec::new());
    mask_context(&m.effects, &mut writes, &mut reads);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (maps, strokes, ctx.w, ctx.h, ctx.opts.allow_approx, ctx.opts.skip_unsupported, ctx.replay_group_decals).hash(&mut h);
    (l.kind == LayerKind::Group).hash(&mut h);
    l.name.hash(&mut h);
    debug_hash(m).hash(&mut h);
    for t in &reads {
        // the lookup the evaluation itself does: the mask-stack anchor, else the content anchor of colour
        let found = {
            let a = ctx.anchors.lock().unwrap();
            a.get(&(*t, MASK_ANCHOR)).or_else(|| a.get(&(*t, 0))).cloned()
        };
        (*t, found.map(|a| image_fingerprint(&a))).hash(&mut h);
    }
    Some((h.finish(), writes))
}

fn scalar_from_store(v: mask_store::Value) -> Scalar {
    match v {
        mask_store::Value::Const(c) => Scalar::Const(c),
        mask_store::Value::Map(m) => Scalar::Map(m.iter().map(|q| *q as f32 / 65535.0).collect()),
    }
}

fn scalar_to_store(s: &Scalar) -> mask_store::Value {
    match s {
        Scalar::Const(c) => mask_store::Value::Const(*c),
        Scalar::Map(m) => mask_store::Value::Map(std::sync::Arc::new(
            m.iter().map(|x| (x.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16).collect(),
        )),
    }
}

/// A group's mask can read an anchor point that sits on the mask of a layer inside the group, which the stack order
/// reaches only after the group's mask.
fn eval_descendant_anchors(l: &Layer, ctx: &mut Ctx) {
    fn holder<'a>(ls: &'a [Layer], uid: u64) -> Option<&'a Layer> {
        ls.iter().find_map(|c| match &c.mask {
            Some(m) if defines_anchor(&m.effects, uid) => Some(c),
            _ => holder(&c.children, uid),
        })
    }
    let Some(m) = l.mask.as_ref().filter(|m| m.enabled && !l.children.is_empty()) else { return };
    let mut reads = Vec::new();
    effect_refs(&m.effects, &mut reads);
    for uid in reads.into_iter().filter(|u| *u != 0) {
        if ctx.anchors.lock().unwrap().contains_key(&(uid, MASK_ANCHOR)) {
            continue;
        }
        if let Some(h) = holder(&l.children, uid) {
            let replay = std::mem::replace(&mut ctx.replay_group_decals, false);
            let _ = mask_value(h, ctx);
            ctx.replay_group_decals = replay;
        }
    }
}

/// Mask of a layer and whether it could be evaluated faithfully.
fn mask_value(l: &Layer, ctx: &mut Ctx) -> (Scalar, bool) {
    eval_descendant_anchors(l, ctx);
    // the replayed variant of a group mask is cached apart from the plain one (addresses are even)
    let key = l as *const Layer as usize + ctx.replay_group_decals as usize;
    let hit = ctx.masks.lock().unwrap().get(&key).cloned();
    if let Some((s, n, a, u)) = hit {
        ctx.notes.extend(n);
        ctx.approx.extend(a);
        return (s, u);
    }
    let persist = if std::env::var_os("SHARD_NO_MASK_CACHE").is_some() { None } else { persist_key(l, ctx) };
    if let Some((pk, _)) = &persist {
        if let Some((value, n, a, u, anchors)) = mask_store::get(*pk) {
            let s = scalar_from_store(value);
            // the anchor points the mask writes are published as its evaluation would have done
            for (uid, vals) in anchors {
                let data: Vec<f32> = vals.iter().map(|q| *q as f32 / 65535.0).collect();
                let img = Arc::new(Image { w: ctx.w, h: ctx.h, n: 1, data });
                set_anchor(ctx, (uid, MASK_ANCHOR), img);
            }
            ctx.notes.extend(n.iter().cloned());
            ctx.approx.extend(a.iter().cloned());
            ctx.masks.lock().unwrap().insert(key, (s.clone(), n, a, u));
            return (s, u);
        }
    }
    let (n0, a0) = (ctx.notes.len(), ctx.approx.len());
    let outer = std::mem::replace(&mut ctx.unreliable, false);
    let v = mask_value_uncached(l, ctx);
    let unreliable = std::mem::replace(&mut ctx.unreliable, outer);
    let (n, a) = (ctx.notes[n0..].to_vec(), ctx.approx[a0..].to_vec());
    if let Some((pk, writes)) = persist {
        let anchors: Vec<(u64, std::sync::Arc<Vec<u16>>)> = writes
            .iter()
            .filter_map(|uid| {
                let img = ctx.anchors.lock().unwrap().get(&(*uid, MASK_ANCHOR)).cloned()?;
                let q = img.data.iter().map(|x| (x.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16).collect();
                Some((*uid, std::sync::Arc::new(q)))
            })
            .collect();
        mask_store::put(pk, scalar_to_store(&v), n.clone(), a.clone(), unreliable, anchors);
    }
    ctx.masks.lock().unwrap().insert(key, (v.clone(), n, a, unreliable));
    (v, unreliable)
}

fn mask_value_uncached(l: &Layer, ctx: &mut Ctx) -> Scalar {
    let Some(m) = &l.mask else { return Scalar::Const(1.0) };
    if !m.enabled {
        return Scalar::Const(1.0);
    }
    let npx = (ctx.w * ctx.h) as usize;
    let base = if m.initial != 0 { 1.0 } else { 0.0 };
    mask_effects(&m.effects, Scalar::Const(base), l, ctx, npx)
}

/// Diagnostic (`SHARD_TRACE_TIMING`): prints how long one mask effect took when it is dropped.
struct EffectTimer {
    start: std::time::Instant,
    name: String,
}

impl Drop for EffectTimer {
    fn drop(&mut self) {
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        if ms >= 4.0 {
            eprintln!("[time]       mask effect {:>7.1} ms  {}", ms, self.name);
        }
    }
}

/// Evaluate mask effects in order on top of `v`; groups are evaluated in place (their children in order).
fn mask_effects(effects: &[Effect], mut v: Scalar, l: &Layer, ctx: &mut Ctx, npx: usize) -> Scalar {
    let timing = std::env::var_os("SHARD_TRACE_TIMING").is_some();
    for e in effects {
        if !e.visible {
            continue;
        }
        let t_eff = std::time::Instant::now();
        let _guard = timing.then(|| EffectTimer { start: t_eff, name: format!("{} / {}", l.name, effect_name(&e.kind)) });
        let (mode, eop) = e.blend.first().map(|b| (b.mode, b.opacity)).unwrap_or((BlendMode::NORMAL, 1.0));
        match &e.kind {
            EffectKind::Fill(f) => {
                // the last source of the fill wins, like the content of a fill layer
                let mut src: Option<(Scalar, f32)> = None;
                for s in &f.sources {
                    match s {
                        Source::Uniform { color: Some(c), opacity, .. } => {
                            // experiment SHARD_MASK_UNIFORM_SRGB=1: the stored value read as linear and encoded
                            let v = if std::env::var_os("SHARD_MASK_UNIFORM_SRGB").is_some() { linear_to_srgb(c[0]) } else { c[0] };
                            src = Some((Scalar::Const(v), *opacity))
                        }
                        Source::Bitmap { resource: Some(r), opacity, space, .. } => {
                            if let Some(img) = bitmap_map(f, r, space.as_deref(), MASK_ANCHOR, 1, &l.name, ctx) {
                                src = Some((Scalar::Map(img.data), *opacity));
                            }
                        }
                        Source::Reference { target, opacity, levels: ref_levels, .. } => {
                            let found = {
                                let a = ctx.anchors.lock().unwrap();
                                a.get(&(*target, MASK_ANCHOR)).or_else(|| a.get(&(*target, 0))).cloned()
                            };
                            if std::env::var_os("SHARD_TRACE_ANCHOR").is_some() {
                                eprintln!(
                                    "[anchor] '{}' reads {target}: {}",
                                    l.name,
                                    match &found {
                                        Some(i) => format!("mean {:.3}", i.data.iter().sum::<f32>() / i.data.len().max(1) as f32),
                                        None => "missing".into(),
                                    }
                                );
                            }
                            match found {
                                Some(img) => {
                                    let lv = ref_levels.as_ref().filter(|_| std::env::var_os("SHARD_NO_REF_LEVELS").is_none());
                                    let vals: Vec<f32> = img
                                        .data
                                        .chunks_exact(img.n)
                                        .map(|p| p.iter().sum::<f32>() / img.n as f32)
                                        .map(|x| lv.map_or(x, |l| l.apply(x, 0)))
                                        .collect();
                                    src = Some((Scalar::Map(vals), *opacity));
                                }
                                None if *target == 0 && std::env::var("SHARD_REF_ZERO").is_ok() => {
                                    // a reference with no anchor chosen (experiment: white / black)
                                    let v = if std::env::var("SHARD_REF_ZERO").as_deref() == Ok("black") { 0.0 } else { 1.0 };
                                    src = Some((Scalar::Const(v), *opacity));
                                }
                                None => {
                                    ctx.unreliable = true;
                                    ctx.notes.push(format!("reference to an unknown anchor on '{}'", l.name));
                                }
                            }
                        }
                        Source::Procedural { procedural, opacity, .. } => {
                            let t0 = std::time::Instant::now();
                            let gen = if let Some(values) = native::generate(procedural, ctx.w, ctx.h) {
                                let values = lay(&Image { w: ctx.w, h: ctx.h, n: 1, data: values }, f, 1, ctx).data;
                                Some(procedural::Generated { values, approx: String::new() })
                            } else if ctx.opts.allow_approx {
                                procedural::generate_scaled(procedural, ctx.w, ctx.h, ctx.opts.maps, &f.uv, &procedural::ProjSpec::of(f))
                            } else {
                                None
                            };
                            if std::env::var_os("SHARD_TRACE").is_some() {
                                eprintln!("[mask gen] {} {}x{}: {:?}", procedural.graph_name().unwrap_or("?"), ctx.w, ctx.h, t0.elapsed());
                            }
                            match gen {
                                Some(g) => {
                                    if !g.approx.is_empty() {
                                        ctx.approx.push(g.approx);
                                    }
                                    src = Some((Scalar::Map(g.values), *opacity));
                                }
                                None => {
                                    ctx.unreliable = true;
                                    ctx.notes.push(format!(
                                        "procedural {} on '{}'",
                                        procedural.graph_name().unwrap_or("?"),
                                        l.name
                                    ))
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // A planar projection that does not repeat covers only its projector's box: outside it the fill
                // leaves the mask alone (a test pistol's serial-number mask is a white planar fill the size of the
                // engraving; read as white everywhere it lit the whole metal group through a Lighten reference).
                let footprint = match (&src, f.projection, f.projector) {
                    (Some(_), Projection::Planar, Some(pr)) if pr.wrap == 0 && std::env::var_os("SHARD_PLANAR_EVERYWHERE").is_none() => {
                        planar_footprint(f, ctx)
                    }
                    _ => None,
                };
                match src {
                    Some((s, sop)) if footprint.is_some() => {
                        let fp = footprint.unwrap();
                        let before = v.clone();
                        let after = combine(v, &s, mode, (eop * sop).clamp(0.0, 1.0), npx);
                        v = Scalar::Map((0..npx).map(|i| before.at(i) + (after.at(i) - before.at(i)) * fp[i]).collect());
                    }
                    Some((s, sop)) => v = combine(v, &s, mode, (eop * sop).clamp(0.0, 1.0), npx),
                    None => {
                        ctx.unreliable = true;
                        if !f.sources.iter().any(|s| matches!(s, Source::Procedural { .. })) {
                            ctx.notes.push(format!("mask fill with non-uniform source on '{}'", l.name));
                        }
                    }
                }
            }
            EffectKind::Filter { procedural: Some(p) } => {
                let mut buf = match v {
                    Scalar::Const(c) => vec![c; npx],
                    Scalar::Map(m) => m,
                };
                // A filter effect blends its result over the mask with its own mode and opacity (a test pistol's
                // `Cutline` bevel is in Screen: read as a replacement, the bevel of a line under its threshold
                // erased the line). Replace, or Normal at full opacity, is the plain result.
                // SHARD_MASK_FILTER_REPLACE=1: the old reading.
                let blended = !(mode.name() == "Replace" || (mode == BlendMode::NORMAL && eop >= 1.0))
                    && std::env::var_os("SHARD_MASK_FILTER_REPLACE").is_none();
                let before = blended.then(|| buf.clone());
                let t0 = std::time::Instant::now();
                let own = native::apply(p, &mut buf, 1, ctx.w, ctx.h);
                let is_own = own.is_some();
                let mut done = if own.is_some() { own } else if ctx.opts.allow_approx { procedural::filter(p, &mut buf, ctx.w, ctx.h) } else { None };
                // A filter without a native version (bevel_smooth, blur_slope...) runs in the Substance engine on the
                // mask, at the largest size it renders, resampled back (a test pistol's `Cutline` bevel was dropped and
                // the frame lost its raised parting line). SHARD_NO_MASK_ORACLE=1 keeps ignoring them.
                if done.is_none()
                    && ctx.opts.allow_approx
                    && std::env::var_os("SHARD_NO_ORACLE").is_none()
                    && std::env::var_os("SHARD_NO_MASK_ORACLE").is_none()
                {
                    if let Some((rw, rh)) = procedural::render_size(p, ctx.w, ctx.h) {
                        let (w, h) = (ctx.w as usize, ctx.h as usize);
                        let input = if (rw, rh) == (ctx.w, ctx.h) {
                            buf.clone()
                        } else {
                            procedural::resample_map(&buf, w, h, rw as usize, rh as usize)
                        };
                        let fed = Image { w: rw, h: rh, n: 1, data: input };
                        if let Some(r) = ctx.opts.maps.render_graph(p, None, rw, rh, Some(&fed)) {
                            let grey: Vec<f32> = r.data.chunks_exact(r.n).map(|px| px[0]).collect();
                            buf = if (r.w, r.h) == (ctx.w, ctx.h) {
                                grey
                            } else {
                                procedural::resample_map(&grey, r.w as usize, r.h as usize, w, h)
                            };
                            done = Some(format!("mask filter {}: Substance engine at {rw}x{rh}", p.graph_name().unwrap_or("?")));
                        }
                    }
                }
                if std::env::var_os("SHARD_TRACE").is_some() {
                    eprintln!("[mask filter] {} {}x{}: {:?} ({})", p.graph_name().unwrap_or("?"), ctx.w, ctx.h, t0.elapsed(), done.as_deref().unwrap_or("not evaluated"));
                }
                let evaluated = done.is_some();
                match done {
                    Some(_) if is_own => {}
                    Some(d) => ctx.approx.push(d),
                    None => {
                        ctx.unreliable = true;
                        let msg = format!("mask filter {} on '{}'", p.graph_name().unwrap_or("?"), l.name);
                        if ctx.opts.allow_approx {
                            ctx.approx.push(format!("ignored {msg}"));
                        } else {
                            ctx.notes.push(msg);
                        }
                    }
                }
                v = match before {
                    Some(b) if evaluated => combine(Scalar::Map(b), &Scalar::Map(buf), mode, eop.clamp(0.0, 1.0), npx),
                    _ => Scalar::Map(buf),
                };
            }
            EffectKind::Group { children } => {
                // A group blended with a mode of its own is a canvas of its own: its content (the clicks and
                // strokes of a polygon-fill selection) works on the neutral value of the mode and the result is
                // blended over what is below. A `Multiply` group restricts a generator to what the clicks keep
                // and carves it where they are black; white clicks leave it as it is (Hull `Dirt 1`: the clicks
                // read as writes of 1 made it +9.5 base colour of error).
                let neutral = match mode.name() {
                    "Multiply" => Some(1.0),
                    "LinearDodge" | "Subtract" | "Screen" => Some(0.0),
                    _ => None,
                };
                match neutral {
                    Some(n) if !legacy_clicks() => {
                        let canvas = mask_effects(children, Scalar::Const(n), l, ctx, npx);
                        v = combine(v, &canvas, mode, eop.clamp(0.0, 1.0), npx);
                    }
                    _ => v = mask_effects(children, v, l, ctx, npx),
                }
            }
            EffectKind::Anchor { .. } => {
                if e.uid != 0 {
                    let data: Vec<f32> = match &v {
                        Scalar::Const(c) => vec![*c; npx],
                        Scalar::Map(m) => m.clone(),
                    };
                    if std::env::var_os("SHARD_TRACE_ANCHOR").is_some() {
                        let mean = data.iter().sum::<f32>() / data.len().max(1) as f32;
                        eprintln!("[anchor] mask anchor {} on '{}': mean {mean:.3}", e.uid, l.name);
                        // SHARD_TRACE_ANCHOR=DIR: also the anchor as DIR/anchor_<uid>.pgm
                        let dir = std::path::PathBuf::from(std::env::var_os("SHARD_TRACE_ANCHOR").unwrap());
                        if dir.is_dir() {
                            let mut b = format!("P5\n{} {}\n255\n", ctx.w, ctx.h).into_bytes();
                            b.extend(data.iter().map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8));
                            let _ = std::fs::write(dir.join(format!("anchor_{}.pgm", e.uid)), b);
                        }
                    }
                    let img = Arc::new(Image { w: ctx.w, h: ctx.h, n: 1, data });
                    set_anchor(ctx, (e.uid, MASK_ANCHOR), img);
                }
            }
            EffectKind::Levels(lv) => {
                v = match v {
                    Scalar::Const(c) => Scalar::Const(lv.apply(c, 0).clamp(0.0, 1.0)),
                    Scalar::Map(mut m) => {
                        m.iter_mut().for_each(|x| *x = lv.apply(*x, 0).clamp(0.0, 1.0));
                        Scalar::Map(m)
                    }
                };
            }
            EffectKind::Paint(a) | EffectKind::Eraser(a) | EffectKind::Smudge(a) if a.is_blank() => {}
            EffectKind::Smudge(a) if a.pull.is_some() && ctx.opts.strokes.is_some() => {
                let mut plane = Image { w: ctx.w, h: ctx.h, n: 1, data: (0..npx).map(|i| v.at(i)).collect() };
                pull_over(a, ctx, &mut plane, None, None);
                v = Scalar::Map(plane.data);
            }
            EffectKind::Paint(a) | EffectKind::Eraser(a) if ctx.opts.allow_approx && ctx.opts.strokes.is_some() => {
                if !a.strokes.is_empty() {
                    let raster = ctx.opts.strokes.unwrap();
                    let mut buf = match v {
                        Scalar::Const(c) => vec![c; npx],
                        Scalar::Map(m) => m,
                    };
                    let value = a
                        .color
                        .iter()
                        .find_map(|s| match s {
                            Source::Uniform { color: Some(c), .. } => Some(c[0]),
                            _ => None,
                        })
                        .unwrap_or(1.0);
                    let revert = match e.kind {
                        EffectKind::Eraser(_) if std::env::var_os("SHARD_ERASER_BLACK").is_some() => Some(0.0),
                        EffectKind::Eraser(_) => {
                            Some(l.mask.as_ref().map(|m| if m.initial != 0 { 1.0 } else { 0.0 }).unwrap_or(0.0))
                        }
                        _ => None,
                    };
                    if std::env::var_os("SHARD_TRACE_STROKES").is_some() {
                        eprintln!("[paint] layer '{}' mask action: {} strokes, value {:.2}, opacity {:.2}", l.name, a.strokes.len(), value, a.opacity);
                    }
                    let stencil_img = match &a.stencil {
                        Some(Stencil::Procedural(p)) => ctx.opts.maps.render_graph(p, None, 512, 512, None),
                        Some(Stencil::Bitmap { resource: Some(r) }) => ctx.opts.bitmaps.bitmap(r).map(|b| Arc::new(stencil_square(&b))),
                        _ => None,
                    };
                    // the alpha of a textured brush (its graph rendered once; the plain round brush is analytic)
                    let shape_img = brush_shape(&a.brush, ctx);
                    if std::env::var_os("SHARD_TRACE_STROKES").is_some() {
                        eprintln!(
                            "[paint] brush graph {:?} size {:.4} spacing {:.2} flow {:.2}: alpha image {}",
                            a.brush.shape.as_ref().and_then(|p| p.graph_name()),
                            a.brush.size,
                            a.brush.spacing,
                            a.brush.flow,
                            shape_img.as_ref().map(|i| format!("{}x{}x{}", i.w, i.h, i.n)).unwrap_or_else(|| "none".into())
                        );
                    }
                    raster.paint(a, &mut buf, ctx.w, ctx.h, value, revert, stencil_img.as_deref(), shape_img.as_deref());
                    ctx.approx.push(format!("{} painted strokes replayed on '{}'", a.strokes.len(), l.name));
                    v = Scalar::Map(buf);
                }
            }
            // SHARD_GROUP_DECALS=visible: the old behaviour, a group whose whole mask is polygon-fill clicks is
            // shown everywhere. By default the clicks are replayed (see `apply_layer` for the channels where a
            // passthrough group ignores them).
            EffectKind::Decal(_)
                if l.kind == LayerKind::Group
                    && (!ctx.replay_group_decals || std::env::var("SHARD_GROUP_DECALS").ok().as_deref() == Some("visible"))
                    && l.mask.as_ref().is_some_and(|m| !has_generators(&m.effects) && legacy_clicks()) =>
            {
                ctx.approx.push(format!("decal-only mask of group '{}' treated as fully visible", l.name));
                if matches!(&v, Scalar::Const(c) if *c == 0.0) {
                    v = Scalar::Const(1.0);
                }
            }
            // experiment: SHARD_NO_DECALS=1 skips every polygon-fill effect of masks
            EffectKind::Decal(_) if std::env::var_os("SHARD_NO_DECALS").is_some() => {}
            EffectKind::Decal(hits) if ctx.opts.allow_approx && ctx.opts.strokes.is_some() => {
                if !hits.is_empty() {
                    let raster = ctx.opts.strokes.unwrap();
                    let mut buf = match v {
                        Scalar::Const(c) => vec![c; npx],
                        Scalar::Map(m) => m,
                    };
                    // A group whose whole mask is selections starts fully shown: its clicks carve parts
                    // out (black) rather than build it up -- the frame of a test screen is never clicked
                    // yet shows the group in Painter.
                    // (a group whose clicks are all white is a selection: it starts black and shows only
                    // where clicked, like a test screen's polymer layer over its keys)
                    let mixed = hits.iter().any(|h| h.color[0] <= 0.5);
                    let value = hits[0].color[0];
                    // SHARD_DECAL_BLACK_HITS=ignore|<n>: diagnostic variants of the black clicks
                    let kept: Vec<shard_model::DecalHit>;
                    // Clicks at exactly (0.5, 0.5) are not selections the user made (a test screen's `Metal` group
                    // has 26 of them; ignoring them is what makes the screen and the keys match the export);
                    // SHARD_DECAL_BLACK_HITS=all replays them.
                    // A click at the exact centre of the view (0.5, 0.5) is not a selection of white: in the Painter
                    // export of an interior set the chunks those clicks reach are black whatever colour the click
                    // carries (corr 0.15 -> 0.67 on the `Vehicle_Interior` mask), so they act as an eraser.
                    // SHARD_CENTER_CLICKS=ignore|asis selects the old behaviours (a test screen's `Metal` group was
                    // tuned with the centre clicks left out).
                    let centred = |h: &shard_model::DecalHit| {
                        (legacy_clicks() || h.rect.is_none())
                            && (h.position[0] - 0.5).abs() < 1e-3
                            && (h.position[1] - 0.5).abs() < 1e-3
                    };
                    let erased: Vec<shard_model::DecalHit>;
                    let hits: &[shard_model::DecalHit] = match std::env::var("SHARD_CENTER_CLICKS").ok().as_deref() {
                        Some("asis") => hits,
                        Some("ignore") => {
                            erased = hits.iter().filter(|h| !centred(h)).cloned().collect();
                            &erased
                        }
                        _ => {
                            erased = hits
                                .iter()
                                .map(|h| {
                                    let mut h = h.clone();
                                    if centred(&h) {
                                        h.color = [0.0; 3];
                                    }
                                    h
                                })
                                .collect();
                            &erased
                        }
                    };
                    // SHARD_DECAL_BLACK_HITS=ignore|inview|nocenter|both|whiteonly_inview|all: diagnostic filters
                    let hits: &[shard_model::DecalHit] = match std::env::var("SHARD_DECAL_BLACK_HITS").ok().as_deref() {
                        Some("all") => hits,
                        Some("ignore") => {
                            kept = hits.iter().filter(|h| h.color[0] > 0.5).cloned().collect();
                            &kept
                        }
                        Some(mode @ ("inview" | "nocenter" | "both" | "whiteonly_inview")) => {
                            let inview = |h: &shard_model::DecalHit| (0.0..=1.0).contains(&h.position[0]) && (0.0..=1.0).contains(&h.position[1]);
                            let center = |h: &shard_model::DecalHit| (h.position[0] - 0.5).abs() < 1e-3 && (h.position[1] - 0.5).abs() < 1e-3;
                            kept = hits
                                .iter()
                                .filter(|h| match mode {
                                    "inview" => inview(h),
                                    "nocenter" => !center(h),
                                    "both" => inview(h) && !center(h),
                                    _ => inview(h) || h.color[0] > 0.5,
                                })
                                .cloned()
                                .collect();
                            &kept
                        }
                        _ => hits,
                    };
                    // a group of mixed clicks starts fully shown (see above)
                    if l.kind == LayerKind::Group
                        && mixed
                        && legacy_clicks()
                        && std::env::var_os("SHARD_GROUP_DECAL_BLACK").is_none()
                    {
                        let untouched = matches!(&buf[..], b if b.iter().all(|x| *x == 0.0));
                        if untouched {
                            buf.iter_mut().for_each(|x| *x = 1.0);
                        }
                    }
                    if raster.decal(hits, &mut buf, ctx.w, ctx.h, value) {
                        ctx.approx.push(format!("{} decal / polygon-fill hits replayed on '{}'", hits.len(), l.name));
                    } else {
                        ctx.unreliable = true;
                    }
                    v = Scalar::Map(buf);
                }
            }
            other => {
                // hand-painted strokes, decals, levels... are not evaluated; approximate mode ignores
                // the effect instead of dropping the whole layer
                ctx.unreliable = true;
                let msg = format!("mask effect {:?} on '{}'", effect_name(other), l.name);
                if ctx.opts.allow_approx {
                    ctx.approx.push(format!("ignored {msg}"));
                } else {
                    ctx.notes.push(msg);
                }
            }
        }
        // SHARD_TRACE_MASK=<layer name>: the mask of that layer after every effect (mean, max)
        if std::env::var("SHARD_TRACE_MASK").is_ok_and(|n| n == l.name) {
            let (mean, max) = match &v {
                Scalar::Const(c) => (*c, *c),
                Scalar::Map(m) => (m.iter().sum::<f32>() / m.len().max(1) as f32, m.iter().fold(f32::MIN, |a, b| a.max(*b))),
            };
            eprintln!("[mask trace] '{}' after {} {}: mean {mean:.4} max {max:.3}", l.name, effect_name(&e.kind), e.uid);
            // SHARD_TRACE_MASK_DIR=DIR: the mask after each effect as DIR/mask.pgm (the last one stays)
            if let Some(dir) = std::env::var_os("SHARD_TRACE_MASK_DIR") {
                let mut b = format!("P5\n{} {}\n255\n", ctx.w, ctx.h).into_bytes();
                b.extend((0..npx).map(|i| (v.at(i).clamp(0.0, 1.0) * 255.0).round() as u8));
                let _ = std::fs::write(std::path::Path::new(&dir).join("mask.pgm"), b);
            }
        }
    }
    v
}

/// Does a mask contain something that generates coverage on its own (fills, filters)? Decals,
/// strokes, levels, groups and anchors do not.
fn has_generators(es: &[Effect]) -> bool {
    es.iter().any(|e| match &e.kind {
        EffectKind::Fill(_) | EffectKind::Filter { .. } => true,
        EffectKind::Group { children } => has_generators(children),
        _ => false,
    })
}

/// The click masks of groups follow Painter: the mask starts at `maskInitial`, every click (a point or a
/// `DataDecalHitRect` marquee) selects its chunk (white) or erases it (black), on every channel the group blends.
/// A scope glass group whose mask was 12 clicks tinted the whole turret blue under the older approximations
/// (a mixed group started shown, its clicks were not replayed on the channels it blends by default, marquees
/// were read as clicks at the centre of the view); Test screen ladder, base colour of the whole set 2.0 -> 1.5.
/// `SHARD_GROUP_CLICKS_LEGACY=1` brings those approximations back.
fn legacy_clicks() -> bool {
    static LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LEGACY.get_or_init(|| std::env::var_os("SHARD_GROUP_CLICKS_LEGACY").is_some())
}

/// `(has white clicks, has black clicks)` of the polygon-fill effects in `es`.
fn decal_colors(es: &[Effect]) -> (bool, bool) {
    let mut r = (false, false);
    for e in es {
        match &e.kind {
            EffectKind::Decal(h) => {
                r.0 |= h.iter().any(|x| x.color[0] > 0.5);
                r.1 |= h.iter().any(|x| x.color[0] <= 0.5);
            }
            EffectKind::Group { children } => {
                let c = decal_colors(children);
                r = (r.0 || c.0, r.1 || c.1);
            }
            _ => {}
        }
    }
    r
}

fn effect_name(k: &EffectKind) -> &'static str {
    match k {
        EffectKind::Fill(_) => "fill",
        EffectKind::Paint(_) => "paint",
        EffectKind::Eraser(_) => "eraser",
        EffectKind::Smudge(_) => "smudge",
        EffectKind::Group { .. } => "group",
        EffectKind::Filter { .. } => "filter",
        EffectKind::Levels(_) => "levels",
        EffectKind::Anchor { .. } => "anchor",
        EffectKind::Decal(_) => "decal",
        EffectKind::Other(_) => "other",
    }
}

/// Channel `bit` of a material graph evaluated by the external renderer, through the fill's UV transform.
/// Colour channels come out sRGB-encoded and are linearised like the app's own colour pipeline.
fn rendered_content(
    p: &shard_model::Procedural,
    bit: u32,
    n: usize,
    ctx: &Ctx,
    uv: &shard_model::UvTransform,
    spec: &procedural::ProjSpec,
) -> Option<Image> {
    let trace = std::env::var_os("SHARD_TRACE_RENDER").is_some();
    let Some((output, space)) = procedural_output_for(p, bit) else {
        if trace {
            eprintln!("[render] {}: no output for channel {bit}", p.graph_name().unwrap_or("?"));
        }
        return None;
    };
    let Some((rw, rh)) = procedural::render_size(p, ctx.w, ctx.h) else {
        if trace {
            eprintln!("[render] {}: size {:?} not renderable ({}x{})", p.graph_name().unwrap_or("?"), p.resolution, ctx.w, ctx.h);
        }
        return None;
    };
    let t_render = std::time::Instant::now();
    let Some(img) = ctx.opts.maps.render_graph(p, Some(output), rw, rh, None) else {
        if trace {
            eprintln!("[render] {}: render of '{output}' at {rw}x{rh} failed or unavailable", p.graph_name().unwrap_or("?"));
        }
        return None;
    };
    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
        eprintln!("[time]     render_graph {} {:?}", p.graph_name().unwrap_or("?"), t_render.elapsed());
    }
    if trace {
        let vals: Vec<f32> = img.data.iter().step_by(img.n).copied().collect();
        let mean = vals.iter().sum::<f32>() / vals.len().max(1) as f32;
        let (lo, hi) = vals.iter().fold((f32::MAX, f32::MIN), |(a, b), v| (a.min(*v), b.max(*v)));
        eprintln!(
            "[render] {} '{output}' bit {bit}: {}x{} mean {:.3} range {:.3}..{:.3}",
            p.graph_name().unwrap_or("?"),
            img.w,
            img.h,
            mean,
            lo,
            hi
        );
    }
    let xf = procedural::UvXform::new(uv);
    // Every graph output a colour channel takes is sRGB-encoded, the pattern ones too (`bnw_spots_2` overlaid on the
    // An interior set's `Dirt`: the darkening matches Painter's to 0.3 levels, base colour 2.4 -> 2.1 and another test project
    // 16.1 -> 15.9; the earlier "pattern outputs are linear" rule was measured while other faults hid this).
    // SHARD_PROC_SRGB_ALL=0: only outputs named like colour are decoded; SHARD_PROC_LINEAR=name,name|* forces linear.
    let colour_output = {
        let id = output.to_ascii_lowercase();
        ["basecolor", "base_color", "base color", "diffuse", "albedo", "color", "emissive", "emission"]
            .iter()
            .any(|k| id.contains(k))
    };
    let linear_graph = std::env::var("SHARD_PROC_LINEAR")
        .is_ok_and(|v| v.split(',').any(|n| n == "*" || Some(n) == p.graph_name()))
        || (!colour_output && std::env::var("SHARD_PROC_SRGB_ALL").is_ok_and(|v| v == "0"));
    let colour = is_colour(bit) && n >= 3 && !linear_graph;
    let surface = if (spec.projector.is_some()
        && procedural::is_3d(spec.kind)
        && std::env::var_os("SHARD_NO_PROJECTOR").is_none())
        || (spec.kind == Projection::Triplanar && std::env::var_os("SHARD_TRIPLANAR").is_some())
    {
        ctx.opts.maps.surface(ctx.w, ctx.h)
    } else {
        None
    };
    // a prepared projector turns every surface texel into its texture taps once; all components share them
    let prep = surface.as_ref().and_then(|_| procedural::ProjPrep::new(spec));
    // the UV lookups read the mip level matching their footprint (see `procedural::mip_for`)
    let uv_img = procedural::mip_for(img.clone(), &xf, ctx.w);
    let (w, h) = (ctx.w as usize, ctx.h as usize);
    let mut data = vec![0.0f32; w * h * n];
    procedural::par_rows(&mut data, w * n, |y, row| {
        for x in 0..w {
            let ti = y * w + x;
            let out = &mut row[x * n..(x + 1) * n];
            match &surface {
                Some(sf) if sf.covered[ti] => match &prep {
                    Some(pr) => {
                        let taps = pr.taps(sf, ti, &xf, img.w, img.h);
                        for (c, o) in out.iter_mut().enumerate() {
                            *o = taps.sample(&img, c, n);
                        }
                    }
                    None => {
                        for (c, o) in out.iter_mut().enumerate() {
                            *o = procedural::triplanar_sample(&img, c, n, sf, ti, &xf);
                        }
                    }
                },
                _ => {
                    let (u, v) = xf.map((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                    for (c, o) in out.iter_mut().enumerate() {
                        *o = sample(&uv_img, u, v, c, n);
                    }
                }
            }
        }
    });
    let mut img = Image { w: ctx.w, h: ctx.h, n, data };
    if colour {
        let space = space.map_or_else(|| ctx.opts.colour.procedural_space(), str::to_string);
        img.data.iter_mut().for_each(|v| *v = v.clamp(0.0, 1.0));
        ctx.opts.colour.decode(&space).apply(&mut img.data, n);
    } else {
        data_space(&mut img, space, bit);
    }
    Some(img)
}

/// Identifier of the graph output that feeds channel `bit` (a material graph has one per channel).
fn procedural_output_for(p: &shard_model::Procedural, bit: u32) -> Option<(&str, Option<&str>)> {
    p.outputs.iter().find(|o| o.channels.contains(bit)).map(|o| (o.id.as_str(), o.space.as_deref().filter(|s| !s.is_empty())))
}

/// What the layer content writes to channel `bit` (None = channel untouched) and its opacity.
fn content_value(l: &Layer, bit: u32, n: usize, acc: &Image, ctx: &mut Ctx) -> Option<(Content, f32)> {
    let mut result: Option<(Content, f32)> = None;
    fn walk(
        effects: &[Effect],
        bit: u32,
        n: usize,
        name: &str,
        acc: &Image,
        ctx: &mut Ctx,
        filter_layer: bool,
        result: &mut Option<(Content, f32)>,
    ) {
        // a filter over painted content processes the values and keeps the coverage (put back once it is done)
        let mut painted: Option<Arc<Vec<f32>>> = None;
        let rewrap = |result: &mut Option<(Content, f32)>, painted: &mut Option<Arc<Vec<f32>>>| {
            if let Some(cov) = painted.take() {
                if let Some((Content::Map(img), op)) = result.take() {
                    *result = Some((Content::Covered(img, cov), op));
                }
            }
        };
        for e in effects {
            rewrap(result, &mut painted);
            if !e.visible {
                continue;
            }
            if matches!(e.kind, EffectKind::Filter { .. }) && matches!(result, Some((Content::Covered(..), _))) {
                if let Some((Content::Covered(img, cov), op)) = result.take() {
                    painted = Some(cov);
                    *result = Some((Content::Map(img), op));
                }
            }
            match &e.kind {
                EffectKind::Fill(f) => {
                    // the content built below this fill; the fill writes its own and is blended over it
                    let below = result.take();
                    for s in &f.sources {
                        let written = result.take();
                        match s {
                            Source::Uniform { channels, color, opacity } if channels.contains(bit) => {
                                if let Some(c) = color {
                                    let v: Vec<f32> = if n == 3 { c.to_vec() } else { vec![c[0]] };
                                    *result = Some((Content::Const(v), *opacity));
                                }
                            }
                            Source::Bitmap { channels, resource: Some(r), opacity, space } if channels.contains(bit) => {
                                if let Some(img) = bitmap_map(f, r, space.as_deref(), bit, n, name, ctx) {
                                    *result = Some((Content::Map(img), *opacity));
                                }
                            }
                            Source::Reference { channels, opacity, target, levels } if channels.contains(bit) => {
                                let lv = levels.as_ref().filter(|_| std::env::var_os("SHARD_NO_REF_LEVELS").is_none());
                                let leveled = |mut im: Image| {
                                    if let Some(l) = lv {
                                        let n = im.n;
                                        for (i, x) in im.data.iter_mut().enumerate() {
                                            *x = l.apply(*x, i % n);
                                        }
                                    }
                                    im
                                };
                                let found = ctx.anchors.lock().unwrap().get(&(*target, bit)).cloned();
                                match found {
                                    Some(img) if img.n == n => *result = Some((Content::Map(leveled((*img).clone())), *opacity)),
                                    Some(img) => {
                                        // component count differs (e.g. grey anchor into colour): replicate / average
                                        let mut data = Vec::with_capacity((img.w * img.h) as usize * n);
                                        for px in img.data.chunks_exact(img.n) {
                                            let m = px.iter().sum::<f32>() / img.n as f32;
                                            for c in 0..n {
                                                data.push(if img.n >= n { px[c] } else { m });
                                            }
                                        }
                                        *result = Some((Content::Map(leveled(Image { w: img.w, h: img.h, n, data })), *opacity));
                                    }
                                    None => ctx.notes.push(format!("reference to an unknown anchor on '{}'", name)),
                                }
                            }
                            Source::Procedural { channels, procedural, opacity } if channels.contains(bit) => {
                                // exact render by the Substance engine, else the graph's constant output, else a
                                // native approximation (each step runs once: the render is the expensive part)
                                let mut done = false;
                                if penumbra::is_graph_source(procedural) {
                                    if let Some(img) = penumbra_map(f, bit, n, name, ctx) {
                                        *result = Some((Content::Map(img), *opacity));
                                    }
                                    done = true;
                                }
                                if let Some(data) = native::generate(procedural, ctx.w, ctx.h) {
                                    let img = lay(&Image { w: ctx.w, h: ctx.h, n: 1, data }, f, n, ctx);
                                    *result = Some((Content::Map(img), *opacity));
                                    done = true;
                                }
                                if !done && ctx.opts.allow_approx && std::env::var_os("SHARD_NO_ORACLE").is_none() {
                                    let spec = procedural::ProjSpec::of(f);
                                    if let Some(img) = rendered_content(procedural, bit, n, ctx, &f.uv, &spec) {
                                        ctx.approx.push(format!(
                                            "content {}: Substance engine (exact)",
                                            procedural.graph_name().unwrap_or("?")
                                        ));
                                        *result = Some((Content::Map(img), *opacity));
                                        done = true;
                                    }
                                }
                                if !done && ctx.opts.allow_approx {
                                    let g = procedural_output_for(procedural, bit)
                                        .and_then(|(o, _)| procedural::generate_output(procedural, o, n));
                                    if let Some(g) = g {
                                        ctx.approx.push(format!("content {}", g.note));
                                        *result = Some((Content::Const(g.values), *opacity));
                                        done = true;
                                    }
                                }
                                if !done && ctx.opts.allow_approx {
                                    match procedural::generate_scaled(procedural, ctx.w, ctx.h, ctx.opts.maps, &f.uv, &procedural::ProjSpec::of(f)) {
                                        Some(g) => {
                                            ctx.approx.push(format!("content {}", g.approx));
                                            let mut data = Vec::with_capacity(g.values.len() * n);
                                            for v in &g.values {
                                                for _ in 0..n {
                                                    data.push(*v);
                                                }
                                            }
                                            *result = Some((Content::Map(Image { w: ctx.w, h: ctx.h, n, data }), *opacity));
                                        }
                                        None => ctx.notes.push(format!("{} source on '{}'", s.kind(), name)),
                                    }
                                    done = true;
                                }
                                if !done {
                                    ctx.notes.push(format!("{} source on '{}'", s.kind(), name));
                                }
                            }
                            Source::Bitmap { channels, .. } | Source::Procedural { channels, .. } | Source::Reference { channels, .. }
                                if channels.contains(bit) =>
                            {
                                ctx.notes.push(format!("{} source on '{}'", s.kind(), name));
                            }
                            _ => {}
                        }
                        let picture = match s {
                            Source::Bitmap { space, resource, .. } => match space.as_deref() {
                                Some(shard_color::choice::DATA | shard_color::choice::RAW) => false,
                                Some(_) => true,
                                None => resource.as_deref().is_none_or(|r| ctx.opts.bitmaps.stored(r).depth != shard_color::Depth::Float),
                            },
                            Source::Procedural { procedural, .. } => {
                                let data = procedural_output_for(procedural, bit).is_some_and(|o| o.1 == Some(shard_color::choice::DATA));
                                !data && !penumbra::is_graph_source(procedural) && !native::is_native(procedural)
                            }
                            _ => false,
                        };
                        // Height is signed: a 0..1 picture spans -1..1 in it (0.5 = no relief), unless it holds floats or is
                        // said to hold plain data
                        if picture && is_signed(bit) {
                            match result.as_mut() {
                                Some((Content::Const(v), _)) => v.iter_mut().for_each(|x| *x = 2.0 * *x - 1.0),
                                Some((Content::Map(i) | Content::Covered(i, _), _)) => i.data.iter_mut().for_each(|x| *x = 2.0 * *x - 1.0),
                                None => {}
                            }
                        }
                        if result.is_none() {
                            *result = written;
                        }
                    }
                    if f.projection == Projection::Planar && f.projector.is_some_and(|p| p.wrap == 0) {
                        if let Some((fp, (c, op))) = planar_footprint(f, ctx).and_then(|fp| Some((fp, result.take()?))) {
                            let img = match c {
                                Content::Map(i) | Content::Covered(i, _) => i,
                                Content::Const(v) => Image::filled(ctx.w, ctx.h, &v),
                            };
                            *result = Some((Content::Covered(img, Arc::new(fp)), op));
                        }
                    }
                    // blend what the fill produced over the content below, with the effect's blend mode
                    *result = match (below, result.take()) {
                        (Some(prev), Some(new)) => Some(stack_effects(prev, new, e, bit, n)),
                        (Some(prev), None) => Some(prev),
                        (None, new) => new,
                    };
                }
                EffectKind::Group { children } => walk(children, bit, n, name, acc, ctx, filter_layer, result),
                EffectKind::Anchor { .. } if e.uid != 0 => {
                    // remember the content at this point for `reference` sources elsewhere
                    if let Some((c, _)) = result.as_ref() {
                        let img = match c {
                            Content::Map(i) | Content::Covered(i, _) => i.clone(),
                            Content::Const(v) => {
                                let mut d = Vec::with_capacity((ctx.w * ctx.h) as usize * v.len());
                                for _ in 0..ctx.w * ctx.h {
                                    d.extend_from_slice(v);
                                }
                                Image { w: ctx.w, h: ctx.h, n: v.len(), data: d }
                            }
                        };
                        set_anchor(ctx, (e.uid, bit), Arc::new(img));
                    }
                }
                // filters, levels and strokes only matter when they act on this channel
                EffectKind::Levels(lv) if e.channels.is_empty() || e.channels.contains(bit) => {
                    match result.take() {
                        Some((Content::Covered(mut img, cov), op)) => {
                            let nn = img.n;
                            for px in img.data.chunks_exact_mut(nn) {
                                for (c, x) in px.iter_mut().enumerate() {
                                    *x = level(lv, *x, c, bit);
                                }
                            }
                            *result = Some((Content::Covered(img, cov), op));
                        }
                        Some((Content::Const(v), op)) => {
                            let v = v.iter().enumerate().map(|(c, x)| level(lv, *x, c, bit)).collect();
                            *result = Some((Content::Const(v), op));
                        }
                        Some((Content::Map(mut img), op)) => {
                            let nn = img.n;
                            for px in img.data.chunks_exact_mut(nn) {
                                for (c, x) in px.iter_mut().enumerate() {
                                    *x = level(lv, *x, c, bit);
                                }
                            }
                            *result = Some((Content::Map(img), op));
                        }
                        None => ctx.notes.push(format!("levels without content on '{}'", name)),
                    }
                }
                EffectKind::Filter { procedural: Some(p) }
                    if (ctx.opts.allow_approx || native::is_native(p)) && (e.channels.is_empty() || e.channels.contains(bit)) =>
                {
                    // a filter processes the content built so far; a layer made only of filters (a
                    // "filter layer") processes everything already composited below. A filter inside a
                    // layer with fills only acts on the channels that layer writes.
                    if result.is_none() && !filter_layer {
                        continue;
                    }
                    let (base, op) = match result.take() {
                        Some((Content::Map(i), op)) | Some((Content::Covered(i, _), op)) => (i, op),
                        Some((Content::Const(v), op)) => {
                            let mut d = Vec::with_capacity((ctx.w * ctx.h) as usize * v.len());
                            for _ in 0..ctx.w * ctx.h {
                                d.extend_from_slice(&v);
                            }
                            (Image { w: ctx.w, h: ctx.h, n: v.len(), data: d }, op)
                        }
                        None => (acc.clone(), 1.0),
                    };
                    let mut img = base;
                    // Painter's stack is continuous past the UV islands, so a spatial filter (sharpen, highpass,
                    // blur) at an island border reads more of the same surface. Here the uncovered texels hold
                    // whatever the masks gave them: a test vehicle's interior Sharpen on top of the stack turned
                    // 95% of the island border ring black (black lines along every UV seam in the viewport). The
                    // input is padded from the covered texels first; SHARD_NO_FILTER_PAD=1 feeds it as is.
                    if std::env::var_os("SHARD_NO_FILTER_PAD").is_none() {
                        if let Some(s) = ctx.opts.maps.surface(img.w, img.h).filter(|s| s.covered.len() == (img.w * img.h) as usize) {
                            let t_d = std::time::Instant::now();
                            dilate(&mut img.data, img.n, &s.covered, img.w, img.h, img.w + img.h);
                            if std::env::var_os("SHARD_TRACE_TIMING").is_some() { eprintln!("[time]     filter pad {:?}", t_d.elapsed()); }
                        }
                    }
                    let nn = img.n;
                    // the filters reproduced natively skip the external renderer (one run per edit below them was
                    // ~0.8 s at 1024); SHARD_FILTER_ORACLE=1 sends them to it again
                    if let Some(d) = native::apply(p, &mut img.data, nn, img.w, img.h) {
                        if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
                            eprintln!("[time]     {d}");
                        }
                        *result = Some((Content::Map(img), op));
                        continue;
                    }
                    let native = procedural::native_filter(p) && std::env::var_os("SHARD_FILTER_ORACLE").is_none();
                    if !native && std::env::var_os("SHARD_NO_ORACLE").is_none() {
                        // a filter writes the graph output that belongs to this channel (finish_rough has
                        // normal / roughness / glossiness outputs); one that has none does not touch it
                        let out_id = procedural_output_for(p, bit).map(|o| o.0);
                        let skip = out_id.is_none() && p.outputs.len() > 1;
                        if std::env::var_os("SHARD_TRACE_RENDER").is_some() && bit == 0 {
                            eprintln!(
                                "[filter] {} on '{}': outputs {:?} -> picked {:?}",
                                p.graph_name().unwrap_or("?"),
                                name,
                                p.outputs.iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
                                out_id
                            );
                            eprintln!("[filter]   tweaks {:?}", p.tweaks);
                        }
                        if let (false, Some((rw, rh))) = (skip, procedural::render_size(p, img.w, img.h)) {
                            if rw == img.w && rh == img.h {
                                // experiment (SHARD_FILTER_SRGB=1): a colour channel is handed to the graph sRGB-encoded
                                // and its result decoded, as an artist's filter sees it
                                let graph = p.graph_name().unwrap_or("");
                                let listed = |var: &str| {
                                    std::env::var(var).is_ok_and(|v| v.split(',').any(|n| n == "*" || n == graph))
                                };
                                let colour_ch = matches!(bit, 0 | 4);
                                let srgb = colour_ch && (std::env::var_os("SHARD_FILTER_SRGB").is_some() || listed("SHARD_FILTER_SRGB_IN"));
                                let decode = colour_ch && (std::env::var_os("SHARD_FILTER_SRGB").is_some() || listed("SHARD_FILTER_SRGB_OUT"));
                                let fed = if srgb {
                                    let mut e = img.clone();
                                    for v in e.data.iter_mut() {
                                        *v = linear_to_srgb(v.clamp(0.0, 1.0));
                                    }
                                    e
                                } else {
                                    img.clone()
                                };
                                if let Some(dir) = std::env::var_os("SHARD_FILTER_PROBE") {
                                    probe_filter_graph(ctx, p, out_id, rw, rh, std::path::Path::new(&dir));
                                }
                                let t_r = std::time::Instant::now();
                                let first = ctx.opts.maps.render_graph(p, out_id, rw, rh, Some(&fed));
                                if std::env::var_os("SHARD_TRACE_TIMING").is_some() { eprintln!("[time]     filter render n={} {:?}", fed.n, t_r.elapsed()); }
                                if let Some(mut r) = first {
                                    if std::env::var_os("SHARD_TRACE_RENDER").is_some() {
                                        let mean = |i: &Image| (0..i.n).map(|c| i.data.iter().skip(c).step_by(i.n).sum::<f32>() / (i.w * i.h) as f32).collect::<Vec<_>>();
                                        eprintln!("[filter]   bit {bit}: in {:?} -> out {:?}", mean(&fed), mean(&r));
                                    }
                                    // A filter graph whose output is declared grayscale (the Painter filters sharpen,
                                    // highpass...: the engine converts a colour input to luminance) is run by Painter on
                                    // the components of a colour channel, so the colour survives: once per component
                                    // (the hull of a test vehicle turned grey under a Sharpen on top of the stack).
                                    // SHARD_FILTER_GRAY=1 keeps the old single (luminance) pass.
                                    if r.n == 1 && fed.n >= 3 && std::env::var_os("SHARD_FILTER_GRAY").is_none() {
                                        let mut planes: Vec<Option<Arc<Image>>> = Vec::new();
                                        let mut ok = true;
                                        for c in 0..3usize {
                                            let one = Image {
                                                w: fed.w,
                                                h: fed.h,
                                                n: 1,
                                                data: fed.data.iter().skip(c).step_by(fed.n).copied().collect(),
                                            };
                                            let t_r = std::time::Instant::now();
                                            let q = ctx.opts.maps.render_graph(p, out_id, rw, rh, Some(&one));
                                            if std::env::var_os("SHARD_TRACE_TIMING").is_some() { eprintln!("[time]     filter render plane {:?}", t_r.elapsed()); }
                                            match q {
                                                Some(q) => planes.push(Some(q)),
                                                None => {
                                                    ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if ok {
                                            let npx = (img.w * img.h) as usize;
                                            let mut data = Vec::with_capacity(npx * 3);
                                            for i in 0..npx {
                                                for q in planes.iter().flatten() {
                                                    data.push(q.data[i * q.n]);
                                                }
                                            }
                                            r = Arc::new(Image { w: img.w, h: img.h, n: 3, data });
                                        }
                                    }
                                    let mut data = Vec::with_capacity((img.w * img.h) as usize * nn);
                                    for px in r.data.chunks_exact(r.n) {
                                        for c in 0..nn {
                                            let v = px[c.min(r.n - 1)];
                                            data.push(if decode { srgb_to_linear(v.clamp(0.0, 1.0)) } else { v });
                                        }
                                    }
                                    ctx.approx.push(format!(
                                        "filter {}: Substance engine (exact)",
                                        p.graph_name().unwrap_or("?")
                                    ));
                                    *result = Some((Content::Map(Image { w: img.w, h: img.h, n: nn, data }), op));
                                    continue;
                                }
                            }
                        }
                    }
                    let t_native = std::time::Instant::now();
                    let mut applied = procedural::filter_color(p, &mut img.data, nn);
                    let color_done = applied.is_some();
                    for c in 0..nn {
                        if color_done {
                            break;
                        }
                        let mut ch: Vec<f32> = img.data.iter().skip(c).step_by(nn).copied().collect();
                        match procedural::filter(p, &mut ch, ctx.w, ctx.h) {
                            Some(d) => applied = Some(d),
                            None => {
                                applied = None;
                                break;
                            }
                        }
                        for (i, v) in ch.into_iter().enumerate() {
                            img.data[i * nn + c] = v;
                        }
                    }
                    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
                        eprintln!("[time]     filter native {:?} {:?}", p.graph_name(), t_native.elapsed());
                    }
                    match applied {
                        Some(d) => ctx.approx.push(format!("filter layer: {d}")),
                        // unknown filter: leave the content as it is rather than dropping the layer
                        None => ctx.approx.push(format!(
                            "ignored filter {} on '{}'",
                            p.graph_name().unwrap_or("?"),
                            name
                        )),
                    }
                    *result = Some((Content::Map(img), op));
                }
                EffectKind::Filter { .. } | EffectKind::Levels(_) => {
                    if std::env::var_os("SHARD_TRACE_RENDER").is_some() && bit == 0 {
                        eprintln!("[filter-skip] '{}' {:?} channels {:?} allow_approx {}", name, effect_name(&e.kind), e.channels, ctx.opts.allow_approx);
                    }
                    if e.channels.is_empty() || e.channels.contains(bit) {
                        ctx.notes.push(format!("{} effect on '{}'", effect_name(&e.kind), name));
                    }
                }
                EffectKind::Smudge(a) if a.pull.is_some() && ctx.opts.strokes.is_some() => {
                    let writes = a.color.iter().any(|s| matches!(s, Source::Uniform { channels, .. } if channels.contains(bit)));
                    if !writes {
                        continue;
                    }
                    let (mut img, cover, op) = match result.take() {
                        Some((Content::Covered(i, c), op)) => (i, Some(c.to_vec()), op),
                        Some((Content::Map(i), op)) => (i, None, op),
                        Some((Content::Const(v), op)) => (Image::filled(ctx.w, ctx.h, &v), None, op),
                        None => (Image::filled(ctx.w, ctx.h, &vec![0.0; n]), Some(vec![0.0; (ctx.w * ctx.h) as usize]), 1.0),
                    };
                    let mut cover = cover;
                    pull_over(a, ctx, &mut img, cover.as_mut(), Some(acc));
                    *result = Some((cover.map_or_else(|| Content::Map(img.clone()), |c| Content::Covered(img.clone(), Arc::new(c))), op));
                }
                EffectKind::Paint(a) | EffectKind::Eraser(a)
                    if !a.is_blank() && (e.channels.is_empty() || e.channels.contains(bit)) && ctx.opts.strokes.is_some() =>
                {
                    let erase = matches!(e.kind, EffectKind::Eraser(_));
                    // a paint action writes the channels it has a value for; an eraser removes every channel
                    let value: Option<Vec<f32>> = a.color.iter().find_map(|s| match s {
                        Source::Uniform { channels, color: Some(c), .. } if channels.contains(bit) => {
                            Some(if n == 3 { c.to_vec() } else { vec![c[0]] })
                        }
                        _ => None,
                    });
                    if !erase && value.is_none() {
                        continue;
                    }
                    let Some(cover) = paint_coverage(a, ctx) else { continue };
                    *result = paint_over(result.take(), value.as_deref(), &cover, erase, n, ctx.w, ctx.h);
                }
                EffectKind::Paint(a) | EffectKind::Eraser(a) | EffectKind::Smudge(a) => {
                    if !a.strokes.is_empty() && (e.channels.is_empty() || e.channels.contains(bit)) {
                        ctx.notes.push(format!("paint strokes on '{}'", name));
                    }
                }
                _ => {}
            }
        }
        rewrap(result, &mut painted);
    }
    fn has_fill(es: &[Effect]) -> bool {
        es.iter().any(|e| match &e.kind {
            EffectKind::Fill(_) => true,
            EffectKind::Group { children } => has_fill(children),
            _ => false,
        })
    }
    let filter_layer = std::env::var_os("SHARD_FILTER_ON_ACC").is_some() || !has_fill(&l.content);
    // what a layer writes does not depend on the stack below unless it filters it: kept between compositions, an
    // edit no longer evaluates again the fills and procedurals of every unchanged layer above it
    let key = content_key(l, bit, n, ctx, filter_layer);
    if let Some(k) = key {
        let t_hit = std::time::Instant::now();
        if let Some(hit) = content_store::get(k) {
            prof::add(&prof::HIT, t_hit);
            ctx.notes.extend(hit.notes);
            ctx.approx.extend(hit.approx);
            for (key, img) in hit.anchors {
                set_anchor(ctx, key, img);
            }
            return hit.result;
        }
    }
    let (notes0, approx0, log0) = (ctx.notes.len(), ctx.approx.len(), ctx.anchor_log.len());
    walk(&l.content, bit, n, &l.name, acc, ctx, filter_layer, &mut result);
    if let Some(k) = key {
        let anchors = ctx.anchor_log[log0..].iter().filter_map(|k| ctx.anchors.lock().unwrap().get(k).map(|a| (*k, a.clone()))).collect();
        content_store::put(
            k,
            content_store::Entry {
                result: result.clone(),
                notes: ctx.notes[notes0..].to_vec(),
                approx: ctx.approx[approx0..].to_vec(),
                anchors,
            },
        );
    }
    result
}

/// Where the strokes of `a` go (0..1 per texel), the same for every channel: replayed once per action and size.
fn paint_coverage(a: &shard_model::PaintAction, ctx: &Ctx) -> Option<Arc<Vec<f32>>> {
    use std::hash::{Hash, Hasher};
    type Memo = std::sync::Mutex<Vec<(u64, Arc<Vec<f32>>)>>;
    static MEMO: std::sync::OnceLock<Memo> = std::sync::OnceLock::new();
    let raster = ctx.opts.strokes?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (debug_hash(a), ctx.w, ctx.h, raster.cache_token()).hash(&mut h);
    let key = h.finish();
    let memo = MEMO.get_or_init(Default::default);
    if let Some(hit) = memo.lock().ok()?.iter().find(|(k, _)| *k == key) {
        return Some(hit.1.clone());
    }
    let stencil = match &a.stencil {
        Some(Stencil::Procedural(p)) => ctx.opts.maps.render_graph(p, None, 512, 512, None),
        Some(Stencil::Bitmap { resource: Some(r) }) => ctx.opts.bitmaps.bitmap(r).map(|b| Arc::new(stencil_square(&b))),
        _ => None,
    };
    let shape = brush_shape(&a.brush, ctx);
    let mut buf = vec![0.0f32; (ctx.w * ctx.h) as usize];
    if !a.hits.is_empty() {
        raster.decal(&a.hits, &mut buf, ctx.w, ctx.h, 1.0);
        buf.iter_mut().for_each(|v| *v *= a.opacity);
    }
    raster.paint(a, &mut buf, ctx.w, ctx.h, 1.0, None, stencil.as_deref(), shape.as_deref());
    if std::env::var_os("SHARD_TRACE_STROKES").is_some() {
        eprintln!("[paint] coverage of {} strokes at {}x{}: {:.0} texels", a.strokes.len(), ctx.w, ctx.h, buf.iter().sum::<f32>());
    }
    let cover = Arc::new(buf);
    // a paint layer holds one action per stroke: keep every coverage of the layers being painted (256 MB)
    let mut m = memo.lock().ok()?;
    m.push((key, cover.clone()));
    while m.iter().map(|(_, c)| c.len() * 4).sum::<usize>() > 256 << 20 && m.len() > 1 {
        m.remove(0);
    }
    Some(cover)
}

/// Apply a clone or smudge to `img`, which covers its texels by `cover` (all of it without) over `below`. Every batch
/// reads the picture as the one before left it.
fn pull_over(a: &shard_model::PaintAction, ctx: &Ctx, img: &mut Image, mut cover: Option<&mut Vec<f32>>, below: Option<&Image>) {
    let Some(batches) = pulled(a, ctx) else { return };
    let (w, h, n) = (ctx.w as i64, ctx.h as i64, img.n);
    let mut new: Vec<f32> = Vec::new();
    for b in batches.iter() {
        new.clear();
        new.resize(b.len() * n, 0.0);
        {
            let (img, cover) = (&*img, cover.as_deref());
            let at = |x: i64, y: i64, c: usize| {
                let i = (y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize;
                let v = img.data[i * n + c];
                match (cover, below) {
                    (Some(k), Some(u)) => u.data[i * u.n + c.min(u.n - 1)] * (1.0 - k[i]) + v * k[i],
                    _ => v,
                }
            };
            procedural::par_rows(&mut new, n, |k, out| {
                let (x, y) = (b[k].uv[0] * w as f32 - 0.5, b[k].uv[1] * h as f32 - 0.5);
                let (x0, y0) = (x.floor(), y.floor());
                let (fx, fy, xi, yi) = (x - x0, y - y0, x0 as i64, y0 as i64);
                for (c, o) in out.iter_mut().enumerate() {
                    let top = at(xi, yi, c) * (1.0 - fx) + at(xi + 1, yi, c) * fx;
                    let low = at(xi, yi + 1, c) * (1.0 - fx) + at(xi + 1, yi + 1, c) * fx;
                    *o = top * (1.0 - fy) + low * fy;
                }
            });
        }
        for (p, v) in b.iter().zip(new.chunks_exact(n)) {
            let i = p.texel as usize;
            let k = cover.as_ref().map_or(1.0, |c| c[i]);
            let total = k + p.a - k * p.a;
            for (d, s) in img.data[i * n..(i + 1) * n].iter_mut().zip(v) {
                *d = if total > 0.0 { (*d * k * (1.0 - p.a) + s * p.a) / total } else { *s };
            }
            if let Some(c) = cover.as_mut() {
                c[i] = total;
            }
        }
    }
}

/// Where the texels of a clone or smudge take their colour from, found once for every channel.
fn pulled(a: &shard_model::PaintAction, ctx: &Ctx) -> Option<Arc<Vec<Vec<Pulled>>>> {
    use std::hash::{Hash, Hasher};
    type Memo = std::sync::Mutex<Vec<(u64, Arc<Vec<Vec<Pulled>>>)>>;
    static MEMO: std::sync::OnceLock<Memo> = std::sync::OnceLock::new();
    let raster = ctx.opts.strokes?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (debug_hash(a), ctx.w, ctx.h, raster.cache_token()).hash(&mut h);
    let key = h.finish();
    let memo = MEMO.get_or_init(Default::default);
    if let Some(hit) = memo.lock().ok()?.iter().find(|(k, _)| *k == key) {
        return Some(hit.1.clone());
    }
    let shape = brush_shape(&a.brush, ctx);
    let mut out = Vec::new();
    raster.pull(a, ctx.w, ctx.h, shape.as_deref(), &mut |b| out.push(b));
    let out = Arc::new(out);
    let mut memo = memo.lock().ok()?;
    memo.push((key, out.clone()));
    let bytes = |b: &Vec<Vec<Pulled>>| b.iter().map(|x| x.len() * std::mem::size_of::<Pulled>()).sum::<usize>();
    while memo.len() > 1 && memo.iter().map(|(_, b)| bytes(b)).sum::<usize>() > 256 << 20 {
        memo.remove(0);
    }
    Some(out)
}

fn has_pull(es: &[Effect]) -> bool {
    es.iter().any(|e| match &e.kind {
        EffectKind::Smudge(a) => a.pull.is_some(),
        EffectKind::Group { children } => has_pull(children),
        _ => false,
    })
}

/// The layer content after a paint (towards `value`) or an eraser pass with coverage `cover`: over opaque content
/// it mixes in place (an eraser leaves it partly transparent), over painted content the two coverages combine.
fn paint_over(below: Option<(Content, f32)>, value: Option<&[f32]>, cover: &[f32], erase: bool, n: usize, w: u32, h: u32) -> Option<(Content, f32)> {
    let npx = (w * h) as usize;
    let opaque = |c: &Content| -> Image {
        match c {
            Content::Const(v) => Image::filled(w, h, &(0..n).map(|k| v[k.min(v.len() - 1)]).collect::<Vec<_>>()),
            Content::Map(img) | Content::Covered(img, _) => img.clone(),
        }
    };
    if erase {
        return match below {
            None => None,
            Some((Content::Covered(img, cov), op)) => {
                let cov: Vec<f32> = cov.iter().zip(cover).map(|(c, a)| c * (1.0 - a)).collect();
                Some((Content::Covered(img, Arc::new(cov)), op))
            }
            Some((c, op)) => {
                let img = opaque(&c);
                Some((Content::Covered(img, Arc::new(cover.iter().map(|a| 1.0 - a).collect())), op))
            }
        };
    }
    let v = value?;
    let at = |k: usize| v[k.min(v.len() - 1)];
    match below {
        None => {
            let img = Image::filled(w, h, &(0..n).map(at).collect::<Vec<_>>());
            Some((Content::Covered(img, Arc::new(cover.to_vec())), 1.0))
        }
        Some((Content::Covered(mut img, cov), op)) => {
            let mut out = vec![0.0f32; npx];
            for i in 0..npx {
                let (c, a) = (cov[i], cover[i]);
                let total = c + a - c * a;
                out[i] = total;
                for k in 0..n {
                    let px = &mut img.data[i * n + k];
                    *px = if total > 0.0 { (*px * c * (1.0 - a) + at(k) * a) / total } else { at(k) };
                }
            }
            Some((Content::Covered(img, Arc::new(out)), op))
        }
        Some((c, op)) => {
            let mut img = opaque(&c);
            for i in 0..npx {
                let a = cover[i];
                for k in 0..n {
                    let px = &mut img.data[i * n + k];
                    *px += (at(k) - *px) * a;
                }
            }
            Some((Content::Map(img), op))
        }
    }
}

/// Key of what layer `l` writes on `bit`, or `None` when it cannot be kept: no identity for the mesh maps and
/// strokes (the same condition as the checkpoints), or a filter layer, which processes the stack below it.
fn content_key(l: &Layer, bit: u32, n: usize, ctx: &Ctx, filter_layer: bool) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    fn has_filter(es: &[Effect]) -> bool {
        es.iter().any(|e| match &e.kind {
            EffectKind::Filter { .. } => true,
            EffectKind::Group { children } => has_filter(children),
            _ => false,
        })
    }
    ctx.ck?;
    if (filter_layer && has_filter(&l.content)) || has_pull(&l.content) || std::env::var_os("SHARD_NO_CONTENT_CACHE").is_some() {
        return None;
    }
    let maps = ctx.opts.maps.cache_token()?;
    let strokes = ctx.opts.strokes.and_then(|s| s.cache_token()).unwrap_or(0);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (0xC047_E701u32, debug_hash(&l.content), &l.name, bit, n, ctx.w, ctx.h, maps, strokes).hash(&mut h);
    (ctx.opts.allow_approx, ctx.opts.skip_unsupported, ctx.opts.colour.key(), std::env::var_os("SHARD_NO_ORACLE").is_some()).hash(&mut h);
    // `reference` sources read anchor points written lower in the stack
    let mut refs = Vec::new();
    effect_refs(&l.content, &mut refs);
    for uid in refs {
        let found = ctx.anchors.lock().unwrap().get(&(uid, bit)).cloned();
        found.map(|a| image_fingerprint(&a)).hash(&mut h);
    }
    Some(h.finish())
}

/// What layers wrote between compositions, by [`content_key`] (budget `SHARD_CONTENT_MB`, default 768).
mod content_store {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::{Content, Image};

    #[derive(Clone)]
    pub struct Entry {
        pub result: Option<(Content, f32)>,
        pub notes: Vec<String>,
        pub approx: Vec<String>,
        pub anchors: Vec<((u64, u32), Arc<Image>)>,
    }

    #[derive(Default)]
    struct Store {
        map: HashMap<u64, (Entry, u64)>,
        bytes: usize,
        tick: u64,
    }

    fn budget() -> usize {
        static B: OnceLock<usize> = OnceLock::new();
        *B.get_or_init(|| std::env::var("SHARD_CONTENT_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(768) << 20)
    }

    fn size(e: &Entry) -> usize {
        let content = match &e.result {
            Some((Content::Map(i), _)) => i.data.len() * 4,
            _ => 0,
        };
        content + e.anchors.iter().map(|(_, a)| a.data.len() * 4).sum::<usize>()
    }

    fn store() -> &'static Mutex<Store> {
        static S: OnceLock<Mutex<Store>> = OnceLock::new();
        S.get_or_init(Default::default)
    }

    pub fn get(key: u64) -> Option<Entry> {
        let mut s = store().lock().ok()?;
        s.tick += 1;
        let t = s.tick;
        let (e, tick) = s.map.get_mut(&key)?;
        *tick = t;
        Some(e.clone())
    }

    pub fn put(key: u64, e: Entry) {
        let sz = size(&e);
        if sz > budget() / 4 {
            return;
        }
        let Ok(mut s) = store().lock() else { return };
        s.tick += 1;
        let t = s.tick;
        s.bytes += sz;
        if let Some((old, _)) = s.map.insert(key, (e, t)) {
            s.bytes -= size(&old);
        }
        while s.bytes > budget() {
            let Some((&oldest, _)) = s.map.iter().min_by_key(|(_, (_, t))| *t) else { break };
            if let Some((e, _)) = s.map.remove(&oldest) {
                s.bytes -= size(&e);
            }
        }
    }

    pub fn clear() {
        if let Ok(mut s) = store().lock() {
            s.map.clear();
            s.bytes = 0;
        }
    }
}

/// Does the layer (or a layer below it in a group) hold an anchor point in its content?
fn has_content_anchor(l: &Layer) -> bool {
    fn eff(es: &[Effect]) -> bool {
        es.iter().any(|e| match &e.kind {
            EffectKind::Anchor { .. } => e.uid != 0,
            EffectKind::Group { children } => eff(children),
            _ => false,
        })
    }
    eff(&l.content) || l.children.iter().any(has_content_anchor)
}

/// Levels in the content of a group adjust the group's flattened result for the channels they list (a test vehicle
/// interior's `Vehicle_Interior` stretches Roughness with one). Filters in a group's content are not applied.
/// Levels without "clamp" can leave 0..1; only the float channels (height, displacement, normals) keep such values,
/// the others are stored normalised.
fn level(lv: &shard_model::Levels, x: f32, c: usize, bit: u32) -> f32 {
    let v = lv.apply(x, c);
    if matches!(bit, 1 | 5 | 22 | 44) { v } else { v.clamp(0.0, 1.0) }
}

fn apply_group_levels(l: &Layer, bit: u32, img: &mut Image) {
    fn walk(es: &[Effect], bit: u32, img: &mut Image) {
        for e in es.iter().filter(|e| e.visible) {
            match &e.kind {
                EffectKind::Levels(lv) if e.channels.contains(bit) => {
                    let n = img.n;
                    for px in img.data.chunks_exact_mut(n) {
                        for (c, x) in px.iter_mut().enumerate() {
                            *x = level(lv, *x, c, bit);
                        }
                    }
                }
                EffectKind::Group { children } => walk(children, bit, img),
                _ => {}
            }
        }
    }
    walk(&l.content, bit, img);
}

fn apply_layer(l: &Layer, bit: u32, acc: &mut Image, ctx: &mut Ctx) {
    if !l.visible {
        // a hidden layer does not blend, but its anchor points stay available to the layers that
        // reference them (the usual way to keep a filtered copy of the stack as a source)
        if has_content_anchor(l) && std::env::var_os("SHARD_NO_HIDDEN_ANCHORS").is_none() {
            gpu_sync(acc, ctx);
            let keep = ctx.notes.len();
            let n = acc.n;
            let t_hidden = std::time::Instant::now();
            let _ = content_value(l, bit, n, acc, ctx);
            prof::add(&prof::HIDDEN, t_hidden);
            if l.children.iter().any(has_content_anchor) {
                let mut scratch = acc.clone();
                let saved = ctx.alpha.take();
                apply_layers(&l.children, bit, &mut scratch, ctx);
                ctx.alpha = saved;
            }
            ctx.notes.truncate(keep);
        }
        return;
    }
    // diagnostic: SHARD_HIDE_LAYER=name1,name2 skips layers/groups by name
    if let Ok(v) = std::env::var("SHARD_HIDE_LAYER") {
        if v.split(',').any(|n| n.trim() == l.name) {
            return;
        }
    }
    let (mut mode, mut op) = blend_for(&l.blend, bit, l.kind == LayerKind::Group);
    // diagnostic: SHARD_BLEND_OVERRIDE="Layer name|bit|Mode[|opacity];..." replaces one channel blend of a layer
    if let Ok(spec) = std::env::var("SHARD_BLEND_OVERRIDE") {
        for item in spec.split(';') {
            let f: Vec<&str> = item.split('|').collect();
            if f.len() >= 3 && f[0] == l.name && f[1].parse::<u32>().ok() == Some(bit) {
                if let Some(i) = (0..32u8).find(|i| BlendMode(*i).name().eq_ignore_ascii_case(f[2])) {
                    mode = BlendMode(i);
                }
                if let Some(o) = f.get(3).and_then(|v| v.parse::<f32>().ok()) {
                    op = o;
                }
            }
        }
    }
    if mode.name() == "Disable" {
        return;
    }
    let notes_before = ctx.notes.len();
    if !is_blend_implemented(mode) {
        ctx.notes.push(format!("blend mode {} on '{}'", mode.name(), l.name));
    }
    let notes_mask_start = ctx.notes.len();
    // A group whose mask is only polygon-fill clicks follows them on the channels where it blends as an
    // isolated group (a test project, `Metal` group: Height and Normal have an explicit Normal blend and show
    // the black clicks on the screen and the keys -- flat Normal there in the export). On the channels it
    // passes through it is shown everywhere: colour, roughness and metallic keep its steel layers over the
    // bolts, back plate and end wall that carry black clicks.
    let click_mask = l.kind == LayerKind::Group && l.mask.as_ref().is_some_and(|k| !has_generators(&k.effects) && k.enabled);
    // diagnostic: SHARD_GROUP_DECALS_ONLY=a,b replays the clicks of those groups on every channel and shows the
    // other click-mask groups everywhere
    let only = std::env::var("SHARD_GROUP_DECALS_ONLY").ok();
    // a group whose clicks are all white is a selection and is honoured on every channel
    let white_only = click_mask && l.mask.as_ref().is_some_and(|k| decal_colors(&k.effects) == (true, false));
    // a mode that only came from the default of an unlisted channel does not bring the group's clicks with it
    let default_mode = l.kind == LayerKind::Group
        && !l.blend.iter().any(|b| b.channels.contains(bit))
        && match std::env::var("SHARD_GROUP_DEFAULT").ok().as_deref() {
            Some("passthrough") => false,
            Some("listed_all_channels") => !l.blend.is_empty(),
            Some("scalar_if_listed") => !l.blend.is_empty() && !matches!(bit, 1 | 22),
            _ => true,
        };
    ctx.replay_group_decals = click_mask
        && (!legacy_clicks()
            || match &only {
                Some(v) => v.split(',').any(|n| n == l.name),
                None => {
                    (mode != BlendMode::PASSTHROUGH && !default_mode)
                        || white_only
                        || std::env::var_os("SHARD_GROUP_DECALS_ALL_CHANNELS").is_some()
                }
            });
    let t_mask = std::time::Instant::now();
    let (mut m, unreliable) = mask_value(l, ctx);
    prof::add(&prof::MASK, t_mask);
    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
        let ms = t_mask.elapsed().as_secs_f64() * 1000.0;
        if ms >= 20.0 {
            eprintln!("[time]   mask  bit {bit:2} {ms:>8.0} ms  {}", l.name);
        }
    }
    ctx.replay_group_decals = false;
    // with approximations, a group whose mask cannot be reproduced is shown (mask ignored) rather
    // than dropped; the notes of its mask do not count as unsupported content
    let notes_before = if l.kind == LayerKind::Group && ctx.opts.allow_approx {
        notes_before.max(notes_mask_start.max(ctx.notes.len()))
    } else {
        notes_before
    };
    if unreliable && l.kind == LayerKind::Group && ctx.opts.allow_approx && std::env::var_os("SHARD_TRUST_MASKS").is_none() {
        // a group is an organiser: when its mask cannot be reproduced, show its content instead of
        // nothing -- unless the mask is made only of decals / hand-painted strokes (no generator at
        // all): then its initial value is the best estimate (a decal-only mask starts empty)
        let initial = l.mask.as_ref().map(|k| if k.initial != 0 { 1.0 } else { 0.0 }).unwrap_or(1.0);
        let only_marks = l.mask.as_ref().is_some_and(|k| !has_generators(&k.effects));
        // SHARD_DECAL_MASK_EMPTY=1: treat a decal-only mask as empty (default: shown, decals are not decoded)
        let empty_ok = only_marks && std::env::var_os("SHARD_DECAL_MASK_EMPTY").is_some();
        m = Scalar::Const(if empty_ok { initial } else { 1.0 });
        ctx.approx.push(format!("mask of group '{}' not reproducible: {}", l.name, if empty_ok { "initial value used" } else { "ignored" }));
    }
    let npx = (acc.w * acc.h) as usize;
    if !l.excluded_parts.is_empty() {
        if let Some(parts) = ctx.opts.maps.parts(&l.excluded_parts, acc.w, acc.h) {
            m = Scalar::Map((0..npx).map(|i| m.at(i) * parts[i]).collect());
        }
    }
    if l.kind == LayerKind::Group {
        gpu_sync(acc, ctx);
        if std::env::var_os("SHARD_TRACE_LAYERS").is_some() && bit == 0 {
            let mean = (0..npx).map(|i| m.at(i)).sum::<f32>() / npx.max(1) as f32;
            eprintln!("  [{}px] group '{}' mode={} op={} mask_mean={:.3} replay_clicks={}", ctx.w, l.name, mode.name(), op, mean, ctx.replay_group_decals);
        }
        if ctx.opts.skip_unsupported && ctx.notes.len() > notes_before {
            if std::env::var_os("SHARD_TRACE_LAYERS").is_some() && bit == 0 {
                eprintln!("    xx [{}] SKIPPED group '{}': {:?}", ctx.name, l.name, &ctx.notes[notes_before..]);
            }
            return;
        }
        let unmasked = matches!(m, Scalar::Const(c) if c >= 1.0);
        if mode == BlendMode::PASSTHROUGH && unmasked {
            // Children composite straight into the accumulator (folder acts only as organiser).
            ctx.ck_next = group_children_base(ctx, false);
            apply_layers(&l.children, bit, acc, ctx);
            apply_group_levels(l, bit, acc);
        } else if mode == BlendMode::PASSTHROUGH {
            // Passthrough with a mask: the children's result is faded in by the group mask.
            let t_g = std::time::Instant::now();
            let coverage_before = ctx.alpha.clone();
            let mut inner = acc.clone();
            prof::add(&prof::GROUP, t_g);
            ctx.ck_next = group_children_base(ctx, false);
            apply_layers(&l.children, bit, &mut inner, ctx);
            apply_group_levels(l, bit, &mut inner);
            let t_g = std::time::Instant::now();
            let n = acc.n;
            let inner = &inner;
            let w = acc.w as usize;
            procedural::par_rows(&mut acc.data, w * n, |y, row| {
                for (x, px) in row.chunks_exact_mut(n).enumerate() {
                    let i = y * w + x;
                    let a = (op * m.at(i)).clamp(0.0, 1.0);
                    for (c, d) in px.iter_mut().enumerate() {
                        let (dst, src) = (*d, inner.data[i * n + c]);
                        *d = dst + (src - dst) * a;
                    }
                }
            });
            // inside an isolated group the coverage written by the children shows only where the mask does
            if let (Some(before), Some(after)) = (coverage_before, ctx.alpha.as_mut()) {
                for (i, (b, a)) in before.iter().zip(after.iter_mut()).enumerate() {
                    *a = b + (*a - b) * (op * m.at(i)).clamp(0.0, 1.0);
                }
            }
            prof::add(&prof::GROUP, t_g);
        } else {
            // An isolated group: its children are composed on their own (empty where nothing is written), then
            // the result is blended onto what is below with the group's mode, opacity and mask. `Replace` also
            // replaces with emptiness: a channel its children do not write comes out as the default value (a
            // `Replace` group over Normal flattens the normals below it).
            let t_g = std::time::Instant::now();
            let parent_alpha = ctx.alpha.take();
            ctx.alpha = Some(vec![0.0; npx]);
            let mut inner = acc.clone();
            prof::add(&prof::GROUP, t_g);
            ctx.ck_next = group_children_base(ctx, true);
            apply_layers(&l.children, bit, &mut inner, ctx);
            apply_group_levels(l, bit, &mut inner);
            let t_g = std::time::Instant::now();
            let inner_alpha = ctx.alpha.take().unwrap_or_else(|| vec![1.0; npx]);
            ctx.alpha = parent_alpha;
            let replace = mode.name() == "Replace";
            let default = default_value(bit);
            let n = acc.n;
            let (inner, inner_alpha, m) = (&inner, &inner_alpha, &m);
            for_texels(acc, ctx.alpha.as_mut(), |i, px, pa| {
                let a_g = (op * m.at(i)).clamp(0.0, 1.0);
                if a_g <= 0.0 {
                    return;
                }
                let cover = inner_alpha[i];
                if replace {
                    for (c, d) in px.iter_mut().enumerate() {
                        let s = cover * inner.data[i * n + c] + (1.0 - cover) * default[c.min(default.len() - 1)];
                        *d += (s - *d) * a_g;
                    }
                    // a replaced pixel is opaque: the default value stands where the children wrote nothing
                    if let Some(pa) = pa {
                        *pa += (1.0 - *pa) * a_g;
                    }
                    return;
                }
                let a = a_g * cover;
                if a <= 0.0 {
                    return;
                }
                let pa_v = pa.as_ref().map(|p| **p).unwrap_or(1.0);
                let mut ar = pa_v;
                for (c, d) in px.iter_mut().enumerate() {
                    let (nd, na) = composite_px(mode, *d, inner.data[i * n + c], a, pa_v);
                    *d = nd;
                    ar = na;
                }
                if let Some(pa) = pa {
                    *pa = ar;
                }
            });
            prof::add(&prof::GROUP, t_g);
        }
        return;
    }
    let n = acc.n;
    let reads_stack = layer_reads_stack(l);
    if reads_stack {
        gpu_sync(acc, ctx);
    }
    let t_content = std::time::Instant::now();
    let content = content_value(l, bit, n, acc, ctx);
    prof::add(&prof::CONTENT, t_content);
    if std::env::var_os("SHARD_TRACE_TIMING").is_some() {
        let ms = t_content.elapsed().as_secs_f64() * 1000.0;
        if ms >= 20.0 {
            eprintln!("[time]   content bit {bit:2} {ms:>8.0} ms  {}", l.name);
        }
    }
    if ctx.opts.skip_unsupported && ctx.notes.len() > notes_before {
        if std::env::var_os("SHARD_TRACE_LAYERS").is_some() && bit == 0 {
            eprintln!("    xx [{}] SKIPPED '{}': {:?}", ctx.name, l.name, &ctx.notes[notes_before..]);
        }
        return;
    }
    // SHARD_TRACE_CONTENT=<bit>: statistics of what every layer writes to that channel
    if std::env::var("SHARD_TRACE_CONTENT").ok().and_then(|v| v.parse::<u32>().ok()) == Some(bit) {
        let mean_mask = (0..npx).map(|i| m.at(i)).sum::<f32>() / npx.max(1) as f32;
        match &content {
            Some((Content::Const(v), sop)) => {
                eprintln!("  [content bit {bit}] '{}' {} op {:.2} mask mean {:.3}: const {:.4} @ {:.2}", l.name, mode.name(), op, mean_mask, v[0], sop)
            }
            Some((Content::Map(img), sop)) | Some((Content::Covered(img, _), sop)) => {
                let vals: Vec<f32> = img.data.iter().step_by(img.n).copied().collect();
                let mean = vals.iter().sum::<f32>() / vals.len() as f32;
                let var = vals.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / vals.len() as f32;
                let (lo, hi) = vals.iter().fold((f32::MAX, f32::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
                eprintln!(
                    "  [content bit {bit}] '{}' {} op {:.2} mask mean {:.3}: map mean {:.3} std {:.3} range {:.3}..{:.3} @ {:.2}",
                    l.name, mode.name(), op, mean_mask, mean, var.sqrt(), lo, hi, sop
                )
            }
            None => {}
        }
    }
    if std::env::var_os("SHARD_TRACE_LAYERS").is_some() && bit == 0 {
        let mean = (0..npx).map(|i| m.at(i)).sum::<f32>() / npx.max(1) as f32;
        eprintln!(
            "  [{}px] layer '{}' mode={} op={} mask_mean={:.3} content={}",
            ctx.w,
            l.name,
            mode.name(),
            op,
            mean,
            match &content {
                Some((Content::Const(v), s)) => format!("const{:?}@{}", v, s),
                Some((Content::Map(_), s)) => format!("map@{}", s),
                Some((Content::Covered(..), s)) => format!("painted@{}", s),
                None => "none".into(),
            }
        );
    }
    if let Some((content, sop)) = content {
        // experiment: blend colour channels on their sRGB-encoded values (SHARD_BLEND_SRGB=1)
        let srgb_blend = (matches!(bit, 0 | 4) && std::env::var_os("SHARD_BLEND_SRGB").is_some())
            || std::env::var("SHARD_BLEND_SRGB_BITS").is_ok_and(|v| v.split(',').any(|x| x.trim().parse::<u32>().ok() == Some(bit)));
        let t_blend = std::time::Instant::now();
        let mut on_gpu = false;
        if ctx.gpu.is_some() && !srgb_blend && !matches!(content, Content::Covered(..)) {
            let t_key = std::time::Instant::now();
            let filter_layer = std::env::var_os("SHARD_FILTER_ON_ACC").is_some() || !effects_have_fill(&l.content);
            let src_key = if reads_stack { None } else { content_key(l, bit, n, ctx, filter_layer) };
            let mask_key = match &m {
                Scalar::Map(_) => persist_key(l, ctx).map(|(k, _)| k),
                Scalar::Const(_) => None,
            };
            prof::add(&prof::GROUP, t_key);
            if !ctx.gpu_dirty {
                let t = std::time::Instant::now();
                if let Some(g) = ctx.gpu.as_mut() {
                    g.begin(acc, ctx.alpha.as_deref());
                }
                ctx.gpu_dirty = true;
                prof::add(&prof::GPUSYNC, t);
            }
            let src = match &content {
                Content::Const(v) => GpuSrc::Const(v),
                Content::Map(img) | Content::Covered(img, _) => GpuSrc::Map(img),
            };
            let w = match &m {
                Scalar::Const(c) => GpuWeight::Const(*c),
                Scalar::Map(v) => GpuWeight::Map(v),
            };
            on_gpu = ctx.gpu.as_mut().is_some_and(|g| g.blend(src, src_key, w, mask_key, mode, op * sop));
        }
        if !on_gpu {
            gpu_sync(acc, ctx);
        }
        let (content, m) = (&content, &m);
        let content_at = |i: usize, c: usize| match content {
            Content::Const(v) => v[c.min(v.len() - 1)],
            Content::Map(img) | Content::Covered(img, _) => img.data[i * n + c],
        };
        let cover_at = |i: usize| match content {
            Content::Covered(_, cov) => cov[i],
            _ => 1.0,
        };
        if !on_gpu { for_texels(acc, ctx.alpha.as_mut(), |i, px, pa| {
            let a = (op * sop * m.at(i) * cover_at(i)).clamp(0.0, 1.0);
            if a <= 0.0 {
                return;
            }
            let pa_v = pa.as_ref().map(|p| **p).unwrap_or(1.0);
            let mut ar = pa_v;
            for (c, d) in px.iter_mut().enumerate() {
                let s = content_at(i, c);
                if srgb_blend && pa_v >= 1.0 {
                    let (bs, ss) = (linear_to_srgb(d.clamp(0.0, 1.0)), linear_to_srgb(s.clamp(0.0, 1.0)));
                    *d = srgb_to_linear((bs + (blend(mode, bs, ss) - bs) * a).clamp(0.0, 1.0));
                } else {
                    let (nd, na) = composite_px(mode, *d, s, a, pa_v);
                    *d = nd;
                    ar = na;
                }
            }
            if let Some(pa) = pa {
                *pa = ar;
            }
        }); }
        prof::add(&prof::BLEND, t_blend);
        if std::env::var_os("SHARD_TRACE_LAYERS").is_some() && bit == 0 {
            let mean_c = |c: usize| acc.data.iter().skip(c.min(n - 1)).step_by(n).sum::<f32>() / npx.max(1) as f32;
            eprintln!(
                "    -> [{}] after '{}': mean(R,G,B)=({:.4}, {:.4}, {:.4})",
                ctx.name,
                l.name,
                mean_c(0),
                mean_c(1),
                mean_c(2)
            );
        }
        // SHARD_PROBE_PIXEL=u,v (0..1): value of that texel after every layer (resolution >= 256);
        // SHARD_PROBE_BIT selects the channel (default 0 = base colour)
        let probe_bit = std::env::var("SHARD_PROBE_BIT").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        if bit == probe_bit && acc.w >= 256 {
            if let Some((u, v)) = std::env::var("SHARD_PROBE_PIXEL").ok().and_then(|s| {
                let mut it = s.split(',').filter_map(|t| t.trim().parse::<f32>().ok());
                Some((it.next()?, it.next()?))
            }) {
                let (x, y) = (((u * acc.w as f32) as u32).min(acc.w - 1), ((v * acc.h as f32) as u32).min(acc.h - 1));
                let i = ((y * acc.w + x) as usize) * n;
                eprintln!(
                    "    @px {}x{} after '{}' [{} op {:.2}, mask {:.3}, content {:.4}]: {:.4}",
                    acc.w,
                    acc.h,
                    l.name,
                    mode.name(),
                    op * sop,
                    m.at((y * acc.w + x) as usize),
                    match &content {
                        Content::Const(v) => v[0],
                        Content::Map(img) | Content::Covered(img, _) => img.data[i],
                    },
                    acc.data[i]
                );
            }
        }
    }
}

/// Diagnostic (SHARD_FILTER_PROBE=DIR): render a filter graph on synthetic single-channel inputs and write
/// input/output pairs as raw little-endian f32 (`<graph>_<case>_<w>x<h>_{in,out}.f32`), to fit a native version.
fn probe_filter_graph(ctx: &Ctx, p: &shard_model::Procedural, out_id: Option<&str>, w: u32, h: u32, dir: &std::path::Path) {
    let graph = p.graph_name().unwrap_or("graph").to_string();
    let npx = (w * h) as usize;
    let mut cases: Vec<(&str, Vec<f32>)> = Vec::new();
    let mut imp = vec![0.5f32; npx];
    imp[(h as usize / 2) * w as usize + w as usize / 2] = 0.75;
    cases.push(("impulse", imp));
    let mut seed = 0x1234_5678u32;
    let noise: Vec<f32> = (0..npx)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / (1u32 << 24) as f32
        })
        .collect();
    cases.push(("noise", noise));
    let step: Vec<f32> = (0..npx).map(|i| if (i % w as usize) < w as usize / 2 { 0.2 } else { 0.8 }).collect();
    cases.push(("step", step));
    // SHARD_FILTER_PROBE_SWEEP="Param=v1,v2,...": also render the noise case with that parameter at each value
    let mut runs: Vec<(String, shard_model::Procedural, &str, Vec<f32>)> =
        cases.iter().map(|(n, d)| (n.to_string(), p.clone(), *n, d.clone())).collect();
    if let Some((param, vals)) = std::env::var("SHARD_FILTER_PROBE_SWEEP").ok().as_deref().and_then(|v| v.split_once('=')) {
        if p.tweaks.contains_key(param) {
            for v in vals.split(',').filter_map(|x| x.trim().parse::<f32>().ok()) {
                let mut q = p.clone();
                q.tweaks.insert(param.to_string(), shard_model::Tweak::Float(v));
                for (n, d) in &cases {
                    runs.push((format!("{n}_{param}{v}"), q.clone(), n, d.clone()));
                }
            }
        }
    }
    for (name, p, _, data) in runs {
        let p = &p;
        let img = Image { w, h, n: 1, data };
        let Some(r) = ctx.opts.maps.render_graph(p, out_id, w, h, Some(&img)) else { continue };
        let tag = format!("{graph}_{name}_{w}x{h}");
        let raw = |v: &[f32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let _ = std::fs::write(dir.join(format!("{tag}_in.f32")), raw(&img.data));
        let out: Vec<f32> = r.data.iter().step_by(r.n).copied().collect();
        let _ = std::fs::write(dir.join(format!("{tag}_out.f32")), raw(&out));
        eprintln!("[filter probe] {tag} n={} tweaks {:?}", r.n, p.tweaks);
    }
}
