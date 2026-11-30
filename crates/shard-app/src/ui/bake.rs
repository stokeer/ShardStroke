//! BAKE mode (Mode > Bake Mesh Maps, F8): its own windows (Texture Set List, Mesh Map Bakers, Common Settings /
//! Mesh Map Settings, Baking Log) and the viewport split into the 3D view and the UV view. The ticked texture sets
//! are baked as one session in the background (they occlude each other) and the results assigned to the sets, so
//! generators, the viewport AO and the export use them.

use super::*;
use shard_engine::bake::{bake_to_files, Antialiasing, BakeProgress, BakedFile, Map, PaintMap, SetBake, Settings, SkewSettings, ALL_MAPS};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

const SIZES: [u32; 6] = [128, 256, 512, 1024, 2048, 4096];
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

pub struct BakeState {
    /// Per texture set: ticked for the next bake.
    pub sets: Vec<bool>,
    /// Per texture set: its ticked bakers (in [`ALL_MAPS`] order).
    pub set_maps: Vec<[bool; 10]>,
    /// Per texture set: its skew correction settings and its painted skew map (the overlay's alpha is the amount,
    /// rows like the textures; None = not painted).
    pub skew: Vec<SkewSettings>,
    pub skew_canvas: Vec<Option<crate::paint::PaintTexture>>,
    /// "Paint skew correction" is on: the brush paints the active set's skew map and the viewports show it.
    pub skew_painting: bool,
    skew_dirty: bool,
    skew_rev: u64,
    skew_upload: Option<std::time::Instant>,
    /// Where the UV-view skew brush was at the last frame of the drag.
    uv_last: Option<egui::Pos2>,
    /// Share of the Bake Settings window given to the common settings (above the separator).
    pub settings_split: f32,
    /// Per texture set: its common and per-baker settings (output size and antialiasing included).
    pub set_settings: Vec<Settings>,
    /// High-poly scene (the project's when its file is there) and whether to use it.
    pub high_poly: Option<std::path::PathBuf>,
    pub use_high: bool,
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
            skew_painting: false,
            skew_dirty: false,
            skew_rev: 0,
            skew_upload: None,
            uv_last: None,
            settings_split: 0.58,
            set_settings: Vec::new(),
            high_poly: None,
            use_high: true,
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

pub struct BakeJob {
    progress: Arc<BakeProgress>,
    current: Arc<std::sync::atomic::AtomicUsize>,
    rx: Receiver<Result<Vec<BakedFile>, String>>,
    t0: std::time::Instant,
    sets: Vec<usize>,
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
        b.skew_canvas = (0..n).map(|_| None).collect();
        b.skew_painting = false;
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
        b.high_poly = self.project_path.as_deref().and_then(shard_engine::bake::project_high_poly).filter(|p| p.exists());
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

    /// "Paint skew correction" on / off: the viewports show the skew maps while it is on.
    pub(crate) fn set_skew_painting(&mut self, on: bool) {
        self.bake.skew_painting = on;
        if on {
            self.bake.skew_dirty = true;
            self.upload_skew_view();
        } else {
            self.refresh_view();
        }
    }

    fn skew_canvas_mut(&mut self, set: usize) -> Option<&mut crate::paint::PaintTexture> {
        let (w, h) = self.scene.texs.get(set).map(|t| (t.w, t.h))?;
        if self.bake.skew_canvas.len() <= set {
            self.bake.skew_canvas.resize_with(set + 1, || None);
        }
        let c = self.bake.skew_canvas[set].get_or_insert_with(|| {
            let mut c = crate::paint::PaintTexture::new(w, h);
            c.set_base_solid(SKEW_BASE);
            c
        });
        Some(c)
    }

    /// The painted skew amount of set `set` for the baker (None when nothing is painted).
    fn skew_paint_map(&self, set: usize) -> Option<PaintMap> {
        let c = self.bake.skew_canvas.get(set)?.as_ref().filter(|c| c.has_paint())?;
        let (rgba, w, h) = c.overlay();
        Some(PaintMap { width: w, height: h, values: rgba.chunks_exact(4).map(|p| p[3] as f32 / 255.0).collect() })
    }

