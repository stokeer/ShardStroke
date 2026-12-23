//! Mesh curvature from the surface alone. The baker library weighs the shaded normals, which rounds off the facet
//! edges and doubled chamfer lines the reference software shows; here short rays leave every sample along both
//! sides of the geometric surface: what the outer ones hit makes it concave, what the inner ones hit convex.

use std::sync::atomic::Ordering::Relaxed;

use rayon::prelude::*;
use shard_compose::Image;
use texturecraft_bake::tracing::{CpuTracer, Hemisphere, Query, Ray, RayScene, TraceMesh, Tracer};
use texturecraft_bake::{BakeError, BakeRequest, Progress};
use texturecraft_core::{BakeSettings, BakedMap, SelfOcclusion, ThicknessNormalization};
use texturecraft_geom::glam::Vec3;
use texturecraft_geom::Hit;

// measured against the reference bakes of four projects (docs/CHANGELOG.md, 130)
const REACH: f32 = 3.0;
const POWER: f32 = 1.15;
const LIMIT: f32 = 0.37;
/// Keeps a sample away from the thickness map's 1.0, the value of texels outside the islands.
const HALF: f32 = 0.5;
const CHUNK: usize = 1 << 15;

struct Curvature<'t> {
    inner: &'t dyn Tracer,
    rays: usize,
    radius: f32,
    epsilon: f32,
    same_part: bool,
}

struct Scene<'a> {
    inner: Box<dyn RayScene + 'a>,
    offsets: Vec<(Vec3, bool)>,
    radius: f32,
    epsilon: f32,
    same_part: bool,
}

impl Tracer for Curvature<'_> {
    fn name(&self) -> String {
        self.inner.name()
    }

    fn scene<'a>(&'a self, meshes: &[TraceMesh<'a>]) -> Result<Box<dyn RayScene + 'a>, BakeError> {
        let pairs = self.rays.div_ceil(2).max(1);
        let offsets = (0..pairs * 2)
            .map(|j| {
                let height = ((j / 2) as f32 + 0.5) / pairs as f32;
                let (z, turn) = (height * height, (j / 2) as f32 * 2.399963);
                let r = (1.0 - z * z).sqrt();
                let out = j % 2 == 0;
                (Vec3::new(r * turn.cos(), r * turn.sin(), if out { z } else { -z }), out)
            })
            .collect();
        Ok(Box::new(Scene { inner: self.inner.scene(meshes)?, offsets, radius: self.radius, epsilon: self.epsilon, same_part: self.same_part }))
    }
}

impl RayScene for Scene<'_> {
    fn closest(&mut self, mesh: usize, rays: &[Ray], ignore_backface: bool) -> Result<Vec<Option<Hit>>, BakeError> {
        self.inner.closest(mesh, rays, ignore_backface)
    }

    fn hemispheres(&mut self, passes: &[Hemisphere], queries: &[Query]) -> Result<Vec<Vec<[f32; 4]>>, BakeError> {
        let (offsets, radius, epsilon, same_part) = (&self.offsets, self.radius, self.epsilon, self.same_part);
        let n = offsets.len();
        let mut values = vec![[0.0f32; 4]; queries.len()];
        for mesh in [0u32, 1] {
            let chosen: Vec<usize> = (0..queries.len()).filter(|i| queries[*i].mesh == mesh).collect();
            for chunk in chosen.chunks((CHUNK * 32 / n).max(1)) {
                let rays: Vec<Ray> = chunk
                    .par_iter()
                    .flat_map_iter(|i| {
                        let q = &queries[*i];
                        let (t, b) = q.geo.any_orthonormal_pair();
                        let key = if same_part { q.key } else { texturecraft_bake::tracing::ANY };
                        offsets.iter().map(move |(d, out)| Ray {
                            origin: q.pos + q.geo * if *out { epsilon } else { -epsilon },
                            max_distance: radius,
                            direction: (t * d.x + b * d.y + q.geo * d.z).normalize(),
                            key,
                        })
                    })
                    .collect();
                let hits = self.inner.closest(mesh as usize, &rays, false)?;
                for (i, hits) in chunk.iter().zip(hits.chunks_exact(n)) {
                    let sum: f32 = hits
                        .iter()
                        .zip(offsets)
                        .filter_map(|(h, (_, out))| h.as_ref().map(|h| (1.0 - h.t / radius).max(0.0) * if *out { -1.0 } else { 1.0 }))
                        .sum();
                    values[*i][0] = sum / n as f32 * HALF;
                }
            }
        }
        Ok(vec![values; passes.len()])
    }
}

/// Bake the curvature map `req` asks for: samples, cage and padding are the library's (as its thickness pass).
pub fn bake(req: &BakeRequest, tracer: &dyn Tracer, progress: &Progress) -> Result<(Image, String), BakeError> {
    let k = req.settings.maps.curvature.parameters.mesh;
    let (lo, hi) = req.mesh.bounds();
    let scale = (hi - lo).max_element().max(1e-6);
    let mut settings: BakeSettings = req.settings.clone();
    settings.maps.select([BakedMap::Thickness]);
    settings.maps.thickness.parameters.normalization = ThicknessNormalization::None;
    let run = |inner: &dyn Tracer| {
        let own = Curvature {
            inner,
            rays: k.rays as usize,
            radius: REACH * k.sampling_radius * if k.relative_to_bounding_box { scale } else { 1.0 },
            epsilon: scale * 2e-6,
            same_part: k.self_intersection == SelfOcclusion::SameMeshName,
        };
        texturecraft_bake::bake_on(&BakeRequest { settings: &settings, ..*req }, progress, &own)
    };
    let mut out = run(tracer)?;
    // on an error the library starts over on its own CPU tracer, which would leave the plain thickness here
    if out.tracer.starts_with("CPU (") {
        out = run(&CpuTracer)?;
    }
    let mut data = out.maps.remove(&BakedMap::Thickness).unwrap_or_default();
    let top = data.par_iter().filter(|v| **v < 1.0).map(|v| v.abs()).reduce(|| 0.0, f32::max);
    data.par_iter_mut().for_each(|v| {
        *v = if *v >= 1.0 {
            0.5
        } else if k.auto_tonemapping {
            let x = (v.abs() / top.max(1e-6)).powf(POWER) * v.signum();
            (x / LIMIT).tanh() * LIMIT + 0.5
        } else {
            ((*v / HALF - k.value_min) / (k.value_max - k.value_min)).clamp(0.0, 1.0)
        }
    });
    Ok((Image { w: out.resolution, h: out.height, n: 1, data }, out.tracer.to_string()))
}

/// Run `parts` one after the other on one progress bar.
pub fn in_parts<T>(progress: &Progress, parts: u32, mut f: impl FnMut(u32, &Progress) -> T) -> Vec<T> {
    if parts == 1 {
        return vec![f(0, progress)];
    }
    (0..parts)
        .map(|i| {
            let (part, ended) = (Progress::new(), std::sync::atomic::AtomicBool::new(false));
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !ended.load(Relaxed) {
                        if progress.cancel.load(Relaxed) {
                            part.cancel();
                        }
                        progress.done.store((i * 10_000 + part.done.load(Relaxed).min(10_000)) / parts, Relaxed);
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                });
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i, &part)));
                ended.store(true, Relaxed);
                r.unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
        })
        .collect()
}
