//! Scene state: mesh, paint texture, brush, camera. No GPU or UI types here.

use std::path::Path;

use glam::{Mat4, Vec2, Vec3, Vec4};

use crate::mesh::Mesh;
use crate::paint::{Brush, PaintTexture, Tool};

pub struct Camera {
    pub yaw: f32,
    pub pitch: f32,
    pub dist: f32,
    pub target: Vec3,
    /// Offset of the projection centre in NDC: the scene fills the whole window and is centred in the free
    /// area the windows leave open.
    pub center: Vec2,
    /// Vertical field of view, degrees (Painter's default 45; Display Settings > Camera).
    pub fov: f32,
}

impl Camera {
    pub fn new() -> Self {
        Self { yaw: 0.6, pitch: 0.35, dist: 4.4, target: Vec3::ZERO, center: Vec2::ZERO, fov: 45.0 }
    }
    pub fn eye(&self) -> Vec3 {
        self.target
            + self.dist
                * Vec3::new(
                    self.pitch.cos() * self.yaw.sin(),
                    self.pitch.sin(),
                    self.pitch.cos() * self.yaw.cos(),
                )
    }
    pub fn view_proj(&self, aspect: f32) -> Mat4 {
        let v = Mat4::look_at_rh(self.eye(), self.target, Vec3::Y);
        // Painter's default camera: 45 degrees of vertical field of view (Display Settings > Camera)
        let p = Mat4::perspective_rh(self.fov.clamp(5.0, 120.0).to_radians(), aspect, 0.05, 100.0);
        Mat4::from_translation(Vec3::new(self.center.x, self.center.y, 0.0)) * p * v
    }
    pub fn ray(&self, aspect: f32, ndc: Vec2) -> (Vec3, Vec3) {
        let inv = self.view_proj(aspect).inverse();
        let a = inv * Vec4::new(ndc.x, ndc.y, 0.0, 1.0);
        let b = inv * Vec4::new(ndc.x, ndc.y, 1.0, 1.0);
        let (a, b) = (a.truncate() / a.w, b.truncate() / b.w);
        (a, (b - a).normalize())
    }
}

/// Resolution of every texture set's paint target.
pub const TEX_SIZE: u32 = 1024;

/// Where the texture square of the 2D view is, in the window's NDC.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Flat {
    pub min: Vec2,
    pub max: Vec2,
}

impl Flat {
    /// Texture position (0..1, v down) of a window position.
    pub fn uv(&self, ndc: Vec2) -> Vec2 {
        let t = (ndc - self.min) / (self.max - self.min);
        Vec2::new(t.x, 1.0 - t.y)
    }

    pub fn ndc(&self, uv: Vec2) -> Vec2 {
        self.min + Vec2::new(uv.x, 1.0 - uv.y) * (self.max - self.min)
    }
}

/// A clone or smudge stroke being painted.
pub struct LivePull {
    pub pull: shard_model::Pull,
    /// Projection and view the stroke is recorded with.
    pub view: Mat4,
    /// Clone: the shading map before the stroke.
    pub aux: Option<Vec<u8>>,
    /// Clone: colour, roughness and metallic that the texels met so far take from the source.
    pub seen: std::collections::HashMap<u32, Option<([f32; 3], [f32; 2])>>,
    /// Smudge: the last stamp, and the pixels moved since.
    pub last: Vec2,
    pub rest: f32,
}