    /// A brush stroke in BAKE mode: it paints the active set's skew map while "Paint skew correction" is on, and
    /// nothing otherwise (the layers are not painted in this mode).
    pub(crate) fn skew_stroke(&mut self, aspect: f32, vp: (f32, f32), ndc: glam::Vec2, prev: Option<glam::Vec2>) -> Option<glam::Vec2> {
        if !self.bake.skew_painting {
            return None;
        }
        let set = self.active();
        let mut canvas = std::mem::replace(self.skew_canvas_mut(set)?, crate::paint::PaintTexture::new(1, 1));
        std::mem::swap(&mut self.scene.texs[set], &mut canvas);
        let color = self.scene.brush.color;
        self.scene.brush.color = SKEW_PAINT;
        let r = self.scene.paint_stroke(aspect, vp, ndc, prev);
        self.scene.brush.color = color;
        std::mem::swap(&mut self.scene.texs[set], &mut canvas);
        self.bake.skew_canvas[set] = Some(canvas);
        self.bake.skew_dirty = true;
        r
    }

    /// Show the skew maps in the 3D view (every 40 ms at most while painting).
    fn upload_skew_view(&mut self) {
        let n = self.stacks.len();
        let empty: Vec<u8> = SKEW_BASE.iter().map(|v| (v * 255.0) as u8).chain([255]).collect();
        let images: Vec<(u32, u32, Vec<u8>)> = (0..n)
            .map(|i| match self.bake.skew_canvas.get(i).and_then(|c| c.as_ref()) {
                Some(c) => (c.w, c.h, c.resolve_full()),
                None => (1, 1, empty.clone()),
            })
            .collect();
        self.render_cmds.push(RenderCmd::SetView(Some(images)));
        self.bake.skew_dirty = false;
        self.bake.skew_rev += 1;
        self.bake.skew_upload = Some(std::time::Instant::now());
    }

    /// The skew maps for the saved project: one grey PNG per painted set in `<project>_bakes`, paths relative to the
    /// project when they are inside its folder.
    pub(crate) fn skew_json(&self, project: &std::path::Path) -> serde_json::Value {
        let dir = project.with_file_name(format!("{}_bakes", project.file_stem().and_then(|s| s.to_str()).unwrap_or("project")));
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        let mut out = Vec::new();
        for (set, st) in self.stacks.iter().enumerate() {
            let Some(m) = self.skew_paint_map(set) else { continue };
            let safe: String = st.name.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
            let path = dir.join(format!("{safe}_skew.png"));
            let img = shard_compose::Image { w: m.width, h: m.height, n: 1, data: m.values };
            if std::fs::create_dir_all(&dir).is_err() || shard_engine::oracle::write_png16(&path, &img).is_err() {
                continue;
            }
            let rel = path.strip_prefix(base).map(|r| r.to_string_lossy().replace('\\', "/")).ok();
            let k = self.bake.skew.get(set).copied().unwrap_or_default();
            out.push(serde_json::json!({ "set": st.name, "path": path.to_string_lossy(), "rel": rel,
                "edge_protection": k.edge_protection, "edge_distance": k.edge_distance, "edge_contrast": k.edge_contrast }));
        }
        serde_json::Value::Array(out)
    }

