//! Mesh-map baking through TextureCraft's clean-room baker (`texturecraft-bake`, MIT OR Apache-2.0).

use std::collections::BTreeMap;
use std::sync::Arc;

use rayon::prelude::*;
use shard_compose::Image;
use texturecraft_bake::{BakeRequest, Progress};
use texturecraft_core::{BakeResolution, BakeSettings, BakedMap, PositionNormalizationScale};
use texturecraft_geom::glam::{Vec2, Vec3};
use texturecraft_geom::{BaseColor, Bvh, SubMesh};

pub use texturecraft_bake::Progress as BakeProgress;
pub use texturecraft_core::BakedMap as Map;
pub use texturecraft_core::BakeAntialiasing as Antialiasing;
pub use texturecraft_bake::BakePaintMap as PaintMap;
pub use texturecraft_core as types;
pub use texturecraft_geom::glam as geom_math;
pub use texturecraft_core::{SkewCorrectionMethod, SkewSettings};

/// One texture set of a bake session: its enabled bakers and what was painted for it (0..1 over its UV atlas, laid
/// out like the baked maps).
#[derive(Clone, Debug, Default)]
pub struct SetBake {
    pub set: usize,
    pub maps: Vec<BakedMap>,
    pub skew: Option<Arc<PaintMap>>,
    pub skew_settings: SkewSettings,
    /// Share of the cage distances kept at every texel.
    pub cage_paint: Option<Arc<PaintMap>>,
    /// The set's own bake settings (None: the baker's defaults).
    pub settings: Option<BakeSettings>,
}
pub use texturecraft_core::BakeSettings as Settings;

impl SetBake {
    pub fn paint(&self) -> Paint<'_> {
        Paint { skew: self.skew.as_deref().map(|m| (m, self.skew_settings)), cage: self.cage_paint.as_deref() }
    }
}

/// The maps painted over a texture set for its bake.
#[derive(Clone, Copy, Default)]
pub struct Paint<'a> {
    pub skew: Option<(&'a PaintMap, SkewSettings)>,
    pub cage: Option<&'a PaintMap>,
}

/// Resource prefix of a baked map written by [`bake_to_files`] (raw 16-bit PNG, no color conversion).
pub const BAKED: &str = "baked:";

/// One GPU tracer for the process: its device is created on the first bake; without an adapter the baker
/// falls back to the CPU.
fn gpu_tracer() -> &'static texturecraft_render::gpu_bake::GpuBaker {
    static G: std::sync::OnceLock<texturecraft_render::gpu_bake::GpuBaker> = std::sync::OnceLock::new();
    G.get_or_init(texturecraft_render::gpu_bake::GpuBaker::new)
}

/// The mesh in the baker's form, with the triangles of the texture sets in `sets` only. With the low-poly mesh
/// standing in for the high-poly one, the reference's occluders are the sets baked in the same session: a vehicle's
/// hull slots were baked together (Hull_Slot_01 AO 0.05 alone, 0.78 with the other hull slots) and its turrets
/// alone (the hull around a turret turned its AO black).
pub fn to_geom(mesh: &crate::mesh::Mesh, sets: &[usize]) -> texturecraft_geom::Mesh {
    let v = &mesh.vertices;
    let mut indices = Vec::with_capacity(mesh.indices.len());
    let mut submeshes = Vec::new();
    let keep = |t: usize, set: usize| mesh.tri_mat.get(t).copied().unwrap_or(0) as usize == set && sets.contains(&set);
    // where mirrored halves share UV islands the reference keeps the first triangle and the baker the last; runs of
    // one source object become one submesh named after it (the high-poly match keys on these names)
    let reverse = std::env::var_os("SHARD_BAKE_FORWARD").is_none();
    let part_name = |t: usize, set: usize| -> String {
        mesh.tri_part.get(t).and_then(|p| mesh.part_names.get(*p as usize)).cloned().unwrap_or_else(|| mesh.set_names[set].clone())
    };
    for set in 0..mesh.set_count() {
        let mut order: Vec<usize> = (0..mesh.indices.len() / 3).filter(|t| keep(*t, set)).collect();
        if reverse {
            order.reverse();
        }
        let mut run: Option<(String, u32)> = None;
        for t in order {
            let name = part_name(t, set);
            if run.as_ref().is_none_or(|(n, _)| *n != name) {
                if let Some((n, start)) = run.take() {
                    submeshes.push(SubMesh { name: n, material: set, start, count: indices.len() as u32 - start });
                }
                run = Some((name, indices.len() as u32));
            }
            indices.extend_from_slice(&mesh.indices[3 * t..3 * t + 3]);
        }
        if let Some((n, start)) = run {
            submeshes.push(SubMesh { name: n, material: set, start, count: indices.len() as u32 - start });
        }
    }
    let mut g = texturecraft_geom::Mesh {
        positions: v.iter().map(|x| Vec3::from(x.pos)).collect(),
        normals: v.iter().map(|x| Vec3::from(x.normal)).collect(),
        uvs: v.iter().map(|x| Vec2::new(x.uv[0], 1.0 - x.uv[1])).collect(),
        indices,
        submeshes,
        materials: mesh.set_names.clone(),
        ..Default::default()
    };
    g.compute_tangents();
    g
}

/// The low-poly side of a bake session: the geometry of the sets baked together and its acceleration structure,
/// built once for all of them, with the cage that goes with it.
pub struct Session {
    geom: texturecraft_geom::Mesh,
    bvh: Bvh,
    base: Vec<Option<Arc<BaseColor>>>,
    cage: Option<texturecraft_geom::Mesh>,
}

/// The maps of one texture set and what traced them.
pub struct Baked {
    pub maps: BTreeMap<BakedMap, Image>,
    pub tracer: String,
}

/// What the viewport draws of a texture set's bake: the cage, the high poly with what the rays miss, the hard edges
/// without a UV seam and the parts paired by name.
pub struct Shapes {
    pub shell: texturecraft_bake::CageShell,
    pub reach: texturecraft_bake::HighPolyReach,
    pub pairs: Vec<texturecraft_bake::NamePair>,
}

impl Session {
    /// `cage`: a cage mesh in the low poly's frame (see [`HighPolyScene::load_cage`]).
    pub fn new(mesh: &crate::mesh::Mesh, sets: &[usize], cage: Option<&texturecraft_geom::Mesh>) -> Result<Session, String> {
        let geom = to_geom(mesh, sets);
        let bvh = Bvh::new(&geom);
        let base = vec![None; geom.materials.len()];
        let cage = cage.map(|c| match_cage(&geom, c)).transpose()?;
        Ok(Session { geom, bvh, base, cage })
    }

    fn request<'a>(&'a self, set: usize, settings: &'a BakeSettings, high: Option<&'a HighPolyScene>, paint: Paint<'a>) -> BakeRequest<'a> {
        let high = high.filter(|_| !settings.high_poly.use_low_as_high);
        BakeRequest {
            mesh: &self.geom,
            bvh: &self.bvh,
            material: set,
            low_base_color: &self.base,
            settings,
            high: high.map(|h| texturecraft_bake::HighPoly { file_ids: &h.file_ids, mesh: &h.mesh, bvh: &h.bvh, base_color: &h.base }),
            cage: self.cage.as_ref(),
            skew: paint.skew.map(|s| s.0),
            cage_paint: paint.cage,
            tiles: (1, 1),
        }
    }