impl LivePull {
    /// Colour, roughness and metallic the texel `i` at `pos` gets from the clone's source.
    fn cloned(&mut self, look: &shard_engine::pull::Look, tex: &PaintTexture, x: u32, y: u32, pos: Option<Vec3>) -> Option<([f32; 3], [f32; 2])> {
        let shard_model::Pull::Clone { offset } = self.pull else { return None };
        let offset = Vec2::from(offset);
        let size = Vec2::new(tex.w as f32, tex.h as f32);
        let aux = &self.aux;
        *self.seen.entry(y * tex.w + x).or_insert_with(|| {
            let uv = match pos {
                Some(p) => Vec2::from(look.source(p, offset)?),
                None => (Vec2::new(x as f32, y as f32) + 0.5) / size - offset,
            };
            if !(uv.cmpge(Vec2::ZERO).all() && uv.cmplt(Vec2::ONE).all()) {
                return None;
            }
            let (sx, sy) = ((uv.x * size.x) as u32, (uv.y * size.y) as u32);
            let k = ((sy * tex.w + sx) * 4) as usize;
            Some((tex.composite_before(sx, sy), aux.as_ref().map_or([0.5, 0.0], |a| [a[k + 1], a[k + 2]].map(|v| v as f32 / 255.0))))
        })
    }
}

pub struct Scene {
    /// Shared with the background compositions (a job takes a reference, not a copy of the mesh).
    pub mesh: std::sync::Arc<Mesh>,
    /// One paint target per texture set (material); `mesh.tri_mat` selects the set of a triangle.
    pub texs: Vec<PaintTexture>,
    pub brush: Brush,
    pub tool: Tool,
    pub cam: Camera,
    pub mesh_name: String,
    /// File the mesh was loaded from when it is a loose mesh (not a project scene).
    pub mesh_path: Option<std::path::PathBuf>,
    /// Loose meshes are loaded with every UV tile as a texture set of its own.
    pub split_uv_tiles: bool,
    /// Texture set receiving paint (only triangles of this set are painted, like in Painter).
    pub active_set: usize,
    /// Texture sets hidden in the viewport (bit per set): not drawn, and the brush and the eyedropper see
    /// through them.
    pub hidden_sets: u32,
    /// The only texture set shown (Alt+Q / the isolate button); the brush sees only it too.
    pub isolated: Option<usize>,
    stamp_rng: u64,
    /// Pen pressure of the current input (1 for a mouse), and the one at the previous stamp of the stroke.
    pub pressure: f32,
    stamp_pressure: f32,
    /// What a stroke shows while it is painted: the colour overlay, and roughness / metallic in the shading map.
    pub live_color: bool,
    pub live_aux: bool,
    pub live_height: bool,
    /// Mirror symmetry (L): every stamp is laid again mirrored through the plane x = 0 of the scene, like the
    /// recorded `duplicateMatrix` the replay applies.
    pub symmetry: bool,
    /// Lazy mouse (D): the brush trails the pointer by this many pixels.
    pub lazy: bool,
    pub lazy_distance: f32,
    /// Set while a stroke is painted in the 2D view: stamps go straight to the texture.
    pub flat: Option<Flat>,
    pub last_flat: Option<Vec2>,
    pub pull: Option<LivePull>,
    /// Surface point under the last stamp (where a Shift + click straight line starts).
    pub last_hit: Option<Vec3>,
    /// The brush's alpha image for the live preview, and the brush alpha it was made for.
    alpha_img: Option<(Option<&'static str>, [f32; 3], std::sync::Arc<Vec<f32>>, u32)>,
}

const PREVIEW_ALPHA_SIDE: u32 = 128;

/// The alpha's square picture for the live preview and its side.
pub(crate) fn preview_alpha_image(b: &Brush) -> Option<(Vec<f32>, u32)> {
    let id = b.alpha?;
    if let Some(path) = id.strip_prefix("file:") {
        let img = shard_engine::bitmaps::read_image_file(std::path::Path::new(path))?;
        let sq = shard_compose::stencil_square(&img);
        return Some((sq.data, sq.w));
    }
    Some((shard_compose::native::alpha(&b.alpha_procedural()?, PREVIEW_ALPHA_SIDE)?, PREVIEW_ALPHA_SIDE))
}

/// Bilinear sample of a square alpha at `(u, v)` in 0..1 (v down); nothing outside it.
fn sample_alpha(img: &[f32], n: u32, u: f32, v: f32) -> f32 {
    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
        return 0.0;
    }
    let (x, y) = (u * n as f32 - 0.5, v * n as f32 - 0.5);
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let g = |xi: i64, yi: i64| if xi < 0 || yi < 0 || xi >= n as i64 || yi >= n as i64 { 0.0 } else { img[(yi * n as i64 + xi) as usize] };
    let (xi, yi) = (x0 as i64, y0 as i64);
    let top = g(xi, yi) * (1.0 - fx) + g(xi + 1, yi) * fx;
    let bottom = g(xi, yi + 1) * (1.0 - fx) + g(xi + 1, yi + 1) * fx;
    top * (1.0 - fy) + bottom * fy
}

