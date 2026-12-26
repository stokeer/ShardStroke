//! Color management in the interface: the project's color settings, color space choices, the color picker and the
//! swatches.

use std::sync::{Arc, Mutex};

use egui::{pos2, vec2, Align, Color32, Layout, Pos2, Rect, RichText, Sense, Stroke};
use shard_color::{choice, ocio, Engine, Manager, Settings};
use shard_model::{Effect, EffectKind, Layer, Source};

use super::{AppState, UndoEntry};
use crate::icons::Icon;
use crate::theme;
use crate::widgets as w;

/// The artist's swatches (sRGB); `true` when they changed and the config must be written.
static SWATCHES: Mutex<(Vec<[u8; 3]>, bool)> = Mutex::new((Vec::new(), false));
const SWATCHES_MAX: usize = 64;

fn swatches() -> Vec<[u8; 3]> {
    SWATCHES.lock().map(|s| s.0.clone()).unwrap_or_default()
}

fn edit_swatches(f: impl FnOnce(&mut Vec<[u8; 3]>)) {
    if let Ok(mut s) = SWATCHES.lock() {
        f(&mut s.0);
        s.0.truncate(SWATCHES_MAX);
        s.1 = true;
    }
}

/// Every uniform color of `layers` that a color channel takes, through `f`.
fn map_colours(layers: &mut [Layer], f: &dyn Fn([f32; 3]) -> [f32; 3]) {
    fn sources(ss: &mut [Source], f: &dyn Fn([f32; 3]) -> [f32; 3]) {
        for s in ss {
            if let Source::Uniform { channels, color: Some(c), .. } = s {
                if (0..64).any(|b| channels.contains(b) && shard_compose::is_colour(b)) && c.iter().any(|v| *v != c[0]) {
                    *c = f(*c);
                }
            }
        }
    }
    fn effects(es: &mut [Effect], f: &dyn Fn([f32; 3]) -> [f32; 3]) {
        for e in es {
            match &mut e.kind {
                EffectKind::Fill(x) => sources(&mut x.sources, f),
                EffectKind::Paint(a) => sources(&mut a.color, f),
                EffectKind::Group { children } => effects(children, f),
                _ => {}
            }
        }
    }
    for l in layers {
        effects(&mut l.content, f);
        map_colours(&mut l.children, f);
    }
}

/// What a color space choice is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Holds {
    Colour,
    Normal,
    Data,
    /// Height: -1..1, stored as 0..1.
    Signed,
}

impl Holds {
    pub(super) fn auto(self) -> &'static str {
        match self {
            Holds::Normal => "as the project",
            Holds::Signed => "signed data",
            _ => "data",
        }
    }

    pub(super) fn of(channels: &shard_model::ChannelSet, in_mask: bool) -> Holds {
        match (0..64u32).find(|b| channels.contains(*b)).unwrap_or(0) {
            _ if in_mask => Holds::Data,
            22 => Holds::Normal,
            b if shard_compose::is_signed(b) => Holds::Signed,
            b if shard_compose::is_colour(b) => Holds::Colour,
            _ => Holds::Data,
        }
    }
}

/// A color space choice; `auto`: the name of what "Auto" gives. True when it changed.
pub(super) fn space_combo(ui: &mut egui::Ui, id: &str, label: &str, space: &mut Option<String>, holds: Holds, auto: &str, m: &Manager) -> bool {
    let auto = format!("Auto ({auto})");
    let mut items: Vec<(Option<String>, String)> = vec![(None, auto.clone())];
    let mut add = |v: &str, n: &str| items.push((Some(v.to_string()), n.to_string()));
    match holds {
        Holds::Colour => {
            add(choice::SRGB, &format!("Standard sRGB ({})", m.srgb_name()));
            add(choice::WORKING, &format!("Working space ({})", m.working_name()));
            add(choice::RAW, "Raw");
            m.spaces(false).iter().for_each(|n| add(n, n));
        }
        Holds::Normal => {
            add(choice::NORMAL_GL, "Normal, OpenGL (green up)");
            add(choice::NORMAL_DX, "Normal, DirectX (green down)");
        }
        Holds::Data | Holds::Signed => {
            add(choice::DATA, "Data");
            add(choice::DATA_SIGNED, "Data, signed (0.5 is zero)");
        }
    }
    let cur = items.iter().find(|i| i.0 == *space).map_or_else(|| space.clone().unwrap_or(auto), |i| i.1.clone());
    let names: Vec<&str> = items.iter().map(|i| i.1.as_str()).collect();
    match w::form_combo(ui, id, label, &cur, &names, true) {
        Some(k) if items[k].0 != *space => {
            *space = items[k].0.clone();
            true
        }
        _ => false,
    }
}

