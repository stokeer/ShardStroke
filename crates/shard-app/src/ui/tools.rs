//! Polygon fill, clone and smudge: what a click or a stroke of those tools does.

use super::*;
use crate::scene::LivePull;
use shard_engine::pull::Look;
use shard_engine::strokes::SetStrokes;
use shard_model::{PaintAction, Pull};

#[derive(Clone, Copy, Debug, PartialEq)]
enum CloneSource {
    Surface(glam::Vec3),
    Texture(glam::Vec2),
}

pub struct ToolState {
    /// Polygon fill: 0 triangle, 2 mesh element, 3 UV island.
    pub granularity: i32,
    /// Clone: every stroke starts again from the source (else the distance to it stays).
    pub absolute: bool,
    source: Option<CloneSource>,
    offset: Option<(bool, glam::Vec2)>,
    poly: Vec<shard_model::DecalHit>,
    /// Triangles, elements or islands the drag already filled.
    filled: HashSet<u32>,
}

impl Default for ToolState {
    fn default() -> Self {
        Self { granularity: 3, absolute: false, source: None, offset: None, poly: Vec::new(), filled: HashSet::new() }
    }
}

impl AppState {
    fn look_matrix(&self) -> glam::Mat4 {
        let c = &self.scene.cam;
        glam::Mat4::perspective_rh(c.fov.clamp(5.0, 120.0).to_radians(), 1.0, 0.05, 100.0) * glam::Mat4::look_at_rh(c.eye(), c.target, glam::Vec3::Y)
    }

    /// V + click: where the clone takes its colour from.
    pub fn set_clone_source(&mut self, aspect: f32, ndc: glam::Vec2) {
        let source = match self.scene.flat {
            Some(f) => Some(CloneSource::Texture(f.uv(ndc))),
            None => {
                let (o, d) = self.scene.cam.ray(aspect, ndc);
                self.scene.hit(o, d).map(|h| CloneSource::Surface(h.point))
            }
        };
        if source.is_some() {
            (self.tools.source, self.tools.offset) = (source, None);
            self.status = "Clone source set".into();
        }
    }

    /// Get the live stroke of the clone or smudge tool ready; false when it cannot start.
    pub(super) fn begin_pull(&mut self, aspect: f32, ndc: glam::Vec2) -> bool {
        let at = self.scene.stroke_ndc(aspect, ndc);
        let flat = self.scene.flat.is_some();
        let view = self.look_matrix();
        let pull = match self.scene.tool {
            Tool::Smudge => Pull::Smudge,
            Tool::Clone => {
                let kept = self.tools.offset.filter(|(f, _)| *f == flat && !self.tools.absolute).map(|(_, o)| o);
                let offset = kept.or_else(|| match (self.tools.source?, flat) {
                    (CloneSource::Texture(uv), true) => Some(at - uv),
                    (CloneSource::Surface(p), false) => Some(at - Look::new(&self.scene.mesh, self.scene.active_set, view).ndc(p)),
                    _ => None,
                });
                let Some(offset) = offset else {
                    self.status = "Hold V and click where to clone from".into();
                    return false;
                };
                self.tools.offset = Some((flat, offset));
                Pull::Clone { offset: offset.to_array() }
            }
            _ => return true,
        };
        let set = self.scene.active_set;
        let clones = matches!(pull, Pull::Clone { .. }) && self.scene.live_aux;
        let aux = self.scene.texs.get(set).filter(|_| clones).and_then(|t| t.aux.as_ref().filter(|a| (a.w, a.h) == (t.w, t.h)).map(|a| a.data.clone()));
        self.scene.pull = Some(LivePull { pull, view, aux, seen: Default::default(), last: at, rest: 0.0 });
        true
    }