    /// Bake `maps` of texture set `set` at `size` texels (its width; the height keeps the settings' proportion).
    #[allow(clippy::too_many_arguments)]
    pub fn bake(
        &self,
        set: usize,
        size: u32,
        maps: &[BakedMap],
        base: Option<&BakeSettings>,
        high: Option<&HighPolyScene>,
        paint: Paint,
        progress: &Progress,
    ) -> Result<Baked, String> {
        let mut settings = base.cloned().unwrap_or_default();
        let resolution = |n: u32| BakeResolution::from_pixels(n).ok_or_else(|| format!("unsupported bake size {n}"));
        if let Some(h) = settings.common.resolution_height {
            let h = (h.pixels() as u64 * size as u64 / settings.common.resolution.pixels() as u64) as u32;
            settings.common.resolution_height = Some(resolution(h)?);
        }
        settings.common.resolution = resolution(size)?;
        settings.maps.position.parameters.scale = PositionNormalizationScale::PerMaterial;
        if let Some((_, k)) = paint.skew {
            settings.skew = k;
        }
        let own_curvature = maps.contains(&BakedMap::Curvature)
            && settings.maps.curvature.parameters.method == texturecraft_core::CurvatureMethod::Mesh;
        let rest: Vec<BakedMap> = maps.iter().copied().filter(|m| !(own_curvature && *m == BakedMap::Curvature)).collect();
        settings.maps.select(rest.iter().copied());
        let req = self.request(set, &settings, high, paint);
        let tracer: &dyn texturecraft_bake::tracing::Tracer =
            if std::env::var_os("SHARD_BAKE_CPU").is_some() { &texturecraft_bake::tracing::CpuTracer } else { gpu_tracer() };
        let (mut out, mut curvature) = (None, None);
        let passes: Vec<bool> = [(own_curvature, true), (!rest.is_empty() || !own_curvature, false)].into_iter().filter(|p| p.0).map(|p| p.1).collect();
        crate::curvature::in_parts(progress, passes.len() as u32, |i, progress| {
            if passes[i as usize] {
                curvature = Some(crate::curvature::bake(&req, tracer, progress)?);
            } else {
                out = Some(texturecraft_bake::bake_on(&req, progress, tracer)?);
            }
            Ok(())
        })
        .into_iter()
        .collect::<Result<(), texturecraft_bake::BakeError>>()
        .map_err(|e| e.to_string())?;
        let used = out.as_ref().map(|o| o.tracer.to_string()).or(curvature.as_ref().map(|c| c.1.clone())).unwrap_or_default();
        if std::env::var_os("SHARD_TRACE_BAKE").is_some() {
            eprintln!("[bake] {} on {}", self.geom.materials[set], used);
        }
        let maps = out
            .into_iter()
            .flat_map(|o| o.maps.into_iter().map(move |(m, data)| (m, data, o.resolution, o.height)))
            .map(|(m, mut data, w, h)| {
                let n = data.len() / (w * h) as usize;
                // the baker's UVs run v down and ours v up: its tangent-space green comes out the other way round
                if matches!(m, BakedMap::Normal | BakedMap::BentNormal) && n >= 3 {
                    data.chunks_exact_mut(n).for_each(|px| px[1] = 1.0 - px[1]);
                }
                (m, Image { w, h, n, data })
            })
            .chain(curvature.map(|c| (BakedMap::Curvature, c.0)))
            .collect();
        Ok(Baked { maps, tracer: used })
    }

    /// The shapes of texture set `set`'s bake, from the ray starts the bake itself uses. The distances of
    /// `settings` do not enter: [`Shapes`] is evaluated at any distance.
    pub fn shapes(&self, set: usize, settings: &BakeSettings, high: Option<&HighPolyScene>, paint: Paint) -> Result<Shapes, String> {
        let mut settings = settings.clone();
        if let Some((_, k)) = paint.skew {
            settings.skew = k;
        }
        let mut req = self.request(set, &settings, high, paint);
        let shell = texturecraft_bake::CageShell::new(&req).map_err(|e| e.to_string())?;
        let used = req.high.is_some();
        if let (true, Some(h)) = (used, high) {
            req.high = Some(texturecraft_bake::HighPoly { file_ids: &h.file_ids, mesh: h.welded(), bvh: &h.bvh, base_color: &h.base });
        }
        let reach = texturecraft_bake::HighPolyReach::new(&req).map_err(|e| e.to_string())?;
        let pairs = high.filter(|_| used).map(|h| texturecraft_bake::NamePair::list(&self.geom, set, &h.mesh, &settings.high_poly)).unwrap_or_default();
        Ok(Shapes { shell, reach, pairs })
    }
}

impl Shapes {
    /// Share of the set's high-poly vertices the rays miss at these cage distances.
    pub fn missed(&self, frontal: f32, rear: f32) -> Option<f32> {
        let seen: Vec<bool> = (0..self.reach.vertices.len()).into_par_iter().filter_map(|v| self.reach.missed(v, frontal, rear)).collect();
        (!seen.is_empty()).then(|| seen.iter().filter(|m| **m).count() as f32 / seen.len() as f32)
    }

    /// Auto cage: the smallest frontal and rear distances that reach the high poly, from the vertices a ray may hit
    /// at all. The last thousandth of the vertices is left out (hidden or stray parts would open the cage for
    /// everything else) and 5% is added.
    pub fn auto_distances(&self) -> Option<(f32, f32)> {
        let along: Vec<f32> = self
            .reach
            .vertices
            .par_iter()
            .flatten()
            .filter(|v| v.name_matches)
            .filter_map(|v| match v.start {
                texturecraft_bake::RayStart::Distance { up, .. } if !self.reach.ignore_backface || v.high_facing.dot(up) >= 0.0 => Some((v.high_position - v.low_position).dot(up)),
                _ => None,
            })
            .collect();
        if along.is_empty() {
            return None;
        }
        let side = |sign: f32| {
            let mut d: Vec<f32> = along.iter().map(|a| (a * sign).max(0.0)).collect();
            let k = ((d.len() - 1) as f32 * 0.999) as usize;
            *d.select_nth_unstable_by(k, f32::total_cmp).1 * 1.05 / self.reach.cage_units.max(1e-12)
        };
        Some((side(1.0).max(1e-5), side(-1.0).max(1e-5)))
    }
}