pub(super) fn to8(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
}

pub(super) fn color32(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    let v = u32::from_str_radix(s, 16).ok().filter(|_| s.len() == 6)?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// Saturation / value square with the hue strip beside it.
pub(super) fn sv_square(ui: &mut egui::Ui, id: egui::Id, hsv: &mut [f32; 3], size: egui::Vec2) {
    const N: usize = 16;
    let [h, s, v] = *hsv;
    let (area, _) = ui.allocate_exact_size(size, Sense::hover());
    let sq = Rect::from_min_size(area.min, vec2(size.x - 28.0, size.y));
    let strip = Rect::from_min_max(pos2(sq.max.x + 8.0, sq.min.y), area.max);
    let p = ui.painter().clone();
    let mut mesh = egui::Mesh::default();
    for j in 0..=N {
        for i in 0..=N {
            let (si, vj) = (i as f32 / N as f32, 1.0 - j as f32 / N as f32);
            let at = pos2(sq.min.x + si * sq.width(), sq.min.y + (j as f32 / N as f32) * sq.height());
            mesh.colored_vertex(at, color32(to8(super::quick::hsv_to_rgb([h, si, vj]))));
        }
    }
    let row = (N + 1) as u32;
    for j in 0..N as u32 {
        for i in 0..N as u32 {
            let a = j * row + i;
            mesh.add_triangle(a, a + 1, a + row);
            mesh.add_triangle(a + 1, a + row + 1, a + row);
        }
    }
    for k in 0..=36u32 {
        let t = k as f32 / 36.0;
        let y = strip.min.y + t * strip.height();
        let c = color32(to8(super::quick::hsv_to_rgb([t, 1.0, 1.0])));
        mesh.colored_vertex(pos2(strip.min.x, y), c);
        mesh.colored_vertex(pos2(strip.max.x, y), c);
        if k > 0 {
            let b = row * row + 2 * k;
            mesh.add_triangle(b - 2, b - 1, b);
            mesh.add_triangle(b - 1, b + 1, b);
        }
    }
    p.add(egui::Shape::mesh(mesh));
    p.rect_stroke(sq, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Outside);
    p.rect_stroke(strip, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Outside);
    let mut held = |rect: Rect, part: &str| -> Option<Pos2> {
        let r = ui.interact(rect, id.with(part), Sense::click_and_drag());
        r.is_pointer_button_down_on().then(|| r.interact_pointer_pos()).flatten()
    };
    if let Some(at) = held(sq, "sv") {
        hsv[1] = ((at.x - sq.min.x) / sq.width()).clamp(0.0, 1.0);
        hsv[2] = 1.0 - ((at.y - sq.min.y) / sq.height()).clamp(0.0, 1.0);
    }
    if let Some(at) = held(strip, "hue") {
        hsv[0] = ((at.y - strip.min.y) / strip.height()).clamp(0.0, 0.9999);
    }
    let mark = pos2(sq.min.x + s * sq.width(), sq.min.y + (1.0 - v) * sq.height());
    p.circle_stroke(mark, 6.0, Stroke::new(2.0, Color32::BLACK));
    p.circle_stroke(mark, 5.0, Stroke::new(1.5, Color32::WHITE));
    let hy = strip.min.y + h * strip.height();
    let bar = Rect::from_min_max(pos2(strip.min.x - 2.0, hy - 2.5), pos2(strip.max.x + 2.0, hy + 2.5));
    p.rect_stroke(bar, 2.0, Stroke::new(1.5, Color32::WHITE), egui::StrokeKind::Middle);
}

/// The swatches, with a button that keeps `current`; a click gives a swatch, a right click takes it away.
pub(super) fn swatch_row(ui: &mut egui::Ui, current: [u8; 3], size: f32) -> Option<[u8; 3]> {
    let all = swatches();
    let mut pick = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
        if w::icon_button(ui, Icon::Plus, size, false, !all.contains(&current)).on_hover_text("Keep this color as a swatch").clicked() {
            edit_swatches(|s| {
                if !s.contains(&current) {
                    s.push(current);
                }
            });
        }
        for c in &all {
            let r = super::quick::swatch(ui, *c, size, *c == current).on_hover_text("Click: use it. Right click: take it away");
            if r.clicked() {
                pick = Some(*c);
            }
            if r.secondary_clicked() {
                edit_swatches(|s| s.retain(|x| x != c));
            }
        }
    });
    pick
}

