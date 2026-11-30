//! The 2D View of MATERIAL mode: the picture of the viewed node with zoom (wheel at the pointer, buttons), pan
//! (left or middle drag), fit (F, double click), 100% (Z: one texel per pixel), tiled display (Space) and the value of
//! the texel under the pointer.

use super::*;

#[derive(Default)]
pub(in crate::ui) struct View2d {
    /// Screen pixels per texel; `None` fits the window.
    zoom: Option<f32>,
    pan: egui::Vec2,
    pub(in crate::ui) tile: bool,
    /// The pointer is over the picture (its keys apply).
    pub(in crate::ui) hover: bool,
    /// Pixels per texel when fitted, and the graph's texels per texel of the picture (it is at most 1024²), from the
    /// last draw.
    fit_scale: f32,
    ratio: f32,
    /// `(node, side, rgba)` of the picture shown, for the texel readout.
    pub(super) px: Option<(u32, u32, Vec<u8>)>,
}

impl View2d {
    pub(in crate::ui) fn fit(&mut self) {
        self.zoom = None;
        self.pan = egui::Vec2::ZERO;
    }

    pub(in crate::ui) fn actual_size(&mut self) {
        self.zoom = Some(self.ratio.max(1e-3));
        self.pan = egui::Vec2::ZERO;
    }

    fn scale(&self) -> f32 {
        self.zoom.unwrap_or(self.fit_scale)
    }

    /// Zoom by `k` keeping the texel under `at` where it is (`centre`: the window's centre).
    fn zoom_by(&mut self, k: f32, at: Pos2, centre: Pos2) {
        let s = self.scale();
        let ns = (s * k).clamp(0.02, 64.0);
        let img_c = centre + self.pan;
        let t = (at - img_c) / s;
        self.pan = at - t * ns - centre;
        self.zoom = Some(ns);
    }
}

