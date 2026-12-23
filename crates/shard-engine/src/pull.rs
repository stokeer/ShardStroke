//! Clone and smudge: a stroke whose texels take the colour of another point of the surface. The same functions make
//! the live stroke and the composed one.

use glam::{Mat4, Vec2, Vec3, Vec4};
use rayon::prelude::*;
use shard_compose::Pulled;
use shard_model::{PaintAction, Pull, Stroke};

use crate::mesh::Mesh;
use crate::strokes::{falloff, shared_cloud, SetStrokes};

/// The camera of a stroke, to look for the surface elsewhere on the screen.
pub struct Look<'a> {
    mesh: &'a Mesh,
    set: u32,
    view: Mat4,
    inv: Mat4,
}

impl<'a> Look<'a> {
    pub fn new(mesh: &'a Mesh, set: usize, view_proj: Mat4) -> Self {
        Self { mesh, set: set as u32, view: view_proj, inv: view_proj.inverse() }
    }

    pub fn ndc(&self, p: Vec3) -> Vec2 {
        let c = self.view * p.extend(1.0);
        Vec2::new(c.x, c.y) / c.w.max(1e-6)
    }

    pub fn hit(&self, at: Vec2) -> Option<crate::mesh::Hit> {
        let (n, f) = (self.inv * Vec4::new(at.x, at.y, -1.0, 1.0), self.inv * Vec4::new(at.x, at.y, 1.0, 1.0));
        let (n, f) = (n.truncate() / n.w, f.truncate() / f.w);
        self.mesh.raycast_where(n, (f - n).normalize_or_zero(), |t| self.mesh.tri_mat.get(t).copied() == Some(self.set))
    }

    /// Texture position (v down) of the surface `offset` away on the screen from the point `p`.
    pub fn source(&self, p: Vec3, offset: Vec2) -> Option<[f32; 2]> {
        let h = self.hit(self.ndc(p) - offset)?;
        Some([h.uv.x, 1.0 - h.uv.y])
    }

    /// One smudge stamp: the brush went from `from` to `to` on the screen and drags what was under it.
    pub fn drag(&self, from: Vec2, to: Vec2, diameter: f32, hardness: f32, flow: f32, w: u32, h: u32) -> Vec<Pulled> {
        let Some(centre) = self.hit(to).map(|h| h.point) else { return Vec::new() };
        let cloud = shared_cloud(self.mesh, self.set as usize, w, h);
        let r = (diameter * 0.5).max(cloud.texel_size * 0.75);
        let mut under: Vec<(u32, Vec3, f32)> = Vec::new();
        cloud.query(centre, r, |t| {
            let a = falloff(t.pos.distance(centre) / r, hardness.min(0.99)) * flow;
            if a > 0.0 {
                under.push((t.idx, t.pos, a));
            }
        });
        under.par_iter().filter_map(|(i, p, a)| Some(Pulled { texel: *i, uv: self.source(*p, to - from)?, a: *a })).collect()
    }
}

/// [`Look::drag`] in the 2D view: positions and `r` are fractions of the texture.
pub fn drag_flat(from: Vec2, to: Vec2, r: f32, hardness: f32, flow: f32, w: u32, h: u32) -> Vec<Pulled> {
    let size = Vec2::new(w as f32, h as f32);
    let (c, r) = (to * size, (r * size.x).max(0.75));
    let (lo, hi) = ((c - r).floor().max(Vec2::ZERO), (c + r).ceil().min(size - 1.0));
    let mut out = Vec::new();
    for y in lo.y as i64..=hi.y as i64 {
        for x in lo.x as i64..=hi.x as i64 {
            let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
            let a = falloff(p.distance(c) / r, hardness.min(0.99)) * flow;
            if a > 0.0 {
                out.push(Pulled { texel: y as u32 * w + x as u32, uv: (p / size - (to - from)).to_array(), a });
            }
        }
    }
    out
}

fn key_ndc(s: &Stroke, k: usize) -> Vec2 {
    let p = Vec2::from(s.keys[k].pos);
    if s.view_type == 0 { Vec2::new(p.x, 1.0 - p.y) } else { p * 2.0 - 1.0 }
}