/// The color picker: `linear` is linear sRGB, edited as sRGB, linear sRGB, working space values, HSV or a hex code.
pub(super) fn picker(ui: &mut egui::Ui, id: egui::Id, linear: &mut [f32; 3], m: &Manager) -> bool {
    use shard_compose::{linear_to_srgb, srgb_to_linear};
    let before = *linear;
    let srgb = linear.map(linear_to_srgb);
    // the hue survives a grey or black color
    let (mut hsv, of) = ui.data(|d| d.get_temp::<([f32; 3], [f32; 3])>(id)).unwrap_or(([0.0; 3], [-1.0; 3]));
    if of != *linear {
        let now = super::quick::rgb_to_hsv(srgb);
        hsv = [if now[1] <= 0.0 || now[2] <= 0.0 { hsv[0] } else { now[0] }, now[1], now[2]];
    }
    let was = hsv;
    ui.set_width(236.0);
    sv_square(ui, id, &mut hsv, vec2(236.0, 150.0));
    ui.add_space(6.0);
    let mode_id = egui::Id::new("picker_mode");
    let mut mode = ui.data_mut(|d| *d.get_persisted_mut_or(mode_id, 0usize));
    let working = m.to_working().is_some();
    let names = [("sRGB", true, ""), ("Linear", true, ""), ("HSV", true, ""), ("Working", true, "")];
    let names = &names[..if working { 4 } else { 3 }];
    mode = mode.min(names.len() - 1);
    if let Some(k) = w::segmented(ui, names, mode) {
        ui.data_mut(|d| d.insert_persisted(mode_id, k));
        mode = k;
    }
    let mut v = match mode {
        0 => srgb,
        1 => *linear,
        2 => hsv,
        _ => m.enter(*linear),
    };
    let shown = v;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for x in v.iter_mut() {
            ui.add_sized(vec2(55.0, 20.0), egui::DragValue::new(x).range(0.0..=1.0).clamp_existing_to_range(false).speed(0.004).fixed_decimals(3));
        }
        let hex_id = id.with("hex");
        let now = super::quick::hex(to8(srgb));
        let mut text = ui.data(|d| d.get_temp::<String>(hex_id)).unwrap_or_else(|| now.clone());
        let r = ui.add_sized(vec2(58.0, 20.0), egui::TextEdit::singleline(&mut text).font(egui::FontId::monospace(9.0)));
        if r.has_focus() {
            ui.data_mut(|d| d.insert_temp(hex_id, text.clone()));
        } else {
            ui.data_mut(|d| d.remove::<String>(hex_id));
            if r.lost_focus() && text != now {
                if let Some(c) = parse_hex(&text) {
                    *linear = c.map(|v| srgb_to_linear(v as f32 / 255.0));
                }
            }
        }
    });
    if v != shown {
        match mode {
            0 => *linear = v.map(srgb_to_linear),
            1 => *linear = v,
            2 => hsv = v,
            _ => *linear = m.leave(v),
        }
    }
    if hsv != was {
        *linear = super::quick::hsv_to_rgb(hsv).map(srgb_to_linear);
    }
    ui.add_space(4.0);
    if let Some(c) = swatch_row(ui, to8(linear.map(linear_to_srgb)), 18.0) {
        *linear = c.map(|v| srgb_to_linear(v as f32 / 255.0));
    }
    let changed = *linear != before;
    if changed && hsv == was {
        let now = super::quick::rgb_to_hsv(linear.map(linear_to_srgb));
        hsv = [if now[1] <= 0.0 || now[2] <= 0.0 { hsv[0] } else { now[0] }, now[1], now[2]];
    }
    ui.data_mut(|d| d.insert_temp(id, (hsv, *linear)));
    changed
}

