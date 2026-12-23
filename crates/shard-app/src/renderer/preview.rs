//! The 3D Preview of MATERIAL mode: a material shown on a sphere, a plane or the project mesh, drawn by the
//! viewport's own passes (same shading, environment and post effects) into a target the size of the window that
//! shows it. The scene's buffers, material and targets are swapped out for the draw and put back after it.

use super::*;

/// How the 3D Preview lights and frames its object: its own turn of the environment (added to the viewport's),
/// exposure (a factor) and the environment behind the object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreviewLook {
    pub env_yaw: f32,
    pub exposure: f32,
    pub background: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Sphere,
    Plane,
    Mesh,
}

struct Prim {
    vbuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,
    count: u32,
}

#[derive(Default)]
pub struct Preview {
    target: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
    set: Option<SetGpu>,
    sphere: Option<Prim>,
    plane: Option<Prim>,
    depth: Option<(wgpu::TextureView, (u32, u32))>,
    msaa: Option<(wgpu::TextureView, (u32, u32))>,
    targets: Option<Targets>,
    /// Samples the depth and MSAA targets were made with.
    samples: u32,
}

impl Preview {
    /// The last picture drawn.
    pub fn view(&self) -> Option<&wgpu::TextureView> {
        self.target.as_ref().map(|t| &t.1)
    }
}

fn vertex(pos: [f32; 3], normal: [f32; 3], uv: [f32; 2]) -> Vertex {
    Vertex { pos, normal, uv, mat: 0, tangent: [0.0; 3], bitangent: [0.0; 3] }
}

/// Unit sphere; the material wraps twice around it so its texels stay square.
fn sphere() -> (Vec<Vertex>, Vec<u32>) {
    let (rings, segs) = (96u32, 192u32);
    let mut v = Vec::new();
    for i in 0..=rings {
        let t = std::f32::consts::PI * i as f32 / rings as f32;
        for j in 0..=segs {
            let p = std::f32::consts::TAU * j as f32 / segs as f32;
            let n = [t.sin() * p.cos(), t.cos(), -t.sin() * p.sin()];
            v.push(vertex(n, n, [2.0 * j as f32 / segs as f32, 1.0 - i as f32 / rings as f32]));
        }
    }
    let mut idx = Vec::new();
    for i in 0..rings {
        for j in 0..segs {
            let (a, b) = (i * (segs + 1) + j, (i + 1) * (segs + 1) + j);
            idx.extend_from_slice(&[a, b, a + 1, a + 1, b, b + 1]);
        }
    }
    (v, idx)
}

/// A 2 x 2 square facing +Z.
fn plane() -> (Vec<Vertex>, Vec<u32>) {
    let n = [0.0, 0.0, 1.0];
    let v = vec![
        vertex([-1.0, 1.0, 0.0], n, [0.0, 1.0]),
        vertex([1.0, 1.0, 0.0], n, [1.0, 1.0]),
        vertex([-1.0, -1.0, 0.0], n, [0.0, 0.0]),
        vertex([1.0, -1.0, 0.0], n, [1.0, 0.0]),
    ];
    (v, vec![0, 2, 1, 1, 2, 3])
}

