//! TEXTURE mode's 2D view: the active texture set flat, next to the 3D view or instead of it (F1 to F4). It shows
//! the texture the 3D view samples, so a stroke painted in either appears in both at once.

use super::*;
use crate::scene::Flat;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ViewLayout {
    Both,
    #[default]
    Only3d,
    Only2d,
}

pub struct UvView {
    pub layout: ViewLayout,
    /// The 2D view on the left.
    swap: bool,
    zoom: f32,
    pan: egui::Vec2,
    /// The view and the texture square inside it, in points.
    area: Option<(Rect, Rect)>,
    pub image: Option<egui::TextureId>,
    seams: Option<(usize, usize, egui::TextureHandle)>,
    show_seams: bool,
}

impl Default for UvView {
    fn default() -> Self {
        Self { layout: ViewLayout::default(), swap: false, zoom: 1.0, pan: egui::Vec2::ZERO, area: None, image: None, seams: None, show_seams: true }
    }
}

const GAP: f32 = 2.0;

impl AppState {
    pub fn set_view_layout(&mut self, l: ViewLayout) {
        self.uv.layout = l;
    }

    pub fn swap_views(&mut self) {
        self.uv.swap = !self.uv.swap;
    }

    /// Split the free area; returns the 3D view's part.
    pub(super) fn split_views(&mut self, free: Rect) -> Rect {
        self.uv.area = None;
        if self.material || self.baking || self.uv.layout == ViewLayout::Only3d || !free.is_finite() || free.width() < 80.0 {
            return free;
        }
        let (left, right) = (Rect::from_min_max(free.min, pos2(free.center().x - GAP, free.max.y)), Rect::from_min_max(pos2(free.center().x + GAP, free.min.y), free.max));
        let (flat, solid) = match (self.uv.layout, self.uv.swap) {
            (ViewLayout::Only2d, _) => (free, Rect::from_min_size(free.min - vec2(1e4, 1e4), free.size())),
            (_, true) => (left, right),
            _ => (right, left),
        };
        let (tw, th) = self.scene.texs.get(self.active()).map_or((1.0, 1.0), |t| (t.w as f32, t.h as f32));
        let fit = ((flat.width() - 32.0) / tw).min((flat.height() - 80.0) / th).max(1e-3);
        let sq = Rect::from_center_size(flat.center() + vec2(0.0, 12.0) + self.uv.pan, vec2(tw, th) * fit * self.uv.zoom);
        self.uv.area = Some((flat, sq));
        solid
    }

    /// The texture square under `at` (points), in the window's NDC.
    pub fn flat_at(&self, at: egui::Pos2, screen: egui::Vec2) -> Option<Flat> {
        let (view, sq) = self.uv.area?;
        view.contains(at).then(|| {
            let ndc = |p: egui::Pos2| glam::Vec2::new(p.x / screen.x * 2.0 - 1.0, 1.0 - p.y / screen.y * 2.0);
            let (a, b) = (ndc(sq.min), ndc(sq.max));
            Flat { min: glam::Vec2::new(a.x, b.y), max: glam::Vec2::new(b.x, a.y) }
        })
    }

    pub fn flat_pan(&mut self, d: egui::Vec2) {
        self.uv.pan += d;
    }

    /// Zoom by `k` keeping what is under `at` in place.
    pub fn flat_zoom(&mut self, k: f32, at: egui::Pos2) {
        let Some((_, sq)) = self.uv.area else { return };
        let z = (self.uv.zoom * k).clamp(0.1, 64.0);
        let k = z / self.uv.zoom;
        self.uv.pan += (sq.center() - at) * (k - 1.0);
        self.uv.zoom = z;
    }

    pub fn flat_fit(&mut self) {
        (self.uv.zoom, self.uv.pan) = (1.0, egui::Vec2::ZERO);
    }

    pub(super) fn uv_viewport(&mut self, ctx: &egui::Context) {
        let Some((view, sq)) = self.uv.area else { return };
        let set = self.active();
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Background, egui::Id::new("uv_view"))).with_clip_rect(view);
        p.rect_filled(view, 0.0, theme::BG_VIEWPORT);
        p.rect_stroke(view, 0.0, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
        let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        if let Some(id) = self.uv.image {
            p.image(id, sq, whole, Color32::WHITE);
        }
        if self.uv.show_seams {
            let mesh = std::sync::Arc::as_ptr(&self.scene.mesh) as usize;
            if !self.uv.seams.as_ref().is_some_and(|(m, s, _)| (*m, *s) == (mesh, set)) {
                let img = seam_picture(&self.scene.mesh, set, 2048);
                self.uv.seams = Some((mesh, set, ctx.load_texture("uv_seams", img, egui::TextureOptions::LINEAR)));
            }
            if let Some((_, _, t)) = &self.uv.seams {
                p.image(t.id(), sq, whole, Color32::from_white_alpha(130));
            }
        }
        p.rect_stroke(sq, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Outside);
        let label = format!("{}  {} x {}", self.stacks[set].name, self.scene.texs[set].w, self.scene.texs[set].h);
        egui::Area::new(egui::Id::new("uv_bar")).order(egui::Order::Middle).fade_in(false).pivot(Align2::LEFT_BOTTOM).fixed_pos(pos2(view.min.x + 8.0, view.max.y - 8.0)).show(ctx, |ui| {
            egui::Frame::new().fill(theme::card()).stroke(Stroke::new(1.0, theme::BORDER)).inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).size(10.0).color(theme::TEXT_DIM));
                    ui.toggle_value(&mut self.uv.show_seams, RichText::new("UV seams").size(10.0));
                    if ui.button(RichText::new("Fit").size(10.0)).clicked() {
                        self.flat_fit();
                    }
                });
            });
        });
    }
}

/// The borders of the UV islands of `set` as white lines on nothing.
fn seam_picture(mesh: &crate::mesh::Mesh, set: usize, side: usize) -> egui::ColorImage {
    let key = |uv: [f32; 2]| ((uv[0] * 65536.0).round() as i64, (uv[1] * 65536.0).round() as i64);
    let mut edges: std::collections::HashMap<_, (u32, [[f32; 2]; 2])> = std::collections::HashMap::new();
    for (t, tri) in mesh.indices.chunks_exact(3).enumerate() {
        if mesh.tri_mat.get(t).copied() != Some(set as u32) {
            continue;
        }
        for (a, b) in [(0, 1), (1, 2), (2, 0)] {
            let (a, b) = (mesh.vertices[tri[a] as usize].uv, mesh.vertices[tri[b] as usize].uv);
            let (ka, kb) = (key(a), key(b));
            edges.entry(if ka < kb { (ka, kb) } else { (kb, ka) }).or_insert((0, [a, b])).0 += 1;
        }
    }
    let mut img = egui::ColorImage::new([side, side], Color32::TRANSPARENT);
    for (_, [a, b]) in edges.values().filter(|e| e.0 == 1) {
        let s = side as f32;
        let (x0, y0, x1, y1) = (a[0] * s, (1.0 - a[1]) * s, b[0] * s, (1.0 - b[1]) * s);
        let n = (x1 - x0).abs().max((y1 - y0).abs()).ceil().clamp(1.0, 2.0 * s) as usize;
        for k in 0..=n {
            let t = k as f32 / n as f32;
            let (x, y) = ((x0 + (x1 - x0) * t) as i64, (y0 + (y1 - y0) * t) as i64);
            if (0..side as i64).contains(&x) && (0..side as i64).contains(&y) {
                img.pixels[y as usize * side + x as usize] = Color32::WHITE;
            }
        }
    }
    img
}