/// `cage` as the baker wants it: one triangle per triangle of `low`, corner by corner. A cage is the low poly pushed
/// out, so its triangles are found by their UVs, the nearest one where islands overlap; files order and split
/// their parts differently from the project's scene, so the order tells nothing.
fn match_cage(low: &texturecraft_geom::Mesh, cage: &texturecraft_geom::Mesh) -> Result<texturecraft_geom::Mesh, String> {
    const CELLS: f32 = 1024.0;
    const UV_TOLERANCE: f32 = 1e-4;
    const TURNS: [[usize; 3]; 6] = [[0, 1, 2], [1, 2, 0], [2, 0, 1], [0, 2, 1], [2, 1, 0], [1, 0, 2]];
    // inside their UV tile: the low poly's tiles may have become texture sets
    let corners = |m: &texturecraft_geom::Mesh, t: usize| -> [(Vec2, Vec3); 3] {
        let c = [0, 1, 2].map(|k| m.indices[3 * t + k] as usize).map(|i| (m.uvs[i], m.positions[i]));
        let tile = ((c[0].0 + c[1].0 + c[2].0) / 3.0).floor();
        c.map(|(uv, p)| (uv - tile, p))
    };
    let cell = |c: &[(Vec2, Vec3); 3]| {
        let q = (c[0].0 + c[1].0 + c[2].0) / 3.0 * CELLS;
        (q.x.floor() as i32, q.y.floor() as i32)
    };
    let mut grid: std::collections::HashMap<(i32, i32), Vec<u32>> = std::collections::HashMap::new();
    for t in 0..cage.triangle_count() {
        grid.entry(cell(&corners(cage, t))).or_default().push(t as u32);
    }
    let found: Vec<Option<[Vec3; 3]>> = (0..low.triangle_count())
        .into_par_iter()
        .map(|t| {
            let l = corners(low, t);
            let (cx, cy) = cell(&l);
            let mut best: Option<(f32, [Vec3; 3])> = None;
            for c in (-1..=1).flat_map(|y| (-1..=1).map(move |x| (cx + x, cy + y))).filter_map(|k| grid.get(&k)).flatten() {
                let g = corners(cage, *c as usize);
                for turn in TURNS {
                    if (0..3).any(|k| (l[k].0 - g[turn[k]].0).abs().max_element() > UV_TOLERANCE) {
                        continue;
                    }
                    let p = turn.map(|k| g[k].1);
                    let d: f32 = (0..3).map(|k| (p[k] - l[k].1).length()).sum();
                    if best.as_ref().is_none_or(|b| d < b.0) {
                        best = Some((d, p));
                    }
                }
            }
            best.map(|b| b.1)
        })
        .collect();
    let lost = found.iter().filter(|f| f.is_none()).count();
    if lost > 0 {
        return Err(format!("cage: {lost} of {} low poly triangles have no counterpart (a cage needs the low poly's triangles and UVs)", found.len()));
    }
    let positions: Vec<Vec3> = found.into_iter().flatten().flatten().collect();
    let n = positions.len();
    Ok(texturecraft_geom::Mesh {
        positions,
        normals: vec![Vec3::Y; n],
        tangents: vec![texturecraft_geom::glam::Vec4::new(1.0, 0.0, 0.0, 1.0); n],
        uvs: vec![Vec2::ZERO; n],
        indices: (0..n as u32).collect(),
        ..Default::default()
    })
}

/// Bake the enabled maps of one texture set from its low-poly mesh at `size` texels; the sets in `with` (baked in
/// the same session) occlude it too.
#[allow(clippy::too_many_arguments)]
pub fn bake_set(
    mesh: &crate::mesh::Mesh,
    set: usize,
    with: &[usize],
    size: u32,
    maps: &[BakedMap],
    base: Option<&BakeSettings>,
    high: Option<&HighPolyScene>,
    paint: Paint,
    progress: &Progress,
) -> Result<BTreeMap<BakedMap, Image>, String> {
    let sets: Vec<usize> = std::iter::once(set).chain(with.iter().copied()).collect();
    Ok(Session::new(mesh, &sets, None)?.bake(set, size, maps, base, high, paint, progress)?.maps)
}

/// The bake settings a project was baked with (`baking/baking.ini`), over every tweak list of the file. Values the
/// file does not carry keep the baker's defaults.
pub fn project_settings(path: &std::path::Path) -> Option<BakeSettings> {
    project_settings_for(path, None)
}

/// The tweak lists a texture set's material points at (`commonParameters`, `detailParameters` and each baker's
/// `parameters` hold their `uid`).
fn material_lists(ini: &serde_json::Value, material_uid: u64) -> Option<std::collections::HashSet<u64>> {
    let m = ini.get("materials")?.as_array()?.iter().find(|m| m.get("materialUID").and_then(|v| v.as_u64()) == Some(material_uid))?;
    let uid = |v: &serde_json::Value| -> Option<u64> {
        let h = v.as_str()?.strip_prefix("raw:")?;
        let b: Vec<u8> = (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect::<Option<_>>()?;
        Some(u64::from_le_bytes(b.get(..8)?.try_into().ok()?))
    };
    let mp = m.get("materialParameters")?;
    let mut out: std::collections::HashSet<u64> = [mp.get("commonParameters"), mp.get("detailParameters")].into_iter().flatten().filter_map(uid).collect();
    out.extend(m.get("definitions").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|d| uid(d.get("parameters")?)));
    Some(out)
}