    /// Re-load the skew maps saved with a project.
    pub(crate) fn restore_skew(&mut self, project: &std::path::Path, v: &serde_json::Value) {
        self.sync_bake_state();
        let base = project.parent().unwrap_or(std::path::Path::new(""));
        for e in v.as_array().into_iter().flatten() {
            let Some(set) = e["set"].as_str().and_then(|n| self.stacks.iter().position(|s| s.name == n)) else { continue };
            let cands = [e["rel"].as_str().map(|r| base.join(r)), e["path"].as_str().map(std::path::PathBuf::from)];
            let Some(img) = cands.into_iter().flatten().find(|p| p.exists()).and_then(|p| shard_engine::bitmaps::read_image_file(&p)) else { continue };
            let rgba: Vec<u8> = img.data.chunks_exact(img.n as usize).flat_map(|p| [255, 255, 255, (p[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8]).collect();
            if let Some(c) = self.skew_canvas_mut(set) {
                c.set_overlay(img.w, img.h, &rgba);
            }
            if let Some(k) = self.bake.skew.get_mut(set) {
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

    fn bake_jobs(&self) -> Vec<SetBake> {
        (0..self.stacks.len())
            .filter(|i| self.bake.sets.get(*i).copied().unwrap_or(false))
            .map(|set| SetBake {
                set,
                maps: ALL_MAPS.iter().zip(self.bake.set_maps.get(set).copied().unwrap_or(DEFAULT_MAPS)).filter(|(_, on)| *on).map(|(m, _)| *m).collect(),
                skew: self.skew_paint_map(set).map(Arc::new),
                skew_settings: self.bake.skew.get(set).copied().unwrap_or_default(),
                settings: self.bake.set_settings.get(set).cloned(),
            })
            .filter(|j| !j.maps.is_empty())
            .collect()
    }

    pub(crate) fn start_bake(&mut self) {
        self.sync_bake_state();
        let jobs = self.bake_jobs();
        let Some(project) = self.bake_source() else { return };
        if jobs.is_empty() || self.bake.job.is_some() {
            return;
        }
        let dir = project.with_file_name(format!("{}_bakes", project.file_stem().and_then(|s| s.to_str()).unwrap_or("project")));
        let mesh = self.scene.mesh.clone();
        let size = self.bake.set_settings.get(jobs[0].set).map(|s| s.common.resolution.pixels()).unwrap_or(1024);
        let progress = Arc::new(BakeProgress::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let high_path = self.bake.high_poly.clone().filter(|_| self.bake.use_high);
        let current = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (p, c) = (progress.clone(), current.clone());
        let sets: Vec<usize> = jobs.iter().map(|j| j.set).collect();
        let names: Vec<&str> = sets.iter().filter_map(|s| self.stacks.get(*s).map(|st| st.name.as_str())).collect();
        self.bake.log.push(format!("Baking {} texture set(s) at {size}x{size}: {}", sets.len(), names.join(", ")));
        if let Some(h) = &high_path {
            self.bake.log.push(format!("High poly: {}", h.display()));
        }
        std::thread::spawn(move || {
            let high = match high_path.map(|h| shard_engine::bake::load_high_poly(&h, &mesh)) {
                Some(Err(e)) => {
                    let _ = tx.send(Err(format!("high poly: {e}")));
                    return;
                }
                Some(Ok(h)) => Some(h),
                None => None,
            };
            let _ = tx.send(bake_to_files(&mesh, &jobs, size, high.as_ref(), &dir, &p, &c));
        });
        self.bake.result = None;
        self.bake.job = Some(BakeJob { progress, current, rx, t0: std::time::Instant::now(), sets });
    }

    fn finish_bake(&mut self, files: Vec<BakedFile>) {
        for f in &files {
            let Some(name) = self.stacks.get(f.set).map(|s| s.name.clone()) else { continue };
            let path = std::path::PathBuf::from(f.url.strip_prefix(shard_engine::bake::BAKED).unwrap_or(&f.url));
            self.assign_baked(&name, f.usage, &path);
        }
        self.bake.preview = None;
        self.mark_recompose();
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

    /// Every frame: show the skew strokes, collect a finished bake.
    pub(crate) fn bake_window(&mut self, ctx: &egui::Context) {
        if self.bake.skew_painting && !self.baking {
            self.set_skew_painting(false);
        }
        if self.bake.skew_painting && self.bake.skew_dirty {
            if self.bake.skew_upload.is_none_or(|t| t.elapsed().as_millis() >= 40) {
                self.upload_skew_view();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(40));
            }
        }
        let Some(job) = &self.bake.job else { return };
        match job.rx.try_recv() {
            Ok(r) => {
                let (secs, count) = (job.t0.elapsed().as_secs_f32(), job.sets.len());
                self.bake.job = None;
                let msg = match r {
                    Ok(files) => {
                        let n = files.len();
                        self.finish_bake(files);
                        format!("Baked {n} map(s) for {count} texture set(s) in {secs:.1} s")
                    }
                    Err(e) => format!("Bake failed: {e}"),
                };
                self.bake.log.push(msg.clone());
                self.status = msg.clone();
                self.bake.result = Some(msg);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.bake.job = None,
        }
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
                    if ui.button("Apply checked to all Texture Sets").clicked() {
                        self.bake.set_maps.iter_mut().for_each(|m| *m = cur);
                        ui.close_menu();
                    }
                    if ui.button("Sync all settings to all Texture Sets").clicked() {
                        let skew = self.bake.skew.get(set).copied().unwrap_or_default();
                        self.bake.set_maps.iter_mut().for_each(|m| *m = cur);
                        self.bake.skew.iter_mut().for_each(|s| *s = skew);
                        ui.close_menu();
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
        ui.add_enabled_ui(!busy, |ui| {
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
        ui.label(RichText::new("COMMON SETTINGS").size(9.0).color(Color32::WHITE));
        ui.label(RichText::new(self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or("")).size(10.0).color(theme::TEXT));
        egui::ScrollArea::vertical().id_salt("bake_common").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                w::form_title(ui, "COMMON", true, false);
                let s = self.bake_settings_mut(set);
                let items: Vec<String> = SIZES.iter().map(|s| s.to_string()).collect();
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                if let Some(k) = w::form_combo(ui, "bake_size", "Output size", &s.common.resolution.pixels().to_string(), &refs, true) {
                    if let Some(r) = tc::BakeResolution::from_pixels(SIZES[k]) {
                        s.common.resolution = r;
                    }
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
                            if self.bake.high_poly.is_some() && ui.small_button("x").on_hover_text("Remove").clicked() {
                                self.bake.high_poly = None;
                            }
                            if ui.small_button("+").on_hover_text("Add a high poly file").clicked() {
                                if let Some(p) = rfd::FileDialog::new().add_filter("Mesh", &shard_engine::mesh_import::EXTENSIONS).pick_file() {
                                    self.bake.high_poly = Some(p);
                                    self.bake.use_high = true;
                                }
                            }
                        });
                    });
                    match &self.bake.high_poly {
                        Some(h) => {
                            let name = h.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                            w::checkbox(ui, &mut self.bake.use_high, name).on_hover_text(h.display().to_string());
                        }
                        None => {
                            ui.label(RichText::new("No high poly: the low poly mesh is used").size(9.0).color(theme::TEXT_DIM));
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
                    w::form_slider(ui, "Max frontal distance", &mut s.cage.max_frontal, 0.0..=1.0, 3);
                    w::form_slider(ui, "Max rear distance", &mut s.cage.max_rear, 0.0..=1.0, 3);
                    w::checkbox(ui, &mut s.cage.relative_to_bounding_box, "Relative to bounding box");
                    w::checkbox(ui, &mut s.cage.average_normals, "Average normals");
                });

                w::form_title(ui, "SKEW CORRECTION", false, false);
                let applies = self.bake.set_settings.get(set).is_some_and(|s| s.skew_applies()) && self.bake.high_poly.is_some() && self.bake.use_high;
                let painted = self.bake.skew_canvas.get(set).is_some_and(|c| c.as_ref().is_some_and(|c| c.has_paint()));
                let mut toggle = None;
                let mut clear = false;
                ui.horizontal(|ui| {
                    let on = self.bake.skew_painting;
                    let text = RichText::new("Paint skew correction").color(if on { theme::accent_hover() } else { theme::TEXT });
                    if ui.add(egui::Button::new(text).selected(on)).on_hover_text("Paint where the rays should leave straight from the low poly surface (white) instead of along the averaged normals; the eraser takes it back").clicked() {
                        toggle = Some(!on);
                    }
                    ui.label(RichText::new(if painted { "painted" } else { "not painted" }).size(9.0).color(theme::TEXT_DIM));
                    if painted && ui.small_button("Clear").clicked() {
                        clear = true;
                    }
                });
                if let Some(on) = toggle {
                    self.set_skew_painting(on);
                }
                if clear {
                    if let Some(Some(c)) = self.bake.skew_canvas.get_mut(set) {
                        c.clear_paint();
                    }
                    self.bake.skew_dirty = true;
                }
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
        let busy = self.bake.job.is_some();
        ui.horizontal(|ui| {
            ui.label(RichText::new("MESH MAP SETTINGS").size(9.0).color(Color32::WHITE));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                        w::form_slider(ui, "Ground plane offset", &mut p.ground_plane.offset, -1.0..=1.0, 3);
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
                        w::form_slider(ui, "Sampling radius", &mut c.sampling_radius, 0.0..=0.1, 4);
                        w::checkbox(ui, &mut c.relative_to_bounding_box, "Relative to bounding box");
                        self_occ_ui(ui, "curv_si", "Self intersection", &mut c.self_intersection);
                        w::checkbox(ui, &mut c.auto_tonemapping, "Auto tonemapping");
                        ui.add_enabled_ui(!c.auto_tonemapping, |ui| {
                            w::form_slider(ui, "Min value", &mut c.value_min, -1.0..=0.0, 2);
                            w::form_slider(ui, "Max value", &mut c.value_max, 0.0..=1.0, 2);
                        });
                    } else {
                        ui.label(RichText::new("Read from the baked normal map").size(9.0).color(theme::TEXT_DIM));
                    }
                }
                Map::Position => {
                    let p = &mut s.maps.position.parameters;
                    use tc::PositionMode as P;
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
                    format!("High poly: {}", self.bake.high_poly.as_ref().filter(|_| self.bake.use_high).map(|p| p.display().to_string()).unwrap_or_else(|| "low poly mesh".into())),
                    format!("Use low poly as high poly: {}", s.high_poly.use_low_as_high),
                    format!("Match: {:?}  (low {}, high {}, ignore backface {})", s.high_poly.match_mode, s.high_poly.low_suffix, s.high_poly.high_suffix, s.high_poly.ignore_backface_suffix),
                    format!("Cage: {:?}, frontal {:.4}, rear {:.4}, relative {}, average normals {}", s.cage.kind, s.cage.max_frontal, s.cage.max_rear, s.cage.relative_to_bounding_box, s.cage.average_normals),
                ];
                for l in lines {
                    ui.label(RichText::new(l).font(FontId::monospace(10.0)));
                }
            }
            LogTab::Matching => {
                let s = self.bake.set_settings.get(self.active()).cloned().unwrap_or_default();
                let set = self.active();
                let mut parts: Vec<&str> = (0..self.scene.mesh.part_names.len())
                    .filter(|p| self.scene.mesh.tri_part.iter().zip(self.scene.mesh.tri_mat.iter()).any(|(tp, tm)| *tp as usize == *p && *tm as usize == set))
                    .map(|p| self.scene.mesh.part_names[p].as_str())
                    .collect();
                parts.dedup();
                ui.label(RichText::new(format!("Low poly parts of {} ({}):", self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or(""), parts.len())).size(10.0));
                for p in parts {
                    let key = p.strip_suffix(s.high_poly.low_suffix.as_str()).unwrap_or(p);
                    ui.label(RichText::new(format!("{p}  ->  {key}{}", s.high_poly.high_suffix)).font(FontId::monospace(10.0)));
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
        let side = (uv.width() - 32.0).min(uv.height() - 80.0).max(32.0);
        let sq = Rect::from_center_size(uv.center() + vec2(0.0, 12.0), vec2(side, side));
        p.rect_filled(sq, 0.0, theme::WELL);
        let usage = shard_engine::bake::usage(self.bake.selected_map).unwrap_or(6);
        let skew_key = format!("skew:{set}:{}", self.bake.skew_rev);
        if self.bake.skew_painting {
            if self.bake.preview.as_ref().map(|(u, _)| *u != skew_key).unwrap_or(true) {
                let img = self.bake.skew_canvas.get(set).and_then(|c| c.as_ref()).map(|c| egui::ColorImage::from_rgba_unmultiplied([c.w as usize, c.h as usize], &c.resolve_full()));
                self.bake.preview = img.map(|i| (skew_key.clone(), ctx.load_texture("bake_uv_preview", i, egui::TextureOptions::LINEAR)));
            }
            match &self.bake.preview {
                Some((_, tex)) => {
                    p.image(tex.id(), sq, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    p.text(sq.center(), Align2::CENTER_CENTER, "Paint the skew correction on the model", FontId::proportional(11.0), theme::TEXT_DISABLED);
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
        if self.bake.skew_painting {
            self.skew_uv_brush(ctx, sq, set);
        }
        let card =egui::Frame::new().fill(theme::card()).stroke(Stroke::new(1.0, theme::BORDER)).inner_margin(egui::Margin::symmetric(6, 3));
        let n = self.bake_jobs().len();
        let busy = self.bake.job.is_some();
        let progress = self.bake_progress();
        let (mut bake, mut back) = (false, false);
        egui::Area::new(egui::Id::new("bake_bar_3d")).order(egui::Order::Middle).fade_in(false).fixed_pos(free.min + vec2(8.0, 6.0)).show(ctx, |ui| {
            card.show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy && n > 0, egui::Button::new(RichText::new(format!("Bake selected textures ({n})")).color(theme::accent_hover()))).clicked() {
                        bake = true;
                    }
                    if ui.button("Return to painting mode").clicked() {
                        back = true;
                    }
                });
                if let Some((frac, text)) = &progress {
                    ui.add(egui::ProgressBar::new(*frac).desired_width(300.0).text(text.as_str()));
                } else if let Some(r) = &self.bake.result {
                    ui.label(RichText::new(r).size(10.0).color(theme::TEXT_DIM));
                }
            });
        });
        let mut picked = None;
        egui::Area::new(egui::Id::new("bake_bar_uv")).order(egui::Order::Middle).fade_in(false).pivot(Align2::RIGHT_TOP).fixed_pos(pos2(uv.max.x - 8.0, uv.min.y + 6.0)).show(ctx, |ui| {
            card.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("UV").size(10.0).color(theme::TEXT_DIM));
                    egui::ComboBox::from_id_salt("bake_uv_map").icon(w::combo_icon).width(170.0).selected_text(if self.bake.skew_painting { "Skew correction" } else { map_label(self.bake.selected_map) }).show_ui(ui, |ui| {
                        for m in ALL_MAPS {
                            if ui.selectable_label(self.bake.selected_map == m, map_label(m)).clicked() {
                                picked = Some(m);
                            }
                        }
                    });
                    ui.label(RichText::new(self.stacks.get(set).map(|s| s.name.as_str()).unwrap_or("")).size(10.0));
                });
            });
        });
        if let Some(m) = picked {
            self.bake.selected_map = m;
            self.bake.preview = None;
            if self.bake.skew_painting {
                self.set_skew_painting(false);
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
    /// The skew brush in the UV view: dabs straight in texture space along the drag (the 3D view's brush size, in
    /// screen points), the eraser takes the correction back.
    fn skew_uv_brush(&mut self, ctx: &egui::Context, sq: Rect, set: usize) {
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
            self.bake.uv_last = None;
            return;
        }
        let Some(&end) = dabs.last() else { return };
        self.bake.uv_last = Some(end);
        let Some(c) = self.skew_canvas_mut(set) else { return };
        let (tw, th) = (c.w as f32, c.h as f32);
        let r = brush.radius * tw / sq.width().max(1.0);
        for d in dabs {
            let (u, v) = ((d.x - sq.min.x) / sq.width(), (d.y - sq.min.y) / sq.height());
            c.stamp_texels(u * tw, v * th, r, &brush, SKEW_PAINT, tool);
        }
        self.bake.skew_dirty = true;
        ctx.request_repaint();
    }
}

/// The 3D view's share of the free area in BAKE mode (the UV view takes the other half).
pub(super) fn bake_3d_area(free: Rect) -> Rect {
    Rect::from_min_max(free.min, pos2(free.center().x - 2.0, free.max.y))
}

use shard_engine::bake::types as tc;

/// The skew maps as the viewports show them: dark grey where nothing is painted, white at full correction.
const SKEW_BASE: [f32; 3] = [0.17, 0.17, 0.18];
const SKEW_PAINT: [f32; 3] = [1.0, 1.0, 1.0];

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
    w::form_slider(ui, "Max occluder distance", &mut r.max_distance, 0.0..=10.0, 3);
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
        assert!(a.skew_stroke(1.0, (800.0, 800.0), glam::Vec2::ZERO, None).is_none(), "no painting before Paint skew correction");
        a.set_skew_painting(true);
        a.scene.brush.radius = 120.0;
        let mut prev = a.skew_stroke(1.0, (800.0, 800.0), glam::Vec2::ZERO, None);
        assert!(prev.is_some(), "the stroke hits the box");
        for i in 1..10 {
            prev = a.skew_stroke(1.0, (800.0, 800.0), glam::Vec2::new(i as f32 * 0.01, 0.0), prev);
        }
        let m = a.skew_paint_map(0).expect("painted");
        let hi = m.values.iter().cloned().fold(0.0f32, f32::max);
        assert!(hi > 0.5, "{hi}");
        assert!(a.bake_jobs()[0].skew.is_some());
        assert_eq!((a.scene.texs[0].has_paint()), false, "the layers are not painted");

        let file = dir.join("box.shard");
        a.save_project(&file).unwrap();
        let mut b = AppState::new();
        b.open_document(&file);
        assert!(!b.status.starts_with("Open failed"), "{}", b.status);
        let m2 = b.skew_paint_map(0).expect("restored");
        let diff = m.values.iter().zip(&m2.values).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1.0 / 200.0, "{diff}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