impl Scene {
    pub fn new() -> Self {
        Self {
            mesh: std::sync::Arc::new(Mesh::uv_sphere(48, 96)),
            texs: vec![PaintTexture::new(TEX_SIZE, TEX_SIZE)],
            brush: Brush::default(),
            tool: Tool::Paint,
            cam: Camera::new(),
            mesh_name: "Sphere".into(),
            mesh_path: None,
            split_uv_tiles: true,
            active_set: 0,
            hidden_sets: 0,
            isolated: None,
            stamp_rng: 1,
            pressure: 1.0,
            stamp_pressure: 1.0,
            live_color: true,
            live_aux: false,
            live_height: false,
            symmetry: false,
            lazy: false,
            lazy_distance: 25.0,
            flat: None,
            last_flat: None,
            pull: None,
            last_hit: None,
            alpha_img: None,
        }
    }

    /// (Re)create one paint target per texture set of the current mesh (default resolution).
    fn reset_texture_sets(&mut self) {
        let n = self.mesh.set_count();
        self.texs = (0..n).map(|_| PaintTexture::new(TEX_SIZE, TEX_SIZE)).collect();
    }

    /// Resize the paint targets to the given per-set resolutions (paint is discarded).
    pub fn set_resolutions(&mut self, res: &[(u32, u32)]) {
        let n = self.mesh.set_count();
        self.texs = (0..n)
            .map(|i| {
                let (w, h) = res.get(i).copied().unwrap_or((TEX_SIZE, TEX_SIZE));
                PaintTexture::new(w.clamp(64, 4096), h.clamp(64, 4096))
            })
            .collect();
    }

    /// Start recording the active set's tiles for undo.
    pub fn begin_stroke(&mut self) {
        self.stamp_rng = 0x9E37_79B9_7F4A_7C15;
        self.stamp_pressure = self.pressure;
        if let Some(t) = self.texs.get_mut(self.active_set) {
            if self.live_aux {
                t.ensure_live_aux();
            }
            if self.live_height {
                t.ensure_relief();
            }
        }
        if let Some(t) = self.texs.get_mut(self.active_set) {
            t.begin_stroke();
        }
    }

    /// Finish the stroke; the active set index and the tiles it overwrote.
    pub fn end_stroke(&mut self) -> Option<(usize, Vec<crate::paint::TileSnap>)> {
        let set = self.active_set;
        self.texs.get_mut(set)?.end_stroke().map(|t| (set, t))
    }

    /// Nearest hit on a visible texture set.
    pub fn hit(&self, o: Vec3, d: Vec3) -> Option<crate::mesh::Hit> {
        let (hidden, only) = (self.hidden_sets, self.isolated);
        self.mesh.raycast_where(o, d, |t| {
            self.mesh.tri_mat.get(t).is_none_or(|&s| {
                only.is_none_or(|i| i == s as usize) && (s >= 32 || (hidden >> s) & 1 == 0)
            })
        })
    }

    /// Colour seen under `ndc` (the surface's base colour with the paint over it), for the eyedropper.
    pub fn sample_color(&self, aspect: f32, ndc: Vec2) -> Option<[f32; 3]> {
        let (o, d) = self.cam.ray(aspect, ndc);
        let hit = self.hit(o, d)?;
        let set = (*self.mesh.tri_mat.get(hit.tri as usize)? as usize).min(self.texs.len().checked_sub(1)?);
        Some(self.texs[set].color_at_uv(hit.uv.into()))
    }

    pub fn clear_paint(&mut self) {
        for t in &mut self.texs {
            t.clear_paint();
        }
    }