/// A bar of the color; a click opens the picker under it.
pub(super) fn colour_button(ui: &mut egui::Ui, salt: impl std::hash::Hash, linear: &mut [f32; 3], m: &Manager, size: egui::Vec2) -> bool {
    let id = ui.make_persistent_id(salt);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    let h = ui.ctx().animate_bool_with_time(id, resp.hovered(), theme::anim(0.16));
    ui.painter().rect_filled(rect, 0.0, color32(to8(linear.map(shard_compose::linear_to_srgb))));
    ui.painter().rect_stroke(rect, 0.0, Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, h)), egui::StrokeKind::Inside);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let popup = id.with("popup");
    if resp.clicked() {
        ui.memory_mut(|mem| mem.toggle_popup(popup));
    }
    egui::popup::popup_below_widget(ui, popup, &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| picker(ui, id.with("picker"), linear, m)).unwrap_or(false)
}

/// The settings being edited in the Project configuration window.
pub(super) struct Editing {
    settings: Settings,
    shown: Arc<Manager>,
}

impl AppState {
    /// The swatches of the config, once at the start.
    pub(super) fn load_swatches(&self) {
        if let Ok(mut s) = SWATCHES.lock() {
            *s = (self.config.swatches.clone(), false);
        }
    }

    pub(super) fn save_swatches(&mut self) {
        let changed = SWATCHES.lock().ok().and_then(|mut s| std::mem::take(&mut s.1).then(|| s.0.clone()));
        if let Some(s) = changed {
            self.config.swatches = s;
            self.config.save();
        }
    }

    /// Change the project's color settings. The colors of the layers keep their looks: they are brought to the new
    /// working space.
    pub(crate) fn set_colour_settings(&mut self, settings: &Settings) {
        let old = self.colours();
        let new = shard_engine::colour::set(&self.colour_key(), settings);
        if let Some(p) = &new.problem {
            self.status = format!("Color management: {p}");
        }
        if old.key() == new.key() {
            return;
        }
        if old.working_name() != new.working_name() || old.to_working().is_some() != new.to_working().is_some() {
            let f = |c: [f32; 3]| new.enter(old.leave(c));
            for st in &mut self.stacks {
                map_colours(&mut st.layers, &f);
                map_colours(&mut st.committed, &f);
            }
            for e in self.undo_stack.iter_mut().chain(&mut self.redo_stack) {
                if let UndoEntry::Layers { layers, .. } = e {
                    map_colours(layers, &f);
                }
            }
        }
        self.edit_rev += 1;
        self.cache_rx = None;
        self.cache_shown.clear();
        self.mark_recompose();
        self.do_recompose(None);
    }

    /// The color settings a project file holds, before its layers are shown.
    pub(super) fn restore_colour(&mut self, v: &serde_json::Value) {
        if let Ok(s) = serde_json::from_value::<Settings>(v.clone()) {
            shard_engine::colour::set(&self.colour_key(), &s);
        }
    }

    pub(super) fn open_project_config(&mut self) {
        let shown = self.colours();
        self.project_config = Some(Editing { settings: shown.settings.clone(), shown });
    }

    /// The "Color profile" of the viewport: plain sRGB, or a display and view of the project's configuration.
    pub(super) fn view_combo(&mut self, ui: &mut egui::Ui, id: &str) {
        let m = self.colours();
        let views = m.views();
        let names: Vec<String> = std::iter::once("sRGB".to_string()).chain(views.iter().map(|(d, v)| if v == "ICC" { d.clone() } else { format!("{d}: {v}") })).collect();
        let s = &m.settings;
        let cur = views.iter().position(|v| v.0 == s.display && v.1 == s.view).map_or(0, |k| k + 1);
        let items: Vec<&str> = names.iter().map(String::as_str).collect();
        if let Some(k) = w::form_combo(ui, id, "Color profile", items[cur], &items, true) {
            let (display, view) = if k == 0 { Default::default() } else { views[k - 1].clone() };
            self.set_colour_settings(&Settings { display, view, ..s.clone() });
            self.edit_rev += 1;
        }
    }

