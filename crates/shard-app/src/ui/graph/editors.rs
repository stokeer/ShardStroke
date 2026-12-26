//! Gradient and curve editors of the node properties.
//!
//! Gradient: click the bar to add a key, drag a key to move it (down off the bar to remove it), right click removes
//! it, the picked key's colour is edited below. Curve: drag a point, double click adds one, right click removes it
//! (the end points stay).

use super::*;

fn picked(ui: &egui::Ui, id: egui::Id) -> Option<usize> {
    ui.memory(|m| m.data.get_temp::<usize>(id))
}

fn set_picked(ui: &egui::Ui, id: egui::Id, k: Option<usize>) {
    ui.memory_mut(|m| match k {
        Some(k) => m.data.insert_temp(id, k),
        None => m.data.remove::<usize>(id),
    });
}

/// Edit gradient `keys` (`position, r, g, b` each); the new keys when they changed.
pub(super) fn gradient_edit(ui: &mut egui::Ui, salt: &str, label: &str, keys: &[f32]) -> Option<Vec<f32>> {
    let mut k: Vec<[f32; 4]> = keys.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
    if k.is_empty() {
        k = vec![[0.0, 0.0, 0.0, 0.0], [1.0, 1.0, 1.0, 1.0]];
    }
    let id = ui.id().with(("grad", salt));
    let mut changed = false;
    ui.label(RichText::new(label.to_uppercase()).size(8.0).color(theme::TEXT_DIM));
    let w_ = ui.available_width().max(60.0);
    let (bar, bresp) = ui.allocate_exact_size(vec2(w_, 20.0), Sense::click());
    let (marks, _) = ui.allocate_exact_size(vec2(w_, 14.0), Sense::hover());
    let p = ui.painter().clone();
    let flat: Vec<f32> = k.iter().flatten().copied().collect();
    let slices = 96;
    for i in 0..slices {
        let (a, b) = (i as f32 / slices as f32, (i + 1) as f32 / slices as f32);
        let c = pn::gradient_at(&flat, (a + b) * 0.5).map(|v| (v.clamp(0.0, 1.0) * 255.0) as u8);
        let r = Rect::from_min_max(pos2(bar.min.x + a * bar.width(), bar.min.y), pos2(bar.min.x + b * bar.width() + 0.5, bar.max.y));
        p.rect_filled(r, 0.0, Color32::from_rgb(c[0], c[1], c[2]));
    }
    p.rect_stroke(bar, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
    let mut sel = picked(ui, id).filter(|s| *s < k.len());
    if bresp.clicked() {
        if let Some(q) = bresp.interact_pointer_pos() {
            let t = ((q.x - bar.min.x) / bar.width()).clamp(0.0, 1.0);
            let c = pn::gradient_at(&flat, t);
            k.push([t, c[0], c[1], c[2]]);
            sel = Some(k.len() - 1);
            changed = true;
        }
    }
    let mut remove = None;
    for i in 0..k.len() {
        let x = bar.min.x + k[i][0].clamp(0.0, 1.0) * bar.width();
        let mr = Rect::from_center_size(pos2(x, marks.center().y), vec2(10.0, 12.0));
        let resp = ui.interact(mr, id.with(("key", i)), Sense::click_and_drag());
        let col = Color32::from_rgb((k[i][1] * 255.0) as u8, (k[i][2] * 255.0) as u8, (k[i][3] * 255.0) as u8);
        p.add(egui::Shape::convex_polygon(vec![pos2(x, marks.min.y), pos2(mr.max.x, marks.min.y + 5.0), pos2(mr.max.x, mr.max.y), pos2(mr.min.x, mr.max.y), pos2(mr.min.x, marks.min.y + 5.0)], col, Stroke::new(1.0, if sel == Some(i) { theme::accent() } else { theme::TEXT_DIM })));
        if resp.clicked() || resp.drag_started() {
            sel = Some(i);
        }
        if resp.dragged() {
            k[i][0] = (k[i][0] + resp.drag_delta().x / bar.width()).clamp(0.0, 1.0);
            changed = true;
        }
        let off = resp.interact_pointer_pos().is_some_and(|q| q.y > marks.max.y + 24.0);
        if (resp.drag_stopped() && off) || resp.secondary_clicked() {
            remove = Some(i);
        }
        resp.on_hover_text("Drag to move · drag down or right click to remove");
    }
    if let Some(i) = remove {
        if k.len() > 2 {
            k.remove(i);
            sel = None;
            changed = true;
        }
    }
    if let Some(i) = sel.filter(|i| *i < k.len()) {
        ui.horizontal(|ui| {
            let mut c = [k[i][1], k[i][2], k[i][3]].map(|x| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            if egui::color_picker::color_edit_button_srgb(ui, &mut c).changed() {
                k[i][1..].copy_from_slice(&c.map(|x| x as f32 / 255.0));
                changed = true;
            }
            ui.label(RichText::new(format!("KEY {} · {:.0}%", i + 1, k[i][0] * 100.0)).size(8.0).color(theme::TEXT_DIM));
        });
    }
    set_picked(ui, id, sel);
    changed.then(|| k.iter().flatten().copied().collect())
}

/// The shelf's textures (name, address), left by the node properties for [`picture_edit`].
pub(super) type Textures = std::sync::Arc<Vec<(String, String)>>;

pub(super) fn textures_id() -> egui::Id {
    egui::Id::new("graph_textures")
}

/// Pick the picture of a bitmap node: one of the shelf's or a file. Its address when it changed.
pub(super) fn picture_edit(ui: &mut egui::Ui, salt: &str, label: &str, url: &str) -> Option<String> {
    let name = |u: &str| std::path::Path::new(u.trim_start_matches("file:")).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out = None;
    let shelf: Option<Textures> = ui.data(|d| d.get_temp(textures_id()));
    w::form_row(ui, label, |ui| {
        ui.horizontal(|ui| {
            let shown = if url.is_empty() { "NONE".to_string() } else { name(url).to_uppercase() };
            egui::ComboBox::from_id_salt(salt).selected_text(RichText::new(shown).size(9.0)).width((ui.available_width() - 60.0).max(40.0)).truncate().show_ui(ui, |ui| {
                if ui.selectable_label(url.is_empty(), "NONE").clicked() {
                    out = Some(String::new());
                }
                for (n, u) in shelf.iter().flat_map(|s| s.iter()) {
                    if ui.selectable_label(u == url, n).clicked() {
                        out = Some(u.clone());
                    }
                }
            });
            if ui.button("FILE").on_hover_text("Pick a picture from the disk").clicked() {
                if let Some(f) = rfd::FileDialog::new().add_filter("Image", &super::super::new_project::IMAGE_EXTENSIONS).pick_file() {
                    out = Some(format!("file:{}", f.to_string_lossy()));
                }
            }
        });
    });
    out.filter(|u| u != url)
}

/// The histogram of what comes in, with handles for the input range (above) and the output range (below). `v`: input
/// low, input high, gamma, output low, output high; the parameter changed and its value.
pub(super) fn levels_edit(ui: &mut egui::Ui, id: u32, hist: Option<&Histogram>, v: [f32; 5]) -> Option<(&'static str, f32)> {
    let [lo, hi, gamma, out_lo, out_hi] = v;
    let ww = ui.available_width().max(80.0);
    let (r, _) = ui.allocate_exact_size(vec2(ww, 116.0), Sense::hover());
    let p = ui.painter().clone();
    let plot = Rect::from_min_max(pos2(r.min.x + 6.0, r.min.y), pos2(r.max.x - 6.0, r.min.y + 78.0));
    p.rect_filled(plot, 0.0, theme::WELL);
    let at = |x: f32| plot.min.x + x.clamp(0.0, 1.0) * plot.width();
    if let Some(h) = hist {
        let bw = plot.width() / BINS as f32;
        for (i, n) in h.iter().enumerate() {
            let x = plot.min.x + i as f32 * bw;
            let mid = (i as f32 + 0.5) / BINS as f32;
            let on = mid >= lo.min(hi) && mid <= lo.max(hi);
            let top = plot.max.y - n.sqrt() * (plot.height() - 4.0);
            p.rect_filled(Rect::from_min_max(pos2(x, top), pos2(x + bw + 0.5, plot.max.y)), 0.0, if on { theme::TEXT_DIM } else { theme::BORDER_STRONG });
        }
    }
    let answer = |x: f32| {
        let t = ((x - lo) / if (hi - lo).abs() < 1e-5 { 1e-5 } else { hi - lo }).clamp(0.0, 1.0);
        out_lo + (out_hi - out_lo) * t.powf(1.0 / gamma.max(1e-3))
    };
    let line: Vec<Pos2> = (0..=64).map(|i| i as f32 / 64.0).map(|x| pos2(at(x), plot.max.y - answer(x).clamp(0.0, 1.0) * plot.height())).collect();
    p.add(egui::Shape::line(line, Stroke::new(1.0, theme::accent())));
    p.rect_stroke(plot, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
    let ramp = Rect::from_min_max(pos2(plot.min.x, r.min.y + 94.0), pos2(plot.max.x, r.min.y + 102.0));
    for i in 0..48 {
        let (a, b) = (i as f32 / 48.0, (i + 1) as f32 / 48.0);
        p.rect_filled(Rect::from_min_max(pos2(at(a), ramp.min.y), pos2(at(b) + 0.5, ramp.max.y)), 0.0, Color32::from_gray((a * 255.0) as u8));
    }
    let mut out = None;
    let mut handle = |key: &'static str, x: f32, y: f32, tip: &str| {
        let hr = Rect::from_center_size(pos2(at(x), y + 5.0), vec2(12.0, 12.0));
        let resp = ui.interact(hr, ui.id().with(("levels", id, key)), Sense::drag());
        let col = if resp.hovered() || resp.dragged() { theme::accent() } else { theme::TEXT };
        p.add(egui::Shape::convex_polygon(vec![pos2(hr.center().x, y), pos2(hr.center().x + 5.0, y + 9.0), pos2(hr.center().x - 5.0, y + 9.0)], col, Stroke::new(1.0, theme::BG_VIEWPORT)));
        if resp.dragged() {
            if let Some(q) = resp.interact_pointer_pos() {
                out = Some((key, ((q.x - plot.min.x) / plot.width()).clamp(0.0, 1.0)));
            }
        }
        resp.on_hover_text(tip);
    };
    handle("in_low", lo, plot.max.y + 1.0, "What becomes black");
    handle("in_high", hi, plot.max.y + 1.0, "What becomes white");
    handle("out_low", out_lo, ramp.max.y + 1.0, "The darkest result");
    handle("out_high", out_hi, ramp.max.y + 1.0, "The brightest result");
    // the middle grey: where the answer is half way
    let mid = 0.5f32.powf(gamma.max(1e-3));
    let mut g = None;
    handle_gamma(ui, &p, id, at(lo + (hi - lo) * mid), plot.max.y + 1.0, |x| {
        let t = (((x - plot.min.x) / plot.width() - lo) / if (hi - lo).abs() < 1e-5 { 1e-5 } else { hi - lo }).clamp(0.02, 0.98);
        g = Some(t.ln() / 0.5f32.ln());
    });
    out.or(g.map(|g| ("gamma", g)))
}

fn handle_gamma(ui: &mut egui::Ui, p: &egui::Painter, id: u32, x: f32, y: f32, mut set: impl FnMut(f32)) {
    let hr = Rect::from_center_size(pos2(x, y + 5.0), vec2(10.0, 12.0));
    let resp = ui.interact(hr, ui.id().with(("levels", id, "gamma")), Sense::drag());
    let col = if resp.hovered() || resp.dragged() { theme::accent() } else { theme::TEXT_DIM };
    p.add(egui::Shape::convex_polygon(vec![pos2(x, y), pos2(x + 4.0, y + 9.0), pos2(x - 4.0, y + 9.0)], col, Stroke::new(1.0, theme::BG_VIEWPORT)));
    if resp.dragged() {
        if let Some(q) = resp.interact_pointer_pos() {
            set(q.x);
        }
    }
    resp.on_hover_text("The middle grey (gamma)");
}

/// Edit curve `points` (`x, y` each); the new points when they changed.
pub(super) fn curve_edit(ui: &mut egui::Ui, salt: &str, label: &str, points: &[f32]) -> Option<Vec<f32>> {
    let mut pts: Vec<[f32; 2]> = points.chunks_exact(2).map(|c| [c[0], c[1]]).collect();
    if pts.len() < 2 {
        pts = vec![[0.0, 0.0], [1.0, 1.0]];
    }
    pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let id = ui.id().with(("curve", salt));
    let mut changed = false;
    ui.label(RichText::new(label.to_uppercase()).size(8.0).color(theme::TEXT_DIM));
    let side = ui.available_width().clamp(80.0, 220.0);
    let (r, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    let p = ui.painter().clone();
    p.rect_filled(r, 0.0, theme::WELL);
    for i in 1..4 {
        let f = i as f32 / 4.0;
        p.vline(r.min.x + f * r.width(), r.y_range(), Stroke::new(1.0, Color32::from_white_alpha(10)));
        p.hline(r.x_range(), r.min.y + f * r.height(), Stroke::new(1.0, Color32::from_white_alpha(10)));
    }
    p.line_segment([r.left_bottom(), r.right_top()], Stroke::new(1.0, Color32::from_white_alpha(18)));
    let to_s = |q: [f32; 2]| pos2(r.min.x + q[0] * r.width(), r.max.y - q[1] * r.height());
    let flat: Vec<f32> = pts.iter().flatten().copied().collect();
    let line: Vec<Pos2> = (0..=64).map(|i| i as f32 / 64.0).map(|x| to_s([x, pn::curve_at(&flat, x)])).collect();
    p.add(egui::Shape::line(line, Stroke::new(1.5, theme::TEXT)));
    p.rect_stroke(r, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
    if resp.double_clicked() {
        if let Some(q) = resp.interact_pointer_pos() {
            pts.push([((q.x - r.min.x) / r.width()).clamp(0.0, 1.0), ((r.max.y - q.y) / r.height()).clamp(0.0, 1.0)]);
            changed = true;
        }
    }
    let n = pts.len();
    let mut remove = None;
    for i in 0..n {
        let c = to_s(pts[i]);
        let pr = ui.interact(Rect::from_center_size(c, vec2(14.0, 14.0)), id.with(("pt", i)), Sense::click_and_drag());
        p.rect_filled(Rect::from_center_size(c, vec2(7.0, 7.0)), 0.0, if pr.hovered() || pr.dragged() { theme::accent() } else { theme::TEXT });
        if pr.dragged() {
            let d = pr.drag_delta();
            let end = i == 0 || i == n - 1;
            if !end {
                pts[i][0] = (pts[i][0] + d.x / r.width()).clamp(0.0, 1.0);
            }
            pts[i][1] = (pts[i][1] - d.y / r.height()).clamp(0.0, 1.0);
            changed = true;
        }
        if pr.secondary_clicked() && i != 0 && i != n - 1 {
            remove = Some(i);
        }
    }
    if let Some(i) = remove {
        pts.remove(i);
        changed = true;
    }
    ui.label(RichText::new("DOUBLE CLICK ADDS A POINT · RIGHT CLICK REMOVES").size(7.0).color(theme::TEXT_DISABLED));
    changed.then(|| {
        pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
        pts.iter().flatten().copied().collect()
    })
}
