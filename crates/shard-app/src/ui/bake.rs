//! BAKE mode (Mode > Bake Mesh Maps, F8): its own windows (Texture Set List, Mesh Map Bakers, Common Settings /
//! Mesh Map Settings, Baking Log) and the viewport split into the 3D view and the UV view. The ticked texture sets
//! are baked as one session in the background (they occlude each other) and the results assigned to the sets, so
//! generators, the viewport AO and the export use them.

use super::*;
use crate::bake_shapes::{Point, Shapes as DrawnShapes};
use shard_engine::bake::{bake_to_files, Antialiasing, BakeProgress, BakedFile, BakedSet, HighPolyScene, Map, Paint, PaintMap, Session, SetBake, Settings, Shapes, SkewSettings, ALL_MAPS};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

const SIZES: [u32; 7] = [128, 256, 512, 1024, 2048, 4096, 8192];
/// Bakers ticked for a texture set the project says nothing about (the reference leaves Height, Bent normals and
/// Opacity off).
const DEFAULT_MAPS: [bool; 10] = [true, true, true, true, true, true, true, false, false, false];

pub fn map_label(m: Map) -> &'static str {
    match m {
        Map::Normal => "Normal",
        Map::WorldNormal => "World space normal",
        Map::Id => "ID",
        Map::AmbientOcclusion => "Ambient occlusion",
        Map::Curvature => "Curvature",
        Map::Position => "Position",
        Map::Thickness => "Thickness",
        Map::Height => "Height",
        Map::BentNormal => "Bent normals",
        Map::Opacity => "Opacity",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum LogTab {
    #[default]
    Process,
    HighPoly,
    Matching,
}

/// What the 3D view of BAKE mode shows: the composed layers, one grey material with the mesh maps, or the picked map.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum BakeView {
    #[default]
    Material,
    Neutral,
    Map,
}

/// The maps the brush paints in BAKE mode, one per texture set: where the rays leave straight from the surface, and
/// where the cage is pulled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BakePaint {
    Skew,
    Cage,
}

impl BakePaint {
    fn id(self) -> &'static str {
        match self {
            BakePaint::Skew => "skew",
            BakePaint::Cage => "cage",
        }
    }
    /// How the viewports show it: (nothing painted, fully painted).
    fn colors(self) -> ([f32; 3], [f32; 3]) {
        match self {
            BakePaint::Skew => ([0.17, 0.17, 0.18], [1.0; 3]),
            BakePaint::Cage => ([0.8; 3], [0.0; 3]),
        }
    }
}

/// Baking visualization: what is drawn over the 3D view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Visual {
    pub only_set: bool,
    pub low: bool,
    pub high: bool,
    pub errors: bool,
    pub cage: bool,
    pub wire: bool,
    pub seams: bool,
    high_color: Color32,
    error_color: Color32,
    cage_color: Color32,
    wire_color: Color32,
    seam_color: Color32,
    cage_opacity: f32,
    wire_opacity: f32,
}

impl Default for Visual {
    fn default() -> Self {
        Self {
            only_set: true,
            low: true,
            high: false,
            errors: false,
            cage: false,
            wire: false,
            seams: false,
            high_color: Color32::from_rgb(80, 130, 230),
            error_color: Color32::from_rgb(230, 50, 40),
            cage_color: Color32::from_rgb(120, 200, 150),
            wire_color: Color32::from_rgb(200, 230, 210),
            seam_color: Color32::from_rgb(230, 40, 210),
            cage_opacity: 0.4,
            wire_opacity: 0.4,
        }
    }
}

impl Visual {
    fn any(&self) -> bool {
        self.high || self.errors || self.cage || self.wire || self.seams
    }
}

/// The high-poly files as loaded (path, size, time) and the low poly they were fitted to.
type HighKey = (Vec<(PathBuf, u64, Option<std::time::SystemTime>)>, u64);
/// The loaded high poly, kept between bakes. The lock is held while loading, so only worker threads take it.
type HighCache = Arc<Mutex<Option<(HighKey, Arc<HighPolyScene>)>>>;

fn cached_high(cache: &HighCache, key: HighKey, mesh: &crate::mesh::Mesh) -> Result<Arc<HighPolyScene>, String> {
    let mut slot = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((k, h)) = slot.as_ref() {
        if *k == key {
            return Ok(h.clone());
        }
    }
    *slot = None;
    let files: Vec<PathBuf> = key.0.iter().map(|f| f.0.clone()).collect();
    let h = Arc::new(shard_engine::bake::load_high_poly(&files, mesh, crate::config::config_dir().map(|d| d.join("high_poly_cache")).as_deref()).map_err(|e| format!("high poly: {e}"))?);
    *slot = Some((key, h.clone()));
    Ok(h)
}

/// The shapes of one set's bake and the request they answer.
struct ShapesView {
    key: String,
    data: Shapes,
    high: Option<Arc<HighPolyScene>>,
}

pub struct BakeState {
    /// Per texture set: ticked for the next bake.
    pub sets: Vec<bool>,
    /// Per texture set: its ticked bakers (in [`ALL_MAPS`] order).
    pub set_maps: Vec<[bool; 10]>,
    /// Per texture set: its skew correction settings, its painted skew map and its painted cage reduction (the
    /// overlay's alpha is the amount, rows like the textures; None = not painted).
    pub skew: Vec<SkewSettings>,
    pub skew_canvas: Vec<Option<crate::paint::PaintTexture>>,
    pub cage_canvas: Vec<Option<crate::paint::PaintTexture>>,
    /// The map the brush paints on the active set; the viewports show it meanwhile.
    pub painting: Option<BakePaint>,
    /// Texture sets that share their settings: a group for each baker (in [`ALL_MAPS`] order) and one for the common
    /// settings, as a flag per set.
    pub links: [Vec<bool>; 11],
    paint_dirty: bool,
    paint_rev: u64,
    paint_upload: Option<std::time::Instant>,
    /// Where the UV-view brush was at the last frame of the drag.
    uv_last: Option<egui::Pos2>,
    /// Share of the Bake Settings window given to the common settings (above the separator).
    pub settings_split: f32,
    /// Per texture set: its common and per-baker settings (output size and antialiasing included).
    pub set_settings: Vec<Settings>,
    /// High-poly files (the project's when it is there), baked as one scene, and whether to use them.
    pub high_files: Vec<PathBuf>,
    pub use_high: bool,
    pub cage_file: Option<PathBuf>,
    high_cache: HighCache,
    /// Per texture set: the bakers that bake again by themselves when something they depend on changes.
    pub auto: Vec<[bool; 10]>,
    /// What each automatic map (set, baker) was last baked from, the ones to bake and when the last change came.
    auto_seen: std::collections::HashMap<(usize, usize), String>,
    auto_pending: std::collections::BTreeSet<(usize, usize)>,
    auto_at: Option<std::time::Instant>,
    /// Counts the changes of the painted maps.
    paint_edits: u64,
    pub view: BakeView,
    /// The view the renderer was last given (None outside BAKE mode).
    view_shown: Option<(BakeView, Map)>,
    pub visual: Visual,
    visual_open: bool,
    shapes: Option<ShapesView>,
    shapes_job: Option<(String, Receiver<Result<(Shapes, Option<Arc<HighPolyScene>>), String>>)>,
    shapes_failed: Option<(String, String)>,
    shapes_drawn: Option<String>,
    /// Texture set whose cage distances are to be fitted when its shapes arrive.
    auto_cage: Option<usize>,
    /// Sets baked while the mesh map was on view: composed again when the layers are.
    recompose: std::collections::BTreeSet<usize>,
    /// Files baked in this session that no saved document names: replacing one deletes it.
    fresh: std::cell::RefCell<std::collections::HashSet<PathBuf>>,
    pub job: Option<BakeJob>,
    pub result: Option<String>,
    /// The baker whose settings the Mesh Map Settings window shows, and the map the UV view shows.
    pub selected_map: Map,
    pub log: Vec<String>,
    pub log_tab: LogTab,
    /// For the projects's sets whose settings were read: the project file they came from.
    loaded_for: Option<std::path::PathBuf>,
    preview: Option<(String, egui::TextureHandle)>,
    uv_edges: Option<(usize, u64, Vec<[egui::Pos2; 2]>)>,
    /// Baked maps assigned in this session: `(set name, usage, file)`, saved with the project.
    pub assigned: Vec<(String, u32, std::path::PathBuf)>,
}

impl Default for BakeState {
    fn default() -> Self {
        Self {
            sets: Vec::new(),
            set_maps: Vec::new(),
            skew: Vec::new(),
            skew_canvas: Vec::new(),
            cage_canvas: Vec::new(),
            painting: None,
            links: Default::default(),
            paint_dirty: false,
            paint_rev: 0,
            paint_upload: None,
            uv_last: None,
            settings_split: 0.58,
            set_settings: Vec::new(),
            high_files: Vec::new(),
            use_high: true,
            cage_file: None,
            high_cache: Default::default(),
            auto: Vec::new(),
            auto_seen: Default::default(),
            auto_pending: Default::default(),
            auto_at: None,
            paint_edits: 0,
            view: BakeView::Material,
            view_shown: None,
            visual: Visual::default(),
            visual_open: false,
            shapes: None,
            shapes_job: None,
            shapes_failed: None,
            shapes_drawn: None,
            auto_cage: None,
            recompose: Default::default(),
            fresh: Default::default(),
            job: None,
            result: None,
            selected_map: Map::Normal,
            log: Vec::new(),
            log_tab: LogTab::Process,
            loaded_for: Some(std::path::PathBuf::from("\u{0}")),
            preview: None,
            uv_edges: None,
            assigned: Vec::new(),
        }
    }
}

/// Index of the common settings in [`BakeState::links`].
const COMMON: usize = 10;

impl BakeState {
    fn canvases(&self, kind: BakePaint) -> &Vec<Option<crate::paint::PaintTexture>> {
        match kind {
            BakePaint::Skew => &self.skew_canvas,
            BakePaint::Cage => &self.cage_canvas,
        }
    }

    fn canvases_mut(&mut self, kind: BakePaint) -> &mut Vec<Option<crate::paint::PaintTexture>> {
        match kind {
            BakePaint::Skew => &mut self.skew_canvas,
            BakePaint::Cage => &mut self.cage_canvas,
        }
    }

    fn linked(&self, group: usize, set: usize) -> bool {
        self.links[group].get(set).copied().unwrap_or(false)
    }

    /// Link set `i` for `group`, with the set on screen (`active`) as the one the group takes its settings from; a
    /// group of one is no group.
    fn set_link(&mut self, group: usize, active: usize, i: usize, on: bool) {
        let g = &mut self.links[group];
        g[i] = on;
        if on {
            g[active] = true;
        } else if g.iter().filter(|v| **v).count() < 2 {
            g.fill(false);
        }
    }

    /// Give the sets linked with `set` its settings.
    fn follow_links(&mut self, set: usize) {
        for group in 0..self.links.len() {
            let members: Vec<usize> = (0..self.set_settings.len()).filter(|i| *i != set && self.linked(group, *i)).collect();
            if !self.linked(group, set) || members.is_empty() {
                continue;
            }
            let Some(from) = self.set_settings.get(set).cloned() else { return };
            for i in members {
                let to = &mut self.set_settings[i];
                if group == COMMON {
                    if (&to.common, &to.high_poly, &to.cage) != (&from.common, &from.high_poly, &from.cage) {
                        (to.common, to.high_poly, to.cage) = (from.common, from.high_poly.clone(), from.cage);
                    }
                    continue;
                }
                let (f, t) = (&from.maps, &mut to.maps);
                match ALL_MAPS[group] {
                    Map::AmbientOcclusion => t.ao.parameters = f.ao.parameters,
                    Map::Curvature => t.curvature.parameters = f.curvature.parameters,
                    Map::Position => t.position.parameters = f.position.parameters,
                    Map::Thickness => t.thickness.parameters = f.thickness.parameters,
                    Map::Height => t.height.parameters = f.height.parameters,
                    Map::BentNormal => t.bent_normal.parameters = f.bent_normal.parameters,
                    Map::Id => t.id.parameters = f.id.parameters,
                    Map::Normal | Map::WorldNormal | Map::Opacity => {}
                }
            }
        }
    }

    /// Another document takes the session's place: drop the running bake and everything tied to the old meshes.
    pub(crate) fn forget(&mut self) {
        if let Some(j) = &self.job {
            j.progress.cancel();
        }
        *self = BakeState { settings_split: self.settings_split, visual: self.visual, visual_open: self.visual_open, view_shown: self.view_shown, ..Default::default() };
    }
}