/// The bake settings of texture set `set` (its material's own tweak lists; every list when `set` is None or the
/// file does not tie the set to a material).
pub fn project_settings_for(path: &std::path::Path, set: Option<&str>) -> Option<BakeSettings> {
    use serde_json::Value;
    use texturecraft_core::{AmbientOcclusionAttenuation, BackfaceMode, BakeAntialiasing, PositionAxis, PositionMode, RayDistribution, RaySettings, SelfOcclusion};
    let mut c = shard_formats::Container::open(path).ok()?;
    let ini = c.decode("baking/baking.ini").ok()?.to_json();
    let raw = |v: &Value| -> Option<Vec<u8>> {
        let h = v.as_str()?.strip_prefix("raw:")?;
        (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect()
    };
    let int = |v: &Value| -> Option<i64> {
        let b = raw(v)?;
        Some(i32::from_le_bytes(b.get(..4)?.try_into().ok()?) as i64)
    };
    let only = set.and_then(|name| {
        let stacks = shard_model::import::import_project_stacks(path).ok()?;
        material_lists(&ini, stacks.iter().find(|s| s.name == name)?.material_uid)
    });
    let mut s = BakeSettings::default();
    for list in ini.get("tweakLists")?.as_array()? {
        if let Some(only) = &only {
            if !list.get("uid").and_then(Value::as_u64).is_some_and(|u| only.contains(&u)) {
                continue;
            }
        }
        // older projects name the bakers after their classes
        let baker = match list.get("bakerId").and_then(Value::as_str).unwrap_or("").trim_start_matches("GLMapBakerManager.") {
            "AOFromDetail" => "AmbientOcclusion",
            "Curvature1FromDetail" => "Curvature",
            "ThicknessFromDetail" => "Thickness",
            "HeightFromDetail" => "Height",
            "BentNormalsFromDetail" => "BentNormals",
            "ColorFromDetail" => "Color",
            other => other,
        };
        let tweaks: std::collections::HashMap<&str, &Value> = list
            .get("tweaks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t.get("identifier")?.as_str()?, t.get("value")?)))
            .collect();
        let f = |k: &str| tweaks.get(k).and_then(|v| v.as_f64()).map(|x| x as f32);
        let b = |k: &str| tweaks.get(k).and_then(|v| v.as_bool());
        let i = |k: &str| tweaks.get(k).and_then(|v| int(v));
        let rays = |r: &mut RaySettings| {
            if let Some(n) = i("Detail.SecondaryCommon.NbSecondary") {
                r.rays = n.max(1) as u32;
            }
            if let Some(x) = f("Detail.SecondaryCommon.MinDistance") {
                r.min_distance = x;
            }
            if let Some(x) = f("Detail.SecondaryCommon.MaxDistance") {
                r.max_distance = x;
            }
            if let Some(x) = b("Detail.SecondaryCommon.MaxDistanceRelativeScale") {
                r.relative_to_bounding_box = x;
            }
            if let Some(x) = f("Detail.SecondaryCommon.Spread") {
                r.spread = x;
            }
            if let Some(x) = i("Detail.SecondaryCommon.Distribution") {
                r.distribution = if x == 0 { RayDistribution::Uniform } else { RayDistribution::Cosine };
            }
        };
        let filter = |x: Option<i64>| if x == Some(1) { SelfOcclusion::SameMeshName } else { SelfOcclusion::Always };
        let backface = |x: Option<i64>| match x {
            Some(1) => BackfaceMode::Always,
            Some(2) => BackfaceMode::ByMeshName,
            _ => BackfaceMode::Never,
        };
        match baker {
            "BakingTweakList.common_parameters" => {
                // two exponents: width and height
                if let Some(x) = tweaks.get("Common.OutputSize").and_then(|v| raw(v)).filter(|r| r.len() >= 8 && r[0] < 16 && r[4] < 16) {
                    if let (Some(w), Some(h)) = (BakeResolution::from_pixels(1 << x[0]), BakeResolution::from_pixels(1 << x[4])) {
                        s.common.resolution = w;
                        s.common.resolution_height = (h != w).then_some(h);
                    }
                }
                if let Some(x) = i("Common.DilationWidth") {
                    s.common.dilation = x.max(0) as u32;
                }
                if let Some(x) = b("Common.ApplyDiffusion") {
                    s.common.apply_diffusion = x;
                }
            }
            "BakingTweakList.detail_parameters" => {
                if let Some(x) = i("Detail.SubSampling") {
                    s.common.antialiasing = BakeAntialiasing::ALL.get(x.clamp(0, 3) as usize).copied().unwrap_or_default();
                }
                if let Some(x) = b("Detail.LowAsHigh") {
                    s.high_poly.use_low_as_high = x;
                }
                if let Some(x) = i("Detail.SkewFaceBehavior") {
                    s.skew.method = if x == 1 { SkewCorrectionMethod::FaceNormalsBased } else { SkewCorrectionMethod::MeshNormalsBased };
                }
                if let Some(x) = b("Detail.IgnoreBackface") {
                    s.high_poly.ignore_backface = x;
                }
                if let Some(x) = i("Detail.FilterMethod") {
                    s.high_poly.match_mode = if x == 1 { texturecraft_core::MeshMatchMode::ByMeshName } else { texturecraft_core::MeshMatchMode::Always };
                }
                let text = |k: &str| tweaks.get(k).and_then(|v| v.as_str()).filter(|t| !t.is_empty() && !t.starts_with("raw:")).map(str::to_string);
                if let Some(x) = text("Detail.LowpolySuffix") {
                    s.high_poly.low_suffix = x;
                }
                if let Some(x) = text("Detail.HipolySuffix") {
                    s.high_poly.high_suffix = x;
                }
                if let Some(x) = text("Detail.BackfaceCullingSuffix") {
                    s.high_poly.ignore_backface_suffix = x;
                }
                if tweaks.get("Detail.CageMesh").and_then(|v| tweak_file(v)).is_some() && i("Detail.CageMode") == Some(0) {
                    s.cage.kind = texturecraft_core::CageType::CustomFile;
                }
                if let Some(x) = f("Detail.MaxHeight") {
                    s.cage.max_frontal = x;
                }
                if let Some(x) = f("Detail.MaxDepth") {
                    s.cage.max_rear = x;
                }
                if let Some(x) = b("Detail.RelativeScale") {
                    s.cage.relative_to_bounding_box = x;
                }
                if let Some(x) = b("Detail.SmoothNormals") {
                    s.cage.average_normals = x;
                }
            }
            "AmbientOcclusion" => {
                let p = &mut s.maps.ao.parameters;
                rays(&mut p.rays);
                p.ignore_backface = backface(i("Detail.SecondaryCommon.IgnoreBackfaceSecondary"));
                p.self_occlusion = filter(i("Detail.SecondaryCommon.FilterMethodSecondary"));
                p.attenuation = match i("Detail.AO.Attenuation") {
                    Some(0) => AmbientOcclusionAttenuation::None,
                    Some(1) => AmbientOcclusionAttenuation::Smooth,
                    _ => AmbientOcclusionAttenuation::Linear,
                };
                if let Some(x) = b("Detail.AO.GroundPlane") {
                    p.ground_plane.enabled = x;
                }
                if let Some(x) = f("Detail.AO.GroundOffset") {
                    p.ground_plane.offset = x;
                }
            }
            "Curvature" => {
                let p = &mut s.maps.curvature.parameters.mesh;
                if let Some(n) = i("Detail.SecondaryCommon.NbSecondary") {
                    p.rays = n.max(1) as u32;
                }
                if let Some(x) = f("Detail.SecondaryCommon.SamplingRadius").or_else(|| f("Detail.Curvature1.SamplingRadius")) {
                    p.sampling_radius = x;
                }
                if let Some(x) = b("Detail.SecondaryCommon.MaxDistanceRelativeScale") {
                    p.relative_to_bounding_box = x;
                }
                p.self_intersection = filter(i("Detail.SecondaryCommon.FilterMethodSecondary"));
                if let Some(x) = b("Detail.Curvature1.AutoMinMax") {
                    p.auto_tonemapping = x;
                }
                if let (Some(lo), Some(hi)) = (f("Detail.Curvature1.TonemappingMin"), f("Detail.Curvature1.TonemappingMax")) {
                    (p.value_min, p.value_max) = (lo, hi);
                }
                if let Some(bounds) = tweaks.get("Detail.Curvature1.TonemappingBounds").and_then(|v| raw(v)).filter(|r| r.len() >= 8) {
                    p.value_min = f32::from_le_bytes(bounds[0..4].try_into().unwrap_or_default());
                    p.value_max = f32::from_le_bytes(bounds[4..8].try_into().unwrap_or_default());
                }
            }
            "Thickness" => {
                let p = &mut s.maps.thickness.parameters;
                rays(&mut p.rays);
                p.self_occlusion = filter(i("Detail.SecondaryCommon.FilterMethodSecondary"));
                use texturecraft_core::ThicknessNormalization as T;
                p.normalization = match i("Detail.Distance.MaximizeRange") {
                    Some(0) => T::RelativeToRayDistances,
                    Some(2) => T::None,
                    _ => T::RelativeToMinMax,
                };
            }
            "Height" => {
                let p = &mut s.maps.height.parameters;
                use texturecraft_core::HeightNormalization as H;
                p.normalization = match i("Detail.Distance.MaximizeRange") {
                    Some(0) => H::RelativeToRayDistances,
                    Some(2) => H::RelativeToMinMax,
                    Some(3) => H::Manual,
                    _ => H::RelativeToLowMesh,
                };
                if let Some(x) = f("Detail.Distance.Divisor").filter(|x| *x > 0.0) {
                    p.scaling_divisor = x;
                }
            }
            "Color" => {
                use texturecraft_core::{IdColorGenerator as G, IdColorSource as C};
                let p = &mut s.maps.id.parameters;
                p.source = match i("Detail.Color.ColorSource") {
                    Some(0) => C::VertexColor,
                    Some(2) => C::FileId,
                    Some(3) => C::MeshId,
                    Some(4) => C::Submesh,
                    _ => C::MaterialColor,
                };
                p.generator = match i("Detail.Color.ColorGenerator") {
                    Some(0) => G::Random,
                    Some(2) => G::Grayscale,
                    _ => G::HueShift,
                };
            }
            "BentNormals" => {
                let p = &mut s.maps.bent_normal.parameters;
                rays(&mut p.rays);
                p.ignore_backface = backface(i("Detail.SecondaryCommon.IgnoreBackfaceSecondary"));
                p.self_occlusion = filter(i("Detail.SecondaryCommon.FilterMethodSecondary"));
            }
            "Position" => {
                let p = &mut s.maps.position.parameters;
                p.axis = match (i("Position.Mode"), i("Position.Axis")) {
                    (Some(1), Some(0)) => PositionAxis::X,
                    (Some(1), Some(1)) => PositionAxis::Y,
                    (Some(1), Some(2)) => PositionAxis::Z,
                    _ => PositionAxis::All,
                };
                p.normalization = match i("Position.Normalization") {
                    Some(0) => PositionMode::BoundingBox,
                    Some(2) => PositionMode::None,
                    _ => PositionMode::BoundingSphere,
                };
            }
            _ => {}
        }
    }
    Some(s)
}

/// The file a tweak names (a `file:///` URL; paths outside ASCII are stored as `hex:` bytes).
fn tweak_file(v: &serde_json::Value) -> Option<std::path::PathBuf> {
    let text = v.as_str().filter(|u| !u.is_empty())?;
    let text = match text.strip_prefix("hex:") {
        Some(h) => {
            let bytes: Option<Vec<u8>> = (0..h.len() / 2).map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()).collect();
            String::from_utf8_lossy(&bytes?).into_owned()
        }
        None => text.to_string(),
    };
    let raw = text.strip_prefix("file:///").or_else(|| text.strip_prefix("file://")).unwrap_or(&text).as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut k = 0;
    while k < raw.len() {
        let coded = (raw[k] == b'%').then(|| raw.get(k + 1..k + 3)).flatten().and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        bytes.push(coded.unwrap_or(raw[k]));
        k += if coded.is_some() { 3 } else { 1 };
    }
    Some(std::path::PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

fn project_file(path: &std::path::Path, tweak: &str) -> Option<std::path::PathBuf> {
    let ini = shard_formats::Container::open(path).ok()?.decode("baking/baking.ini").ok()?.to_json();
    let tweaks = ini.get("tweakLists")?.as_array()?.iter().filter_map(|l| l.get("tweaks")?.as_array()).flatten();
    tweaks.filter(|t| t.get("identifier").and_then(|v| v.as_str()) == Some(tweak)).filter_map(|t| tweak_file(t.get("value")?)).last()
}

/// The high-poly scene a project was baked from (`Detail.HipolyMesh`), when it is set.
pub fn project_high_poly(path: &std::path::Path) -> Option<std::path::PathBuf> {
    project_file(path, "Detail.HipolyMesh")
}

/// The cage file of a project (`Detail.CageMesh`), when it is set.
pub fn project_cage(path: &std::path::Path) -> Option<std::path::PathBuf> {
    project_file(path, "Detail.CageMesh")
}

/// A loaded high-poly scene, placed in the project's frame, with its acceleration structure.
pub struct HighPolyScene {
    pub mesh: texturecraft_geom::Mesh,
    pub bvh: Bvh,
    file_ids: Vec<u32>,
    base: Vec<Option<Arc<BaseColor>>>,
    frame: Frame,
    welded: std::sync::OnceLock<texturecraft_geom::Mesh>,
}

/// From a mesh file's coordinates to the project's: `(p - from) * scale + to`.
#[derive(Clone, Copy)]
struct Frame {
    from: Vec3,
    scale: f32,
    to: Vec3,
}

impl Frame {
    /// Projects store their meshes normalized (centred, longest half-extent 1) while the files keep their own units.
    /// An imported low poly remembers the frame it came from; a project's does not, and there the high poly covers
    /// the same box as the low poly. The box also decides when the remembered frame is in other units.
    fn of(low: &crate::mesh::Mesh, high: &texturecraft_geom::Mesh) -> Frame {
        let (hl, hh) = high.bounds();
        let (ll, lh) = low.vertices.iter().map(|v| Vec3::from(v.pos)).fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), p| (lo.min(p), hi.max(p)));
        let ext = (hh - hl).max_element();
        let boxed = Frame { from: (hl + hh) * 0.5, scale: if ext > 0.0 { (lh - ll).max_element() / ext } else { 1.0 }, to: (ll + lh) * 0.5 };
        match low.source_frame {
            Some((c, r)) if (0.5..=2.0).contains(&(boxed.scale * r)) => Frame { from: Vec3::from(c), scale: 1.0 / r, to: Vec3::ZERO },
            _ => boxed,
        }
    }

    fn place(&self, mesh: &mut texturecraft_geom::Mesh) {
        mesh.positions.par_iter_mut().for_each(|p| *p = (*p - self.from) * self.scale + self.to);
    }
}

impl HighPolyScene {
    /// A cage file in the project's frame: it is modelled around the same scene as the high poly.
    pub fn load_cage(&self, path: &std::path::Path) -> Result<texturecraft_geom::Mesh, String> {
        let mut cage = crate::mesh_import::read_geom(path)?.0;
        self.frame.place(&mut cage);
        Ok(cage)
    }

    /// The scene with one vertex per point of every part (the files give one per corner), for display.
    pub fn welded(&self) -> &texturecraft_geom::Mesh {
        self.welded.get_or_init(|| {
            let mut out = texturecraft_geom::Mesh { submeshes: self.mesh.submeshes.clone(), materials: self.mesh.materials.clone(), ..Default::default() };
            out.indices = self.mesh.indices.clone();
            for part in &self.mesh.submeshes {
                let mut seen: std::collections::HashMap<[u32; 3], u32> = std::collections::HashMap::with_capacity(part.count as usize / 4);
                for i in &mut out.indices[part.start as usize..(part.start + part.count) as usize] {
                    let p = self.mesh.positions[*i as usize];
                    *i = *seen.entry(p.to_array().map(f32::to_bits)).or_insert_with(|| {
                        out.positions.push(p);
                        out.positions.len() as u32 - 1
                    });
                }
            }
            out
        })
    }
}

/// Load the high-poly files as one scene in the frame of `low`. `cache`: folder of the preprocessed files.
pub fn load_high_poly(paths: &[std::path::PathBuf], low: &crate::mesh::Mesh, cache: Option<&std::path::Path>) -> Result<HighPolyScene, String> {
    let mut mesh = texturecraft_geom::Mesh::default();
    let (mut file_ids, mut base) = (Vec::new(), Vec::new());
    let files: Vec<_> = paths.par_iter().map(|p| crate::high_cache::read(p, cache)).collect::<Result<_, _>>()?;
    for (k, (m, mut colors)) in files.into_iter().enumerate() {
        file_ids.resize(file_ids.len() + m.submeshes.len(), k as u32);
        colors.resize(m.materials.len(), None);
        base.extend(colors);
        if k == 0 {
            mesh = m;
        } else {
            mesh.append(&m);
        }
    }
    if mesh.indices.is_empty() {
        return Err("no triangles".into());
    }
    let frame = Frame::of(low, &mesh);
    frame.place(&mut mesh);
    let bvh = Bvh::new(&mesh);
    Ok(HighPolyScene { mesh, bvh, file_ids, base, frame, welded: Default::default() })
}

/// Every baker, in the order of the reference's Mesh Map Bakers list.
pub const ALL_MAPS: [BakedMap; 10] = [
    BakedMap::Normal,
    BakedMap::WorldNormal,
    BakedMap::Id,
    BakedMap::AmbientOcclusion,
    BakedMap::Curvature,
    BakedMap::Position,
    BakedMap::Thickness,
    BakedMap::Height,
    BakedMap::BentNormal,
    BakedMap::Opacity,
];

/// The baked map of a usage number.
pub fn map_of(usage: u32) -> Option<BakedMap> {
    ALL_MAPS.into_iter().find(|m| self::usage(*m) == Some(usage))
}

/// A texture set's own bake settings in the project (`baking/baking.ini` `materials`, keyed by the document
/// material's `uid`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSetBake {
    pub maps: Vec<BakedMap>,
    pub selected: bool,
    pub skew: SkewSettings,
}

