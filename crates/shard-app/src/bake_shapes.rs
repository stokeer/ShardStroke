//! Baking visualization over the 3D view of BAKE mode: the high poly, the cage and the hard edges without a UV seam,
//! hidden by the low poly where it covers them.

use crate::mesh::Vertex;
use shard_engine::bake::HighPolyScene;
use std::sync::Arc;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Point {
    pub pos: [f32; 3],
    pub color: [u8; 4],
}

/// What to draw. The high poly's colours follow its welded vertices; alpha 0 hides a vertex.
#[derive(Default)]
pub struct Shapes {
    pub high: Option<(Arc<HighPolyScene>, Vec<Point>)>,
    /// Triangle list.
    pub cage: Vec<Point>,
    /// Line list.
    pub lines: Vec<Point>,
    /// The low poly hides what is behind it.
    pub occlude: bool,
}

const SHADER: &str = r#"
struct U { vp: mat4x4<f32>, inv_vp: mat4x4<f32>, eye: vec4<f32> };
@group(0) @binding(0) var<uniform> u: U;
struct O { @builtin(position) p: vec4<f32>, @location(0) wp: vec3<f32>, @location(1) c: vec4<f32> };
@vertex fn vs(@location(0) pos: vec3<f32>, @location(1) c: vec4<f32>) -> O {
  return O(u.vp * vec4<f32>(pos, 1.0), pos, c);
}
@vertex fn vs_line(@location(0) pos: vec3<f32>, @location(1) c: vec4<f32>) -> O {
  var p = u.vp * vec4<f32>(pos, 1.0);
  p.z -= 0.0004 * p.w;
  return O(p, pos, c);
}
@vertex fn vs_depth(@location(0) pos: vec3<f32>) -> @builtin(position) vec4<f32> {
  return u.vp * vec4<f32>(pos, 1.0);
}
@fragment fn fs_lit(i: O) -> @location(0) vec4<f32> {
  let n = normalize(cross(dpdx(i.wp), dpdy(i.wp)));
  let l = 0.35 + 0.65 * abs(dot(n, normalize(u.eye.xyz - i.wp)));
  if (i.c.a < 0.5) { discard; }
  return vec4<f32>(i.c.rgb * l, 1.0);
}
@fragment fn fs_depth() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }
@fragment fn fs_flat(i: O) -> @location(0) vec4<f32> { return i.c; }
"#;

struct HighBuffers {
    scene: Arc<HighPolyScene>,
    points: wgpu::Buffer,
    indices: wgpu::Buffer,
    count: u32,
}

pub struct BakeShapes {
    bind: wgpu::BindGroup,
    depth_only: wgpu::RenderPipeline,
    lit: wgpu::RenderPipeline,
    surface: wgpu::RenderPipeline,
    line: wgpu::RenderPipeline,
    depth: Option<((u32, u32), wgpu::TextureView)>,
    high: Option<HighBuffers>,
    cage: Option<(wgpu::Buffer, u32)>,
    lines: Option<(wgpu::Buffer, u32)>,
    occlude: bool,
}