impl AppState {
    /// Set BAKE mode up for a diagnostic picture (`SHARD_SHOT_BAKE`).
    pub fn bake_shot(&mut self, ctx: &egui::Context, mode: &str) {
        if let Some(h) = std::env::var_os("SHARD_SHOT_BAKE_HIGH") {
            self.bake.high_files = vec![h.into()];
        }
        match mode {
            "map" => self.bake.view = BakeView::Map,
            "neutral" => self.bake.view = BakeView::Neutral,
            "shapes" => {
                self.bake.visual = Visual { high: true, errors: true, cage: true, wire: true, seams: true, ..self.bake.visual };
                self.bake.visual_open = true;
                while self.baking && self.bake.shapes_drawn.is_none() && self.bake.shapes_failed.is_none() {
                    self.bake_window(ctx);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            _ => {}
        }
    }
}

enum BakeMsg {
    /// A set is ready; `true` for the quick pass of an automatic bake.
    Set(BakedSet, bool),
    Done(Result<(), String>),
}

pub struct BakeJob {
    progress: Arc<BakeProgress>,
    current: Arc<std::sync::atomic::AtomicUsize>,
    rx: Receiver<BakeMsg>,
    t0: std::time::Instant,
    sets: Vec<usize>,
    maps: usize,
    /// The (set, baker) pairs of an automatic bake.
    auto: Vec<(usize, usize)>,
}

impl AppState {
    /// Mode > Bake Mesh Maps (F8): enter BAKE mode, reading the project's bake settings the first time.
    pub fn open_bake(&mut self) {
        if self.bake_source().is_none() || self.bitmaps.is_none() || self.scene.mesh.indices.is_empty() {
            self.status = "Bake: open a project or import a mesh first".into();
            return;
        }
        self.sync_bake_state();
        self.baking = true;
        self.material = false;
    }

    /// Per-set bake state for the sets of the session: the project's ticks, bakers and skew settings when it was
    /// opened from a project, the defaults otherwise.
    fn sync_bake_state(&mut self) {
        let n = self.stacks.len();
        if self.bake.loaded_for.as_ref() == Some(&self.project_path.clone().unwrap_or_default()) && self.bake.sets.len() == n {
            return;
        }
        let per_set = self.project_path.as_deref().map(shard_engine::bake::project_set_bakes).unwrap_or_default();
        let active = self.active();
        let b = &mut self.bake;
        b.sets.clear();
        b.set_maps.clear();
        b.skew.clear();
        b.set_settings.clear();
        b.auto = vec![[false; 10]; n];
        b.auto_seen.clear();
        b.auto_pending.clear();
        b.skew_canvas = (0..n).map(|_| None).collect();
        b.cage_canvas = (0..n).map(|_| None).collect();
        b.links = std::array::from_fn(|_| vec![false; n]);
        b.painting = None;
        for (i, st) in self.stacks.iter().enumerate() {
            let mut settings = self.project_path.as_deref().and_then(|p| shard_engine::bake::project_settings_for(p, Some(&st.name))).unwrap_or_else(default_settings);
            settings.maps.position.parameters.scale = tc::PositionNormalizationScale::PerMaterial;
            b.set_settings.push(settings);
            match per_set.get(&st.name) {
                Some(p) => {
                    b.sets.push(p.selected);
                    b.set_maps.push(ALL_MAPS.map(|m| p.maps.contains(&m)));
                    b.skew.push(p.skew);
                }
                None => {
                    b.sets.push(i == active);
                    b.set_maps.push(DEFAULT_MAPS);
                    b.skew.push(SkewSettings::default());
                }
            }
        }
        if !b.sets.iter().any(|v| *v) {
            if let Some(v) = b.sets.get_mut(active) {
                *v = true;
            }
        }
        b.high_files = self.project_path.as_deref().and_then(shard_engine::bake::project_high_poly).filter(|p| p.exists()).into_iter().collect();
        b.cage_file = self.project_path.as_deref().and_then(shard_engine::bake::project_cage).filter(|p| p.exists());
        b.loaded_for = Some(self.project_path.clone().unwrap_or_default());
        b.preview = None;
        b.uv_edges = None;
    }

    fn bake_settings_mut(&mut self, set: usize) -> &mut Settings {
        if self.bake.set_settings.len() <= set {
            self.bake.set_settings.resize_with(set + 1, default_settings);
        }
        &mut self.bake.set_settings[set]
    }

    /// Paint the skew or the cage map, or neither: the viewports show the map while it is painted.
    pub(crate) fn set_bake_painting(&mut self, kind: Option<BakePaint>) {
        self.bake.painting = kind;
        if kind.is_some() {
            self.bake.preview = None;
            self.upload_paint_view();
        } else {
            self.refresh_view();
        }
    }

    fn bake_canvas_mut(&mut self, kind: BakePaint, set: usize) -> Option<&mut crate::paint::PaintTexture> {
        let (w, h) = self.scene.texs.get(set).map(|t| (t.w, t.h))?;
        let all = self.bake.canvases_mut(kind);
        if all.len() <= set {
            all.resize_with(set + 1, || None);
        }
        let c = all[set].get_or_insert_with(|| {
            let mut c = crate::paint::PaintTexture::new(w, h);
            c.set_base_solid(kind.colors().0);
            c
        });
        Some(c)
    }

    /// The painted amount of set `set` (None when nothing is painted).
    fn bake_paint_map(&self, kind: BakePaint, set: usize) -> Option<PaintMap> {
        let c = self.bake.canvases(kind).get(set)?.as_ref().filter(|c| c.has_paint())?;
        let (rgba, w, h) = c.overlay();
        Some(PaintMap { width: w, height: h, values: rgba.chunks_exact(4).map(|p| p[3] as f32 / 255.0).collect() })
    }

    /// The share of the cage distances the baker keeps on set `set`.
    fn cage_paint_map(&self, set: usize) -> Option<PaintMap> {
        let mut m = self.bake_paint_map(BakePaint::Cage, set)?;
        m.values.iter_mut().for_each(|v| *v = 1.0 - *v);
        Some(m)
    }

    /// A brush stroke in BAKE mode: it paints the map being painted on the active set, and nothing otherwise (the
    /// layers are not painted in this mode).
    pub(crate) fn bake_stroke(&mut self, aspect: f32, vp: (f32, f32), ndc: glam::Vec2, prev: Option<glam::Vec2>) -> Option<glam::Vec2> {
        let kind = self.bake.painting?;
        let set = self.active();
        let mut canvas = std::mem::replace(self.bake_canvas_mut(kind, set)?, crate::paint::PaintTexture::new(1, 1));
        std::mem::swap(&mut self.scene.texs[set], &mut canvas);
        let color = self.scene.brush.color;
        self.scene.brush.color = kind.colors().1;
        let r = self.scene.paint_stroke(aspect, vp, ndc, prev);
        self.scene.brush.color = color;
        std::mem::swap(&mut self.scene.texs[set], &mut canvas);
        self.bake.canvases_mut(kind)[set] = Some(canvas);
        self.bake.paint_dirty = true;
        r
    }

    /// Record the painted map of the active set for undo while a stroke changes it.
    pub(crate) fn begin_bake_stroke(&mut self) {
        let set = self.active();
        if let Some(c) = self.bake.painting.and_then(|k| self.bake_canvas_mut(k, set)) {
            c.begin_stroke();
        }
    }

    pub(crate) fn end_bake_stroke(&mut self) {
        let set = self.active();
        let Some(kind) = self.bake.painting else { return };
        let tiles = self.bake.canvases_mut(kind).get_mut(set).and_then(|c| c.as_mut()).and_then(|c| c.end_stroke());
        if let Some(tiles) = tiles {
            self.bake.paint_edits += 1;
            self.push_undo(UndoEntry::BakePaint { kind, set, tiles });
        }
    }

    pub(crate) fn swap_bake_paint(&mut self, kind: BakePaint, set: usize, tiles: Vec<crate::paint::TileSnap>) -> Vec<crate::paint::TileSnap> {
        let Some(Some(c)) = self.bake.canvases_mut(kind).get_mut(set) else { return Vec::new() };
        let prev = c.swap_tiles(tiles);
        c.recheck_paint();
        self.bake.paint_dirty = true;
        self.bake.paint_edits += 1;
        prev
    }

    /// Show the painted maps in the 3D view (every 40 ms at most while painting).
    fn upload_paint_view(&mut self) {
        let Some(kind) = self.bake.painting else { return };
        let empty: Vec<u8> = kind.colors().0.iter().map(|v| (v * 255.0) as u8).chain([255]).collect();
        let images: Vec<(u32, u32, Vec<u8>)> = (0..self.stacks.len())
            .map(|i| match self.bake.canvases(kind).get(i).and_then(|c| c.as_ref()) {
                Some(c) => (c.w, c.h, c.resolve_full()),
                None => (1, 1, empty.clone()),
            })
            .collect();
        self.render_cmds.push(RenderCmd::SetView(Some(images)));
        self.bake.paint_dirty = false;
        self.bake.paint_rev += 1;
        self.bake.paint_upload = Some(std::time::Instant::now());
    }

    /// The row that paints map `kind` of `set`: the button, its state and Clear.
    fn paint_row(&mut self, ui: &mut egui::Ui, set: usize, kind: BakePaint, label: &str, hint: &str) {
        let painted = self.bake.canvases(kind).get(set).is_some_and(|c| c.as_ref().is_some_and(|c| c.has_paint()));
        let on = self.bake.painting == Some(kind);
        ui.horizontal(|ui| {
            let text = RichText::new(label).color(if on { theme::accent_hover() } else { theme::TEXT });
            if ui.add(egui::Button::new(text).selected(on)).on_hover_text(hint).clicked() {
                self.set_bake_painting((!on).then_some(kind));
            }
            ui.label(RichText::new(if painted { "painted" } else { "not painted" }).size(9.0).color(theme::TEXT_DIM));
            if painted && ui.small_button("Clear").clicked() {
                if let Some(Some(c)) = self.bake.canvases_mut(kind).get_mut(set) {
                    let tiles = c.clear_paint_recorded();
                    self.push_undo(UndoEntry::BakePaint { kind, set, tiles });
                }
                self.bake.paint_dirty = true;
                self.bake.paint_edits += 1;
            }
        });
    }

    /// The menu that links the active set with others for `group`.
    fn link_menu(&mut self, ui: &mut egui::Ui, set: usize, group: usize) {
        let n = self.stacks.len();
        if n < 2 {
            return;
        }
        let count = self.bake.links[group].iter().filter(|v| **v).count();
        let on = self.bake.linked(group, set);
        let text = RichText::new(if on { format!("Linked ({count})") } else { "Link".into() }).size(9.0).color(if on { theme::accent_hover() } else { theme::TEXT_DIM });
        ui.menu_button(text, |ui| {
            if self.bake.links[group].len() != n {
                self.bake.links[group] = vec![false; n];
            }
            if ui.button("Link all Texture Sets").clicked() {
                self.bake.links[group] = vec![true; n];
                ui.close_menu();
            }
            if ui.add_enabled(count > 0, egui::Button::new("Unlink all")).clicked() {
                self.bake.links[group] = vec![false; n];
                ui.close_menu();
            }
            ui.separator();
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                for i in 0..n {
                    let mut v = self.bake.links[group][i];
                    if ui.checkbox(&mut v, &self.stacks[i].name).changed() {
                        self.bake.set_link(group, set, i, v);
                    }
                }
            });
        })
        .response
        .on_hover_text("Texture sets that share these settings; they take the ones on screen");
    }

    /// The painted maps for the saved project: one grey PNG per painted set in `<project>_bakes`, paths relative to
    /// the project when they are inside its folder.
    pub(crate) fn bake_paint_json(&self, project: &std::path::Path) -> serde_json::Value {
        let dir = project.with_file_name(format!("{}_bakes", project.file_stem().and_then(|s| s.to_str()).unwrap_or("project")));
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        let mut out = Vec::new();
        for (set, st, kind) in self.stacks.iter().enumerate().flat_map(|(i, s)| [BakePaint::Skew, BakePaint::Cage].map(|k| (i, s, k))) {
            let Some(m) = self.bake_paint_map(kind, set) else { continue };
            let safe: String = st.name.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
            let path = dir.join(format!("{safe}_{}.png", kind.id()));
            let img = shard_compose::Image { w: m.width, h: m.height, n: 1, data: m.values };
            if std::fs::create_dir_all(&dir).is_err() || shard_engine::oracle::write_png16(&path, &img).is_err() {
                continue;
            }
            let rel = path.strip_prefix(base).map(|r| r.to_string_lossy().replace('\\', "/")).ok();
            let k = self.bake.skew.get(set).copied().unwrap_or_default();
            out.push(serde_json::json!({ "set": st.name, "kind": kind.id(), "path": path.to_string_lossy(), "rel": rel,
                "edge_protection": k.edge_protection, "edge_distance": k.edge_distance, "edge_contrast": k.edge_contrast }));
        }
        serde_json::Value::Array(out)
    }