/// Per texture set name: the bakers it has ticked, whether it is ticked for baking and its skew settings.
pub fn project_set_bakes(path: &std::path::Path) -> std::collections::HashMap<String, ProjectSetBake> {
    let mut out = std::collections::HashMap::new();
    let Ok(stacks) = shard_model::import::import_project_stacks(path) else { return out };
    let Some(ini) = shard_formats::Container::open(path).ok().and_then(|mut c| c.decode("baking/baking.ini").ok()).map(|v| v.to_json()) else { return out };
    let method = project_settings(path).map(|s| s.skew.method).unwrap_or_default();
    for m in ini.get("materials").and_then(|m| m.as_array()).into_iter().flatten() {
        let Some(uid) = m.get("materialUID").and_then(|v| v.as_u64()) else { continue };
        let Some(st) = stacks.iter().find(|s| s.material_uid == uid) else { continue };
        let maps = m
            .get("definitions")
            .and_then(|d| d.as_array())
            .into_iter()
            .flatten()
            .filter(|d| d.get("enabled").and_then(|e| e.as_bool()) == Some(true))
            .filter_map(|d| map_of(d.get("usage")?.as_u64()? as u32))
            .collect();
        let sk = &m["materialParameters"]["skewParameters"];
        let f = |k: &str, d: f32| sk.get(k).and_then(|v| v.as_f64()).map_or(d, |v| v as f32);
        let defaults = SkewSettings::default();
        let skew = SkewSettings {
            method,
            edge_protection: sk.get("edgeProtection").and_then(|v| v.as_bool()).unwrap_or(defaults.edge_protection),
            edge_distance: f("edgeProtectionDistance", defaults.edge_distance),
            edge_contrast: f("edgeProtectionContrast", defaults.edge_contrast),
        };
        let selected = m.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        out.insert(st.name.clone(), ProjectSetBake { maps, selected, skew });
    }
    out
}