impl BakeShapes {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat, uniform_buf: &wgpu::Buffer) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("bake shapes"), source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bake shapes"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bake shapes"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniform_buf.as_entire_binding() }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("bake shapes"), bind_group_layouts: &[&bgl], push_constant_ranges: &[] });
        const POINT: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![0 => Float32x3, 1 => Unorm8x4];
        const LOW: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x3];
        let pipeline = |vs: &str, fs: &str, topology: wgpu::PrimitiveTopology, write: bool| {
            let low = fs == "fs_depth";
            let targets = [Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: if low { wgpu::ColorWrites::empty() } else { wgpu::ColorWrites::ALL } })];
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("bake shapes"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: if low { std::mem::size_of::<Vertex>() } else { std::mem::size_of::<Point>() } as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: if low { &LOW } else { &POINT },
                    }],
                },
                fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some(fs), compilation_options: Default::default(), targets: &targets }),
                primitive: wgpu::PrimitiveState { topology, cull_mode: low.then_some(wgpu::Face::Back), ..Default::default() },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: write,
                    depth_compare: wgpu::CompareFunction::LessEqual,
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview: None,
                cache: None,
            })
        };
        use wgpu::PrimitiveTopology::{LineList, TriangleList};
        Self {
            depth_only: pipeline("vs_depth", "fs_depth", TriangleList, true),
            lit: pipeline("vs", "fs_lit", TriangleList, true),
            surface: pipeline("vs", "fs_flat", TriangleList, false),
            line: pipeline("vs_line", "fs_flat", LineList, false),
            bind,
            depth: None,
            high: None,
            cage: None,
            lines: None,
            occlude: true,
        }
    }

    pub fn set(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, s: Shapes) {
        use wgpu::util::DeviceExt;
        let limit = device.limits().max_buffer_size;
        let points = |p: &[Point]| -> Option<(wgpu::Buffer, u32)> {
            let bytes: &[u8] = bytemuck::cast_slice(p);
            (!p.is_empty() && bytes.len() as u64 <= limit).then(|| {
                let usage = wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST;
                (device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("bake shapes"), contents: bytes, usage }), p.len() as u32)
            })
        };
        self.occlude = s.occlude;
        self.cage = points(&s.cage);
        self.lines = points(&s.lines);
        self.high = s.high.and_then(|(scene, p)| {
            if let Some(h) = self.high.take().filter(|h| Arc::ptr_eq(&h.scene, &scene)) {
                queue.write_buffer(&h.points, 0, bytemuck::cast_slice(&p));
                return Some(h);
            }
            let idx = &scene.welded().indices;
            let bytes: &[u8] = bytemuck::cast_slice(idx);
            if bytes.len() as u64 > limit {
                return None;
            }
            let (points, _) = points(&p)?;
            let indices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("bake high poly"), contents: bytes, usage: wgpu::BufferUsages::INDEX });
            let count = idx.len() as u32;
            Some(HighBuffers { scene, points, indices, count })
        });
    }

    /// Draw over `target`. `draws` = (first index, count) of the low poly's visible sets.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        clip: Option<(f32, f32, f32, f32)>,
        vbuf: &wgpu::Buffer,
        ibuf: &wgpu::Buffer,
        draws: &[(u32, u32)],
    ) {
        if self.high.is_none() && self.cage.is_none() && self.lines.is_none() {
            return;
        }
        if self.depth.as_ref().is_none_or(|d| d.0 != size) {
            let t = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("bake shapes depth"),
                size: wgpu::Extent3d { width: size.0.max(1), height: size.1.max(1), depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            self.depth = Some((size, t.create_view(&Default::default())));
        }
        let Some((_, depth)) = &self.depth else { return };
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("bake shapes"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Discard }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        if let Some((x, y, w, h)) = clip {
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_scissor_rect(x as u32, y as u32, w as u32, h as u32);
        }
        pass.set_bind_group(0, &self.bind, &[]);
        if self.occlude {
            pass.set_pipeline(&self.depth_only);
            pass.set_vertex_buffer(0, vbuf.slice(..));
            pass.set_index_buffer(ibuf.slice(..), wgpu::IndexFormat::Uint32);
            for &(first, count) in draws {
                pass.draw_indexed(first..first + count, 0, 0..1);
            }
        }
        if let Some(h) = &self.high {
            pass.set_pipeline(&self.lit);
            pass.set_vertex_buffer(0, h.points.slice(..));
            pass.set_index_buffer(h.indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..h.count, 0, 0..1);
        }
        for (buf, pipe) in [(&self.lines, &self.line), (&self.cage, &self.surface)] {
            if let Some((b, n)) = buf {
                pass.set_pipeline(pipe);
                pass.set_vertex_buffer(0, b.slice(..));
                pass.draw(0..*n, 0..1);
            }
        }
    }
}