    /// Re-load the painted maps saved with a project (without a kind: a skew map).
    pub(crate) fn restore_bake_paint(&mut self, project: &std::path::Path, v: &serde_json::Value) {
        self.sync_bake_state();
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        for e in v.as_array().into_iter().flatten() {
            let Some(set) = e["set"].as_str().and_then(|n| self.stacks.iter().position(|s| s.name == n)) else { continue };
            let kind = if e["kind"].as_str() == Some(BakePaint::Cage.id()) { BakePaint::Cage } else { BakePaint::Skew };
            let cands = [e["rel"].as_str().map(|r| base.join(r)), e["path"].as_str().map(std::path::PathBuf::from)];
            let Some(img) = cands.into_iter().flatten().find(|p| p.exists()).and_then(|p| shard_engine::bitmaps::read_image_file(&p)) else { continue };
            let c = kind.colors().1.map(|v| (v * 255.0) as u8);
            let rgba: Vec<u8> = img.data.chunks_exact(img.n as usize).flat_map(|p| [c[0], c[1], c[2], (p[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8]).collect();
            if let Some(c) = self.bake_canvas_mut(kind, set) {
                c.set_overlay(img.w, img.h, &rgba);
            }
            if let (BakePaint::Skew, Some(k)) = (kind, self.bake.skew.get_mut(set)) {
                k.edge_protection = e["edge_protection"].as_bool().unwrap_or(k.edge_protection);
                k.edge_distance = e["edge_distance"].as_f64().map_or(k.edge_distance, |x| x as f32);
                k.edge_contrast = e["edge_contrast"].as_f64().map_or(k.edge_contrast, |x| x as f32);
            }
        }
    }

    /// The file the session's mesh comes from: the bakes are written next to it.
    fn bake_source(&self) -> Option<std::path::PathBuf> {
        self.project_path.clone().or_else(|| self.scene.mesh_path.clone())
    }

    /// Texture set `set` with its ticked bakers and its settings.
    fn set_bake(&self, set: usize) -> SetBake {
        SetBake {
            set,
            maps: ticked_maps(self.bake.set_maps.get(set)),
            skew: self.bake_paint_map(BakePaint::Skew, set).map(Arc::new),
            cage_paint: self.cage_paint_map(set).map(Arc::new),
            skew_settings: self.bake.skew.get(set).copied().unwrap_or_default(),
            settings: self.bake.set_settings.get(set).cloned(),
        }
    }

    /// The ticked texture sets that have a baker ticked.
    fn sets_to_bake(&self) -> Vec<usize> {
        (0..self.stacks.len()).filter(|i| self.bake.sets.get(*i).copied().unwrap_or(false) && !ticked_maps(self.bake.set_maps.get(*i)).is_empty()).collect()
    }

    fn bake_jobs(&self) -> Vec<SetBake> {
        self.sets_to_bake().into_iter().map(|set| self.set_bake(set)).collect()
    }

    pub(crate) fn start_bake(&mut self) {
        self.sync_bake_state();
        let jobs = self.bake_jobs();
        self.run_bake(jobs, &[], Vec::new());
    }

    /// Bake one map of the active set; the other ticked sets occlude it as in a full bake.
    fn bake_one(&mut self, map: usize) {
        let set = self.active();
        self.run_maps(vec![(set, map)], false);
    }

    fn run_maps(&mut self, maps: Vec<(usize, usize)>, auto: bool) {
        let Some(&(set, _)) = maps.first() else { return };
        let job = SetBake { maps: maps.iter().map(|m| ALL_MAPS[m.1]).collect(), ..self.set_bake(set) };
        let others: Vec<usize> = (0..self.stacks.len()).filter(|i| *i != set && self.bake.sets.get(*i).copied().unwrap_or(false)).collect();
        self.run_bake(vec![job], &others, if auto { maps } else { Vec::new() });
    }

    /// The high-poly files in use, identified by what is on the disk now.
    fn high_key(&self) -> Option<HighKey> {
        if !self.bake.use_high || self.bake.high_files.is_empty() {
            return None;
        }
        let files = self.bake.high_files.iter().map(|p| {
            let m = std::fs::metadata(p).ok();
            (p.clone(), m.as_ref().map_or(0, |m| m.len()), m.and_then(|m| m.modified().ok()))
        });
        Some((files.collect(), self.scene.mesh.fingerprint()))
    }

    fn run_bake(&mut self, jobs: Vec<SetBake>, occluders: &[usize], auto: Vec<(usize, usize)>) {
        let Some(project) = self.bake_source() else { return };
        if jobs.is_empty() || self.bake.job.is_some() {
            return;
        }
        let dir = project.with_file_name(format!("{}_bakes", project.file_stem().and_then(|s| s.to_str()).unwrap_or("project")));
        for j in &jobs {
            for (k, _) in ALL_MAPS.iter().enumerate().filter(|(_, m)| j.maps.contains(m)) {
                let key = self.map_key(j.set, k);
                self.bake.auto_seen.insert((j.set, k), key);
                self.bake.auto_pending.remove(&(j.set, k));
            }
        }
        let mesh = self.scene.mesh.clone();
        let progress = Arc::new(BakeProgress::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let high_key = self.high_key().filter(|_| jobs.iter().any(|j| j.settings.as_ref().is_none_or(|s| !s.high_poly.use_low_as_high)));
        let cage_file = self.bake.cage_file.clone().filter(|_| high_key.is_some() && jobs.iter().any(|j| j.settings.as_ref().is_some_and(|s| s.cage.kind == tc::CageType::CustomFile)));
        let current = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (p, c, cache) = (progress.clone(), current.clone(), self.bake.high_cache.clone());
        let sets: Vec<usize> = jobs.iter().map(|j| j.set).collect();
        let maps = jobs.iter().map(|j| j.maps.len()).sum();
        if auto.is_empty() {
            let names: Vec<&str> = sets.iter().filter_map(|s| self.stacks.get(*s).map(|st| st.name.as_str())).collect();
            self.bake.log.push(format!("Baking {maps} map(s) of {} texture set(s): {}", sets.len(), names.join(", ")));
            for f in high_key.iter().flat_map(|h| &h.0) {
                self.bake.log.push(format!("High poly: {}", f.0.display()));
            }
            if let Some(f) = &cage_file {
                self.bake.log.push(format!("Cage: {}", f.display()));
            }
        }
        let occluders = occluders.to_vec();
        let quick = if auto.is_empty() { Vec::new() } else { quick_pass(&jobs) };
        std::thread::spawn(move || {
            let run = || -> Result<(), String> {
                let high = high_key.map(|k| cached_high(&cache, k, &mesh)).transpose()?;
                let cage = match (&high, &cage_file) {
                    (Some(h), Some(f)) => Some(h.load_cage(f)?),
                    _ => None,
                };
                for (jobs, draft) in [(&quick, true), (&jobs, false)] {
                    if !jobs.is_empty() {
                        bake_to_files(&mesh, jobs, &occluders, 1024, high.as_deref(), cage.as_ref(), &dir, &p, &c, &mut |b| {
                            let _ = tx.send(BakeMsg::Set(b, draft));
                        })?;
                    }
                }
                Ok(())
            };
            let r = run();
            let _ = tx.send(BakeMsg::Done(r));
        });
        self.bake.result = None;
        self.bake.job = Some(BakeJob { progress, current, rx, t0: std::time::Instant::now(), sets, maps, auto });
    }

    /// Everything map `k` of `set` is baked from, as text.
    fn map_key(&self, set: usize, k: usize) -> String {
        let s = self.bake.set_settings.get(set).cloned().unwrap_or_else(default_settings);
        let name = ["normal", "world_normal", "id", "ao", "curvature", "position", "thickness", "height", "bent_normal", "opacity"][k];
        let own = serde_json::to_value(&s.maps).ok().map(|v| v[name]["parameters"].to_string());
        let shared = serde_json::to_string(&(&s.common, &s.high_poly, &s.cage, self.bake.skew.get(set))).unwrap_or_default();
        format!("{own:?} {shared} {} {:?} {} {:?}", self.bake.paint_edits, self.bake.high_files, self.bake.use_high, self.bake.cage_file)
    }

    /// Bake again the maps set to follow their settings, once the change has settled.
    fn auto_rebake(&mut self, ctx: &egui::Context) {
        const SETTLE: std::time::Duration = std::time::Duration::from_millis(200);
        if !self.baking {
            return;
        }
        let set = self.active();
        let flags = self.bake.auto.get(set).copied().unwrap_or_default();
        let mut changed = false;
        for k in (0..10).filter(|k| flags[*k]) {
            let key = self.map_key(set, k);
            if self.bake.auto_seen.get(&(set, k)) != Some(&key) {
                self.bake.auto_seen.insert((set, k), key);
                self.bake.auto_pending.insert((set, k));
                changed = true;
            }
        }
        if changed {
            self.bake.auto_at = Some(std::time::Instant::now());
            if let Some(job) = self.bake.job.as_mut().filter(|j| !j.auto.is_empty()) {
                job.progress.cancel();
                self.bake.auto_pending.extend(std::mem::take(&mut job.auto));
            }
        }
        let auto = &self.bake.auto;
        self.bake.auto_pending.retain(|(s, k)| auto.get(*s).is_some_and(|f| f[*k]));
        let Some(&(first, _)) = self.bake.auto_pending.first() else { return };
        if self.bake.auto_at.is_some_and(|t| t.elapsed() < SETTLE) || ctx.input(|i| i.pointer.any_down()) {
            ctx.request_repaint_after(SETTLE);
        } else if self.bake.job.is_none() {
            let maps = self.bake.auto_pending.iter().filter(|m| m.0 == first).copied().collect();
            self.run_maps(maps, true);
        }
    }

    fn finish_set(&mut self, b: BakedSet, draft: bool) {
        let Some(name) = self.stacks.get(b.set).map(|s| s.name.clone()) else { return };
        for f in &b.files {
            let path = PathBuf::from(f.url.strip_prefix(shard_engine::bake::BAKED).unwrap_or(&f.url));
            let old = self.bake.assigned.iter().find(|(n, u, _)| *n == name && *u == f.usage).map(|a| a.2.clone());
            self.assign_baked(&name, f.usage, &path);
            self.bake.fresh.borrow_mut().insert(path);
            if let Some(old) = old.filter(|o| self.bake.fresh.borrow_mut().remove(o)) {
                let _ = std::fs::remove_file(old);
            }
        }
        self.edit_rev += 1;
        self.bake.preview = None;
        self.bake.view_shown = None;
        if !draft {
            self.bake.recompose.insert(b.set);
            self.bake.log.push(format!("{name}: {} map(s) in {:.1} s on {}", b.files.len(), b.secs, b.tracer));
        }
    }

    /// Point texture set `name`'s mesh map `usage` at a baked file (the generators, the viewport AO and the export
    /// read it from now on).
    pub(crate) fn assign_baked(&mut self, name: &str, usage: u32, path: &std::path::Path) {
        let head = shard_engine::compose::assignment_records(name, &[(usage, String::new())]).remove(0);
        self.bake_urls.retain(|u| !u.starts_with(&head));
        self.bake_urls.push(format!("{head}{}{}", shard_engine::bake::BAKED, path.display()));
        if let Some(set) = self.stacks.iter().position(|s| s.name == name) {
            self.normal_sent.remove(&set);
            self.ao_padded.remove(&set);
        }
        self.bake.assigned.retain(|(n, u, _)| !(n == name && *u == usage));
        self.bake.assigned.push((name.to_string(), usage, path.to_path_buf()));
    }

    /// The resource assigned to set `set` for mesh map `usage` (any of the ten).
    fn assigned_url(&self, set: usize, usage: u32) -> Option<String> {
        let name = &self.stacks.get(set)?.name;
        let head = shard_engine::compose::assignment_records(name, &[(usage, String::new())]).remove(0);
        self.bake_urls.iter().find_map(|u| u.strip_prefix(&head).map(str::to_string))
    }

    /// The baked maps for the saved project file: paths relative to `project` when they are inside its folder.
    pub(crate) fn baked_json(&self, project: &std::path::Path) -> serde_json::Value {
        self.bake.fresh.borrow_mut().clear();
        let dir = project.parent().unwrap_or(std::path::Path::new(""));
        serde_json::Value::Array(
            self.bake
                .assigned
                .iter()
                .map(|(n, u, p)| {
                    let rel = p.strip_prefix(dir).map(|r| r.to_string_lossy().replace('\\', "/")).ok();
                    serde_json::json!({ "set": n, "usage": u, "path": p.to_string_lossy(), "rel": rel })
                })
                .collect(),
        )
    }

    /// Re-assign the baked maps saved in a project file whose files still exist.
    pub(crate) fn restore_baked(&mut self, project: &std::path::Path, v: &serde_json::Value) {
        let dir = project.parent().unwrap_or(std::path::Path::new(""));
        for e in v.as_array().into_iter().flatten() {
            let (Some(n), Some(u)) = (e["set"].as_str(), e["usage"].as_u64()) else { continue };
            let cands = [e["rel"].as_str().map(|r| dir.join(r)), e["path"].as_str().map(std::path::PathBuf::from)];
            if let Some(p) = cands.into_iter().flatten().find(|p| p.exists()) {
                self.assign_baked(n, u as u32, &p);
            }
        }
        self.mark_recompose();
    }

    /// The session's bake settings for the saved project (null when BAKE mode was never used).
    pub(crate) fn bake_settings_json(&self, project: &std::path::Path) -> serde_json::Value {
        let b = &self.bake;
        if b.set_settings.len() != self.stacks.len() {
            return serde_json::Value::Null;
        }
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        let file = |p: &PathBuf| serde_json::json!({ "path": p.to_string_lossy(), "rel": p.strip_prefix(base).map(|r| r.to_string_lossy().replace('\\', "/")).ok() });
        let ids = |f: Option<&[bool; 10]>| -> Vec<&str> { ALL_MAPS.iter().zip(f.copied().unwrap_or_default()).filter(|m| m.1).map(|m| m.0.id()).collect() };
        let sets: Vec<serde_json::Value> = (0..self.stacks.len())
            .map(|i| serde_json::json!({ "set": self.stacks[i].name, "bake": b.sets.get(i), "maps": ids(b.set_maps.get(i)), "auto": ids(b.auto.get(i)), "skew": b.skew.get(i), "settings": b.set_settings[i] }))
            .collect();
        let names = |g: &Vec<bool>| -> Vec<&str> { self.stacks.iter().zip(g).filter(|s| *s.1).map(|s| s.0.name.as_str()).collect() };
        let links: serde_json::Map<String, serde_json::Value> = b.links.iter().enumerate().filter(|(_, g)| g.contains(&true)).map(|(k, g)| (link_id(k).to_string(), serde_json::json!(names(g)))).collect();
        serde_json::json!({ "high": b.high_files.iter().map(file).collect::<Vec<_>>(), "use_high": b.use_high, "cage": b.cage_file.as_ref().map(file), "sets": sets, "links": links })
    }

    pub(crate) fn restore_bake_settings(&mut self, project: &std::path::Path, v: &serde_json::Value) {
        let Some(sets) = v["sets"].as_array() else { return };
        self.sync_bake_state();
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        let file = |e: &serde_json::Value| [e["rel"].as_str().map(|r| base.join(r)), e["path"].as_str().map(PathBuf::from)].into_iter().flatten().find(|p| p.exists());
        let flags = |e: &serde_json::Value| ALL_MAPS.map(|m| e.as_array().is_some_and(|a| a.iter().any(|x| x.as_str() == Some(m.id()))));
        let b = &mut self.bake;
        b.high_files = v["high"].as_array().into_iter().flatten().filter_map(file).collect();
        b.use_high = v["use_high"].as_bool().unwrap_or(true);
        b.cage_file = file(&v["cage"]);
        for (k, g) in b.links.iter_mut().enumerate() {
            let names = v["links"][link_id(k)].as_array();
            *g = self.stacks.iter().map(|s| names.is_some_and(|a| a.iter().any(|n| n.as_str() == Some(&s.name)))).collect();
        }
        for e in sets {
            let Some(i) = e["set"].as_str().and_then(|n| self.stacks.iter().position(|s| s.name == n)) else { continue };
            b.sets[i] = e["bake"].as_bool().unwrap_or(b.sets[i]);
            b.set_maps[i] = flags(&e["maps"]);
            b.auto[i] = flags(&e["auto"]);
            if let Ok(s) = serde_json::from_value(e["skew"].clone()) {
                b.skew[i] = s;
            }
            if let Ok(s) = serde_json::from_value(e["settings"].clone()) {
                b.set_settings[i] = s;
            }
        }
        // the maps saved with the project were baked from these settings
        for (i, k) in (0..self.stacks.len()).flat_map(|i| (0..10).map(move |k| (i, k))) {
            if self.bake.auto[i][k] && self.assigned_url(i, shard_engine::bake::usage(ALL_MAPS[k]).unwrap_or(99)).is_some() {
                let key = self.map_key(i, k);
                self.bake.auto_seen.insert((i, k), key);
            }
        }
    }

    /// Every frame: show the painted maps and the bake shapes, collect finished sets, bake what follows its settings.
    pub(crate) fn bake_window(&mut self, ctx: &egui::Context) {
        if self.bake.painting.is_some() && !self.baking {
            self.set_bake_painting(None);
        }
        let set = self.active();
        self.bake.follow_links(set);
        self.bake_messages(ctx);
        self.bake_view_tick();
        self.shapes_tick(ctx);
        self.auto_rebake(ctx);
        if self.bake.painting.is_some() && self.bake.paint_dirty {
            if self.bake.paint_upload.is_none_or(|t| t.elapsed().as_millis() >= 40) {
                self.upload_paint_view();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(40));
            }
        }
    }

    fn bake_messages(&mut self, ctx: &egui::Context) {
        loop {
            let Some(job) = &self.bake.job else { break };
            let end = match job.rx.try_recv() {
                Ok(BakeMsg::Set(b, draft)) => {
                    self.finish_set(b, draft);
                    continue;
                }
                Ok(BakeMsg::Done(r)) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(if job.auto.is_empty() { 100 } else { 30 }));
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("the baker stopped".into()),
            };
            let (secs, count, maps, cancelled) = (job.t0.elapsed().as_secs_f32(), job.sets.len(), job.maps, job.progress.cancel.load(std::sync::atomic::Ordering::Relaxed));
            self.bake.job = None;
            ctx.request_repaint();
            let msg = match end {
                Ok(()) => format!("Baked {maps} map(s) for {count} texture set(s) in {secs:.1} s"),
                Err(_) if cancelled => "Bake cancelled".to_string(),
                Err(e) => format!("Bake failed: {e}"),
            };
            self.bake.log.push(msg.clone());
            self.status = msg.clone();
            self.bake.result = Some(msg);
        }
        if self.bake.job.is_none() && (!self.baking || self.bake.view != BakeView::Map) {
            for set in std::mem::take(&mut self.bake.recompose) {
                self.do_recompose(Some(set));
            }
        }
    }

    /// The per-set pictures BAKE mode puts in the 3D view: `Some(None)` = shaded, `None` = whatever TEXTURE mode shows.
    pub(crate) fn bake_view_images(&self) -> Option<Option<Vec<(u32, u32, Vec<u8>)>>> {
        use shard_compose::BitmapProvider;
        if !self.baking {
            return None;
        }
        match self.bake.view {
            BakeView::Material => None,
            BakeView::Neutral => Some(None),
            BakeView::Map => {
                let usage = shard_engine::bake::usage(self.bake.selected_map)?;
                let image = |i: usize| {
                    let img = self.bitmaps.as_ref()?.bitmap(&self.assigned_url(i, usage)?)?;
                    Some((img.w, img.h, image_rgba8(&img)))
                };
                Some(Some((0..self.stacks.len()).map(|i| image(i).unwrap_or((1, 1, vec![40, 40, 40, 255]))).collect()))
            }
        }
    }

    fn bake_view_tick(&mut self) {
        if !self.baking {
            if self.bake.view_shown.take().is_some() {
                self.render_cmds.push(RenderCmd::Neutral(false));
                self.refresh_view();
            }
            return;
        }
        let want = (self.bake.view, if self.bake.view == BakeView::Map { self.bake.selected_map } else { Map::Normal });
        if self.bake.view_shown != Some(want) && self.bake.painting.is_none() {
            self.bake.view_shown = Some(want);
            self.render_cmds.push(RenderCmd::Neutral(want.0 == BakeView::Neutral));
            self.refresh_view();
        }
    }

    /// Keep the baking visualization up to date: its shapes are computed in the background for the set and settings
    /// on screen, the distances only move them.
    fn shapes_tick(&mut self, ctx: &egui::Context) {
        let set = self.active();
        if let Some((key, rx)) = &self.bake.shapes_job {
            match rx.try_recv() {
                Ok(Ok((data, high))) => {
                    self.bake.shapes = Some(ShapesView { key: key.clone(), data, high });
                    self.bake.shapes_job = None;
                }
                Ok(Err(e)) => {
                    self.status = format!("Baking visualization: {e}");
                    self.bake.shapes_failed = Some((key.clone(), e));
                    self.bake.shapes_job = None;
                    self.bake.auto_cage = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(60)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.bake.shapes_failed = Some((key.clone(), "the shapes could not be computed".into()));
                    self.bake.shapes_job = None;
                    self.bake.auto_cage = None;
                }
            }
        }
        let wanted = self.baking && (self.bake.visual.any() || self.bake.log_tab == LogTab::Matching || self.bake.auto_cage.is_some());
        if !wanted || self.bake.set_settings.len() <= set {
            if self.bake.shapes_drawn.take().is_some() {
                self.render_cmds.push(RenderCmd::BakeShapes(None));
            }
            return;
        }
        let s = &self.bake.set_settings[set];
        let skew = self.bake.skew.get(set).copied().unwrap_or_default();
        let ticked: Vec<usize> = (0..self.stacks.len()).filter(|i| *i == set || self.bake.sets.get(*i).copied().unwrap_or(false)).collect();
        let steer = (s.cage.kind, s.cage.average_normals, s.cage.relative_to_bounding_box);
        let shared = serde_json::to_string(&(&s.high_poly, steer, &skew)).unwrap_or_default();
        let key = format!("{set} {ticked:?} {shared} {} {:?} {:?} {}", self.bake.paint_edits, self.bake.high_files, self.bake.cage_file, self.bake.use_high);
        if self.bake.shapes.as_ref().is_none_or(|v| v.key != key) {
            let failed = self.bake.shapes_failed.as_ref().is_some_and(|f| f.0 == key);
            if self.bake.shapes_job.is_none() && !failed {
                let (settings, paint, high_key, cage_file) = (s.clone(), (self.bake_paint_map(BakePaint::Skew, set), self.cage_paint_map(set)), self.high_key().filter(|_| !s.high_poly.use_low_as_high), self.bake.cage_file.clone().filter(|_| s.cage.kind == tc::CageType::CustomFile));
                let (mesh, cache, (tx, rx)) = (self.scene.mesh.clone(), self.bake.high_cache.clone(), std::sync::mpsc::channel());
                std::thread::spawn(move || {
                    let run = || -> Result<(Shapes, Option<Arc<HighPolyScene>>), String> {
                        let high = high_key.map(|k| cached_high(&cache, k, &mesh)).transpose()?;
                        let cage = match (&high, &cage_file) {
                            (Some(h), Some(f)) => Some(h.load_cage(f)?),
                            _ => None,
                        };
                        let shapes = Session::new(&mesh, &ticked, cage.as_ref())?.shapes(set, &settings, high.as_deref(), Paint { skew: paint.0.as_ref().map(|p| (p, skew)), cage: paint.1.as_ref() })?;
                        Ok((shapes, high))
                    };
                    let _ = tx.send(run());
                });
                self.bake.shapes_job = Some((key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
            return;
        }
        let Some(v) = &self.bake.shapes else { return };
        if self.bake.auto_cage.take_if(|s| *s == set).is_some() {
            match v.data.auto_distances() {
                Some((front, rear)) => {
                    let missed = v.data.missed(front, rear).unwrap_or(0.0) * 100.0;
                    let cage = &mut self.bake.set_settings[set].cage;
                    (cage.max_frontal, cage.max_rear) = (front, rear);
                    self.status = format!("Auto cage: frontal {front:.4}, rear {rear:.4} ({missed:.1}% of the high poly missed)");
                }
                None => self.status = "Auto cage: needs a high poly and the distance based cage".into(),
            }
            self.bake.log.push(self.status.clone());
        }
        let cage = self.bake.set_settings[set].cage;
        let vis = self.bake.visual;
        let lin = |c: Color32, a: f32| {
            let l = egui::Rgba::from(c);
            [l.r(), l.g(), l.b(), a].map(|v| (v * 255.0 + 0.5) as u8)
        };
        let drawn = format!("{key} {} {} {vis:?}", cage.max_frontal, cage.max_rear);
        if self.bake.shapes_drawn.as_ref() == Some(&drawn) {
            return;
        }
        let (shell, reach) = (&v.data.shell, &v.data.reach);
        let has_high = v.high.is_some();
        let corners = if has_high && (vis.cage || vis.wire) { shell.corners(cage.max_frontal) } else { Vec::new() };
        let pairs = |at: &[glam_geom::Vec3], edges: &[[u32; 2]], color: [u8; 4]| -> Vec<Point> { edges.iter().flatten().filter_map(|i| Some(Point { pos: at.get(*i as usize)?.to_array(), color })).collect() };
        let mut lines = if vis.wire { pairs(&corners, &shell.edges, lin(vis.wire_color, vis.wire_opacity)) } else { Vec::new() };
        if vis.seams {
            lines.extend(pairs(&shell.positions, &shell.missing_seams, lin(vis.seam_color, 1.0)));
        }
        let surface = lin(vis.cage_color, vis.cage_opacity);
        let high = v.high.as_ref().filter(|_| vis.high || vis.errors).map(|h| {
            use rayon::prelude::*;
            let (fill, miss) = (lin(vis.high_color, vis.high as u8 as f32), lin(vis.error_color, 1.0));
            let color = |i: usize| match reach.missed(i, cage.max_frontal, cage.max_rear) {
                Some(true) if vis.errors => miss,
                None if vis.only_set => [0; 4],
                _ => fill,
            };
            let points = h.welded().positions.par_iter().enumerate().map(|(i, p)| Point { pos: p.to_array(), color: color(i) }).collect();
            (h.clone(), points)
        });
        let cage = if vis.cage { corners.iter().map(|p| Point { pos: p.to_array(), color: surface }).collect() } else { Vec::new() };
        self.render_cmds.push(RenderCmd::BakeShapes(Some(DrawnShapes { high, cage, lines, occlude: vis.low })));
        self.bake.shapes_drawn = Some(drawn);
    }

    /// The Baking visualization card at the bottom of the 3D view.
    fn visual_card(&mut self, ctx: &egui::Context, free: Rect) {
        let missed = self.bake.shapes.as_ref().filter(|_| self.bake.visual.errors && self.bake.visual_open).and_then(|v| {
            let c = self.bake.set_settings.get(self.active())?.cage;
            let id = egui::Id::new("bake_missed");
            let key = self.bake.shapes_drawn.clone();
            let memo: Option<(Option<String>, Option<f32>)> = ctx.data(|d| d.get_temp(id));
            memo.filter(|m| m.0 == key).map(|m| m.1).unwrap_or_else(|| {
                let m = v.data.missed(c.max_frontal, c.max_rear);
                ctx.data_mut(|d| d.insert_temp(id, (key, m)));
                m
            })
        });
        let busy = self.bake.shapes_job.is_some();
        let has_high = self.high_in_use();
        let b = &mut self.bake;
        egui::Area::new(egui::Id::new("bake_visual")).order(egui::Order::Middle).fade_in(false).pivot(Align2::LEFT_BOTTOM).fixed_pos(pos2(free.min.x + 8.0, free.max.y - 8.0)).show(ctx, |ui| {
            egui::Frame::new().fill(theme::card()).stroke(Stroke::new(1.0, theme::BORDER)).inner_margin(egui::Margin::symmetric(8, 5)).show(ui, |ui| {
                ui.set_width(230.0);
                ui.horizontal(|ui| {
                    if ui.selectable_label(b.visual_open, RichText::new("Baking visualization").size(10.0)).clicked() {
                        b.visual_open = !b.visual_open;
                    }
                    if busy {
                        ui.add(egui::Spinner::new().size(11.0));
                    }
                    if b.visual != Visual::default() && ui.small_button("Reset").clicked() {
                        b.visual = Visual::default();
                    }
                });
                if !b.visual_open {
                    return;
                }
                let v = &mut b.visual;
                let row = |ui: &mut egui::Ui, on: &mut bool, label: &str, color: &mut Color32| {
                    ui.horizontal(|ui| {
                        w::checkbox(ui, on, RichText::new(label).size(10.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.color_edit_button_srgba(color));
                    });
                };
                w::checkbox(ui, &mut v.only_set, RichText::new("Selected texture set only").size(10.0));
                w::checkbox(ui, &mut v.low, RichText::new("Project mesh hides what is behind").size(10.0));
                ui.add_enabled_ui(has_high, |ui| {
                    row(ui, &mut v.high, "High definition mesh", &mut v.high_color);
                    row(ui, &mut v.errors, "Matching error", &mut v.error_color);
                    if let Some(m) = missed {
                        ui.label(RichText::new(format!("{:.1}% of the high poly missed", m * 100.0)).size(9.0).color(theme::TEXT_DIM));
                    }
                    row(ui, &mut v.cage, "Cage surface", &mut v.cage_color);
                    if v.cage {
                        w::form_slider(ui, "Surface opacity", &mut v.cage_opacity, 0.0..=1.0, 2);
                    }
                    row(ui, &mut v.wire, "Cage wireframe", &mut v.wire_color);
                    if v.wire {
                        w::form_slider(ui, "Wireframe opacity", &mut v.wire_opacity, 0.0..=1.0, 2);
                    }
                });
                if !has_high {
                    ui.label(RichText::new("The mesh and cage need a high poly").size(9.0).color(theme::TEXT_DIM));
                }
                row(ui, &mut v.seams, "Hard edges without seam", &mut v.seam_color);
            });
        });
    }

    /// Whether the active set bakes from a high poly.
    fn high_in_use(&self) -> bool {
        self.bake.use_high && !self.bake.high_files.is_empty() && self.bake.set_settings.get(self.active()).is_none_or(|s| !s.high_poly.use_low_as_high)
    }

    /// An automatic bake runs: its settings stay editable, a change starts it over.
    fn bake_is_auto(&self) -> bool {
        self.bake.job.as_ref().is_some_and(|j| !j.auto.is_empty()) || !self.bake.auto_pending.is_empty()
    }

    fn bake_progress(&self) -> Option<(f32, String)> {
        let job = self.bake.job.as_ref()?;
        let k = job.current.load(std::sync::atomic::Ordering::Relaxed);
        let frac = (k as f32 + job.progress.fraction()) / job.sets.len().max(1) as f32;
        let set = job.sets.get(k).and_then(|i| self.stacks.get(*i)).map(|s| s.name.as_str()).unwrap_or("");
        Some((frac, format!("{} / {}  {set}  {:.0}%  {:.0} s", k + 1, job.sets.len(), frac * 100.0, job.t0.elapsed().as_secs_f32())))
    }

    pub(super) fn bake_sets_pane(&mut self, ui: &mut egui::Ui) {
        self.sync_bake_state();
        ui.horizontal(|ui| {
            let n = self.bake.sets.iter().filter(|v| **v).count();
            ui.label(RichText::new(format!("{n} / {} TO BAKE", self.stacks.len())).size(8.0).color(theme::TEXT_DISABLED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("None").clicked() {
                    self.bake.sets.iter_mut().for_each(|v| *v = false);
                }
                if ui.small_button("All").clicked() {
                    self.bake.sets.iter_mut().for_each(|v| *v = true);
                }
            });
        });
        let busy = self.bake.job.is_some();
        egui::ScrollArea::vertical().id_salt("bake_sets").auto_shrink([false, false]).show(ui, |ui| {
            for i in 0..self.stacks.len() {
                let name = self.stacks[i].name.clone();
                let (row, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
                let sel = self.selected_set == i;
                ui.painter().rect_filled(row, 0.0, if sel { theme::SELECTED } else if resp.hovered() { theme::WIDGET_HOVER } else { Color32::TRANSPARENT });
                if sel {
                    ui.painter().rect_filled(Rect::from_min_size(row.min, vec2(2.0, row.height())), 0.0, theme::accent());
                }
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(row.shrink2(vec2(6.0, 0.0))).layout(Layout::left_to_right(Align::Center)));
                child.add_enabled_ui(!busy, |ui| {
                    if let Some(on) = self.bake.sets.get_mut(i) {
                        w::checkbox(ui, on, "");
                    }
                });
                let n_maps = self.bake.set_maps.get(i).map(|m| m.iter().filter(|v| **v).count()).unwrap_or(0);
                child.label(RichText::new(&name).size(10.0).color(if sel { Color32::WHITE } else { theme::TEXT }));
                child.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("{n_maps} maps")).size(8.0).color(theme::TEXT_DISABLED));
                });
                if resp.clicked() {
                    self.selected_set = i;
                    self.bake.preview = None;
                }
            }
        });
    }

    /// Copy the ticked bakers of `set`, and its settings when `settings`, to every set or to the ones ticked to bake.
    fn sync_bakers(&mut self, set: usize, all: bool, settings: bool) {
        let from = self.bake_settings_mut(set).clone();
        let b = &mut self.bake;
        let (maps, skew) = (b.set_maps[set], b.skew.get(set).copied().unwrap_or_default());
        for i in (0..b.set_maps.len()).filter(|i| all || b.sets.get(*i).copied().unwrap_or(false)) {
            b.set_maps[i] = maps;
            if settings {
                b.skew[i] = skew;
                b.set_settings[i] = from.clone();
            }
        }
    }

    pub(super) fn mesh_map_bakers_pane(&mut self, ui: &mut egui::Ui) {
        self.sync_bake_state();
        let set = self.active();
        let set_name = self.stacks.get(set).map(|s| s.name.clone()).unwrap_or_default();
        let busy = self.bake.job.is_some();
        ui.horizontal(|ui| {
            ui.label(RichText::new(set_name.to_uppercase()).size(8.0).color(theme::TEXT_DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("...", |ui| {
                    let Some(cur) = self.bake.set_maps.get(set).copied() else { return };
                    if ui.button("Check all mesh maps").clicked() {
                        self.bake.set_maps[set] = [true; 10];
                        ui.close_menu();
                    }
                    if ui.button("Uncheck all mesh maps").clicked() {
                        self.bake.set_maps[set] = [false; 10];
                        ui.close_menu();
                    }
                    if ui.button("Invert checked mesh maps").clicked() {
                        self.bake.set_maps[set] = cur.map(|v| !v);
                        ui.close_menu();
                    }
                    ui.separator();
                    for (label, all, settings) in [
                        ("Apply checked to the Texture Sets to bake", false, false),
                        ("Apply checked to all Texture Sets", true, false),
                        ("Sync all settings to the Texture Sets to bake", false, true),
                        ("Sync all settings to all Texture Sets", true, true),
                    ] {
                        if ui.button(label).clicked() {
                            self.sync_bakers(set, all, settings);
                            ui.close_menu();
                        }
                    }
                });
            });
        });
        ui.add_space(2.0);
        let common = ui.selectable_label(false, RichText::new("Common settings").size(10.0));
        if common.clicked() {
            self.dock_bake.show(Pane::BakeCommonSettings);
        }
        ui.separator();
        ui.add_enabled_ui(!busy || self.bake_is_auto(), |ui| {
            for (k, m) in ALL_MAPS.iter().enumerate() {
                ui.horizontal(|ui| {
                    if let Some(maps) = self.bake.set_maps.get_mut(set) {
                        w::checkbox(ui, &mut maps[k], "");
                    }
                    let picked = self.bake.selected_map == *m;
                    let has = self.assigned_url(set, shard_engine::bake::usage(*m).unwrap_or(99)).is_some();
                    let text = RichText::new(map_label(*m)).size(10.0).color(if picked { Color32::WHITE } else { theme::TEXT });
                    if ui.selectable_label(picked, text).clicked() {
                        self.bake.selected_map = *m;
                        self.bake.preview = None;
                        self.dock_bake.show(Pane::BakeCommonSettings);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(auto) = self.bake.auto.get_mut(set) {
                            let text = RichText::new("auto").size(8.0).color(if auto[k] { theme::accent_hover() } else { theme::TEXT_DISABLED });
                            if ui.selectable_label(auto[k], text).on_hover_text("Bake this map again by itself when its settings, the cage, the skew or the high poly change").clicked() {
                                auto[k] = !auto[k];
                                if !auto[k] {
                                    self.bake.auto_seen.remove(&(set, k));
                                }
                            }
                        }
                        if has {
                            ui.label(RichText::new("baked").size(8.0).color(theme::accent_hover()));
                        }
                    });
                });
            }
        });
    }

