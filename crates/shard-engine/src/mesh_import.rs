//! Mesh files through `craft-mesh` (Apache-2.0): FBX, glTF / GLB, OBJ, PLY, STL, 3MF, COLLADA, Alembic; USD (`.usd`,
//! `.usda`, `.usdc`, `.usdz`) through `texturecraft-formats` (Apache-2.0).

use std::path::Path;

use craft_mesh::{Limits, Scene};
use texturecraft_geom::glam::{Vec2, Vec3, Vec4};
use texturecraft_geom::{BaseColor, SubMesh};

/// Base colour per material of a bake source (None where the file gives none).
pub type BaseColors = Vec<Option<std::sync::Arc<BaseColor>>>;

pub const EXTENSIONS: [&str; 13] = ["fbx", "gltf", "glb", "obj", "ply", "stl", "3mf", "dae", "abc", "usd", "usda", "usdc", "usdz"];

fn is_usd(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "usd" | "usda" | "usdc" | "usdz"))
}

/// `high`: a bake source (millions of triangles), read without the low-poly checks and UV unwrap.
fn read_usd(path: &Path, high: bool) -> Result<(texturecraft_geom::Mesh, BaseColors), String> {
    let err = |e: texturecraft_formats::FormatError| format!("{}: {e}", path.display());
    let (mut mesh, base) = if high {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("mesh.usd");
        let h = texturecraft_formats::mesh_import::import_high_poly_bytes(name, &bytes).map_err(err)?;
        let mut m = h.mesh;
        m.compute_tangents();
        (m, h.base_color.into_iter().map(|c| c.map(std::sync::Arc::new)).collect())
    } else {
        (texturecraft_formats::mesh_import::import_mesh(path).map_err(err)?.mesh, Vec::new())
    };
    let names = usd_object_names(path);
    for s in &mut mesh.submeshes {
        if let Some(n) = names.get(&s.name) {
            s.name = n.clone();
        }
    }
    Ok((mesh, base))
}

/// Parts are named after their object, like the other formats: DCCs write an object as an Xform holding one Mesh
/// prim named after the mesh data (`/root/Bolt_high/Cylinder_002`), and the `_low` / `_high` match keys on the
/// object name. Mesh names that occur under different objects keep their own name.
fn usd_object_names(path: &Path) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Some(layer) = read_usd_layer(path) else { return out };
    let mut seen: std::collections::HashMap<&str, Option<&str>> = std::collections::HashMap::new();
    for parent in &layer.prims {
        let meshes: Vec<&str> = parent.children.iter().filter_map(|&c| layer.prims.get(c)).filter(|c| c.type_name == "Mesh").map(|c| c.name.as_str()).collect();
        let object = (parent.type_name == "Xform" && meshes.len() == 1).then_some(parent.name.as_str());
        for m in meshes {
            seen.entry(m).and_modify(|o| if *o != object { *o = None }).or_insert(object);
        }
    }
    for (m, o) in seen {
        if let Some(o) = o {
            out.insert(m.to_string(), o.to_string());
        }
    }
    out
}

fn read_usd_layer(path: &Path) -> Option<craft_usd::scene::Layer> {
    let bytes = std::fs::read(path).ok()?;
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("usdz")) {
        use std::io::Read;
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).ok()?;
        let first = (0..zip.len()).find(|&i| zip.by_index(i).ok().is_some_and(|f| [".usda", ".usdc", ".usd"].iter().any(|e| f.name().to_ascii_lowercase().ends_with(e))))?;
        let mut data = Vec::new();
        zip.by_index(first).ok()?.read_to_end(&mut data).ok()?;
        return craft_usd::scene::read_layer(&data).ok();
    }
    craft_usd::scene::read_layer(&bytes).ok()
}

/// A high-poly mesh file as the baker's mesh (world space, a submesh per part) with its material colours.
pub fn read_geom(path: &Path) -> Result<(texturecraft_geom::Mesh, BaseColors), String> {
    if is_usd(path) {
        return read_usd(path, true);
    }
    let scene = read_scene(path)?;
    let base = scene
        .materials
        .iter()
        .map(|m| Some(std::sync::Arc::new(BaseColor { factor: Vec4::from(m.base_color), width: 0, height: 0, texels: Vec::new() })))
        .collect();
    Ok((to_geom(&scene)?, base))
}

