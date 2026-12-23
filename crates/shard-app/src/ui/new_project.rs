//! File > New project (Ctrl+N): a mesh, the document resolution and the baked maps to import, assigned to the
//! texture sets by file name (`$(MATERIAL_NAME)_<map>`).

use super::*;

const SIZES: [u32; 6] = [128, 256, 512, 1024, 2048, 4096];
pub const IMAGE_EXTENSIONS: [&str; 9] = ["png", "tga", "exr", "jpg", "jpeg", "tif", "tiff", "bmp", "hdr"];

#[derive(Default)]
pub struct NewProjectState {
    pub open: bool,
    pub mesh: Option<std::path::PathBuf>,
    pub set_names: Vec<String>,
    /// The mesh reaches past the first UV tile, and whether each tile becomes a texture set.
    pub has_tiles: bool,
    pub split_tiles: bool,
    pub size: u32,
    pub baked: Vec<std::path::PathBuf>,
    pub error: Option<String>,
}

/// Mesh map usage numbers by file-name suffix, longest first so `world_space_normals` is not read as `normals`.
const SUFFIXES: [(&str, u32); 19] = [
    ("worldspacenormals", 3),
    ("worldspacenormal", 3),
    ("worldnormals", 3),
    ("worldnormal", 3),
    ("ambientocclusion", 1),
    ("bentnormals", 8),
    ("bentnormal", 8),
    ("normalbase", 6),
    ("curvature", 2),
    ("thickness", 5),
    ("position", 4),
    ("occlusion", 1),
    ("normals", 6),
    ("opacity", 9),
    ("normal", 6),
    ("height", 7),
    ("ao", 1),
    ("id", 0),
    ("nrm", 6),
];

pub fn usage_label(usage: u32) -> &'static str {
    match usage {
        0 => "ID",
        1 => "Ambient occlusion",
        2 => "Curvature",
        3 => "World space normal",
        4 => "Position",
        5 => "Thickness",
        6 => "Normal",
        7 => "Height",
        8 => "Bent normals",
        9 => "Opacity",
        _ => "?",
    }
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// Which texture set and mesh map a baked file is for: the name ends with a map suffix and holds the set's name
/// (the longest one that fits); with one texture set the name alone is enough.
pub fn match_baked(file: &std::path::Path, sets: &[String]) -> Option<(usize, u32)> {
    let stem = squash(file.file_stem()?.to_str()?);
    // a UV tile number may follow the map's name; the sets carry it after theirs
    let tile = stem.len().checked_sub(4).filter(|k| stem.is_char_boundary(*k) && stem[*k..].starts_with('1') && stem[*k..].bytes().all(|b| b.is_ascii_digit())).unwrap_or(stem.len());
    let (stem, tile) = stem.split_at(tile);
    let (kw, usage) = SUFFIXES.iter().find(|(k, _)| stem.ends_with(k))?;
    let head = format!("{}{tile}", &stem[..stem.len() - kw.len()]);
    let set = sets
        .iter()
        .enumerate()
        .map(|(i, n)| (i, squash(n)))
        .filter(|(_, n)| !n.is_empty() && head.contains(n.as_str()))
        .max_by_key(|(_, n)| n.len())
        .map(|(i, _)| i)
        .or((sets.len() == 1).then_some(0))?;
    Some((set, *usage))
}

impl AppState {
    pub fn open_new_project(&mut self) {
        self.new_project = NewProjectState { open: true, size: crate::scene::TEX_SIZE, split_tiles: true, ..Default::default() };
    }

    fn pick_new_project_mesh(&mut self) {
        let Some(p) = rfd::FileDialog::new().add_filter("Mesh", &shard_engine::mesh_import::EXTENSIONS).pick_file() else { return };
        self.read_new_project_mesh(p);
    }

    fn read_new_project_mesh(&mut self, p: std::path::PathBuf) {
        self.new_project.error = None;
        match shard_engine::mesh_import::load_mesh(&p) {
            Ok(m) => {
                self.new_project.has_tiles = m.has_uv_tiles();
                self.new_project.set_names = if self.new_project.split_tiles { m.split_uv_tiles().set_names } else { m.set_names };
                self.new_project.mesh = Some(p);
            }
            Err(e) => self.new_project.error = Some(e),
        }
    }