    /// Common Settings over the selected baker's Mesh Map Settings, one window with a separator that resizes them.
    pub(super) fn bake_settings_pane(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        let top_h = (full.height() * self.bake.settings_split).clamp(80.0, (full.height() - 80.0).max(80.0));
        let top = Rect::from_min_size(full.min, vec2(full.width(), top_h));
        let bar = Rect::from_min_size(pos2(full.min.x, top.max.y), vec2(full.width(), 8.0));
        let bottom = Rect::from_min_max(pos2(full.min.x, bar.max.y), full.max);
        let mut a = ui.new_child(egui::UiBuilder::new().max_rect(top).layout(Layout::top_down(Align::Min)));
        a.set_clip_rect(top);
        self.bake_common_pane(&mut a);
        let resp = ui.interact(bar, ui.id().with("bake_settings_split"), Sense::drag());
        let hot = resp.hovered() || resp.dragged();
        ui.painter().hline(bar.x_range(), bar.center().y, Stroke::new(if hot { 2.0 } else { 1.0 }, if hot { theme::accent() } else { theme::BORDER_STRONG }));
        if hot {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if resp.dragged() {
            self.bake.settings_split = ((top_h + resp.drag_delta().y) / full.height().max(1.0)).clamp(0.15, 0.85);
        }
        let mut b = ui.new_child(egui::UiBuilder::new().max_rect(bottom).layout(Layout::top_down(Align::Min)));
        b.set_clip_rect(bottom);
        self.mesh_map_settings_pane(&mut b);
        ui.allocate_rect(full, Sense::hover());
    }

    pub(super) fn bake_common_pane(&mut self, ui: &mut egui::Ui) {
        self.sync_bake_state();
        let busy = self.bake.job.is_some();
        let set = self.active();
        ui.horizontal(|ui| {
            ui.label(RichText::new("COMMON SETTINGS").size(9.0).color(Color32::WHITE));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.link_menu(ui, set, COMMON));
        });
        ui.label(RichText::new(self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or("")).size(10.0).color(theme::TEXT));
        egui::ScrollArea::vertical().id_salt("bake_common").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_enabled_ui(!busy || self.bake_is_auto(), |ui| {
                w::form_title(ui, "COMMON", true, false);
                let s = self.bake_settings_mut(set);
                let items: Vec<String> = SIZES.iter().map(|s| s.to_string()).collect();
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                if let Some(k) = w::form_combo(ui, "bake_size", "Output width", &s.common.resolution.pixels().to_string(), &refs, true) {
                    if let Some(r) = tc::BakeResolution::from_pixels(SIZES[k]) {
                        s.common.resolution = r;
                    }
                }
                let heights: Vec<&str> = std::iter::once("Same as width").chain(refs.iter().copied()).collect();
                let cur = s.common.resolution_height.map_or(heights[0].to_string(), |h| h.pixels().to_string());
                if let Some(k) = w::form_combo(ui, "bake_height", "Output height", &cur, &heights, true) {
                    s.common.resolution_height = k.checked_sub(1).and_then(|k| tc::BakeResolution::from_pixels(SIZES[k]));
                }
                let aa = ["None", "Subsampling 2x2", "Subsampling 4x4", "Subsampling 8x8"];
                let cur = Antialiasing::ALL.iter().position(|a| *a == s.common.antialiasing).unwrap_or(0);
                if let Some(k) = w::form_combo(ui, "bake_aa", "Antialiasing", aa[cur], &aa, true) {
                    s.common.antialiasing = Antialiasing::ALL[k];
                }
                let mut dil = s.common.dilation as f32;
                if w::form_slider(ui, "Dilation width", &mut dil, 0.0..=256.0, 0) {
                    s.common.dilation = dil.round() as u32;
                }
                w::checkbox(ui, &mut s.common.apply_diffusion, "Apply diffusion");

                w::form_title(ui, "HIGH POLY PARAMETERS", false, false);
                w::checkbox(ui, &mut s.high_poly.use_low_as_high, "Use Low Poly Mesh as High Poly Mesh");
                let use_low = s.high_poly.use_low_as_high;
                ui.add_enabled_ui(!use_low, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("High poly scene").size(10.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("+").on_hover_text("Add high poly files").clicked() {
                                if let Some(files) = mesh_dialog().pick_files() {
                                    for f in files {
                                        if !self.bake.high_files.contains(&f) {
                                            self.bake.high_files.push(f);
                                        }
                                    }
                                    self.bake.use_high = true;
                                }
                            }
                        });
                    });
                    if self.bake.high_files.is_empty() {
                        ui.label(RichText::new("No high poly: the low poly mesh is used").size(9.0).color(theme::TEXT_DIM));
                    } else {
                        w::checkbox(ui, &mut self.bake.use_high, "Use the high poly");
                        let gone = self.bake.high_files.iter().position(|f| file_row(ui, f));
                        if let Some(k) = gone {
                            self.bake.high_files.remove(k);
                        }
                    }
                    let s = self.bake_settings_mut(set);
                    w::checkbox(ui, &mut s.high_poly.ignore_backface, "Ignore backface");
                    let modes = ["Always", "By mesh name"];
                    let cur = if s.high_poly.match_mode == tc::MeshMatchMode::ByMeshName { 1 } else { 0 };
                    if let Some(k) = w::form_combo(ui, "bake_match", "Match", modes[cur], &modes, true) {
                        s.high_poly.match_mode = if k == 1 { tc::MeshMatchMode::ByMeshName } else { tc::MeshMatchMode::Always };
                    }
                    if s.high_poly.match_mode == tc::MeshMatchMode::ByMeshName {
                        text_row(ui, "Low poly mesh suffix", &mut s.high_poly.low_suffix);
                        text_row(ui, "High poly mesh suffix", &mut s.high_poly.high_suffix);
                        text_row(ui, "Ignore backface suffix", &mut s.high_poly.ignore_backface_suffix);
                    }

                    w::form_title(ui, "CAGE", false, false);
                    let s = self.bake_settings_mut(set);
                    let kinds = ["Distance based", "Custom file"];
                    let custom = s.cage.kind == tc::CageType::CustomFile;
                    if let Some(k) = w::form_combo(ui, "cage_kind", "Cage", kinds[custom as usize], &kinds, true) {
                        s.cage.kind = if k == 1 { tc::CageType::CustomFile } else { tc::CageType::DistanceBased };
                    }
                    if custom {
                        match self.bake.cage_file.clone() {
                            Some(f) => {
                                if file_row(ui, &f) {
                                    self.bake.cage_file = None;
                                }
                            }
                            None => {
                                if ui.button("Select the cage file...").clicked() {
                                    self.bake.cage_file = mesh_dialog().pick_file();
                                }
                                ui.label(RichText::new("The low poly pushed out: same triangles and UVs").size(9.0).color(theme::TEXT_DIM));
                            }
                        }
                    }
                    let fitting = self.bake.auto_cage.is_some();
                    let s = self.bake_settings_mut(set);
                    if !custom {
                        w::form_slider(ui, "Max frontal distance", &mut s.cage.max_frontal, 0.0..=0.2, 4);
                    }
                    w::form_slider(ui, "Max rear distance", &mut s.cage.max_rear, 0.0..=0.2, 4);
                    w::checkbox(ui, &mut s.cage.relative_to_bounding_box, "Relative to bounding box");
                    if !custom {
                        self.paint_row(ui, set, BakePaint::Cage, "Paint cage amount", "Paint where the cage is pulled in towards the low poly (black: down to it); the eraser takes it back");
                        let s = self.bake_settings_mut(set);
                        w::checkbox(ui, &mut s.cage.average_normals, "Average normals");
                        let hint = "Measure the smallest distances that reach the high poly";
                        if ui.add_enabled(self.high_in_use() && !fitting, egui::Button::new(if fitting { "Measuring..." } else { "Auto cage" })).on_hover_text(hint).clicked() {
                            self.bake.auto_cage = Some(set);
                        }
                    }
                });

                w::form_title(ui, "SKEW CORRECTION", false, false);
                let applies = self.bake.set_settings.get(set).is_some_and(|s| s.skew_applies()) && self.high_in_use();
                self.paint_row(ui, set, BakePaint::Skew, "Paint skew correction", "Paint where the rays should leave straight from the low poly surface (white) instead of along the averaged normals; the eraser takes it back");
                if !applies {
                    ui.label(RichText::new("Applies with a high poly and the distance cage with average normals").size(9.0).color(theme::TEXT_DIM));
                }
                if let Some(k) = self.bake.skew.get_mut(set) {
                    w::checkbox(ui, &mut k.edge_protection, "Edge protection");
                    ui.add_enabled_ui(k.edge_protection, |ui| {
                        w::form_slider(ui, "Edge distance", &mut k.edge_distance, 0.0..=1.0, 2);
                        w::form_slider(ui, "Edge contrast", &mut k.edge_contrast, 0.0..=1.0, 2);
                    });
                }
            });
        });
    }

    pub(super) fn mesh_map_settings_pane(&mut self, ui: &mut egui::Ui) {
        self.sync_bake_state();
        let set = self.active();
        let set_name = self.stacks.get(self.active()).map(|s| s.name.clone()).unwrap_or_default();
        let m = self.bake.selected_map;
        let busy = self.bake.job.is_some() && !self.bake_is_auto();
        ui.horizontal(|ui| {
            ui.label(RichText::new("MESH MAP SETTINGS").size(9.0).color(Color32::WHITE));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let k = ALL_MAPS.iter().position(|x| *x == m).unwrap_or(0);
                if ui.add_enabled(self.bake.job.is_none(), egui::Button::new(RichText::new("Bake").color(theme::accent_hover())).small()).on_hover_text("Bake this map of this texture set only").clicked() {
                    self.bake_one(k);
                }
                if !matches!(m, Map::Normal | Map::WorldNormal | Map::Opacity) {
                    self.link_menu(ui, set, k);
                }
                if ui.small_button("Restore defaults").clicked() {
                    let d = Settings::default().maps;
                    let s = self.bake_settings_mut(set);
                    match m {
                        Map::AmbientOcclusion => s.maps.ao.parameters = d.ao.parameters,
                        Map::Curvature => s.maps.curvature.parameters = d.curvature.parameters,
                        Map::Position => s.maps.position.parameters = d.position.parameters,
                        Map::Thickness => s.maps.thickness.parameters = d.thickness.parameters,
                        Map::Height => s.maps.height.parameters = d.height.parameters,
                        Map::BentNormal => s.maps.bent_normal.parameters = d.bent_normal.parameters,
                        Map::Id => s.maps.id.parameters = d.id.parameters,
                        _ => {}
                    }
                }
            });
        });
        ui.label(RichText::new(format!("{set_name} > {}", map_label(m))).size(10.0).color(theme::TEXT));
        ui.separator();
        let s = self.bake_settings_mut(set);
        egui::ScrollArea::vertical().id_salt("bake_map_settings").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| match m {
                Map::AmbientOcclusion => {
                    let p = &mut s.maps.ao.parameters;
                    rays_ui(ui, &mut p.rays, true);
                    backface_ui(ui, "ao_bf", &mut p.ignore_backface);
                    self_occ_ui(ui, "ao_so", "Self occlusion", &mut p.self_occlusion);
                    use tc::AmbientOcclusionAttenuation as A;
                    let att = ["None", "Smooth", "Linear"];
                    let vals = [A::None, A::Smooth, A::Linear];
                    let cur = vals.iter().position(|v| *v == p.attenuation).unwrap_or(0);
                    if let Some(k) = w::form_combo(ui, "ao_att", "Attenuation", att[cur], &att, true) {
                        p.attenuation = vals[k];
                    }
                    w::checkbox(ui, &mut p.ground_plane.enabled, "Ground plane");
                    ui.add_enabled_ui(p.ground_plane.enabled, |ui| {
                        w::form_slider(ui, "Ground plane offset", &mut p.ground_plane.offset, 0.0..=1.0, 3);
                    });
                }
                Map::Curvature => {
                    let p = &mut s.maps.curvature.parameters;
                    let methods = ["Generate from Mesh", "Generate from normal map"];
                    let cur = if p.method == tc::CurvatureMethod::Mesh { 0 } else { 1 };
                    if let Some(k) = w::form_combo(ui, "curv_m", "Method", methods[cur], &methods, true) {
                        p.method = if k == 0 { tc::CurvatureMethod::Mesh } else { tc::CurvatureMethod::NormalMap };
                    }
                    if p.method == tc::CurvatureMethod::Mesh {
                        let c = &mut p.mesh;
                        let mut rays = c.rays as f32;
                        if w::form_slider(ui, "Secondary rays", &mut rays, 1.0..=256.0, 0) {
                            c.rays = rays.round() as u32;
                        }
                        w::form_slider(ui, "Sampling radius", &mut c.sampling_radius, 0.0001..=0.1, 4);
                        w::checkbox(ui, &mut c.relative_to_bounding_box, "Relative to bounding box");
                        self_occ_ui(ui, "curv_si", "Self intersection", &mut c.self_intersection);
                        w::checkbox(ui, &mut c.auto_tonemapping, "Auto tonemapping");
                        ui.add_enabled_ui(!c.auto_tonemapping, |ui| {
                            w::form_slider(ui, "Min value", &mut c.value_min, -1.0..=-0.01, 2);
                            w::form_slider(ui, "Max value", &mut c.value_max, 0.01..=1.0, 2);
                        });
                    } else {
                        let c = &mut p.normal_map;
                        w::form_slider(ui, "Details", &mut c.details, 0.0..=1.0, 2);
                        w::checkbox(ui, &mut c.enable_seams, "Fix the UV seams");
                        ui.add_enabled_ui(c.enable_seams, |ui| {
                            w::form_slider(ui, "Seams intensity", &mut c.seams_intensity, 0.0..=1.0, 2);
                        });
                    }
                }
                Map::Position => {
                    let p = &mut s.maps.position.parameters;
                    use tc::PositionMode as P;
                    use tc::PositionAxis as X;
                    let axes = ["All axis", "X", "Y", "Z"];
                    let picks = [X::All, X::X, X::Y, X::Z];
                    let cur = picks.iter().position(|v| *v == p.axis).unwrap_or(0);
                    if let Some(k) = w::form_combo(ui, "pos_a", "Mode", axes[cur], &axes, true) {
                        p.axis = picks[k];
                    }
                    let modes = ["Bounding box", "Bounding sphere", "None"];
                    let vals = [P::BoundingBox, P::BoundingSphere, P::None];
                    let cur = vals.iter().position(|v| *v == p.normalization).unwrap_or(0);
                    if let Some(k) = w::form_combo(ui, "pos_n", "Normalization type", modes[cur], &modes, true) {
                        p.normalization = vals[k];
                    }
                    ui.label(RichText::new("Normalization scale: per texture set").size(9.0).color(theme::TEXT_DIM));
                }
                Map::Thickness => {
                    let p = &mut s.maps.thickness.parameters;
                    rays_ui(ui, &mut p.rays, true);
                    self_occ_ui(ui, "th_so", "Self occlusion", &mut p.self_occlusion);
                    use tc::ThicknessNormalization as T;
                    let modes = ["Relative to ray distances", "Relative to min/max", "None"];
                    let vals = [T::RelativeToRayDistances, T::RelativeToMinMax, T::None];
                    let cur = vals.iter().position(|v| *v == p.normalization).unwrap_or(0);
                    if let Some(k) = w::form_combo(ui, "th_n", "Normalization", modes[cur], &modes, true) {
                        p.normalization = vals[k];
                    }
                }
                Map::Height => {
                    let p = &mut s.maps.height.parameters;
                    use tc::HeightNormalization as H;
                    let modes = ["Relative to ray distances", "Relative to low mesh", "Relative to min/max", "Manual"];
                    let vals = [H::RelativeToRayDistances, H::RelativeToLowMesh, H::RelativeToMinMax, H::Manual];
                    let cur = vals.iter().position(|v| *v == p.normalization).unwrap_or(0);
                    if let Some(k) = w::form_combo(ui, "h_n", "Normalization", modes[cur], &modes, true) {
                        p.normalization = vals[k];
                    }
                    w::form_slider(ui, "Scaling divisor", &mut p.scaling_divisor, 0.001..=10.0, 3);
                }
                Map::Id => {
                    let p = &mut s.maps.id.parameters;
                    use tc::{IdColorGenerator as G, IdColorSource as C};
                    let names = ["Vertex color", "Material color", "File ID", "Mesh ID", "Submesh ID"];
                    let vals = [C::VertexColor, C::MaterialColor, C::FileId, C::MeshId, C::Submesh];
                    let cur = vals.iter().position(|v| *v == p.source).unwrap_or(1);
                    if let Some(k) = w::form_combo(ui, "id_src", "Color source", names[cur], &names, true) {
                        p.source = vals[k];
                    }
                    let generated = !matches!(p.source, C::VertexColor | C::MaterialColor);
                    let names = ["Random", "Hue shift", "Grayscale"];
                    let vals = [G::Random, G::HueShift, G::Grayscale];
                    let cur = vals.iter().position(|v| *v == p.generator).unwrap_or(1);
                    if let Some(k) = w::form_combo(ui, "id_gen", "Color generator", names[cur], &names, generated) {
                        p.generator = vals[k];
                    }
                }
                Map::BentNormal => {
                    let p = &mut s.maps.bent_normal.parameters;
                    rays_ui(ui, &mut p.rays, true);
                    backface_ui(ui, "bn_bf", &mut p.ignore_backface);
                    self_occ_ui(ui, "bn_so", "Self occlusion", &mut p.self_occlusion);
                }
                _ => {
                    ui.label(RichText::new("This baker only uses the common settings").size(9.0).color(theme::TEXT_DIM));
                }
            });
        });
    }

    pub(super) fn baking_log_pane(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (tab, label) in [(LogTab::Process, "Baking Process"), (LogTab::HighPoly, "High Poly Parameters"), (LogTab::Matching, "Matching by Name")] {
                if ui.selectable_label(self.bake.log_tab == tab, RichText::new(label).size(10.0)).clicked() {
                    self.bake.log_tab = tab;
                }
            }
        });
        ui.separator();
        if let Some((frac, text)) = self.bake_progress() {
            ui.add(egui::ProgressBar::new(frac).desired_width(ui.available_width() - 80.0).text(text));
            if ui.small_button("Cancel").clicked() {
                if let Some(job) = &self.bake.job {
                    job.progress.cancel();
                }
            }
        }
        egui::ScrollArea::vertical().id_salt("bake_log").stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| match self.bake.log_tab {
            LogTab::Process => {
                if self.bake.log.is_empty() {
                    ui.label(RichText::new("Nothing baked in this session yet").size(10.0).color(theme::TEXT_DIM));
                }
                for l in &self.bake.log {
                    ui.label(RichText::new(l).size(10.0).font(FontId::monospace(10.0)));
                }
            }
            LogTab::HighPoly => {
                let s = self.bake.set_settings.get(self.active()).cloned().unwrap_or_default();
                let lines = [
                    format!("High poly: {}", if self.high_in_use() { self.bake.high_files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ") } else { "low poly mesh".into() }),
                    format!("Use low poly as high poly: {}", s.high_poly.use_low_as_high),
                    format!("Match: {:?}  (low {}, high {}, ignore backface {})", s.high_poly.match_mode, s.high_poly.low_suffix, s.high_poly.high_suffix, s.high_poly.ignore_backface_suffix),
                    format!("Cage: {:?}, frontal {:.4}, rear {:.4}, relative {}, average normals {}", s.cage.kind, s.cage.max_frontal, s.cage.max_rear, s.cage.relative_to_bounding_box, s.cage.average_normals),
                ];
                for l in lines {
                    ui.label(RichText::new(l).font(FontId::monospace(10.0)));
                }
            }
            LogTab::Matching => {
                let name = self.stacks.get(self.active()).map(|s| s.name.as_str()).unwrap_or("");
                let mono = |t: String, c: Color32| RichText::new(t).font(FontId::monospace(10.0)).color(c);
                if !self.high_in_use() {
                    ui.label(RichText::new("No high poly to match").size(10.0).color(theme::TEXT_DIM));
                } else if self.bake.shapes_job.is_some() {
                    ui.label(RichText::new("Reading the high poly...").size(10.0).color(theme::TEXT_DIM));
                } else if let Some(v) = &self.bake.shapes {
                    let lost = v.data.pairs.iter().filter(|p| p.low.is_some() && p.high.is_none()).count();
                    let color = if lost > 0 { self.bake.visual.error_color } else { theme::TEXT };
                    ui.label(RichText::new(format!("{name}: {} pair(s), {lost} low poly part(s) without a high poly", v.data.pairs.iter().filter(|p| !p.unpaired()).count())).size(10.0).color(color));
                    for p in &v.data.pairs {
                        let line = match (&p.low, &p.high) {
                            (Some(l), Some(h)) => mono(format!("{l}  ->  {h}"), theme::TEXT),
                            (Some(l), None) => mono(format!("{l}  ->  no high poly"), self.bake.visual.error_color),
                            (None, Some(h)) => mono(format!("(other sets or unmatched)  {h}"), theme::TEXT_DISABLED),
                            (None, None) => continue,
                        };
                        ui.label(line);
                    }
                } else if let Some((_, e)) = &self.bake.shapes_failed {
                    ui.label(RichText::new(e).size(10.0).color(self.bake.visual.error_color));
                }
            }
        });
    }

    /// BAKE mode's viewports: the 3D view keeps the left of the free area, the UV view of the active set takes the
    /// right; each has its bar (Bake / Return to painting mode, the map shown).
    pub(super) fn bake_viewports(&mut self, ctx: &egui::Context, free: Rect) {
        let uv = Rect::from_min_max(pos2(free.center().x + 2.0, free.min.y), free.max);
        let set = self.active();
        let layer = egui::LayerId::new(egui::Order::Background, egui::Id::new("bake_uv_view"));
        let p = ctx.layer_painter(layer);
        p.rect_filled(uv, 0.0, theme::BG_VIEWPORT);
        p.vline(uv.min.x - 1.0, uv.y_range(), Stroke::new(1.0, theme::BORDER));
        let (tw, th) = self.bake.set_settings.get(set).map_or((1, 1), |s| s.common.output_size());
        let scale = ((uv.width() - 32.0) / tw as f32).min((uv.height() - 80.0) / th as f32).max(1e-3);
        let sq = Rect::from_center_size(uv.center() + vec2(0.0, 12.0), vec2(tw as f32, th as f32) * scale);
        p.rect_filled(sq, 0.0, theme::WELL);
        let usage = shard_engine::bake::usage(self.bake.selected_map).unwrap_or(6);
        let paint_key = format!("paint:{set}:{}", self.bake.paint_rev);
        if let Some(kind) = self.bake.painting {
            if self.bake.preview.as_ref().map(|(u, _)| *u != paint_key).unwrap_or(true) {
                let img = self.bake.canvases(kind).get(set).and_then(|c| c.as_ref()).map(|c| egui::ColorImage::from_rgba_unmultiplied([c.w as usize, c.h as usize], &c.resolve_full()));
                self.bake.preview = img.map(|i| (paint_key.clone(), ctx.load_texture("bake_uv_preview", i, egui::TextureOptions::LINEAR)));
            }
            match &self.bake.preview {
                Some((_, tex)) => {
                    p.image(tex.id(), sq, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    p.text(sq.center(), Align2::CENTER_CENTER, "Paint on the model or here", FontId::proportional(11.0), theme::TEXT_DISABLED);
                }
            }
        } else if let Some(url) = self.assigned_url(set, usage) {
            if self.bake.preview.as_ref().map(|(u, _)| u != &url).unwrap_or(true) {
                use shard_compose::BitmapProvider;
                self.bake.preview = self.bitmaps.as_ref().and_then(|b| b.bitmap(&url)).map(|img| (url.clone(), ctx.load_texture("bake_uv_preview", to_color_image(&img), egui::TextureOptions::LINEAR)));
            }
            if let Some((_, tex)) = &self.bake.preview {
                p.image(tex.id(), sq, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
        } else {
            p.text(sq.center(), Align2::CENTER_CENTER, format!("{} not baked", map_label(self.bake.selected_map)), FontId::proportional(11.0), theme::TEXT_DISABLED);
        }
        let key = self.scene.mesh.indices.len() as u64 ^ ((self.scene.mesh.vertices.len() as u64) << 32);
        if self.bake.uv_edges.as_ref().map(|(s, k, _)| *s != set || *k != key).unwrap_or(true) {
            self.bake.uv_edges = Some((set, key, uv_edges(&self.scene.mesh, set)));
        }
        if let Some((_, _, edges)) = &self.bake.uv_edges {
            let stroke = Stroke::new(1.0, Color32::from_white_alpha(110));
            let to = |q: egui::Pos2| pos2(sq.min.x + q.x * sq.width(), sq.min.y + q.y * sq.height());
            p.extend(edges.iter().map(|[a, b]| egui::Shape::line_segment([to(*a), to(*b)], stroke)));
        }
        if let Some(kind) = self.bake.painting {
            self.bake_uv_brush(ctx, sq, set, kind);
        }
        let card = egui::Frame::new().fill(theme::card()).stroke(Stroke::new(1.0, theme::BORDER)).inner_margin(egui::Margin::symmetric(6, 3));
        let n = self.sets_to_bake().len();
        let busy = self.bake.job.is_some();
        let progress = self.bake_progress();
        let (mut bake, mut back) = (false, false);
        egui::Area::new(egui::Id::new("bake_bar_3d")).order(egui::Order::Middle).fade_in(false).fixed_pos(free.min + vec2(8.0, 6.0)).show(ctx, |ui| {
            card.show(ui, |ui| {
                ui.set_max_width((uv.min.x - free.min.x - 30.0).max(120.0));
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!busy && n > 0, egui::Button::new(RichText::new(format!("Bake selected textures ({n})")).color(theme::accent_hover()))).clicked() {
                        bake = true;
                    }
                    if ui.button("Return to painting mode").clicked() {
                        back = true;
                    }
                });
                ui.horizontal(|ui| {
                    let views = [(BakeView::Material, "Material"), (BakeView::Neutral, "Neutral material"), (BakeView::Map, "Mesh map")];
                    let cur = views.iter().find(|v| v.0 == self.bake.view).map_or("", |v| v.1);
                    egui::ComboBox::from_id_salt("bake_3d_view").icon(w::combo_icon).width(120.0).selected_text(cur).show_ui(ui, |ui| {
                        for (v, label) in views {
                            ui.selectable_value(&mut self.bake.view, v, label);
                        }
                    });
                });
                if let Some((frac, text)) = &progress {
                    ui.add(egui::ProgressBar::new(*frac).desired_width(ui.available_width().min(300.0)).text(text.as_str()));
                } else if let Some(r) = &self.bake.result {
                    ui.label(RichText::new(r).size(10.0).color(theme::TEXT_DIM));
                }
            });
        });
        self.visual_card(ctx, free);
        let mut picked = None;
        egui::Area::new(egui::Id::new("bake_bar_uv")).order(egui::Order::Middle).fade_in(false).pivot(Align2::RIGHT_TOP).fixed_pos(pos2(uv.max.x - 8.0, uv.min.y + 6.0)).show(ctx, |ui| {
            card.show(ui, |ui| {
                ui.set_max_width((uv.width() - 30.0).max(120.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("UV").size(10.0).color(theme::TEXT_DIM));
                    egui::ComboBox::from_id_salt("bake_uv_map").icon(w::combo_icon).width((uv.width() - 130.0).clamp(80.0, 170.0)).selected_text(match self.bake.painting { Some(BakePaint::Skew) => "Skew correction", Some(BakePaint::Cage) => "Cage amount", None => map_label(self.bake.selected_map) }).show_ui(ui, |ui| {
                        for m in ALL_MAPS {
                            if ui.selectable_label(self.bake.selected_map == m, map_label(m)).clicked() {
                                picked = Some(m);
                            }
                        }
                    });
                    ui.add(egui::Label::new(RichText::new(self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or("")).size(10.0)).truncate());
                });
            });
        });
        if let Some(m) = picked {
            self.bake.selected_map = m;
            self.bake.preview = None;
            if self.bake.painting.is_some() {
                self.set_bake_painting(None);
            }
        }
        if bake {
            self.start_bake();
        }
        if back {
            self.set_painting();
        }
    }
}