    /// Where the clone would read for a brush at `ndc`.
    pub(super) fn clone_mark(&self, aspect: f32, ndc: glam::Vec2) -> Option<glam::Vec2> {
        if self.scene.tool != Tool::Clone {
            return None;
        }
        let flat = self.scene.flat;
        match (self.tools.offset.filter(|(f, _)| *f == flat.is_some() && !self.tools.absolute), self.tools.source?) {
            (Some((_, o)), _) => Some(match flat {
                Some(f) => f.ndc(f.uv(ndc) - o),
                None => ndc - o / glam::Vec2::new(aspect, 1.0),
            }),
            (None, CloneSource::Texture(uv)) => flat.map(|f| f.ndc(uv)),
            (None, CloneSource::Surface(p)) if flat.is_none() => {
                let c = self.scene.cam.view_proj(aspect) * p.extend(1.0);
                (c.w > 1e-6).then(|| glam::Vec2::new(c.x, c.y) / c.w)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------ polygon fill

    pub(super) fn poly_begin(&mut self, aspect: f32, ndc: glam::Vec2) {
        self.tools.poly.clear();
        self.tools.filled.clear();
        self.poly_move(aspect, ndc);
    }

    /// Fill what is under the pointer, once per triangle, element or island of the drag.
    pub(super) fn poly_move(&mut self, aspect: f32, ndc: glam::Vec2) {
        let set = self.scene.active_set;
        let mesh = self.scene.mesh.clone();
        let of_set = |t: usize| mesh.tri_mat.get(t).copied() == Some(set as u32);
        let hit = match self.scene.flat {
            Some(f) => {
                let uv = f.uv(ndc);
                let uv = glam::Vec2::new(uv.x, 1.0 - uv.y);
                (0..mesh.indices.len() / 3).filter(|t| of_set(*t)).find_map(|t| {
                    let v = [0, 1, 2].map(|k| &mesh.vertices[mesh.indices[3 * t + k] as usize]);
                    let q = v.map(|x| glam::Vec2::from(x.uv));
                    let det = (q[1] - q[0]).perp_dot(q[2] - q[0]);
                    let (s, r) = ((uv - q[0]).perp_dot(q[2] - q[0]) / det, (q[1] - q[0]).perp_dot(uv - q[0]) / det);
                    let inside = det.abs() > 1e-12 && s >= 0.0 && r >= 0.0 && s + r <= 1.0;
                    inside.then(|| (t, glam::Vec3::from(v[0].pos) * (1.0 - s - r) + glam::Vec3::from(v[1].pos) * s + glam::Vec3::from(v[2].pos) * r))
                })
            }
            None => {
                let (o, d) = self.scene.cam.ray(aspect, ndc);
                self.scene.hit(o, d).map(|h| (h.tri as usize, h.point)).filter(|(t, _)| of_set(*t))
            }
        };
        let Some((tri, point)) = hit else { return };
        let strokes = SetStrokes::new(&mesh, set, 1.0);
        if !self.tools.filled.insert(strokes.group_of(tri, self.tools.granularity)) {
            return;
        }
        let brush = self.scene.brush;
        let mask = self.mask_edit.is_some();
        let value = if !mask || luminance(brush.color) > 0.5 { 1.0 } else { 0.0 };
        let click = SetStrokes::click_on(&mesh, tri, point, self.tools.granularity, [value; 3]);
        let t = match self.mask_edit.as_mut() {
            Some(me) => &mut me.tex,
            None => &mut self.scene.texs[set],
        };
        let mut cover = vec![0.0f32; (t.w * t.h) as usize];
        use shard_compose::StrokeRaster;
        strokes.decal(&[shard_model::DecalHit { color: [1.0; 3], ..click.clone() }], &mut cover, t.w, t.h, 1.0);
        let (aux, height) = (self.scene.live_aux, self.scene.live_height);
        let (w, h) = (t.w, t.h);
        for (i, c) in cover.iter().enumerate().filter(|(_, c)| **c > 0.0) {
            let (x, y) = (i as u32 % w, i as u32 / w);
            let a = if mask { *c } else { c * brush.opacity };
            if mask || self.scene.live_color {
                t.blend_texel(x, y, a, if mask { [value; 3] } else { brush.color }, Tool::Paint);
            }
            if aux {
                t.blend_aux(x, y, a, brush.roughness, brush.metallic);
            }
            if let (true, Some(v)) = (height, brush.height) {
                t.blend_height(x, y, a, v);
            }
        }
        t.touch(0, 0, w, h);
        self.tools.poly.push(click);
        if mask {
            self.upload_mask_view();
        }
    }

    /// Mouse up: the clicks join the paint layer or the open mask.
    pub(super) fn poly_end(&mut self) {
        use shard_model::edit as ed;
        let hits = std::mem::take(&mut self.tools.poly);
        if hits.is_empty() {
            return;
        }
        let effect = |kind| Effect { uid: shard_model::next_uid(), visible: true, channels: ChannelSet(u128::MAX), label: None, blend: vec![], kind };
        if let Some((set, path)) = self.mask_edit.as_ref().map(|m| (m.set, m.path.clone())) {
            if let Some(m) = ed::layer_at_mut(&mut self.stacks[set].layers, &path).and_then(|l| l.mask.as_mut()) {
                match m.effects.last_mut().map(|e| &mut e.kind) {
                    Some(EffectKind::Decal(h)) => {
                        let mut all = h.to_vec();
                        all.extend(hits);
                        *h = all.into();
                    }
                    _ => m.effects.push(effect(EffectKind::Decal(hits.into()))),
                }
            }
            self.mark_recompose();
            self.upload_mask_view();
            return;
        }
        let Some(ls) = self.layer_stroke.take() else { return };
        let brush = self.scene.brush;
        let color = brush_values(&brush, &self.colours());
        let gen = self.refine_gen.get(ls.set).copied().unwrap_or(0);
        let Some(l) = ed::layer_at_mut(&mut self.stacks[ls.set].layers, &ls.path) else { return };
        match l.content.last_mut().map(|e| &mut e.kind) {
            Some(EffectKind::Paint(a)) if a.is_blank() || (a.strokes.is_empty() && a.color == color && a.opacity == brush.opacity) => {
                (a.color, a.opacity) = (color, brush.opacity);
                a.hits.extend(hits);
            }
            _ => l.content.push(effect(EffectKind::Paint(PaintAction { color, opacity: brush.opacity, hits, ..Default::default() }))),
        }
        self.overlay_clear.insert(ls.set, gen);
        self.mark_recompose();
    }

    /// The tool's own settings, above the brush.
    pub(super) fn tool_section(&mut self, ui: &mut egui::Ui) {
        let hint = |ui: &mut egui::Ui, s: &str| ui.label(RichText::new(s).size(10.0).color(theme::TEXT_DIM));
        match self.scene.tool {
            Tool::PolyFill => {
                w::title_row(ui, "POLYGON FILL", false);
                let modes = [("Triangle", 0), ("Mesh element", 2), ("UV island", 3)];
                let at = modes.iter().position(|m| m.1 == self.tools.granularity).unwrap_or(2);
                if let Some(k) = w::segmented(ui, &modes.map(|m| (m.0, true, "")), at) {
                    self.tools.granularity = modes[k].1;
                }
                hint(ui, "Click or drag over the model. On a mask, a light brush colour shows and a dark one hides.");
            }
            Tool::Clone => {
                w::title_row(ui, "CLONE", false);
                let at = self.tools.absolute as usize;
                if let Some(k) = w::segmented(ui, &[("Relative", true, "Keeps the distance to the source"), ("Absolute", true, "Every stroke starts at the source")], at) {
                    self.tools.absolute = k == 1;
                }
                hint(ui, "Hold V and click where to clone from.");
            }
            Tool::Smudge => {
                w::title_row(ui, "SMUDGE", false);
                hint(ui, "Flow is how much of the colour the brush drags along.");
            }
            _ => return,
        }
        ui.add_space(6.0);
        w::separator(ui);
    }
}

pub(super) fn luminance(c: [f32; 3]) -> f32 {
    (0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2]).clamp(0.0, 1.0)
}