    pub(crate) fn create_new_project(&mut self) -> Result<(), String> {
        let np = std::mem::take(&mut self.new_project);
        let mesh = np.mesh.clone().ok_or("no mesh selected")?;
        self.scene.split_uv_tiles = np.split_tiles;
        if let Err(e) = self.scene.load_mesh(&mesh) {
            self.new_project = NewProjectState { error: Some(e.clone()), ..np };
            return Err(e);
        }
        self.mesh_imported();
        let n = self.scene.texs.len();
        self.scene.set_resolutions(&vec![(np.size, np.size); n]);
        let names: Vec<String> = self.stacks.iter().map(|s| s.name.clone()).collect();
        let (mut assigned, mut skipped) = (0, Vec::new());
        for f in &np.baked {
            match match_baked(f, &names) {
                Some((set, usage)) => {
                    self.assign_baked(&names[set], usage, f);
                    assigned += 1;
                }
                None => skipped.push(f.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string()),
            }
        }
        self.mark_recompose();
        self.config.note_recent(&mesh);
        self.config.save();
        self.status = format!("New project from {} ({n} texture set(s), {s}x{s}), {assigned} baked map(s) assigned", mesh.display(), s = np.size);
        if !skipped.is_empty() {
            self.status.push_str(&format!("; not matched: {}", skipped.join(", ")));
        }
        Ok(())
    }