impl AppState {
    pub(in crate::ui) fn view2d_pane(&mut self, ui: &mut egui::Ui) {
        let id = self.graph.view_node();
        let tex = match (&self.graph.view_tex, id.and_then(|id| self.graph.thumbs.get(&id))) {
            (Some((at, t)), _) if Some(*at) == id => Some(t.clone()),
            (_, Some(t)) => Some(t.clone()),
            _ => None,
        };
        let side = tex.as_ref().map_or(1.0, |t| t.size()[0].max(1) as f32);
        let graph_side = 1u32 << self.graph.doc.size_log2;

        // tool row
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
        let v = &mut self.graph.v2;
        v.ratio = graph_side as f32 / side;
        let mut x = bar.min.x;
        let pct = format!("{:.0}%", v.scale() * side / graph_side as f32 * 100.0);
        let items: [(String, f32, &str, bool); 6] = [
            ("TILE".into(), 46.0, "Tiled display (Space)", v.tile),
            ("-".into(), 24.0, "Zoom out (wheel)", false),
            (pct, 54.0, "One texel per screen pixel (Z)", false),
            ("+".into(), 24.0, "Zoom in (wheel)", false),
            ("FIT".into(), 40.0, "Fit in the window (F, double click)", v.zoom.is_none()),
            ("1:1".into(), 36.0, "100% (Z)", false),
        ];
        let centre_guess = ui.available_rect_before_wrap().center();
        for (k, (t, ww, tip, on)) in items.into_iter().enumerate() {
            let r = Rect::from_min_size(pos2(x, bar.min.y), vec2(ww, 22.0));
            x += ww + 3.0;
            let resp = ui.interact(r, ui.id().with(("v2b", k)), Sense::click()).on_hover_text(tip);
            let h = ui.ctx().animate_bool_with_time(resp.id, on || resp.hovered(), theme::anim(0.16));
            let p = ui.painter();
            p.rect_filled(r, 0.0, w::mix(theme::WELL, theme::TEXT, h));
            p.rect_stroke(r, 0.0, Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, h)), egui::StrokeKind::Inside);
            p.text(r.center(), Align2::CENTER_CENTER, t, FontId::proportional(8.0), w::mix(theme::TEXT_DIM, theme::BG_VIEWPORT, h));
            if resp.clicked() {
                match k {
                    0 => v.tile = !v.tile,
                    1 => v.zoom_by(1.0 / 1.25, centre_guess, centre_guess),
                    3 => v.zoom_by(1.25, centre_guess, centre_guess),
                    4 => v.fit(),
                    _ => v.actual_size(),
                }
            }
        }
        let name = id.and_then(|id| self.graph.doc.node(id)).map(|n| label(&n.kind).to_uppercase()).unwrap_or_default();
        ui.painter().text(pos2(bar.max.x - 4.0, bar.center().y), Align2::RIGHT_CENTER, format!("{name} · {graph_side}²"), FontId::proportional(8.0), theme::TEXT_DISABLED);
        ui.add_space(4.0);

        // the picture
        let area = ui.available_rect_before_wrap();
        let info_h = 18.0;
        let area = Rect::from_min_max(area.min, pos2(area.max.x, area.max.y - info_h));
        if area.width() < 16.0 || area.height() < 16.0 {
            return;
        }
        let resp = ui.interact(area, ui.id().with("v2_area"), Sense::click_and_drag());
        let v = &mut self.graph.v2;
        v.fit_scale = ((area.width().min(area.height()) - 12.0) / side).max(1e-3);
        v.hover = resp.hovered();
        if resp.hovered() {
            let (wheel, q) = ui.input(|i| (i.raw_scroll_delta.y + i.raw_scroll_delta.x, i.pointer.hover_pos()));
            if wheel != 0.0 {
                if let Some(q) = q {
                    v.zoom_by((wheel * 0.002).exp(), q, area.center());
                }
            }
        }
        if resp.dragged_by(egui::PointerButton::Primary) || resp.dragged_by(egui::PointerButton::Middle) {
            v.pan += resp.drag_delta();
        }
        if resp.double_clicked() {
            v.fit();
        }
        let s = v.scale();
        let img = Rect::from_center_size(area.center() + v.pan, vec2(side * s, side * s));
        let p = ui.painter().with_clip_rect(area);
        p.rect_filled(area, 0.0, theme::BG_VIEWPORT);
        match &tex {
            Some(t) if v.tile => {
                let uv = Rect::from_min_max(((area.min - img.min) / img.size()).to_pos2(), ((area.max - img.min) / img.size()).to_pos2());
                p.image(t.id(), area, uv, Color32::WHITE);
                p.rect_stroke(img, 0.0, Stroke::new(1.0, Color32::from_white_alpha(30)), egui::StrokeKind::Outside);
            }
            Some(t) => {
                p.image(t.id(), img, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                p.rect_stroke(img, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Outside);
            }
            None => {
                p.rect_filled(img, 0.0, theme::WELL);
            }
        }

        // the texel under the pointer
        let info = Rect::from_min_size(pos2(area.min.x, area.max.y + 2.0), vec2(area.width(), info_h - 2.0));
        let mut line = String::new();
        if let (Some(q), Some((pid, pside, px))) = (resp.hover_pos(), &v.px) {
            if Some(*pid) == id {
                let t = (q - img.min) / img.width();
                let inside = (0.0..1.0).contains(&t.x) && (0.0..1.0).contains(&t.y);
                if inside || v.tile {
                    let n = *pside as i64;
                    let (tx, ty) = (((t.x * n as f32).floor() as i64).rem_euclid(n), ((t.y * n as f32).floor() as i64).rem_euclid(n));
                    let i = ((ty * n + tx) * 4) as usize;
                    if let Some(c) = px.get(i..i + 3) {
                        let k = graph_side as f32 / *pside as f32;
                        line = format!("X {:.0}  Y {:.0}   R {:.3}  G {:.3}  B {:.3}", tx as f32 * k, ty as f32 * k, c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
                    }
                }
            }
        }
        ui.painter().text(pos2(info.min.x + 2.0, info.center().y), Align2::LEFT_CENTER, line, FontId::proportional(8.0), theme::TEXT_DIM);
    }
}