impl AppState {
    /// The bake paint brush in the UV view: dabs straight in texture space along the drag (the 3D view's brush size, in
    /// screen points), the eraser takes the correction back.
    fn bake_uv_brush(&mut self, ctx: &egui::Context, sq: Rect, set: usize, kind: BakePaint) {
        let (brush, tool) = (self.scene.brush, self.scene.tool);
        let mut dabs: Vec<egui::Pos2> = Vec::new();
        let last = self.bake.uv_last;
        let mut released = false;
        egui::Area::new(egui::Id::new("bake_uv_paint")).order(egui::Order::Middle).fade_in(false).fixed_pos(sq.min).show(ctx, |ui| {
            let resp = ui.allocate_rect(Rect::from_min_size(sq.min, sq.size()), Sense::click_and_drag());
            if let Some(at) = resp.hover_pos() {
                ui.painter().circle_stroke(at, brush.radius, Stroke::new(1.0, Color32::from_white_alpha(180)));
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            if resp.is_pointer_button_down_on() {
                if let Some(at) = ui.ctx().pointer_latest_pos() {
                    match last {
                        Some(prev) => {
                            let step = (2.0 * brush.radius * brush.spacing / 100.0).max(0.5);
                            let n = ((at - prev).length() / step).ceil().clamp(1.0, 400.0) as usize;
                            dabs.extend((1..=n).map(|k| prev + (at - prev) * (k as f32 / n as f32)));
                        }
                        None => dabs.push(at),
                    }
                }
            } else {
                released = true;
            }
        });
        if released {
            if self.bake.uv_last.take().is_some() {
                self.end_bake_stroke();
            }
            return;
        }
        let Some(&end) = dabs.last() else { return };
        if self.bake.uv_last.replace(end).is_none() {
            self.begin_bake_stroke();
        }
        let Some(c) = self.bake_canvas_mut(kind, set) else { return };
        let (tw, th) = (c.w as f32, c.h as f32);
        let r = brush.radius * tw / sq.width().max(1.0);
        for d in dabs {
            let (u, v) = ((d.x - sq.min.x) / sq.width(), (d.y - sq.min.y) / sq.height());
            c.stamp_texels(u * tw, v * th, r, &brush, kind.colors().1, tool);
        }
        self.bake.paint_dirty = true;
        ctx.request_repaint();
    }
}

/// The 3D view's share of the free area in BAKE mode (the UV view takes the other half).
pub(super) fn bake_3d_area(free: Rect) -> Rect {
    Rect::from_min_max(free.min, pos2(free.center().x - 2.0, free.max.y))
}

use shard_engine::bake::types as tc;
use shard_engine::bake::geom_math as glam_geom;

fn ticked_maps(maps: Option<&[bool; 10]>) -> Vec<Map> {
    ALL_MAPS.iter().zip(maps.copied().unwrap_or(DEFAULT_MAPS)).filter(|(_, on)| *on).map(|(m, _)| *m).collect()
}

/// The first pass of an automatic bake: small and without antialiasing, so a change shows at once. Empty when the
/// settings are already that light.
fn quick_pass(jobs: &[SetBake]) -> Vec<SetBake> {
    const SIZE: u32 = 512;
    let light = |s: &Settings| { let (w, h) = s.common.output_size(); w.max(h) <= SIZE } && s.common.antialiasing == Antialiasing::None;
    let jobs = jobs.iter().filter(|j| j.settings.as_ref().is_some_and(|s| !light(s))).map(|j| {
        let mut j = j.clone();
        if let Some(s) = &mut j.settings {
            let (w, h) = s.common.output_size();
            let shrink = (w.max(h) / SIZE).max(1);
            s.common.resolution = tc::BakeResolution::from_pixels((w / shrink).max(16)).unwrap_or_default();
            s.common.resolution_height = tc::BakeResolution::from_pixels((h / shrink).max(16)).filter(|r| *r != s.common.resolution);
            s.common.antialiasing = Antialiasing::None;
        }
        j
    });
    jobs.collect()
}

/// The name of a link group in saved projects.
fn link_id(group: usize) -> &'static str {
    ALL_MAPS.get(group).map_or("common", |m| m.id())
}