    /// Edit > Project configuration: the color management of the project.
    pub(super) fn project_config_window(&mut self, ctx: &egui::Context) {
        let Some(mut ed) = self.project_config.take() else { return };
        let before = ed.settings.clone();
        let frame = egui::Frame::new()
            .fill(theme::PANEL_ALT)
            .stroke(Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(22))
            .shadow(egui::epaint::Shadow { offset: [0, 14], blur: 44, spread: 0, color: Color32::from_black_alpha(170) });
        let (mut close, mut apply) = (false, false);
        let modal = egui::Modal::new(egui::Id::new("project_config"))
            .area(egui::Modal::default_area(egui::Id::new("project_config")).fade_in(false))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(150))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("PROJECT CONFIGURATION").size(12.0).color(Color32::WHITE));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close |= w::icon_button(ui, Icon::Close, 24.0, false, true).on_hover_text("Close (Esc)").clicked();
                    });
                });
                ui.label(RichText::new("COLOR MANAGEMENT").size(8.0).color(theme::TEXT_DIM));
                ui.add_space(12.0);
                let room = (ctx.screen_rect().height() - 220.0).max(240.0);
                egui::ScrollArea::vertical().max_height(room).show(ui, |ui| settings_form(ui, &mut ed));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = RichText::new("APPLY").size(10.0).color(theme::on_accent());
                        apply = ui.add(egui::Button::new(label).fill(theme::accent()).min_size(vec2(110.0, 30.0))).clicked();
                        close |= ui.add(egui::Button::new("Cancel").min_size(vec2(90.0, 30.0))).clicked();
                    });
                });
            });
        close |= modal.should_close();
        if ed.settings != before {
            ed.shown = Arc::new(Manager::new(&ed.settings));
        }
        if apply {
            self.set_colour_settings(&ed.settings);
        } else if !close {
            self.project_config = Some(ed);
        }
    }
}

/// A switch with the whole row for its label.
pub(super) fn toggle(ui: &mut egui::Ui, label: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        ui.add_space(w::FORM_PAD);
        ui.label(RichText::new(label).size(10.0).color(theme::TEXT));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(10.0);
            if w::switch(ui, *on, true).clicked() {
                *on = !*on;
            }
        });
    });
    ui.add_space(4.0);
}