/// The project's mesh-map usage number of a baked map (`baking/baking.ini` order).
pub fn usage(map: BakedMap) -> Option<u32> {
    Some(match map {
        BakedMap::Id => 0,
        BakedMap::AmbientOcclusion => 1,
        BakedMap::Curvature => 2,
        BakedMap::WorldNormal => 3,
        BakedMap::Position => 4,
        BakedMap::Thickness => 5,
        BakedMap::Normal => 6,
        BakedMap::Height => 7,
        BakedMap::BentNormal => 8,
        BakedMap::Opacity => 9,
    })
}

/// One baked map written to disk: the texture set, its usage number and the resource URL to assign.
pub struct BakedFile {
    pub set: usize,
    pub usage: u32,
    pub url: String,
}

/// One texture set as it leaves the baker.
pub struct BakedSet {
    pub set: usize,
    pub files: Vec<BakedFile>,
    pub secs: f32,
    pub tracer: String,
}

/// Bake `jobs` as one session (each set occluded by the others and by `occluders`), write every map as a 16-bit PNG
/// in `dir` and hand each set to `done` as soon as it is ready: a cancelled session keeps the sets already baked.
/// `progress` follows the set being baked (and cancels it); `current` holds its index.
#[allow(clippy::too_many_arguments)]
pub fn bake_to_files(
    mesh: &crate::mesh::Mesh,
    jobs: &[SetBake],
    occluders: &[usize],
    size: u32,
    high: Option<&HighPolyScene>,
    cage: Option<&texturecraft_geom::Mesh>,
    dir: &std::path::Path,
    progress: &Progress,
    current: &std::sync::atomic::AtomicUsize,
    done: &mut dyn FnMut(BakedSet),
) -> Result<(), String> {
    use std::sync::atomic::Ordering::Relaxed;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut sets: Vec<usize> = jobs.iter().map(|j| j.set).chain(occluders.iter().copied()).collect();
    sets.sort_unstable();
    sets.dedup();
    let session = Session::new(mesh, &sets, cage.filter(|_| high.is_some()))?;
    for (k, job) in jobs.iter().enumerate() {
        let set = job.set;
        if progress.cancel.load(Relaxed) {
            return Err("cancelled".into());
        }
        let t = std::time::Instant::now();
        current.store(k, Relaxed);
        progress.done.store(0, Relaxed);
        let size = job.settings.as_ref().map(|s| s.common.resolution.pixels()).unwrap_or(size);
        let baked = session.bake(set, size, &job.maps, job.settings.as_ref(), high, job.paint(), progress).map_err(|e| format!("{}: {e}", mesh.set_names[set]))?;
        let name: String = mesh.set_names[set].chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
        let files = baked
            .maps
            .par_iter()
            .filter_map(|(map, img)| Some((map, usage(*map)?, img)))
            .map(|(map, usage, img)| {
                let path = dir.join(format!("{name}_{}_{stamp}.png", map.id()));
                crate::oracle::write_png16(&path, img)?;
                Ok(BakedFile { set, usage, url: format!("{BAKED}{}", path.display()) })
            })
            .collect::<Result<Vec<_>, String>>()?;
        done(BakedSet { set, files, secs: t.elapsed().as_secs_f32(), tracer: baked.tracer });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square of `n` x `n` cells over x, z in -1..1 at height `y(x, z)`, one part `name`; `flip` reverses the
    /// triangle order.
    fn sheet(name: &str, n: u32, flip: bool, y: impl Fn(f32, f32) -> f32) -> String {
        let mut o = String::new();
        let at = |i: u32| i as f32 / n as f32;
        for (i, j) in (0..=n).flat_map(|j| (0..=n).map(move |i| (i, j))) {
            let (x, z) = (at(i) * 2.0 - 1.0, at(j) * 2.0 - 1.0);
            o += &format!("v {x} {} {z}\nvt {} {}\n", y(x, z), at(i), at(j));
        }
        o += &format!("vn 0 1 0\no {name}\nusemtl Plane\n");
        let mut faces: Vec<String> = Vec::new();
        for (i, j) in (0..n).flat_map(|j| (0..n).map(move |i| (i, j))) {
            let v = |i: u32, j: u32| j * (n + 1) + i + 1;
            let f = |a: u32, b: u32, c: u32| format!("f {a}/{a}/1 {b}/{b}/1 {c}/{c}/1\n");
            faces.push(f(v(i, j), v(i, j + 1), v(i + 1, j + 1)));
            faces.push(f(v(i, j), v(i + 1, j + 1), v(i + 1, j)));
        }
        if flip {
            faces.reverse();
        }
        o + &faces.concat()
    }

    struct Files(std::path::PathBuf);
    impl Files {
        fn new(tag: &str) -> Files {
            let d = std::env::temp_dir().join(format!("shard_bake_{tag}_{}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            Files(d)
        }
        fn put(&self, name: &str, text: String) -> std::path::PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, text).unwrap();
            p
        }
    }
    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mean(img: &Image) -> f32 {
        img.data.iter().sum::<f32>() / img.data.len() as f32
    }

    #[test]
    fn auto_cage_reaches_a_high_poly_the_default_distances_miss() {
        let d = Files::new("auto");
        let low = crate::mesh_import::load_mesh(&d.put("low.obj", sheet("P_low", 2, false, |_, _| 0.0))).unwrap();
        // 0.2 above the low poly on one half, 0.1 below on the other
        let high = load_high_poly(&[d.put("high.obj", sheet("P_high", 40, false, |x, _| if x > 0.0 { 0.2 } else { -0.1 }))], &low, None).unwrap();
        let mut st = BakeSettings::default();
        let session = Session::new(&low, &[0], None).unwrap();
        let shapes = session.shapes(0, &st, Some(&high), Paint::default()).unwrap();
        let before = shapes.missed(st.cage.max_frontal, st.cage.max_rear).unwrap();
        let (front, rear) = shapes.auto_distances().unwrap();
        assert!(before > 0.9, "{before}");
        assert!((front - 0.105).abs() < 1e-3 && (rear - 0.0525).abs() < 1e-3, "{front} {rear}");
        assert_eq!(shapes.missed(front, rear), Some(0.0));
        let opacity = |st: &BakeSettings| mean(&session.bake(0, 64, &[BakedMap::Opacity], Some(st), Some(&high), Paint::default(), &Progress::new()).unwrap().maps[&BakedMap::Opacity]);
        assert!(opacity(&st) < 0.1);
        (st.cage.max_frontal, st.cage.max_rear) = (front, rear);
        assert!(opacity(&st) > 0.95, "{}", opacity(&st));
        assert_eq!(shapes.pairs, vec![texturecraft_bake::NamePair { low: Some("P_low".into()), high: Some("P_high".into()) }]);
    }

    #[test]
    fn a_cage_file_drives_the_rays_whatever_its_triangle_order() {
        let d = Files::new("cage");
        let low = crate::mesh_import::load_mesh(&d.put("low.obj", sheet("P_low", 4, false, |_, _| 0.0))).unwrap();
        let high = load_high_poly(&[d.put("high.obj", sheet("P_high", 40, false, |_, _| 0.2))], &low, None).unwrap();
        let cage = high.load_cage(&d.put("cage.obj", sheet("P_low", 4, true, |x, _| 0.3 + 0.1 * x))).unwrap();
        let session = Session::new(&low, &[0], Some(&cage)).unwrap();
        for (l, c) in session.geom.indices.iter().zip(&session.cage.as_ref().unwrap().positions) {
            let l = session.geom.positions[*l as usize];
            assert!((*c - Vec3::new(l.x, 0.3 + 0.1 * l.x, l.z)).length() < 1e-5, "{l} {c}");
        }
        let mut st = BakeSettings::default();
        st.cage.kind = texturecraft_core::CageType::CustomFile;
        let m = session.bake(0, 64, &[BakedMap::Opacity], Some(&st), Some(&high), Paint::default(), &Progress::new()).unwrap().maps;
        assert!(mean(&m[&BakedMap::Opacity]) > 0.95);
        let other = high.load_cage(&d.put("other.obj", sheet("P_low", 3, false, |_, _| 0.3))).unwrap();
        assert!(Session::new(&low, &[0], Some(&other)).err().unwrap().contains("no counterpart"));
    }

    #[test]
    fn high_poly_files_bake_together_and_low_as_high_leaves_them_out() {
        let d = Files::new("files");
        let low = crate::mesh_import::load_mesh(&d.put("low.obj", sheet("P_low", 2, false, |_, _| 0.0))).unwrap();
        let half = |name: &str, side: f32| sheet(name, 40, false, move |x, _| if x * side >= 0.0 { 0.01 } else { -0.5 });
        let both = [d.put("a.obj", half("A", 1.0)), d.put("b.obj", half("B", -1.0))];
        let high = load_high_poly(&both, &low, None).unwrap();
        let session = Session::new(&low, &[0], None).unwrap();
        let mut st = BakeSettings::default();
        st.maps.id.parameters.source = texturecraft_core::IdColorSource::FileId;
        let id = |st: &BakeSettings| session.bake(0, 64, &[BakedMap::Id], Some(st), Some(&high), Paint::default(), &Progress::new()).unwrap().maps.remove(&BakedMap::Id).unwrap();
        let img = id(&st);
        let px = |img: &Image, x: usize| -> Vec<f32> { img.data[(32 * 64 + x) * 3..][..3].to_vec() };
        assert_ne!(px(&img, 10), px(&img, 54), "one colour per file");
        st.high_poly.use_low_as_high = true;
        let img = id(&st);
        assert_eq!(px(&img, 10), px(&img, 54), "the low poly is one file");
    }

    /// A flat rectangle over x in `x0..x1` at height `y`, facing up.
    fn plate(name: &str, x0: f32, x1: f32, y: f32) -> String {
        let v: String = [(x0, -1.0), (x1, -1.0), (x1, 1.0), (x0, 1.0)].iter().map(|(x, z)| format!("v {x} {y} {z}\n")).collect();
        format!("{v}vt 0 0\nvn 0 1 0\no {name}\nusemtl Plane\nf 1/1/1 4/1/1 3/1/1\nf 1/1/1 3/1/1 2/1/1\n")
    }

    /// The maps no reference bake exists for, against what plane geometry says they are.
    #[test]
    fn maps_of_known_shapes_have_the_values_geometry_gives() {
        use texturecraft_core::{HeightNormalization, IdColorSource, ThicknessNormalization};
        const N: usize = 128;
        let d = Files::new("known");
        let low = crate::mesh_import::load_mesh(&d.put("low.obj", sheet("P_low", 2, false, |_, _| 0.0))).unwrap();
        let session = Session::new(&low, &[0], None).unwrap();
        let mut st = BakeSettings::default();
        (st.cage.max_frontal, st.cage.max_rear) = (0.15, 0.15);
        let bake = |st: &BakeSettings, map: BakedMap, files: &[String]| {
            let paths: Vec<_> = files.iter().enumerate().map(|(i, t)| d.put(&format!("{i}.obj"), t.clone())).collect();
            let high = load_high_poly(&paths, &low, None).unwrap();
            session.bake(0, N as u32, &[map], Some(st), Some(&high), Paint::default(), &Progress::new()).unwrap().maps.remove(&map).unwrap()
        };
        // mean over 16 rows and the columns `x`
        let at = |img: &Image, x: std::ops::Range<usize>, c: usize| {
            let v: Vec<f32> = (56..72).flat_map(|y| x.clone().map(move |x| (y * N + x) * img.n + c)).map(|i| img.data[i]).collect();
            v.iter().sum::<f32>() / v.len() as f32
        };
        let near = |v: f32, want: f32, by: f32, what: &str| assert!((v - want).abs() < by, "{what}: {v}, geometry gives {want}");

        let steps = [plate("A_high", -1.0, 0.0, -0.1), plate("B_high", 0.0, 1.0, 0.2)];
        st.maps.height.parameters.normalization = HeightNormalization::RelativeToRayDistances;
        let h = bake(&st, BakedMap::Height, &steps);
        near(at(&h, 20..40, 0), 0.5 - 0.1 / 0.6, 2e-3, "height below");
        near(at(&h, 90..110, 0), 0.5 + 0.2 / 0.6, 2e-3, "height above");
        st.maps.height.parameters.normalization = HeightNormalization::RelativeToLowMesh;
        let h = bake(&st, BakedMap::Height, &steps);
        near(at(&h, 20..40, 0), 0.25, 2e-3, "height below, low mesh");
        near(at(&h, 90..110, 0), 1.0, 2e-3, "height above, low mesh");

        near(mean(&bake(&st, BakedMap::Opacity, &steps[..1])), 0.5, 0.01, "opacity");

        st.maps.id.parameters.source = IdColorSource::MeshId;
        let id = bake(&st, BakedMap::Id, &steps);
        let colour = |x: usize| id.data[(64 * N + x) * id.n..][..3].to_vec();
        assert!(colour(5) == colour(58) && colour(70) == colour(120) && colour(5) != colour(120), "one flat colour per mesh");

        (st.cage.max_frontal, st.cage.max_rear) = (0.005, 0.005);
        // cosine rays through a slab: the mean of min(t / cos, reach) is 2t - t^2 / reach
        let t = &mut st.maps.thickness.parameters;
        t.normalization = ThicknessNormalization::None;
        (t.rays.max_distance, t.rays.rays) = (0.25, 256);
        let slab = [plate("Top_high", -1.0, 1.0, 0.0), plate("Bottom_high", -1.0, 1.0, -0.1)];
        near(at(&bake(&st, BakedMap::Thickness, &slab), 56..72, 0), 0.2 - 0.01 / 0.5, 5e-3, "thickness");

        // under the edge of a wide roof half the sky is gone and the bent normal leans (2 / pi, 1) to the open side
        st.maps.bent_normal.parameters.rays.rays = 256;
        let roof = [plate("Floor_high", -1.0, 1.0, 0.0), plate("Roof_high", 0.0, 1.0, 0.05)];
        let lean = std::f32::consts::FRAC_2_PI;
        let len = (1.0 + lean * lean).sqrt();
        let b = bake(&st, BakedMap::BentNormal, &roof);
        near(at(&b, 63..65, 0), 0.5 - 0.5 * lean / len, 0.03, "bent normal x");
        near(at(&b, 63..65, 1), 0.5, 0.03, "bent normal y");
        near(at(&b, 63..65, 2), 0.5 + 0.5 / len, 0.03, "bent normal z");
        near(at(&b, 10..14, 2), 1.0, 0.02, "bent normal in the open");

        (st.cage.max_frontal, st.cage.max_rear) = (0.05, 0.05);
        st.maps.curvature.parameters.mesh.sampling_radius = 0.01;
        // a ridge at x = -0.5 and a valley at x = 0.5
        let c = bake(&st, BakedMap::Curvature, &[sheet("Fold_high", 4, false, |x, _| if x == -0.5 { 0.1 } else if x == 0.5 { -0.1 } else { 0.0 })]);
        let (ridge, valley) = (at(&c, 31..33, 0), at(&c, 95..97, 0));
        assert!(ridge > 0.7 && valley < 0.3, "{ridge} {valley}");
        near(ridge + valley, 1.0, 0.02, "curvature is symmetric");
        near(at(&c, 60..68, 0), 0.5, 1e-3, "curvature of a plane");
    }

    #[test]
    fn tweak_files_are_urls_or_hex_bytes() {
        let f = |t: &str| tweak_file(&serde_json::json!(t)).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(f("file:///C:/a%20b/high.fbx").as_deref(), Some("C:/a b/high.fbx"));
        let hex: String = "file:///C:/Área/high.fbx".bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(f(&format!("hex:{hex}")).as_deref(), Some("C:/Área/high.fbx"));
        assert_eq!(f(""), None);
    }

    /// `SHARD_CORPUS=... cargo test -p shard-engine baked_files_round_trip -- --ignored`: maps written by
    /// `bake_to_files` read back through the project's bitmaps as baked, within 16-bit rounding.
    #[test]
    #[ignore]
    fn baked_files_round_trip() {
        use shard_compose::BitmapProvider;
        let Some(dir) = std::env::var_os("SHARD_CORPUS") else { return };
        let path = std::path::Path::new(&dir).join("screen.spp");
        let proj = crate::project::Project::open(&path).unwrap();
        let out = std::env::temp_dir().join("shard_bake_round_trip");
        let maps = [BakedMap::AmbientOcclusion, BakedMap::WorldNormal];
        let mut files = Vec::new();
        let job = SetBake { set: 0, maps: maps.to_vec(), ..Default::default() };
        bake_to_files(&proj.mesh, &[job], &[], 256, None, None, &out, &Progress::new(), &Default::default(), &mut |b| files.extend(b.files)).unwrap();
        let direct = bake_set(&proj.mesh, 0, &[], 256, &maps, None, None, Paint::default(), &Progress::new()).unwrap();
        let bitmaps = crate::bitmaps::ProjectBitmaps::open(&path, 4096).unwrap();
        assert_eq!(files.len(), 2);
        for f in &files {
            let map = if f.usage == 1 { BakedMap::AmbientOcclusion } else { BakedMap::WorldNormal };
            let read = bitmaps.bitmap(&f.url).expect("baked map reads back");
            let want = &direct[&map];
            assert_eq!((read.w, read.h), (want.w, want.h));
            let n = read.n.min(want.n);
            let worst = (0..(read.w * read.h) as usize)
                .flat_map(|i| (0..n).map(move |c| (i, c)))
                .map(|(i, c)| (read.data[i * read.n + c] - want.data[i * want.n + c]).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 1e-3, "{map:?}: worst {worst}");
        }
        let _ = std::fs::remove_dir_all(out);
    }

    /// Cancelling stops the set being baked, not only between sets.
    #[test]
    #[ignore]
    fn cancel_stops_inside_a_set() {
        let Some(dir) = std::env::var_os("SHARD_CORPUS") else { return };
        let proj = crate::project::Project::open(&std::path::Path::new(&dir).join("screen.spp")).unwrap();
        let mut st = BakeSettings::default();
        st.common.antialiasing = texturecraft_core::BakeAntialiasing::Subsampling8x8;
        let progress = std::sync::Arc::new(Progress::new());
        let p = progress.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            p.cancel();
        });
        let t = std::time::Instant::now();
        let out = std::env::temp_dir().join("shard_bake_cancel");
        let r = bake_to_files(&proj.mesh, &[SetBake { set: 0, maps: vec![BakedMap::Curvature], settings: Some(st.clone()), ..Default::default() }], &[], 2048, None, None, &out, &progress, &Default::default(), &mut |_| {});
        let secs = t.elapsed().as_secs_f32();
        eprintln!("cancelled after {secs:.1} s: {:?}", r.as_ref().err());
        assert!(r.is_err() && secs < 10.0);
        let _ = std::fs::remove_dir_all(out);
    }
}