    pub(crate) fn new_project_window(&mut self, ctx: &egui::Context) {
        if !self.new_project.open {
            return;
        }
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(22))
            .shadow(egui::epaint::Shadow { offset: [0, 14], blur: 44, spread: 0, color: Color32::from_black_alpha(170) });
        let (mut retile, mut pick, mut add, mut create, mut close) = (false, false, false, false, false);
        let modal = egui::Modal::new(egui::Id::new("new_project"))
            .area(egui::Modal::default_area(egui::Id::new("new_project")).fade_in(false))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(150))
            .show(ctx, |ui| {
                let np = &mut self.new_project;
                ui.set_width(560.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("NEW PROJECT").size(12.0).color(Color32::WHITE));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if w::icon_button(ui, Icon::Close, 24.0, false, true).on_hover_text("Close (Esc)").clicked() {
                            close = true;
                        }
                    });
                });
                ui.add_space(14.0);
                ui.label(RichText::new("BASIC SETTINGS").size(8.0).color(theme::TEXT_DIM));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("3D mesh").size(10.0));
                    let name = np.mesh.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("No mesh selected").to_string();
                    let shown = ui.label(RichText::new(name).size(10.0).color(if np.mesh.is_some() { theme::TEXT } else { theme::TEXT_DIM }));
                    if let Some(p) = &np.mesh {
                        shown.on_hover_text(p.display().to_string());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Select...").clicked() {
                            pick = true;
                        }
                    });
                });
                if !np.set_names.is_empty() {
                    ui.label(RichText::new(format!("Texture sets: {}", np.set_names.join(", "))).size(9.0).color(theme::TEXT_DIM));
                }
                if np.has_tiles && w::checkbox(ui, &mut np.split_tiles, "Convert UV tiles into individual texture sets").on_hover_text("Off: the tiles are painted over each other").changed() {
                    retile = true;
                }
                ui.add_space(6.0);
                let items: Vec<String> = SIZES.iter().map(|s| format!("{s} x {s}")).collect();
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                let cur = format!("{0} x {0}", np.size);
                if let Some(k) = w::form_combo(ui, "new_project_size", "Document resolution", &cur, &refs, true) {
                    np.size = SIZES[k];
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("IMPORT BAKED MAPS [{:02}]", np.baked.len())).size(8.0).color(theme::TEXT_DIM));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Clear").clicked() {
                            np.baked.clear();
                        }
                        if ui.small_button("Add").on_hover_text("Import mesh normal maps and baked maps for all materials").clicked() {
                            add = true;
                        }
                    });
                });
                ui.label(RichText::new("Assigned by name: $(MATERIAL_NAME)_normal, _ambient_occlusion, _curvature, _world_space_normals, _position, _thickness, _height, _id").size(9.0).color(theme::TEXT_DIM));
                egui::ScrollArea::vertical().id_salt("new_project_baked").max_height(180.0).show(ui, |ui| {
                    let mut remove = None;
                    for (i, f) in np.baked.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            ui.label(RichText::new(name).size(10.0)).on_hover_text(f.display().to_string());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("x").clicked() {
                                    remove = Some(i);
                                }
                                let target = if np.set_names.is_empty() {
                                    "select a mesh".to_string()
                                } else {
                                    match match_baked(f, &np.set_names) {
                                        Some((s, u)) => format!("{} > {}", np.set_names[s], usage_label(u)),
                                        None => "not matched".to_string(),
                                    }
                                };
                                ui.label(RichText::new(target).size(9.0).color(theme::TEXT_DIM));
                            });
                        });
                    }
                    if let Some(i) = remove {
                        np.baked.remove(i);
                    }
                });
                if let Some(e) = &np.error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(e).size(10.0).color(theme::ERROR));
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add_enabled(np.mesh.is_some(), egui::Button::new("Create")).clicked() {
                            create = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if pick {
            self.pick_new_project_mesh();
        }
        if retile {
            if let Some(p) = self.new_project.mesh.clone() {
                self.read_new_project_mesh(p);
            }
        }
        if add {
            if let Some(files) = rfd::FileDialog::new().add_filter("Image", &IMAGE_EXTENSIONS).pick_files() {
                for f in files {
                    if !self.new_project.baked.contains(&f) {
                        self.new_project.baked.push(f);
                    }
                }
            }
        }
        if create {
            let _ = self.create_new_project();
        } else if close || modal.should_close() {
            self.new_project.open = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baked_files_match_sets_by_name() {
        let sets = vec!["Hull".to_string(), "Hull_Slot_01".to_string(), "Wheels".to_string()];
        let m = |f: &str| match_baked(std::path::Path::new(f), &sets);
        assert_eq!(m("tank_Hull_Slot_01_normal_base.png"), Some((1, 6)));
        assert_eq!(m("Hull_world_space_normals.tga"), Some((0, 3)));
        assert_eq!(m("Wheels_ambient_occlusion.exr"), Some((2, 1)));
        assert_eq!(m("Hull_bent_normals.png"), Some((0, 8)));
        assert_eq!(m("Turret_curvature.png"), None);
        assert_eq!(m("Hull_albedo.png"), None);
        let tiles = ["Body.1001".to_string(), "Body.1002".to_string()];
        assert_eq!(match_baked(std::path::Path::new("Body_normal.1002.png"), &tiles), Some((1, 6)));
        assert_eq!(match_baked(std::path::Path::new("Body_1001_ao.png"), &tiles), Some((0, 1)));
        assert_eq!(match_baked(std::path::Path::new("Any_AO.png"), &["Body".to_string()]), Some((0, 1)));
    }

    #[test]
    fn a_new_project_loads_the_mesh_and_assigns_its_baked_maps() {
        let dir = std::env::temp_dir().join(format!("shard_new_project_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj = dir.join("plane.obj");
        std::fs::write(&obj, "v -1 0 -1\nv 1 0 -1\nv 1 0 1\nv -1 0 1\nvt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nvn 0 1 0\nusemtl Plate\nf 1/1/1 3/3/1 2/2/1\nf 1/1/1 4/4/1 3/3/1\n").unwrap();
        let ao = dir.join("Plate_ambient_occlusion.png");
        shard_engine::oracle::write_png16(&ao, &shard_compose::Image::filled(8, 8, &[0.25])).unwrap();
        let mut a = AppState::new();
        a.open_new_project();
        a.new_project.mesh = Some(obj);
        a.new_project.size = 512;
        a.new_project.baked = vec![ao, dir.join("Plate_albedo.png")];
        a.create_new_project().unwrap();
        assert!(!a.new_project.open);
        assert_eq!(a.stacks.len(), 1);
        assert_eq!((a.scene.texs[0].w, a.scene.texs[0].h), (512, 512));
        let img = a.bake_image(0, Bake::AmbientOcclusion).expect("AO assigned");
        assert!((img.data[0] - 0.25).abs() < 1e-3);
        assert!(a.status.contains("1 baked map(s) assigned") && a.status.contains("Plate_albedo.png"), "{}", a.status);
        std::fs::remove_dir_all(&dir).ok();
    }
}
