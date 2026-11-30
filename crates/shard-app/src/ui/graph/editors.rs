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