    /// Replace the mesh with the scene stored in a Painter project (`.spp`).
    pub fn load_project_mesh(&mut self, path: &Path) -> Result<usize, String> {
        let mut c = shard_formats::Container::open(path).map_err(|e| e.to_string())?;
        let scene = c.scene().map_err(|e| e.to_string())?;
        if scene.meshes.is_empty() {
            return Err("project has no readable scene mesh".into());
        }
        let n = scene.meshes.len();
        self.mesh = std::sync::Arc::new(Mesh::from_scene(&scene));
        // the scene keeps Painter's own coordinates: the camera looks at its centre from a distance that frames it
        let (centre, radius) = self.mesh.bounds();
        self.cam.target = centre;
        self.cam.dist = 4.4 * (radius / 1.2).clamp(0.05, 50.0);
        self.mesh_path = None;
        self.mesh_name = format!(
            "{} ({} meshes, {} sets)",
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("project"),
            n,
            self.mesh.set_count()
        );
        self.reset_texture_sets();
        Ok(n)
    }

    pub fn load_mesh(&mut self, path: &Path) -> Result<(), String> {
        let obj = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("obj"));
        let mesh = match shard_engine::mesh_import::load_mesh(path) {
            Ok(m) => m,
            Err(_) if obj => Mesh::load_obj(path)?,
            Err(e) => return Err(e),
        };
        self.mesh = std::sync::Arc::new(if self.split_uv_tiles { mesh.split_uv_tiles() } else { mesh });
        self.mesh_path = Some(path.to_path_buf());
        self.mesh_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("mesh").to_string();
        self.reset_texture_sets();
        Ok(())
    }

    /// Projection painting: paint a stroke segment from `prev` to `ndc` (normalized device coords in
    /// the viewport). The brush is a sphere in 3D space whose screen size is `brush.radius` pixels,
    /// so the footprint on the surface is undistorted regardless of the UV layout.
    /// `vp_px` is the viewport size in pixels. Returns the new "previous" position.
    /// A window position as strokes are recorded: square NDC without the shift that centres the scene, or the
    /// texture position in the 2D view.
    pub fn stroke_ndc(&self, aspect: f32, ndc: Vec2) -> Vec2 {
        match self.flat {
            Some(f) => f.uv(ndc),
            None => (ndc - self.cam.center) * Vec2::new(aspect, 1.0),
        }
    }

    /// Drag the picture along with the brush up to `ndc`, a stamp every `spacing`.
    fn smudge_to(&mut self, mut p: LivePull, aspect: f32, vp_px: (f32, f32), prev: Vec2, ndc: Vec2) -> LivePull {
        use shard_engine::pull::{drag_flat, Look};
        let b = self.brush;
        let set = self.active_set;
        let mesh = self.mesh.clone();
        let look = Look::new(&mesh, set, p.view);
        let px = Vec2::new(vp_px.0, vp_px.1) * 0.5;
        let (len, step) = (((ndc - prev) * px).length(), (2.0 * b.radius * (b.spacing / 100.0).max(0.02)).max(0.5));
        let press = |on: bool, min: f32, v: f32| if on { min + (1.0 - min) * v } else { 1.0 };
        let mut d = step - p.rest;
        while d <= len {
            let at_win = prev + (ndc - prev) * (d / len);
            let at = self.stroke_ndc(aspect, at_win);
            let r = b.radius * press(b.pressure_size, b.size_min, self.pressure);
            let flow = b.flow * b.opacity * press(b.pressure_flow, b.flow_min, self.pressure);
            let Some(t) = self.texs.get_mut(set) else { break };
            let (w, h) = (t.w, t.h);
            let batch = match self.flat {
                Some(f) => {
                    self.last_flat = Some(at);
                    drag_flat(p.last, at, r / ((f.max.x - f.min.x) * px.x).max(1.0), b.hardness, flow, w, h)
                }
                None => match look.hit(at) {
                    Some(hit) => {
                        self.last_hit = Some(hit.point);
                        let per_px = 2.0 * (self.cam.fov.clamp(5.0, 120.0).to_radians() * 0.5).tan() * (hit.point - self.cam.eye()).length() / vp_px.1.max(1.0);
                        look.drag(p.last, at, 2.0 * r * per_px, b.hardness, flow, w, h)
                    }
                    None => Vec::new(),
                },
            };
            let read: Vec<([f32; 3], [f32; 2])> = batch
                .iter()
                .map(|q| {
                    let (x, y) = (q.uv[0] * w as f32 - 0.5, q.uv[1] * h as f32 - 0.5);
                    let (fx, fy) = (x - x.floor(), y - y.floor());
                    let mut out = ([0.0f32; 3], [0.0f32; 2]);
                    for (dx, dy, k) in [(0, 0, (1.0 - fx) * (1.0 - fy)), (1, 0, fx * (1.0 - fy)), (0, 1, (1.0 - fx) * fy), (1, 1, fx * fy)] {
                        let (sx, sy) = ((x.floor() as i64 + dx).clamp(0, w as i64 - 1) as u32, (y.floor() as i64 + dy).clamp(0, h as i64 - 1) as u32);
                        t.composite(sx, sy).iter().zip(&mut out.0).for_each(|(v, o)| *o += v * k);
                        if let (true, Some(a)) = (self.live_aux, &t.aux) {
                            let i = ((sy * w + sx) * 4) as usize;
                            out.1[0] += a.data[i + 1] as f32 / 255.0 * k;
                            out.1[1] += a.data[i + 2] as f32 / 255.0 * k;
                        }
                    }
                    out
                })
                .collect();
            let (mut lo, mut hi) = ((w, h), (0, 0));
            for (q, (rgb, rm)) in batch.iter().zip(&read) {
                let (x, y) = (q.texel % w, q.texel / w);
                (lo, hi) = ((lo.0.min(x), lo.1.min(y)), (hi.0.max(x + 1), hi.1.max(y + 1)));
                if self.live_color {
                    t.blend_texel(x, y, q.a, *rgb, Tool::Paint);
                }
                if self.live_aux {
                    t.blend_aux(x, y, q.a, b.roughness.map(|_| rm[0]), b.metallic.map(|_| rm[1]));
                }
            }
            if hi.0 > lo.0 {
                t.touch(lo.0, lo.1, hi.0, hi.1);
            }
            p.last = at;
            d += step;
        }
        p.rest = len - (d - step);
        p
    }

    pub fn paint_stroke(&mut self, aspect: f32, vp_px: (f32, f32), ndc: Vec2, prev: Option<Vec2>) -> Option<Vec2> {
        if self.pull.as_ref().is_some_and(|p| p.pull == shard_model::Pull::Smudge) {
            if let (Some(prev), Some(p)) = (prev, self.pull.take()) {
                self.pull = Some(self.smudge_to(p, aspect, vp_px, prev, ndc));
            }
            return Some(ndc);
        }
        let diam_ndc = 2.0 * self.brush.radius / (vp_px.1 * 0.5).max(1.0);
        let step = (diam_ndc * self.brush.spacing / 100.0).max(1e-4);
        let mut pts = Vec::new();
        let (p0, p1) = (self.stamp_pressure, self.pressure);
        let heading = prev.map_or(0.0, |p| (ndc.y - p.y).atan2((ndc.x - p.x) * aspect));
        match prev {
            Some(p) => {
                let d = ndc - p;
                let len = Vec2::new(d.x * aspect, d.y).length();
                let n = (len / step).ceil().clamp(1.0, 400.0) as u32;
                for i in 1..=n {
                    let t = i as f32 / n as f32;
                    pts.push((p + d * t, p0 + (p1 - p0) * t));
                }
            }
            None => pts.push((ndc, p1)),
        }
        self.stamp_pressure = p1;
        let mut any = false;
        let b = self.brush;
        for (p, press) in pts {
            let r = [self.next_random(), self.next_random(), self.next_random(), self.next_random()];
            let press = press.clamp(0.0, 1.0);
            let size_press = if b.pressure_size { b.size_min + (1.0 - b.size_min) * press } else { 1.0 };
            let flow_press = if b.pressure_flow { b.flow_min + (1.0 - b.flow_min) * press } else { 1.0 };
            let size = (1.0 - b.size_jitter.clamp(0.0, 1.0) * r[0]) * size_press;
            let flow = (1.0 - b.flow_jitter.clamp(0.0, 1.0) * r[1]) * flow_press;
            let j = b.position_jitter * diam_ndc * size;
            let p = p + Vec2::new((2.0 * r[2] - 1.0) * j / aspect.max(1e-4), (2.0 * r[3] - 1.0) * j);
            let mut angle = (b.angle + b.angle_jitter * (2.0 * self.next_random() - 1.0)).to_radians();
            if b.follow_path {
                angle += heading;
            }
            any |= self.stamp_ndc(aspect, vp_px, p, size, flow, angle);
        }
        if any || prev.is_some() {
            Some(ndc)
        } else {
            None
        }
    }

    fn next_random(&mut self) -> f32 {
        let x = &mut self.stamp_rng;
        *x ^= *x >> 12;
        *x ^= *x << 25;
        *x ^= *x >> 27;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32 / (1u64 << 24) as f32
    }

    fn stamp_ndc(&mut self, aspect: f32, vp_px: (f32, f32), ndc: Vec2, size: f32, flow: f32, angle: f32) -> bool {
        if let Some(f) = self.flat {
            let uv = f.uv(ndc);
            let px = (f.max.x - f.min.x) * 0.5 * vp_px.0;
            self.last_flat = Some(uv);
            self.stamp_flat(uv, self.brush.radius * size / px.max(1.0), flow, angle);
            return true;
        }
        let (o, d) = self.cam.ray(aspect, ndc);
        let Some(hit) = self.hit(o, d) else { return false };
        let eye = self.cam.eye();
        let dist = (hit.point - eye).length();
        let world_per_px = 2.0 * (self.cam.fov.clamp(5.0, 120.0).to_radians() * 0.5).tan() * dist / vp_px.1.max(1.0);
        let r = (self.brush.radius * size * world_per_px).max(1e-5);
        self.last_hit = Some(hit.point);
        self.stamp_surface(hit.point, r, d, flow, angle, false);
        if self.symmetry && self.pull.is_none() {
            let m = Vec3::new(-1.0, 1.0, 1.0);
            self.stamp_surface(hit.point * m, r, d * m, flow, angle, true);
        }
        true
    }

    /// Rasterize every triangle near `centre` into texture space; texels whose 3D position lies
    /// within `r` of `centre` (and that face the viewer) receive paint.
    fn preview_alpha(&mut self) -> Option<(std::sync::Arc<Vec<f32>>, u32)> {
        let b = &self.brush;
        b.alpha?;
        if !self.alpha_img.as_ref().is_some_and(|(id, params, ..)| *id == b.alpha && *params == b.alpha_params) {
            let (img, side) = preview_alpha_image(b)?;
            self.alpha_img = Some((b.alpha, b.alpha_params, std::sync::Arc::new(img), side));
        }
        self.alpha_img.as_ref().map(|a| (a.2.clone(), a.3))
    }

    /// One stamp in texture space: `r` is a fraction of the texture's width.
    fn stamp_flat(&mut self, uv: Vec2, r: f32, flow: f32, angle: f32) {
        let (brush, tool, alpha) = (self.brush, self.tool, self.preview_alpha());
        let (live_color, live_aux, live_height) = (self.live_color, self.live_aux, self.live_height);
        let mesh = self.mesh.clone();
        let look = shard_engine::pull::Look::new(&mesh, self.active_set, Mat4::IDENTITY);
        let Some(t) = self.texs.get_mut(self.active_set) else { return };
        let (w, h) = (t.w as f32, t.h as f32);
        let (c, r) = (uv * Vec2::new(w, h), (r * w).max(0.75));
        let reach = if alpha.is_some() { r * std::f32::consts::SQRT_2 } else { r };
        let (x0, x1) = ((c.x - reach).floor().max(0.0) as i64, (c.x + reach).ceil().min(w - 1.0) as i64);
        let (y0, y1) = ((c.y - reach).floor().max(0.0) as i64, (c.y + reach).ceil().min(h - 1.0) as i64);
        if x1 < x0 || y1 < y0 {
            return;
        }
        let (sa, ca) = angle.sin_cos();
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (dx, dy) = (x as f32 + 0.5 - c.x, c.y - (y as f32 + 0.5));
                let shape = match &alpha {
                    None => crate::paint::falloff((dx * dx + dy * dy).sqrt() / r, brush.hardness),
                    Some((img, side)) => {
                        let (xr, yr) = (dx * ca + dy * sa, -dx * sa + dy * ca);
                        sample_alpha(img, *side, 0.5 + xr / (2.0 * r), 0.5 - yr / (2.0 * r))
                    }
                };
                let a = (shape * brush.flow * flow * brush.opacity).clamp(0.0, 1.0);
                if a <= 0.0 {
                    continue;
                }
                let (x, y) = (x as u32, y as u32);
                let (mut color, mut rough, mut metal) = (brush.color, brush.roughness, brush.metallic);
                if let Some(p) = self.pull.as_mut() {
                    let Some((c, rm)) = p.cloned(&look, t, x, y, None) else { continue };
                    (color, rough, metal) = (c, rough.map(|_| rm[0]), metal.map(|_| rm[1]));
                }
                if live_color {
                    t.blend_texel(x, y, a, color, tool);
                }
                if live_aux {
                    t.blend_aux(x, y, a, rough, metal);
                }
                if let (true, Some(v), None) = (live_height, brush.height, &self.pull) {
                    t.blend_height(x, y, a, v);
                }
            }
        }
        t.touch(x0 as u32, y0 as u32, x1 as u32 + 1, y1 as u32 + 1);
    }

    fn stamp_surface(&mut self, centre: Vec3, r: f32, view_dir: Vec3, flow: f32, angle: f32, mirrored: bool) {
        let brush = self.brush;
        let tool = self.tool;
        let alpha = self.preview_alpha();
        let forward = (self.cam.target - self.cam.eye()).normalize_or_zero();
        let right = forward.cross(Vec3::Y).normalize_or_zero();
        let up = right.cross(forward);
        let (right, up) = if mirrored { (right * Vec3::new(-1.0, 1.0, 1.0), up * Vec3::new(-1.0, 1.0, 1.0)) } else { (right, up) };
        let (sa, ca) = angle.sin_cos();
        let reach = if alpha.is_some() { r * std::f32::consts::SQRT_2 } else { r };
        let r2 = reach * reach;
        // dirty rectangle per texture set
        let mut bbs: Vec<(u32, u32, u32, u32)> = vec![(u32::MAX, u32::MAX, 0, 0); self.texs.len()];
        let mut pull = self.pull.take();
        let mesh = self.mesh.clone();
        let look = shard_engine::pull::Look::new(&mesh, self.active_set, pull.as_ref().map_or(Mat4::IDENTITY, |p| p.view));
        let mut tris = Vec::new();
        self.mesh.query_sphere(centre, reach, |t| tris.push(t));
        let verts = &self.mesh.vertices;
        for ti in tris {
            let set = (self.mesh.tri_mat[ti] as usize).min(self.texs.len() - 1);
            if set != self.active_set {
                continue; // only the active texture set is paintable
            }
            let (tw_i, th_i) = (self.texs[set].w, self.texs[set].h);
            let (tw, th) = (tw_i as f32, th_i as f32);
            let t = &self.mesh.indices[3 * ti..3 * ti + 3];
            let (v0, v1, v2) = (&verts[t[0] as usize], &verts[t[1] as usize], &verts[t[2] as usize]);
            let (p0, p1, p2) = (Vec3::from(v0.pos), Vec3::from(v1.pos), Vec3::from(v2.pos));
            let t0 = Vec2::new(v0.uv[0] * tw, (1.0 - v0.uv[1]) * th);
            let t1 = Vec2::new(v1.uv[0] * tw, (1.0 - v1.uv[1]) * th);
            let t2 = Vec2::new(v2.uv[0] * tw, (1.0 - v2.uv[1]) * th);
            let edge = |a: Vec2, b: Vec2, c: Vec2| (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
            let area = edge(t0, t1, t2);
            if area.abs() < 1e-6 {
                continue;
            }
            let min = t0.min(t1).min(t2);
            let max = t0.max(t1).max(t2);
            let x0 = (min.x.floor() as i64).max(0);
            let y0 = (min.y.floor() as i64).max(0);
            let x1 = (max.x.ceil() as i64).min(tw_i as i64 - 1);
            let y1 = (max.y.ceil() as i64).min(th_i as i64 - 1);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
                    let w0 = edge(t1, t2, p) / area;
                    let w1 = edge(t2, t0, p) / area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                        continue;
                    }
                    let pos = p0 * w0 + p1 * w1 + p2 * w2;
                    let d2 = (pos - centre).length_squared();
                    if d2 >= r2 {
                        continue;
                    }
                    let n = Vec3::from(v0.normal) * w0 + Vec3::from(v1.normal) * w1 + Vec3::from(v2.normal) * w2;
                    if n.dot(view_dir) >= 0.0 {
                        continue; // facing away from the viewer
                    }
                    let shape = match &alpha {
                        None => crate::paint::falloff(d2.sqrt() / r, brush.hardness),
                        Some((img, side)) => {
                            let off = pos - centre;
                            let (x, y) = (off.dot(right), off.dot(up));
                            let (xr, yr) = (x * ca + y * sa, -x * sa + y * ca);
                            sample_alpha(img, *side, 0.5 + xr / (2.0 * r), 0.5 - yr / (2.0 * r))
                        }
                    };
                    let a = shape * brush.flow * flow * brush.opacity;
                    if a <= 0.0 {
                        continue;
                    }
                    let (mut color, mut rough, mut metal) = (brush.color, brush.roughness, brush.metallic);
                    if let Some(p) = pull.as_mut() {
                        let Some((c, rm)) = p.cloned(&look, &self.texs[set], x as u32, y as u32, Some(pos)) else { continue };
                        (color, rough, metal) = (c, rough.map(|_| rm[0]), metal.map(|_| rm[1]));
                    }
                    if self.live_color {
                        self.texs[set].blend_texel(x as u32, y as u32, a.clamp(0.0, 1.0), color, tool);
                    }
                    if self.live_aux {
                        self.texs[set].blend_aux(x as u32, y as u32, a.clamp(0.0, 1.0), rough, metal);
                    }
                    if let (true, Some(v), None) = (self.live_height, brush.height, &pull) {
                        self.texs[set].blend_height(x as u32, y as u32, a.clamp(0.0, 1.0), v);
                    }
                    let bb = &mut bbs[set];
                    bb.0 = bb.0.min(x as u32);
                    bb.1 = bb.1.min(y as u32);
                    bb.2 = bb.2.max(x as u32 + 1);
                    bb.3 = bb.3.max(y as u32 + 1);
                }
            }
        }
        self.pull = pull;
        for (set, bb) in bbs.iter().enumerate() {
            if bb.2 > bb.0 && bb.3 > bb.1 {
                self.texs[set].touch(bb.0, bb.1, bb.2, bb.3);
            }
        }
    }

    /// Recompose the base colour from a layer model and show it as the base of every texture set.
    pub fn set_base_from_document(&mut self, doc: &shard_model::Document) -> Vec<String> {
        let c = shard_compose::compose(doc, 4, 4, &[0]);
        let px = c.channels[&0].pixel(0, 0);
        for t in &mut self.texs {
            t.set_base_solid([px[0], px[1], px[2]].map(shard_compose::linear_to_srgb));
        }
        c.unsupported
    }
}
