//! The native filters' spatial passes on the GPU (`shard_compose::native::Accel`): the same plans as the CPU
//! (kernel weights, box radii, directional taps), interleaved components, wrapped borders.

use shard_compose::native::{Accel, Blur, Post, Tap};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct P {
    w: u32,
    h: u32,
    n: u32,
    r: u32,
    mode: u32,
    count: u32,
    amount: f32,
    pad: u32,
}

pub struct FilterGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    pipes: std::collections::HashMap<&'static str, wgpu::ComputePipeline>,
    max_binding: u64,
}

const ROW: u32 = 65535 * 64;

impl FilterGpu {
    pub fn new() -> Option<FilterGpu> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))?;
        let al = adapter.limits();
        let limits = wgpu::Limits { max_storage_buffer_binding_size: al.max_storage_buffer_binding_size, max_buffer_size: al.max_buffer_size, ..Default::default() };
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor { label: Some("shard-filters"), required_limits: limits, ..Default::default() },
            None,
        ))
        .ok()?;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("filters"),
            source: wgpu::ShaderSource::Wgsl(include_str!("filters.wgsl").into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::COMPUTE, ty, count: None };
        let storage = |read_only| wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("filters"),
            entries: &[
                entry(0, wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }),
                entry(1, storage(true)),
                entry(2, storage(false)),
                entry(3, storage(true)),
                entry(4, storage(true)),
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[&layout], push_constant_ranges: &[] });
        let pipes = ["kernel_rows", "kernel_cols", "box_rows", "box_cols", "directional", "post"]
            .into_iter()
            .map(|e| {
                let pipe = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(e),
                    layout: Some(&pl),
                    module: &module,
                    entry_point: Some(e),
                    compilation_options: Default::default(),
                    cache: None,
                });
                (e, pipe)
            })
            .collect();
        Some(FilterGpu { device, queue, layout, pipes, max_binding: al.max_storage_buffer_binding_size as u64 })
    }

    fn buffer(&self, size: u64) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size.max(16),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn floats(&self, v: &[f32]) -> wgpu::Buffer {
        let pad = [0f32; 4];
        self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(if v.is_empty() { &pad[..] } else { v }),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        })
    }

    /// One pass of `entry` over `threads` invocations.
    #[allow(clippy::too_many_arguments)]
    fn pass(&self, enc: &mut wgpu::CommandEncoder, entry: &str, p: P, threads: u32, src: &wgpu::Buffer, dst: &wgpu::Buffer, k: &wgpu::Buffer, orig: &wgpu::Buffer) {
        let u = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: None, contents: bytemuck::bytes_of(&p), usage: wgpu::BufferUsages::UNIFORM });
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: u.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: src.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: dst.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: k.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: orig.as_entire_binding() },
            ],
        });
        let mut pass = enc.begin_compute_pass(&Default::default());
        pass.set_pipeline(&self.pipes[entry]);
        pass.set_bind_group(0, &bind, &[]);
        let groups = threads.div_ceil(64);
        let rows = (threads as u64).div_ceil(ROW as u64) as u32;
        pass.dispatch_workgroups(groups.min(65535), rows.max(1), 1);
    }

    fn read(&self, enc: wgpu::CommandEncoder, buf: &wgpu::Buffer, out: &mut [f32]) {
        let mut enc = enc;
        let size = (out.len() * 4) as u64;
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        enc.copy_buffer_to_buffer(buf, 0, &staging, 0, size);
        self.queue.submit([enc.finish()]);
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::Maintain::Wait);
        out.copy_from_slice(bytemuck::cast_slice(&slice.get_mapped_range()));
        staging.unmap();
    }

    fn fits(&self, data: &[f32]) -> bool {
        (data.len() * 4) as u64 <= self.max_binding
    }
}

impl Accel for FilterGpu {
    fn blur(&self, data: &mut [f32], n: usize, w: usize, h: usize, plan: &Blur, post: Post) -> bool {
        if !self.fits(data) {
            return false;
        }
        let size = (data.len() * 4) as u64;
        let orig = self.floats(data);
        let (a, b) = (self.buffer(size), self.buffer(size));
        let base = P { w: w as u32, h: h as u32, n: n as u32, r: 0, mode: 0, count: 0, amount: 0.0, pad: 0 };
        let all = data.len() as u32;
        let mut enc = self.device.create_command_encoder(&Default::default());
        let none = self.floats(&[]);
        match plan {
            Blur::Kernel(k) => {
                let kb = self.floats(k);
                let p = P { r: (k.len() / 2) as u32, ..base };
                self.pass(&mut enc, "kernel_rows", p, all, &orig, &a, &kb, &none);
                self.pass(&mut enc, "kernel_cols", p, all, &a, &b, &kb, &none);
            }
            Blur::Boxes(rs) => {
                for (i, &r) in rs.iter().enumerate() {
                    let p = P { r: r as u32, ..base };
                    self.pass(&mut enc, "box_rows", p, (h * n) as u32, if i == 0 { &orig } else { &b }, &a, &none, &none);
                    self.pass(&mut enc, "box_cols", p, (w * n) as u32, &a, &b, &none, &none);
                }
            }
        }
        let result = match post {
            Post::None => &b,
            Post::Sharpen(k) => {
                self.pass(&mut enc, "post", P { mode: 1, amount: k, ..base }, all, &b, &a, &none, &orig);
                &a
            }
            Post::Highpass => {
                self.pass(&mut enc, "post", P { mode: 2, ..base }, all, &b, &a, &none, &orig);
                &a
            }
        };
        self.read(enc, result, data);
        true
    }