impl SetStrokes<'_> {
    pub(crate) fn pull_strokes(&self, a: &PaintAction, w: u32, h: u32, shape: Option<&shard_compose::Image>, emit: &mut dyn FnMut(Vec<Pulled>)) {
        use shard_compose::StrokeRaster;
        let hardness = a.brush.hardness().unwrap_or(0.5);
        for s in a.strokes.iter() {
            let flat = s.view_type == 0;
            let look = Look::new(self.mesh, self.set, if flat { Mat4::IDENTITY } else { Mat4::from_cols_array(&s.projection) * Mat4::from_cols_array(&s.view) });
            match a.pull {
                Some(Pull::Clone { offset }) => {
                    let one = PaintAction { strokes: vec![Stroke { duplicate_count: 0, ..s.clone() }].into(), ..a.clone() };
                    let mut cover = vec![0.0f32; (w * h) as usize];
                    self.paint(&one, &mut cover, w, h, 1.0, None, None, shape);
                    let offset = Vec2::from(offset);
                    let cloud = shared_cloud(self.mesh, self.set, w, h);
                    let size = Vec2::new(w as f32, h as f32);
                    let batch = cover.par_iter().enumerate().filter(|(_, c)| **c > 0.0).filter_map(|(i, c)| {
                        let uv = if flat {
                            let p = Vec2::new((i as u32 % w) as f32 + 0.5, (i as u32 / w) as f32 + 0.5) / size;
                            (p - offset).to_array()
                        } else {
                            let t = cloud.texels.get(cloud.by_idx[i] as usize)?;
                            look.source(t.pos, offset)?
                        };
                        Some(Pulled { texel: i as u32, uv, a: *c })
                    });
                    emit(batch.collect());
                }
                Some(Pull::Smudge) => {
                    // stamps every `spacing` of the brush along the keys, measured on the surface (or the texture)
                    let place = |at: Vec2| if flat { Some(at.extend(0.0)) } else { look.hit(at).map(|h| h.point) };
                    let diameter = if flat { a.brush.size * 0.7 } else { a.brush.size };
                    let step = (a.brush.spacing.max(0.02) * diameter).max(1e-6);
                    let pen = |k: usize| s.pressure.get(k).copied().unwrap_or(1.0);
                    let scaled = |on: bool, min: f32, p: f32| if on { min + (1.0 - min) * p } else { 1.0 };
                    let Some(mut last) = (!s.keys.is_empty()).then(|| key_ndc(s, 0)) else { continue };
                    let mut gone = 0.0f32;
                    for k in 1..s.keys.len() {
                        let (p, q) = (key_ndc(s, k - 1), key_ndc(s, k));
                        let (Some(a3), Some(b3)) = (place(p), place(q)) else {
                            (last, gone) = (q, 0.0);
                            continue;
                        };
                        let len = a3.distance(b3);
                        let mut d = step - gone;
                        while d <= len {
                            let t = d / len.max(1e-9);
                            let (at, press) = (p.lerp(q, t), pen(k - 1) + (pen(k) - pen(k - 1)) * t);
                            let size = diameter * scaled(a.brush.pressure_size, a.brush.pressure_size_min, press);
                            let flow = a.brush.flow * a.opacity * scaled(a.brush.pressure_flow, a.brush.pressure_flow_min, press);
                            emit(if flat { drag_flat(last, at, size * 0.5, hardness, flow, w, h) } else { look.drag(last, at, size, hardness, flow, w, h) });
                            last = at;
                            d += step;
                        }
                        gone = len - (d - step);
                    }
                }
                None => {}
            }
        }
    }

    /// A polygon-fill click on the triangle `tri` at `p`, stored so that the replay finds it whatever hides it.
    pub fn click_on(mesh: &Mesh, tri: usize, p: Vec3, granularity: i32, color: [f32; 3]) -> shard_model::DecalHit {
        let q = [0, 1, 2].map(|k| Vec3::from(mesh.vertices[mesh.indices[3 * tri + k] as usize].pos));
        let n = (q[1] - q[0]).cross(q[2] - q[0]).normalize_or(Vec3::Z);
        // aimed a little inside the triangle: a click on its edge could find the neighbour
        let p = p.lerp((q[0] + q[1] + q[2]) / 3.0, 0.05);
        let depth = 1e-3 * (q[1] - q[0]).length().max((q[2] - q[0]).length()).max(1e-6);
        let up = n.any_orthonormal_vector();
        let position = [0.25, 0.25];
        let eye = p + n * depth;
        let look = Mat4::look_at_rh(eye, p, up);
        let box_ = Mat4::orthographic_rh_gl(-depth, depth, -depth, depth, 0.0, 2.0 * depth);
        // the click sits at (-0.5, -0.5) of that view
        let shift = Mat4::from_translation(Vec3::new(-0.5, -0.5, 0.0));
        shard_model::DecalHit { uid: shard_model::next_uid(), position, rect: None, proj_view_inv: (shift * box_ * look).inverse().to_cols_array(), color, granularity, paint_through: 0, view_type: 1 }
    }
}