/// The baker's mesh as project-scene meshes: one per submesh, UVs back to v up.
fn geom_to_scene(g: &texturecraft_geom::Mesh) -> shard_formats::assbin::Scene {
    let materials = if g.materials.is_empty() { vec!["DefaultMaterial".to_string()] } else { g.materials.clone() };
    let meshes = g
        .submeshes
        .iter()
        .filter(|s| s.count > 0)
        .map(|s| {
            let idx = &g.indices[s.start as usize..(s.start + s.count) as usize];
            let at = |v: &[Vec3], i: u32| v.get(i as usize).map(|p| p.to_array());
            shard_formats::assbin::SceneMesh {
                name: s.name.clone(),
                material: s.material.min(materials.len() - 1) as u32,
                indices: (0..idx.len() as u32).collect(),
                positions: idx.iter().map(|&i| at(&g.positions, i).unwrap_or_default()).collect(),
                normals: (g.normals.len() == g.positions.len()).then(|| idx.iter().map(|&i| at(&g.normals, i).unwrap_or_default()).collect()),
                uvs: Some(idx.iter().map(|&i| g.uvs.get(i as usize).map_or([0.0, 0.0], |u| [u.x, 1.0 - u.y])).collect()),
                ..Default::default()
            }
        })
        .collect();
    shard_formats::assbin::Scene { meshes, materials }
}

pub fn read_scene(path: &Path) -> Result<Scene, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let limits = Limits::default();
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut resolve = |name: &str| std::fs::read(dir.join(name)).ok();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let r = match ext.as_str() {
        "fbx" => craft_mesh::fbx::read(&bytes, &limits, &mut resolve),
        "gltf" | "glb" => craft_mesh::gltf::read(&bytes, &limits, &mut resolve),
        "obj" => craft_mesh::obj::read(&bytes, &limits, &mut resolve),
        "ply" => craft_mesh::ply::read(&bytes, &limits),
        "stl" => craft_mesh::stl::read(&bytes, &limits),
        "3mf" => craft_mesh::threemf::read(&bytes, &limits),
        "dae" => craft_mesh::dae::read(&bytes, &limits),
        "abc" => craft_mesh::abc::read(&bytes, &limits),
        e => return Err(format!("unsupported mesh format `{e}`")),
    };
    r.map_err(|e| format!("{}: {e}", path.display()))
}

/// Every placed mesh of the scene in world space as the baker's mesh: one submesh per placed part, named after
/// its node (the `_low` / `_high` match keys on these names), one material per scene material.
pub fn to_geom(scene: &Scene) -> Result<texturecraft_geom::Mesh, String> {
    let mut g = texturecraft_geom::Mesh::default();
    g.materials = if scene.materials.is_empty() { vec!["Material".into()] } else { scene.materials.iter().map(|m| m.name.clone()).collect() };
    let instances = scene.instances(&Limits::default()).map_err(|e| e.to_string())?;
    let node_name = |mesh: usize| scene.nodes.iter().find(|n| n.mesh == Some(mesh)).map(|n| n.name.clone()).unwrap_or_else(|| scene.meshes[mesh].name.clone());
    let colored = scene.meshes.iter().any(|m| !m.colors.is_empty());
    for (mi, world) in instances {
        let m = &scene.meshes[mi];
        let name = node_name(mi);
        for part in &m.parts {
            let start = g.indices.len() as u32;
            for tri in part.triangles_in(&m.positions) {
                for c in tri {
                    let p = craft_mesh::transform_point(&world, m.positions[c.position as usize]);
                    let n = m.normals.get(c.normal as usize).map(|n| craft_mesh::transform_normal(&world, *n));
                    let uv = m.uv_sets.first().and_then(|s| s.get(c.uv as usize)).copied().unwrap_or([0.0, 0.0]);
                    g.indices.push(g.positions.len() as u32);
                    g.positions.push(Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32));
                    g.normals.push(n.map(|n| Vec3::new(n[0] as f32, n[1] as f32, n[2] as f32)).unwrap_or(Vec3::ZERO));
                    g.uvs.push(Vec2::new(uv[0], uv[1]));
                    if colored {
                        g.colors.push(m.colors.get(c.position as usize).map_or(Vec4::ONE, |c| Vec4::from(*c)));
                    }
                }
            }
            let count = g.indices.len() as u32 - start;
            if count > 0 {
                g.submeshes.push(SubMesh { name: name.clone(), material: part.material.unwrap_or(0).min(g.materials.len() - 1), start, count });
            }
        }
    }
    if g.normals.iter().any(|n| *n == Vec3::ZERO) {
        g.compute_normals();
    }
    g.compute_tangents();
    Ok(g)
}