fn mesh_dialog() -> rfd::FileDialog {
    rfd::FileDialog::new().add_filter("Mesh", &shard_engine::mesh_import::EXTENSIONS)
}

/// A chosen file with a button that removes it (true when pressed).
fn file_row(ui: &mut egui::Ui, f: &std::path::Path) -> bool {
    ui.horizontal(|ui| {
        let gone = ui.small_button("x").on_hover_text("Remove").clicked();
        let color = if f.exists() { theme::TEXT } else { theme::TEXT_DISABLED };
        ui.label(RichText::new(f.file_name().and_then(|n| n.to_str()).unwrap_or("")).size(10.0).color(color)).on_hover_text(f.display().to_string());
        gone
    })
    .inner
}

fn default_settings() -> Settings {
    let mut s = Settings::default();
    s.maps.position.parameters.scale = tc::PositionNormalizationScale::PerMaterial;
    s
}

fn text_row(ui: &mut egui::Ui, label: &str, v: &mut String) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(10.0));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::TextEdit::singleline(v).desired_width(90.0));
        });
    });
}

fn rays_ui(ui: &mut egui::Ui, r: &mut tc::RaySettings, spread: bool) {
    let mut rays = r.rays as f32;
    if w::form_slider(ui, "Secondary rays", &mut rays, 1.0..=256.0, 0) {
        r.rays = rays.round() as u32;
    }
    w::form_slider(ui, "Min occluder distance", &mut r.min_distance, 0.0..=0.1, 5);
    w::form_slider(ui, "Max occluder distance", &mut r.max_distance, 0.001..=10.0, 3);
    r.min_distance = r.min_distance.min(r.max_distance);
    w::checkbox(ui, &mut r.relative_to_bounding_box, "Relative to bounding box");
    if spread {
        w::form_slider(ui, "Spread angle", &mut r.spread, 0.0..=180.0, 0);
        let d = ["Cosine", "Uniform"];
        let cur = if r.distribution == tc::RayDistribution::Cosine { 0 } else { 1 };
        if let Some(k) = w::form_combo(ui, &format!("dist_{}", ui.id().value()), "Distribution", d[cur], &d, true) {
            r.distribution = if k == 0 { tc::RayDistribution::Cosine } else { tc::RayDistribution::Uniform };
        }
    }
}