impl Renderer {
    fn prim(&self, (v, i): (Vec<Vertex>, Vec<u32>)) -> Prim {
        let vbuf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("preview vbuf"),
            contents: bytemuck::cast_slice(&v),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let ibuf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("preview ibuf"),
            contents: bytemuck::cast_slice(&i),
            usage: wgpu::BufferUsages::INDEX,
        });
        Prim { vbuf, ibuf, count: i.len() as u32 }
    }

    /// The previewed material: base colour (sRGB), AO / roughness / metallic in R / G / B and the tangent-space
    /// normal, all `side` x `side` RGBA8.
    pub fn preview_material(&mut self, p: &mut Preview, side: u32, base: &[u8], aux: &[u8], nrm: &[u8]) {
        let mut s = self.make_set(side, side, None, None, None);
        self.write_tex(&s.texture, 0, 0, side, side, base);
        self.generate_mips(&s.texture);
        for (data, slot, label) in [(aux, &mut s.aux, "preview aux"), (nrm, &mut s.nrm, "preview nrm")] {
            let t = self.rgba_texture(side, side, wgpu::TextureFormat::Rgba8Unorm, label);
            self.write_tex(&t, 0, 0, side, side, data);
            self.generate_mips(&t);
            *slot = t;
        }
        s.bind_group = self.bind(&s.texture, &s.aux, &s.nrm, &s.emi);
        p.set = Some(s);
    }

    /// Draw the previewed material on `shape` into the preview's target; false until a material was given.
    pub fn render_preview(&mut self, p: &mut Preview, shape: Shape, size: (u32, u32), view_proj: glam::Mat4, eye: glam::Vec3, look: PreviewLook) -> bool {
        let Some(set) = p.set.take() else { return false };
        if p.samples != self.samples {
            p.samples = self.samples;
            p.depth = None;
            p.msaa = None;
        }
        let size = (size.0.clamp(8, 4096), size.1.clamp(8, 4096));
        if p.target.as_ref().is_none_or(|t| t.2 != size) {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("preview"),
                size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            p.target = Some((tex, view, size));
        }
        let (buffers, range) = match shape {
            Shape::Sphere | Shape::Plane => {
                let slot = if shape == Shape::Sphere { &mut p.sphere } else { &mut p.plane };
                if slot.is_none() {
                    *slot = Some(self.prim(if shape == Shape::Sphere { sphere() } else { plane() }));
                }
                let prim = slot.as_ref().unwrap();
                (Some((prim.vbuf.clone(), prim.ibuf.clone())), (0, prim.count))
            }
            Shape::Mesh => {
                let first = self.ranges.iter().filter(|r| r.1 > 0).map(|r| r.0).min().unwrap_or(0);
                let end = self.ranges.iter().map(|r| r.0 + r.1).max().unwrap_or(0);
                (None, (first, end.saturating_sub(first)))
            }
        };
        let saved_bufs = buffers.map(|(v, i)| (std::mem::replace(&mut self.vbuf, v), std::mem::replace(&mut self.ibuf, i)));
        let saved_ranges = std::mem::replace(&mut self.ranges, vec![range]);
        let saved_sets = std::mem::replace(&mut self.sets, vec![set]);
        std::mem::swap(&mut self.depth, &mut p.depth);
        std::mem::swap(&mut self.msaa, &mut p.msaa);
        std::mem::swap(&mut self.targets, &mut p.targets);
        let saved_view = self.view.take();
        let saved = (self.isolate.take(), self.hidden, self.loading_mask, self.path_trace, self.measure_gpu, self.show_background, self.face_normals);
        let saved_look = (self.env_yaw, self.exposure);
        self.hidden = 0;
        self.loading_mask = 0;
        self.path_trace = false;
        self.measure_gpu = false;
        self.show_background = look.background;
        self.env_yaw += look.env_yaw;
        self.exposure = look.exposure;
        self.face_normals = shape == Shape::Mesh && self.face_normals;
        let target = p.target.as_ref().unwrap().1.clone();
        self.render(&target, size, None, view_proj, eye);
        (self.isolate, self.hidden, self.loading_mask, self.path_trace, self.measure_gpu, self.show_background, self.face_normals) = saved;
        (self.env_yaw, self.exposure) = saved_look;
        self.view = saved_view;
        std::mem::swap(&mut self.targets, &mut p.targets);
        std::mem::swap(&mut self.msaa, &mut p.msaa);
        std::mem::swap(&mut self.depth, &mut p.depth);
        p.set = std::mem::replace(&mut self.sets, saved_sets).pop();
        self.ranges = saved_ranges;
        if let Some((v, i)) = saved_bufs {
            self.vbuf = v;
            self.ibuf = i;
        }
        true
    }
}