/// The scene as the project-scene meshes the app builds its mesh from: one entry per placed part, world space, a
/// material per part (one texture set per material), UVs turned back to v up.
pub fn to_scene(scene: &Scene) -> Result<shard_formats::assbin::Scene, String> {
    let materials: Vec<String> = if scene.materials.is_empty() { vec!["DefaultMaterial".into()] } else { scene.materials.iter().map(|m| m.name.clone()).collect() };
    let instances = scene.instances(&Limits::default()).map_err(|e| e.to_string())?;
    let node_name = |mesh: usize| scene.nodes.iter().find(|n| n.mesh == Some(mesh)).map(|n| n.name.clone()).unwrap_or_else(|| scene.meshes[mesh].name.clone());
    let mut out = Vec::new();
    for (mi, world) in instances {
        let m = &scene.meshes[mi];
        let name = node_name(mi);
        for part in &m.parts {
            let mut sm = shard_formats::assbin::SceneMesh { name: name.clone(), material: part.material.unwrap_or(0).min(materials.len() - 1) as u32, ..Default::default() };
            let (mut pos, mut nor, mut uvs) = (Vec::new(), Vec::new(), Vec::new());
            let mut all_normals = true;
            let mirror = craft_mesh::is_mirror(&world);
            for tri in part.triangles_in(&m.positions) {
                let tri = if mirror { [tri[0], tri[2], tri[1]] } else { tri };
                for c in tri {
                    let p = craft_mesh::transform_point(&world, m.positions[c.position as usize]);
                    pos.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                    match m.normals.get(c.normal as usize) {
                        Some(n) => {
                            let n = craft_mesh::transform_normal(&world, *n);
                            nor.push([n[0] as f32, n[1] as f32, n[2] as f32]);
                        }
                        None => all_normals = false,
                    }
                    let uv = m.uv_sets.first().and_then(|s| s.get(c.uv as usize)).copied().unwrap_or([0.0, 0.0]);
                    uvs.push([uv[0], 1.0 - uv[1]]);
                }
            }
            if pos.is_empty() {
                continue;
            }
            sm.indices = (0..pos.len() as u32).collect();
            sm.positions = pos;
            sm.normals = all_normals.then_some(nor);
            sm.uvs = Some(uvs);
            out.push(sm);
        }
    }
    Ok(shard_formats::assbin::Scene { meshes: out, materials })
}

/// A mesh file as the app's mesh: one texture set per material, centred and scaled like an imported project.
pub fn load_mesh(path: &Path) -> Result<crate::mesh::Mesh, String> {
    let scene = if is_usd(path) { geom_to_scene(&read_usd(path, false)?.0) } else { to_scene(&read_scene(path)?)? };
    if scene.meshes.is_empty() {
        return Err(format!("{}: no triangles", path.display()));
    }
    let mut m = crate::mesh::Mesh::from_scene(&scene);
    m.normalize();
    Ok(m)
}

#[cfg(test)]
mod tests {
    /// `SHARD_IMPORT_CHECK="<project>|<mesh file it was made from>" cargo test -p shard-engine import_matches_project
    /// -- --ignored --nocapture`: importing the mesh file gives the mesh the project stored.
    #[test]
    #[ignore]
    fn import_matches_project() {
        let Ok(v) = std::env::var("SHARD_IMPORT_CHECK") else { return };
        let (proj, file) = v.split_once('|').unwrap();
        let p = crate::project::Project::open(std::path::Path::new(proj)).unwrap().mesh;
        let m = super::load_mesh(std::path::Path::new(file)).unwrap();
        let stats = |m: &crate::mesh::Mesh| {
            let (mut lo, mut hi, mut ulo, mut uhi) = ([f32::MAX; 3], [f32::MIN; 3], [f32::MAX; 2], [f32::MIN; 2]);
            for v in &m.vertices {
                for a in 0..3 {
                    lo[a] = lo[a].min(v.pos[a]);
                    hi[a] = hi[a].max(v.pos[a]);
                }
                for a in 0..2 {
                    ulo[a] = ulo[a].min(v.uv[a]);
                    uhi[a] = uhi[a].max(v.uv[a]);
                }
            }
            (lo, hi, ulo, uhi)
        };
        let key = |m: &crate::mesh::Mesh| {
            let mut k: Vec<(i64, i64, i64, i64, i64)> = m
                .indices
                .iter()
                .map(|&i| {
                    let v = &m.vertices[i as usize];
                    let q = |x: f32| (x * 2000.0).round() as i64;
                    (q(v.pos[0]), q(v.pos[1]), q(v.pos[2]), q(v.uv[0]), q(v.uv[1]))
                })
                .collect();
            k.sort();
            k.dedup();
            k
        };
        eprintln!("project: {} tris, sets {:?}, {:?}", p.indices.len() / 3, p.set_names, stats(&p));
        eprintln!("import:  {} tris, sets {:?}, {:?}", m.indices.len() / 3, m.set_names, stats(&m));
        let (kp, km) = (key(&p), key(&m));
        let common = kp.iter().filter(|x| km.binary_search(x).is_ok()).count();
        eprintln!("corners (position + uv, 1/2000): {} of {} in common", common, kp.len());
        assert_eq!(p.indices.len(), m.indices.len());
        assert!(common as f64 > 0.99 * kp.len() as f64);
    }
}