fn backface_ui(ui: &mut egui::Ui, id: &str, b: &mut tc::BackfaceMode) {
    use tc::BackfaceMode as B;
    let items = ["Never", "Always", "By mesh name"];
    let cur = match b {
        B::Never => 0,
        B::Always => 1,
        B::ByMeshName => 2,
    };
    if let Some(k) = w::form_combo(ui, id, "Ignore backface", items[cur], &items, true) {
        *b = [B::Never, B::Always, B::ByMeshName][k];
    }
}

fn self_occ_ui(ui: &mut egui::Ui, id: &str, label: &str, s: &mut tc::SelfOcclusion) {
    use tc::SelfOcclusion as S;
    let items = ["Always", "Only same mesh name"];
    let cur = if *s == S::Always { 0 } else { 1 };
    if let Some(k) = w::form_combo(ui, id, label, items[cur], &items, true) {
        *s = if k == 0 { S::Always } else { S::SameMeshName };
    }
}

fn to_color_image(img: &shard_compose::Image) -> egui::ColorImage {
    let n = img.n as usize;
    let px: Vec<Color32> = img
        .data
        .chunks_exact(n.max(1))
        .map(|c| {
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            if n >= 3 {
                Color32::from_rgb(q(c[0]), q(c[1]), q(c[2]))
            } else {
                Color32::from_gray(q(c[0]))
            }
        })
        .collect();
    egui::ColorImage { size: [img.w as usize, img.h as usize], pixels: px }
}