    fn directional(&self, data: &mut [f32], n: usize, w: usize, h: usize, taps: &[Tap]) -> bool {
        if !self.fits(data) {
            return false;
        }
        let k: Vec<f32> = taps.iter().flat_map(|t| [f32::from_bits(t.ix), f32::from_bits(t.iy), t.w[0], t.w[1], t.w[2], t.w[3]]).collect();
        let (src, kb, none) = (self.floats(data), self.floats(&k), self.floats(&[]));
        let out = self.buffer((data.len() * 4) as u64);
        let p = P { w: w as u32, h: h as u32, n: n as u32, r: 0, mode: 0, count: taps.len() as u32, amount: 0.0, pad: 0 };
        let mut enc = self.device.create_command_encoder(&Default::default());
        self.pass(&mut enc, "directional", p, data.len() as u32, &src, &out, &kb, &none);
        self.read(enc, &out, data);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shard_compose::native;

    fn noise(len: usize) -> Vec<f32> {
        let mut s = 0x9e37_79b9u32;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 8) as f32 / (1u32 << 24) as f32
            })
            .collect()
    }

    /// Every spatial filter on the GPU against the CPU reference (`SHARD_NATIVE_CPU=1` path), colour and grey.
    #[test]
    fn gpu_filters_match_cpu() {
        let Some(gpu) = FilterGpu::new() else { return };
        let (w, h) = (320usize, 192usize);
        for n in [1usize, 3] {
            let src = noise(w * h * n);
            let mut cases: Vec<(&str, f32, Option<f32>)> = vec![("blur", 1.0, None), ("blur", 20.0, None), ("sharpen", 1.5, None), ("highpass", 12.0, None)];
            cases.push(("directional_blur", 9.0, Some(30.0)));
            for (id, radius, angle) in cases {
                let mut p = native::procedural(id).unwrap();
                p.tweaks.insert("radius".into(), shard_model::Tweak::Float(radius));
                if let Some(a) = angle {
                    p.tweaks.insert("angle".into(), shard_model::Tweak::Float(a));
                }
                let texels = radius * w as f32 / 1024.0;
                let mut ours = src.clone();
                let done = match id {
                    "directional_blur" => gpu.directional(&mut ours, n, w, h, &native::taps(w, h, texels, angle.unwrap().to_radians()).unwrap()),
                    "blur" => gpu.blur(&mut ours, n, w, h, &native::blur_plan(texels / 2.0).unwrap(), Post::None),
                    "sharpen" => gpu.blur(&mut ours, n, w, h, &native::blur_plan(texels.max(0.25)).unwrap(), Post::Sharpen(0.5)),
                    _ => gpu.blur(&mut ours, n, w, h, &native::blur_plan(texels.max(0.25)).unwrap(), Post::Highpass),
                };
                assert!(done);
                let mut cpu = src.clone();
                native::apply(&p, &mut cpu, n, w as u32, h as u32).unwrap();
                let max = ours.iter().zip(&cpu).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
                assert!(max < 2e-5, "{id} r={radius} n={n}: max difference {max}");
            }
        }
    }

    /// `cargo test --release -p shard-gpu gpu_filter_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn gpu_filter_timing() {
        let Some(gpu) = FilterGpu::new() else { return };
        let side = 2048usize;
        for n in [1usize, 3] {
            let src = noise(side * side * n);
            for (label, sigma) in [("kernel sigma 2", 2.0f32), ("boxes sigma 8", 8.0), ("boxes sigma 64", 64.0)] {
                let mut d = src.clone();
                gpu.blur(&mut d, n, side, side, &native::blur_plan(sigma).unwrap(), Post::None);
                let t = std::time::Instant::now();
                gpu.blur(&mut d, n, side, side, &native::blur_plan(sigma).unwrap(), Post::None);
                eprintln!("blur {label} n={n}: {:?}", t.elapsed());
            }
            let taps = native::taps(side, side, 16.0, 0.5).unwrap();
            let mut d = src.clone();
            let t = std::time::Instant::now();
            gpu.directional(&mut d, n, side, side, &taps);
            eprintln!("directional 16 n={n}: {:?}", t.elapsed());
        }
    }
}
