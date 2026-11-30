//! Mesh-map baking through TextureCraft's clean-room baker (`texturecraft-bake`, MIT OR Apache-2.0).

use std::collections::BTreeMap;
use std::sync::Arc;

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
pub use texturecraft_core::{SkewCorrectionMethod, SkewSettings};

/// One texture set of a bake session: its enabled bakers and its painted skew correction (0..1 over its UV
/// atlas, laid out like the baked maps).
#[derive(Clone, Debug)]
pub struct SetBake {
    pub set: usize,
    pub maps: Vec<BakedMap>,
    pub skew: Option<Arc<PaintMap>>,
    pub skew_settings: SkewSettings,
    /// The set's own bake settings (None: the baker's defaults).
    pub settings: Option<BakeSettings>,
}
pub use texturecraft_core::BakeSettings as Settings;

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
    skew: Option<(&PaintMap, SkewSettings)>,
    progress: &Progress,
) -> Result<BTreeMap<BakedMap, Image>, String> {
    let sets: Vec<usize> = std::iter::once(set).chain(with.iter().copied()).collect();
    let g = to_geom(mesh, &sets);
    let bvh = Bvh::new(&g);
    let mut settings = base.cloned().unwrap_or_default();
    settings.common.resolution = BakeResolution::from_pixels(size).ok_or_else(|| format!("unsupported bake size {size}"))?;
    for m in [BakedMap::Normal, BakedMap::WorldNormal, BakedMap::Id, BakedMap::AmbientOcclusion, BakedMap::Curvature, BakedMap::Position, BakedMap::Thickness, BakedMap::Height, BakedMap::BentNormal, BakedMap::Opacity] {
        settings.maps.set_enabled(m, maps.contains(&m));
    }
    settings.maps.position.parameters.scale = PositionNormalizationScale::PerMaterial;
    if let Some((_, k)) = skew {
        settings.skew = k;
    }
    let base: Vec<Option<Arc<BaseColor>>> = vec![None; g.materials.len()];
    let req = BakeRequest { mesh: &g, bvh: &bvh, material: set, low_base_color: &base, settings: &settings, high: high.map(|h| texturecraft_bake::HighPoly { file_ids: &h.file_ids, mesh: &h.mesh, bvh: &h.bvh, base_color: &h.base }), cage: None, skew: skew.map(|(m, _)| m), cage_paint: None, tiles: (1, 1) };
    let out = if std::env::var_os("SHARD_BAKE_CPU").is_some() {
        texturecraft_bake::bake(&req, progress)
    } else {
        texturecraft_bake::bake_on(&req, progress, gpu_tracer())
    }
    .map_err(|e| e.to_string())?;
    if std::env::var_os("SHARD_TRACE_BAKE").is_some() {
        eprintln!("[bake] {} on {}", mesh.set_names[set], out.tracer);
    }
    Ok(out
        .maps
        .into_iter()
        .map(|(m, mut data)| {
            let n = data.len() / (out.resolution * out.height) as usize;
            // the baker's UVs run v down and ours v up: its tangent-space green comes out the other way round
            if matches!(m, BakedMap::Normal | BakedMap::BentNormal) && n >= 3 {
                data.chunks_exact_mut(n).for_each(|px| px[1] = 1.0 - px[1]);
            }
            (m, Image { w: out.resolution, h: out.height, n, data })
        })
        .collect())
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
        let baker = list.get("bakerId").and_then(Value::as_str).unwrap_or("");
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
                if let Some(x) = f("Detail.SecondaryCommon.SamplingRadius") {
                    p.sampling_radius = x;
                }
                if let Some(x) = b("Detail.SecondaryCommon.MaxDistanceRelativeScale") {
                    p.relative_to_bounding_box = x;
                }
                p.self_intersection = filter(i("Detail.SecondaryCommon.FilterMethodSecondary"));
                if let Some(x) = b("Detail.Curvature1.AutoMinMax") {
                    p.auto_tonemapping = x;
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

/// The high-poly scene a project was baked from (`Detail.HipolyMesh`, a `file:///` URL), when it is set.
pub fn project_high_poly(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut c = shard_formats::Container::open(path).ok()?;
    let ini = c.decode("baking/baking.ini").ok()?.to_json();
    let mut found = None;
    for list in ini.get("tweakLists")?.as_array()? {
        for t in list.get("tweaks").and_then(|t| t.as_array()).into_iter().flatten() {
            if t.get("identifier").and_then(|v| v.as_str()) == Some("Detail.HipolyMesh") {
                if let Some(u) = t.get("value").and_then(|v| v.as_str()).filter(|u| !u.is_empty()) {
                    found = Some(u.to_string());
                }
            }
        }
    }
    let url = found?;
    let p = url.strip_prefix("file:///").or_else(|| url.strip_prefix("file://")).unwrap_or(&url);
    let mut bytes = Vec::with_capacity(p.len());
    let raw = p.as_bytes();
    let mut k = 0;
    while k < raw.len() {
        if raw[k] == b'%' && k + 2 < raw.len() {
            if let Ok(v) = u8::from_str_radix(&p[k + 1..k + 3], 16) {
                bytes.push(v);
                k += 3;
                continue;
            }
        }
        bytes.push(raw[k]);
        k += 1;
    }
    Some(std::path::PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

/// A loaded high-poly scene, placed in the project's frame, with its acceleration structure.
pub struct HighPolyScene {
    pub mesh: texturecraft_geom::Mesh,
    pub bvh: Bvh,
    file_ids: Vec<u32>,
    base: Vec<Option<Arc<BaseColor>>>,
}

/// Load a high-poly file and fit it into the frame of `low`: projects store their meshes normalized (centred,
/// longest half-extent 1) while the file keeps its own units; the high poly covers the same box as the low poly.
pub fn load_high_poly(path: &std::path::Path, low: &crate::mesh::Mesh) -> Result<HighPolyScene, String> {
    let mut mesh = crate::mesh_import::read_geom(path)?;
    let bounds = |pos: &mut dyn Iterator<Item = Vec3>| pos.fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), p| (lo.min(p), hi.max(p)));
    let (hl, hh) = bounds(&mut mesh.positions.iter().copied());
    let (ll, lh) = bounds(&mut low.vertices.iter().map(|v| Vec3::from(v.pos)));
    let ext = (hh - hl).max_element();
    if ext > 0.0 {
        let scale = (lh - ll).max_element() / ext;
        let (hc, lc) = ((hl + hh) * 0.5, (ll + lh) * 0.5);
        for p in &mut mesh.positions {
            *p = (*p - hc) * scale + lc;
        }
    }
    let bvh = Bvh::new(&mesh);
    let file_ids = vec![0; mesh.submeshes.len()];
    let base = vec![None; mesh.materials.len()];
    Ok(HighPolyScene { mesh, bvh, file_ids, base })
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

/// Bake `sets` as one session (each one occluded by the others), write every map as a 16-bit PNG in `dir` and
/// return the assignments. `progress` follows the set being baked (and cancels it); `current` holds its index.
pub fn bake_to_files(
    mesh: &crate::mesh::Mesh,
    jobs: &[SetBake],
    size: u32,
    high: Option<&HighPolyScene>,
    dir: &std::path::Path,
    progress: &Progress,
    current: &std::sync::atomic::AtomicUsize,
) -> Result<Vec<BakedFile>, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut out = Vec::new();
    use std::sync::atomic::Ordering::Relaxed;
    for (k, job) in jobs.iter().enumerate() {
        let set = job.set;
        if progress.cancel.load(Relaxed) {
            return Err("cancelled".into());
        }
        current.store(k, Relaxed);
        progress.done.store(0, Relaxed);
        let with: Vec<usize> = jobs.iter().map(|j| j.set).filter(|s| *s != set).collect();
        let size = job.settings.as_ref().map(|s| s.common.resolution.pixels()).unwrap_or(size);
        let baked = bake_set(mesh, set, &with, size, &job.maps, job.settings.as_ref(), high, job.skew.as_deref().map(|m| (m, job.skew_settings)), progress)?;
        let name: String = mesh.set_names[set].chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
        for (map, img) in baked {
            let Some(usage) = usage(map) else { continue };
            let path = dir.join(format!("{name}_{}_{stamp}.png", map.id()));
            crate::oracle::write_png16(&path, &img)?;
            out.push(BakedFile { set, usage, url: format!("{BAKED}{}", path.display()) });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let files = bake_to_files(&proj.mesh, &[SetBake { set: 0, maps: maps.to_vec(), skew: None, skew_settings: Default::default(), settings: None }], 256, None, &out, &Progress::new(), &Default::default()).unwrap();
        let direct = bake_set(&proj.mesh, 0, &[], 256, &maps, None, None, None, &Progress::new()).unwrap();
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
        let r = bake_to_files(&proj.mesh, &[SetBake { set: 0, maps: vec![BakedMap::Curvature], skew: None, skew_settings: Default::default(), settings: Some(st.clone()) }], 2048, None, &out, &progress, &Default::default());
        let secs = t.elapsed().as_secs_f32();
        eprintln!("cancelled after {secs:.1} s: {:?}", r.as_ref().err());
        assert!(r.is_err() && secs < 10.0);
        let _ = std::fs::remove_dir_all(out);
    }
}