/// The UV edges of a texture set in texture rows (y = 1 - v, like the paint and the baked maps), each edge once.
fn uv_edges(mesh: &crate::mesh::Mesh, set: usize) -> Vec<[egui::Pos2; 2]> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (t, tri) in mesh.indices.chunks_exact(3).enumerate() {
        if mesh.tri_mat.get(t).map(|m| *m as usize) != Some(set) {
            continue;
        }
        for k in 0..3 {
            let (a, b) = (tri[k], tri[(k + 1) % 3]);
            let uv = |i: u32| mesh.vertices[i as usize].uv;
            let (ua, ub) = (uv(a), uv(b));
            let q = |u: [f32; 2]| ((u[0] * 8192.0) as i32, (u[1] * 8192.0) as i32);
            let key = if q(ua) <= q(ub) { (q(ua), q(ub)) } else { (q(ub), q(ua)) };
            if seen.insert(key) {
                out.push([pos2(ua[0], 1.0 - ua[1]), pos2(ub[0], 1.0 - ub[1])]);
            }
        }
        if out.len() > 400_000 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUBE: &str = "v -1 -1 1\nv 1 -1 1\nv 1 1 1\nv -1 1 1\nv -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nvt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nusemtl Box\nf 1/1 2/2 3/3 4/4\nf 6/1 5/2 8/3 7/4\nf 2/1 6/2 7/3 3/4\nf 5/1 1/2 4/3 8/4\nf 4/1 3/2 7/3 8/4\nf 5/1 6/2 2/3 1/4\n";

    /// A square over -1..1 at height `y`, `n` x `n` cells.
    fn sheet(name: &str, n: u32, y: f32) -> String {
        let at = |i: u32| i as f32 / n as f32;
        let mut o: String = (0..=n).flat_map(|j| (0..=n).map(move |i| (i, j))).map(|(i, j)| format!("v {} {y} {}\nvt {} {}\n", at(i) * 2.0 - 1.0, at(j) * 2.0 - 1.0, at(i), at(j))).collect();
        o += &format!("vn 0 1 0\no {name}\nusemtl Plane\n");
        for (i, j) in (0..n).flat_map(|j| (0..n).map(move |i| (i, j))) {
            let (a, b) = (j * (n + 1) + i + 1, (j + 1) * (n + 1) + i + 1);
            let (c, d) = (b + 1, a + 1);
            o += &format!("f {a}/{a}/1 {b}/{b}/1 {c}/{c}/1\nf {a}/{a}/1 {c}/{c}/1 {d}/{d}/1\n");
        }
        o
    }

    struct Bench {
        app: AppState,
        ctx: egui::Context,
        dir: PathBuf,
    }

    impl Bench {
        /// BAKE mode on a low poly sheet with a high poly 0.1 above it, at 64 texels.
        fn new(tag: &str) -> Bench {
            let dir = std::env::temp_dir().join(format!("shard_bakemode_{tag}_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("low.obj"), sheet("P_low", 2, 0.0)).unwrap();
            std::fs::write(dir.join("high.obj"), sheet("P_high", 8, 0.1)).unwrap();
            let mut app = AppState::new();
            app.scene.load_mesh(&dir.join("low.obj")).unwrap();
            app.mesh_imported();
            app.open_bake();
            app.bake.set_settings[0].common.resolution = tc::BakeResolution::R64;
            app.bake.set_maps[0] = [false; 10];
            Bench { app, ctx: egui::Context::default(), dir }
        }
        /// Frames until nothing is baking, pending or being measured.
        fn settle(&mut self) {
            let t = std::time::Instant::now();
            loop {
                self.app.bake_window(&self.ctx);
                let b = &self.app.bake;
                if b.job.is_none() && b.auto_pending.is_empty() && b.shapes_job.is_none() && b.auto_cage.is_none() {
                    return;
                }
                assert!(t.elapsed().as_secs() < 60, "{}", self.app.status);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        fn files(&self) -> usize {
            std::fs::read_dir(self.dir.join("low_bakes")).map_or(0, |d| d.count())
        }
        fn mean(&self, map: Map) -> f32 {
            use shard_compose::BitmapProvider;
            let url = self.app.assigned_url(0, shard_engine::bake::usage(map).unwrap()).unwrap();
            let img = self.app.bitmaps.as_ref().unwrap().bitmap(&url).unwrap();
            img.data.iter().sum::<f32>() / img.data.len() as f32
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn auto_maps_bake_again_when_what_they_depend_on_changes() {
        let mut b = Bench::new("auto");
        let (ao, opacity) = (3, 9);
        b.app.bake.auto[0][opacity] = true;
        b.settle();
        assert_eq!(b.files(), 1, "{}", b.app.status);
        assert!(b.mean(Map::Opacity) > 0.95, "the low poly alone is opaque");
        b.app.bake.high_files = vec![b.dir.join("high.obj")];
        b.settle();
        assert!(b.mean(Map::Opacity) < 0.1, "the cage is too small for the high poly: {}", b.mean(Map::Opacity));
        b.app.bake.set_settings[0].cage.max_frontal = 0.1;
        b.settle();
        assert!(b.mean(Map::Opacity) > 0.95, "{}", b.mean(Map::Opacity));
        assert_eq!(b.files(), 1, "replaced maps leave no file behind");
        let url = b.app.assigned_url(0, 9);
        b.app.bake.set_settings[0].maps.ao.parameters.rays.rays = 8;
        b.settle();
        assert_eq!(b.app.assigned_url(0, 9), url, "the AO's settings do not bake the opacity again");
        b.app.bake_one(ao);
        b.settle();
        assert_eq!(b.files(), 2);
        // a saved document keeps its files
        b.app.save_project(&b.dir.join("p.shard")).unwrap();
        b.app.bake.set_settings[0].cage.max_frontal = 0.12;
        b.settle();
        assert_eq!(b.files(), 3);
    }

    /// SHARD_LATENCY_LOW / SHARD_LATENCY_HIGH: time from a settings change to the first and the final picture.
    #[test]
    #[ignore]
    fn auto_rebake_latency() {
        let file = |k: &str| PathBuf::from(std::env::var_os(k).expect(k));
        let mut b = Bench::new("latency");
        b.app.scene.load_mesh(&file("SHARD_LATENCY_LOW")).unwrap();
        b.app.mesh_imported();
        b.app.open_bake();
        b.app.bake.high_files = vec![file("SHARD_LATENCY_HIGH")];
        b.app.bake.set_settings[0].common.resolution = tc::BakeResolution::R2048;
        for k in [0, 3, 4] {
            b.app.bake.auto[0] = [false; 10];
            b.app.bake.auto[0][k] = true;
            b.settle();
            for run in 0..3 {
                let usage = shard_engine::bake::usage(ALL_MAPS[k]).unwrap();
                let old = b.app.assigned_url(0, usage);
                b.app.bake.set_settings[0].cage.max_frontal += 0.001;
                let t = std::time::Instant::now();
                let mut first = None;
                loop {
                    b.app.bake_window(&b.ctx);
                    if first.is_none() && b.app.assigned_url(0, usage) != old {
                        first = Some(t.elapsed().as_millis());
                    }
                    if first.is_some() && b.app.bake.job.is_none() && b.app.bake.auto_pending.is_empty() {
                        break;
                    }
                    assert!(t.elapsed().as_secs() < 60, "{}", b.app.status);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                println!("{} run {run}: first {} ms, final {} ms", map_label(ALL_MAPS[k]), first.unwrap(), t.elapsed().as_millis());
            }
        }
    }

    #[test]
    fn auto_cage_and_the_visualization_follow_the_high_poly() {
        let mut b = Bench::new("cage");
        b.app.bake.high_files = vec![b.dir.join("high.obj")];
        b.app.bake.visual = Visual { errors: true, cage: true, wire: true, ..Default::default() };
        b.settle();
        let drawn = |app: &mut AppState| {
            let last = std::mem::take(&mut app.render_cmds).into_iter().filter_map(|c| if let RenderCmd::BakeShapes(s) = c { Some(s) } else { None }).last();
            last.expect("drawn").map(|s| (s.high.map_or(0, |h| h.1.iter().filter(|p| p.color[3] > 0).count()), s.cage.first().map(|p| p.pos[1]), s.lines.len()))
        };
        let (errors, height, lines) = drawn(&mut b.app).unwrap();
        assert_eq!(errors, 81, "every vertex of the high poly is missed");
        assert!((height.unwrap() - 0.02).abs() < 1e-4 && lines > 0, "{height:?} {lines}");
        b.app.bake.auto_cage = Some(0);
        b.settle();
        b.app.bake_window(&b.ctx);
        let c = b.app.bake.set_settings[0].cage;
        assert!((c.max_frontal - 0.0525).abs() < 1e-3, "{}", b.app.status);
        let (errors, height, _) = drawn(&mut b.app).unwrap();
        assert!(errors == 0 && (height.unwrap() - 0.105).abs() < 1e-3, "{errors} {height:?}");
        b.app.set_painting();
        b.app.bake_window(&b.ctx);
        assert!(drawn(&mut b.app).is_none(), "nothing stays over TEXTURE mode");
    }

    #[test]
    fn a_painted_cage_amount_pulls_the_rays_in() {
        let mut b = Bench::new("cagepaint");
        b.app.bake.high_files = vec![b.dir.join("high.obj")];
        b.app.bake.set_settings[0].cage.max_frontal = 0.1;
        b.app.bake.auto[0][9] = true;
        b.settle();
        assert!(b.mean(Map::Opacity) > 0.95, "{}", b.mean(Map::Opacity));
        // the left half of the set
        b.app.bake_canvas_mut(BakePaint::Cage, 0).unwrap().set_overlay(2, 1, &[0, 0, 0, 255, 0, 0, 0, 0]);
        b.app.bake.paint_edits += 1;
        b.settle();
        let m = b.mean(Map::Opacity);
        assert!((0.3..0.8).contains(&m), "{m}");
        let file = b.dir.join("p.shard");
        b.app.save_project(&file).unwrap();
        let mut o = AppState::new();
        o.open_document(&file);
        let (x, y) = (b.app.cage_paint_map(0).unwrap(), o.cage_paint_map(0).expect("restored"));
        assert_eq!((x.width, x.height), (y.width, y.height));
        assert!(x.values.iter().zip(&y.values).all(|(a, b)| (a - b).abs() < 0.01));
        assert!(o.bake_paint_map(BakePaint::Skew, 0).is_none());
    }

    #[test]
    fn a_map_taller_than_wide_bakes_and_loads() {
        let mut b = Bench::new("tall");
        b.app.bake.set_settings[0].common.resolution_height = Some(tc::BakeResolution::R128);
        b.app.bake_one(5);
        b.settle();
        use shard_compose::BitmapProvider;
        let img = b.app.bitmaps.as_ref().unwrap().bitmap(&b.app.assigned_url(0, 4).unwrap()).unwrap();
        assert_eq!((img.w, img.h), (64, 128));
        let q = quick_pass(&[SetBake { settings: Some({ let mut s = b.app.bake.set_settings[0].clone(); s.common.resolution = tc::BakeResolution::R4096; s.common.resolution_height = Some(tc::BakeResolution::R1024); s }), ..Default::default() }]);
        assert_eq!(q[0].settings.as_ref().unwrap().common.output_size(), (512, 128));
    }

    #[test]
    fn uv_tiles_bake_as_linked_texture_sets() {
        let b = Bench::new("tiles");
        // the sheet twice, the second one in the tile to the right and one unit up
        let (one, n) = (sheet("P_low", 2, 0.0), 9);
        let mut two = one.lines().filter(|l| !l.starts_with("usemtl")).map(|l| {
            let v: Vec<&str> = l.split(' ').collect();
            match v[0] {
                "v" => format!("v {} 1 {}\n", v[1], v[3]),
                "vt" => format!("vt {} {}\n", v[1].parse::<f32>().unwrap() * 0.98 + 1.01, v[2]),
                "f" => {
                    let c = v[1..].iter().map(|c| { let k = c.split('/').next().unwrap().parse::<usize>().unwrap() + n; format!("{k}/{k}/1") });
                    format!("f {}\n", c.collect::<Vec<_>>().join(" "))
                }
                _ => format!("{l}\n"),
            }
        }).collect::<String>();
        two = one.replace("vt 1 ", "vt 0.99 ") + &two;
        let file = b.dir.join("tiles.obj");
        std::fs::write(&file, two).unwrap();
        let mut a = AppState::new();
        a.scene.load_mesh(&file).unwrap();
        a.mesh_imported();
        let names = |a: &AppState| a.stacks.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&a), ["Plane.1001", "Plane.1002"]);
        a.open_bake();
        a.bake.set_link(COMMON, 0, 1, true);
        a.bake.set_link(5, 0, 1, true);
        a.bake.set_settings[0].common.resolution = tc::BakeResolution::R64;
        a.bake.set_settings[0].maps.position.parameters.axis = tc::PositionAxis::Y;
        a.bake.set_settings[0].maps.ao.parameters.rays.rays = 7;
        a.bake.sets = vec![true; 2];
        a.bake.set_maps = vec![ALL_MAPS.map(|m| m == Map::Position); 2];
        let mut b = Bench { app: a, ctx: egui::Context::default(), dir: b.dir.clone() };
        b.settle();
        let (x, y) = (&b.app.bake.set_settings[0], &b.app.bake.set_settings[1]);
        assert_eq!((&x.common, &x.maps.position), (&y.common, &y.maps.position));
        assert_ne!(x.maps.ao, y.maps.ao, "the AO is not linked");
        b.app.start_bake();
        b.settle();
        let map = |a: &AppState, i: usize| a.assigned_url(i, 4).expect("baked");
        assert!(map(&b.app, 0).contains("Plane_1001_position") && map(&b.app, 1).contains("Plane_1002_position"));
        let project = b.dir.join("t.shard");
        b.app.save_project(&project).unwrap();
        let mut o = AppState::new();
        o.scene.split_uv_tiles = false;
        o.open_document(&project);
        assert_eq!(names(&o), names(&b.app));
        assert_eq!((map(&o, 1).replace('\\', "/"), o.bake.links.clone()), (map(&b.app, 1).replace('\\', "/"), b.app.bake.links.clone()));
        b.app.bake.set_link(COMMON, 0, 1, false);
        assert!(!b.app.bake.linked(COMMON, 0), "one set alone is not a group");
    }

    #[test]
    fn bake_settings_survive_save_and_open() {
        let mut b = Bench::new("save");
        b.app.bake.high_files = vec![b.dir.join("high.obj")];
        b.app.bake.auto[0][3] = true;
        b.app.bake.set_maps[0][3] = true;
        let s = &mut b.app.bake.set_settings[0];
        s.cage.max_rear = 0.07;
        s.maps.id.parameters.source = tc::IdColorSource::MeshId;
        let want = s.clone();
        let file = b.dir.join("p.shard");
        b.app.save_project(&file).unwrap();
        let mut o = AppState::new();
        o.open_document(&file);
        o.open_bake();
        assert_eq!(o.bake.set_settings[0], want);
        assert_eq!((o.bake.auto[0][3], o.bake.set_maps[0], o.bake.high_files.clone()), (true, b.app.bake.set_maps[0], b.app.bake.high_files.clone()));
        std::fs::write(b.dir.join("other.obj"), sheet("Q", 2, 0.0)).unwrap();
        o.scene.load_mesh(&b.dir.join("other.obj")).unwrap();
        o.mesh_imported();
        o.open_bake();
        assert!(o.bake.high_files.is_empty(), "another mesh does not keep the high poly");
    }

    #[test]
    fn skew_strokes_undo_and_redo() {
        let mut b = Bench::new("undo");
        b.app.set_bake_painting(Some(BakePaint::Skew));
        b.app.scene.brush.radius = 120.0;
        let sum = |a: &AppState| a.bake_paint_map(BakePaint::Skew, 0).map_or(0.0, |m| m.values.iter().sum::<f32>());
        assert!(b.app.paint_begin(1.0, (800.0, 800.0), glam::Vec2::ZERO).is_some());
        b.app.end_stroke();
        let painted = sum(&b.app);
        assert!(painted > 0.0);
        b.app.undo();
        assert_eq!(sum(&b.app), 0.0);
        b.app.redo();
        assert_eq!(sum(&b.app), painted);
    }

    #[test]
    fn a_painted_skew_map_reaches_the_baker_and_the_saved_project() {
        let dir = std::env::temp_dir().join(format!("shard_skew_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj = dir.join("box.obj");
        std::fs::write(&obj, CUBE).unwrap();
        let mut a = AppState::new();
        a.scene.load_mesh(&obj).unwrap();
        a.mesh_imported();
        a.open_bake();
        assert!(a.baking);
        assert!(a.bake_stroke(1.0, (800.0, 800.0), glam::Vec2::ZERO, None).is_none(), "no painting before Paint skew correction");
        a.set_bake_painting(Some(BakePaint::Skew));
        a.scene.brush.radius = 120.0;
        let mut prev = a.bake_stroke(1.0, (800.0, 800.0), glam::Vec2::ZERO, None);
        assert!(prev.is_some(), "the stroke hits the box");
        for i in 1..10 {
            prev = a.bake_stroke(1.0, (800.0, 800.0), glam::Vec2::new(i as f32 * 0.01, 0.0), prev);
        }
        let m = a.bake_paint_map(BakePaint::Skew, 0).expect("painted");
        let hi = m.values.iter().cloned().fold(0.0f32, f32::max);
        assert!(hi > 0.5, "{hi}");
        assert!(a.bake_jobs()[0].skew.is_some());
        assert_eq!((a.scene.texs[0].has_paint()), false, "the layers are not painted");

        let file = dir.join("box.shard");
        a.save_project(&file).unwrap();
        let mut b = AppState::new();
        b.open_document(&file);
        assert!(!b.status.starts_with("Open failed"), "{}", b.status);
        let m2 = b.bake_paint_map(BakePaint::Skew, 0).expect("restored");
        let diff = m.values.iter().zip(&m2.values).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1.0 / 200.0, "{diff}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