fn settings_form(ui: &mut egui::Ui, ed: &mut Editing) {
    let m = ed.shown.clone();
    let s = &mut ed.settings;
    const ENGINES: [Engine; 3] = [Engine::Legacy, Engine::Ocio, Engine::Icc];
    let items = [("Linear sRGB", true, "Fixed rules, no configuration"), ("OpenColorIO", true, ""), ("ICC profiles", true, "")];
    if let Some(k) = w::segmented(ui, &items, ENGINES.iter().position(|e| *e == s.engine).unwrap_or(0)) {
        if ENGINES[k] != s.engine {
            *s = Settings { engine: ENGINES[k], detect_names: s.detect_names, embedded_icc: s.embedded_icc, embed_on_export: s.embed_on_export, ..Default::default() };
        }
        return;
    }
    ui.add_space(8.0);
    let note = |ui: &mut egui::Ui, t: &str, c: Color32| {
        ui.add(egui::Label::new(RichText::new(t).size(10.0).color(c)).wrap());
    };
    if let Some(p) = &m.problem {
        note(ui, p, theme::WARNING);
    }
    if s.engine == Engine::Legacy {
        note(ui, "Layers blend in linear sRGB. 8 and 16-bit pictures are read as sRGB in color channels, floating point ones as linear.", theme::TEXT_DIM);
    }
    if s.engine == Engine::Ocio {
        let known = ocio::built_in(&s.config);
        let cur = ocio::BUILT_IN.iter().find(|b| Some(b.0) == known).map_or(s.config.as_str(), |b| b.1).to_string();
        let mut names: Vec<&str> = ocio::BUILT_IN.iter().map(|b| b.1).collect();
        names.push("Other configuration...");
        if let Some(k) = w::form_combo(ui, "cm_config", "Configuration", &cur, &names, true) {
            let chosen = match ocio::BUILT_IN.get(k) {
                Some(b) => Some(b.0.to_string()),
                None => rfd::FileDialog::new().set_title("OpenColorIO configuration").add_filter("Configuration", &["ocio"]).pick_file().map(|p| p.to_string_lossy().into_owned()),
            };
            if let Some(config) = chosen {
                *s = Settings { engine: Engine::Ocio, config, detect_names: s.detect_names, embedded_icc: s.embedded_icc, embed_on_export: s.embed_on_export, ..Default::default() };
                return;
            }
        }
    }
    let managed = s.engine != Engine::Legacy;
    let pick = |ui: &mut egui::Ui, id: &str, label: &str, value: &mut String, auto: &str, names: &[String]| {
        let auto = format!("Auto ({auto})");
        let mut items: Vec<&str> = vec![&auto];
        items.extend(names.iter().map(String::as_str));
        let cur = if value.is_empty() { auto.clone() } else { value.clone() };
        if let Some(k) = w::form_combo(ui, id, label, &cur, &items, true) {
            *value = if k == 0 { String::new() } else { names[k - 1].clone() };
        }
    };
    if managed {
        let automatic = Manager::new(&Settings { engine: s.engine, config: s.config.clone(), ..Default::default() });
        let (read, write) = (m.spaces(false), m.spaces(true));
        pick(ui, "cm_working", "Working space", &mut s.working, automatic.working_name(), &m.linear_spaces());
        pick(ui, "cm_srgb", "Standard sRGB", &mut s.standard_srgb, automatic.srgb_name(), &read);
        use shard_color::Depth::{Float, Int16, Int8};
        w::caption(ui, "PICTURES IN COLOR CHANNELS");
        for (k, (label, d)) in [("8 bits", Int8), ("16 bits", Int16), ("Floating point", Float)].into_iter().enumerate() {
            let auto = automatic.picture_space(None, "", d, false).unwrap_or_default();
            pick(ui, &format!("cm_in{k}"), label, &mut s.import[k], &auto, &read);
        }
        pick(ui, "cm_proc", "Procedurals", &mut s.procedural, &automatic.procedural_space(), &read);
        if s.engine == Engine::Ocio {
            toggle(ui, "Color space from the file name", &mut s.detect_names);
        }
        w::caption(ui, "EXPORT");
        for (k, (label, d)) in [("8 bits", Int8), ("16 bits", Int16), ("Floating point", Float)].into_iter().enumerate() {
            pick(ui, &format!("cm_out{k}"), label, &mut s.export[k], &automatic.export_space(d), &write);
        }
    } else {
        w::caption(ui, "PICTURES");
    }
    toggle(ui, "Read the ICC profiles pictures carry", &mut s.embedded_icc);
    toggle(ui, "Write the ICC profile in exported files", &mut s.embed_on_export);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_resource_leaves_one_uniform_per_channel() {
        let src = Source::Bitmap { channels: shard_model::ChannelSet(1 | 1 << 7), resource: Some("x".into()), opacity: 0.5, space: None };
        let read = |v: Vec<Source>| -> Vec<(u128, [f32; 3], f32)> {
            v.into_iter().map(|s| match s { Source::Uniform { channels, color: Some(c), opacity } => (channels.0, c, opacity), _ => panic!("a uniform value") }).collect()
        };
        assert_eq!(read(super::super::cleared_source(&src, false)), [(1, [0.5; 3], 0.5), (1 << 7, [0.3; 3], 0.5)]);
        assert_eq!(read(super::super::cleared_source(&src, true)), [(1 | 1 << 7, [1.0; 3], 0.5)]);
    }

    #[test]
    fn uniform_colours_follow_the_working_space() {
        let mut layers = vec![super::super::new_fill_layer("One", [0.8, 0.3, 0.1], &Manager::legacy())];
        let m = Manager::new(&Settings { engine: Engine::Ocio, config: "aces".into(), ..Default::default() });
        let colour = |ls: &[Layer]| match &ls[0].content[0].kind {
            EffectKind::Fill(f) => match &f.sources[0] {
                Source::Uniform { color: Some(c), .. } => *c,
                _ => panic!(),
            },
            _ => panic!(),
        };
        let was = colour(&layers);
        map_colours(&mut layers, &|c| m.enter(c));
        let direct = super::super::new_fill_layer("One", [0.8, 0.3, 0.1], &m);
        let (a, b) = (colour(&layers), colour(std::slice::from_ref(&direct)));
        assert!((0..3).all(|k| (a[k] - b[k]).abs() < 1e-5) && a != was);
        map_colours(&mut layers, &|c| m.leave(c));
        assert!((0..3).all(|k| (colour(&layers)[k] - was[k]).abs() < 1e-5));
    }

    #[test]
    fn hex_codes() {
        assert_eq!(parse_hex("#0A10FF"), Some([10, 16, 255]));
        assert_eq!(parse_hex("12345"), None);
    }
}
