//! Bake the mesh maps of a project's texture sets from their low-poly meshes and compare them with the maps baked
//! into the project.
//!
//! shard-bake PROJECT [--res 512] [--set NAME] [--with SET,SET] [--aa 1|2|4|8] [--high FILE,FILE] [--shapes] [--auto-cage] [--cache DIR]   (--with: sets baked in the same session, occluders)

use shard_compose::{Image, MeshMap};
use shard_engine::bake::{bake_set, project_settings, Map};
use shard_engine::project::Project;

fn stats(ours: &Image, truth: &Image, cover: Option<&Image>) -> (f64, f64) {
    let n = ours.n.min(truth.n);
    let (mut sum, mut cnt) = (0.0f64, 0usize);
    let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0f64, 0.0, 0.0, 0.0, 0.0);
    for i in 0..(ours.w * ours.h) as usize {
        if cover.is_some_and(|c| c.data[i * c.n] < 0.5) {
            continue;
        }
        for c in 0..n {
            let (a, b) = (ours.data[i * ours.n + c] as f64, truth.data[i * truth.n + c] as f64);
            sum += (a - b).abs();
            cnt += 1;
            sa += a;
            sb += b;
            saa += a * a;
            sbb += b * b;
            sab += a * b;
        }
    }
    let k = cnt.max(1) as f64;
    let cov = sab / k - sa / k * sb / k;
    let corr = cov / ((saa / k - (sa / k).powi(2)).max(1e-12).sqrt() * (sbb / k - (sb / k).powi(2)).max(1e-12).sqrt());
    (sum / k * 255.0, corr)
}

fn flip(img: &Image) -> Image {
    let row = (img.w as usize) * img.n;
    let data = img.data.chunks_exact(row).rev().flatten().copied().collect();
    Image { w: img.w, h: img.h, n: img.n, data }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: shard-bake PROJECT [--res N] [--set NAME]");
    let flag = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let res: u32 = flag("--res").and_then(|v| v.parse().ok()).unwrap_or(512);
    let only = flag("--set");
    let with_names: Vec<String> = flag("--with").map(|v| v.split(',').map(|x| x.trim().to_string()).collect()).unwrap_or_default();
    let proj = Project::open(std::path::Path::new(path)).expect("open project");
    if let Some(files) = flag("--frames") {
        let bounds = |pos: &mut dyn Iterator<Item = [f32; 3]>| {
            let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
            for p in pos {
                for a in 0..3 {
                    lo[a] = lo[a].min(p[a]);
                    hi[a] = hi[a].max(p[a]);
                }
            }
            (lo, hi)
        };
        let (lo, hi) = bounds(&mut proj.mesh.vertices.iter().map(|v| v.pos));
        println!("project mesh: {lo:.4?} .. {hi:.4?}  ({} triangles)", proj.mesh.indices.len() / 3);
        for f in files.split(',') {
            match shard_engine::mesh_import::read_scene(std::path::Path::new(f)).and_then(|s| shard_engine::mesh_import::to_geom(&s)) {
                Ok(g) => {
                    let (lo, hi) = bounds(&mut g.positions.iter().map(|p| [p.x, p.y, p.z]));
                    println!("{f}: {lo:.4?} .. {hi:.4?}  ({} triangles, {} parts)", g.indices.len() / 3, g.submeshes.len());
                }
                Err(e) => println!("{f}: {e}"),
            }
        }
        return;
    }
    if std::env::var_os("SHARD_BAKE_URLS").is_some() {
        for u in &proj.bake_urls {
            println!("url {u}");
        }
    }
    let mut settings = if std::env::var_os("SHARD_BAKE_DEFAULTS").is_some() { None } else { project_settings(std::path::Path::new(path)) };
    if let Some(aa) = flag("--aa").and_then(|v| v.parse::<u32>().ok()).and_then(shard_engine::bake::Antialiasing::from_samples_per_axis) {
        settings.get_or_insert_with(Default::default).common.antialiasing = aa;
    }
    if let Some(st) = &settings {
        println!("project bake settings: antialiasing {:?}, AO {} rays, curvature {} rays radius {}, low as high {}", st.common.antialiasing, st.maps.ao.parameters.rays.rays, st.maps.curvature.parameters.mesh.rays, st.maps.curvature.parameters.mesh.sampling_radius, st.high_poly.use_low_as_high);
    }
    let only_map = std::env::var("SHARD_BAKE_ONLY").ok();
    let high = if std::env::var_os("SHARD_BAKE_NO_HIGH").is_some() {
        None
    } else {
        flag("--high").map(|v| v.split(',').map(std::path::PathBuf::from).collect::<Vec<_>>()).or_else(|| shard_engine::bake::project_high_poly(std::path::Path::new(path)).filter(|p| p.exists()).map(|p| vec![p]))
    };
    let high = high.and_then(|h| {
        let t = std::time::Instant::now();
        match shard_engine::bake::load_high_poly(&h, &proj.mesh, flag("--cache").as_deref().map(std::path::Path::new)) {
            Ok(s) => {
                println!("high poly {h:?} ({} triangles) loaded in {:.1}s", s.mesh.indices.len() / 3, t.elapsed().as_secs_f64());
                if std::env::var_os("SHARD_BAKE_URLS").is_some() {
                    let mut names: Vec<&str> = s.mesh.submeshes.iter().map(|m| m.name.as_str()).collect();
                    names.dedup();
                    println!("high parts: {names:?}");
                    println!("low parts: {:?}", proj.mesh.part_names);
                }
                Some(s)
            }
            Err(e) => {
                println!("high poly {h:?}: {e}");
                None
            }
        }
    });
    let skew = std::env::var("SHARD_BAKE_SKEW").ok().and_then(|v| v.parse::<f32>().ok()).map(shard_engine::bake::PaintMap::constant);
    let pairs_all = [(Map::AmbientOcclusion, MeshMap::AmbientOcclusion), (Map::Curvature, MeshMap::Curvature), (Map::WorldNormal, MeshMap::WorldNormal), (Map::Position, MeshMap::Position), (Map::Normal, MeshMap::NormalBase)];
    let pairs: Vec<(Map, MeshMap)> = pairs_all.into_iter().filter(|(m, _)| only_map.as_deref().is_none_or(|o| o == m.id())).collect();
    for (set, name) in proj.mesh.set_names.iter().enumerate() {
        if only.as_ref().is_some_and(|o| o != name) {
            continue;
        }
        if std::env::var_os("SHARD_BAKE_URLS").is_some() {
            let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
            for (t, tri) in proj.mesh.indices.chunks_exact(3).enumerate() {
                if proj.mesh.tri_mat[t] as usize == set {
                    for &i in tri {
                        let uv = proj.mesh.vertices[i as usize].uv;
                        for k in 0..2 {
                            lo[k] = lo[k].min(uv[k]);
                            hi[k] = hi[k].max(uv[k]);
                        }
                    }
                }
            }
            let mut parts: Vec<(String, [f32; 3], [f32; 3])> = Vec::new();
            for (t, tri) in proj.mesh.indices.chunks_exact(3).enumerate() {
                if proj.mesh.tri_mat[t] as usize != set {
                    continue;
                }
                let pn = proj.mesh.part_names.get(proj.mesh.tri_part.get(t).copied().unwrap_or(0) as usize).cloned().unwrap_or_default();
                let k = match parts.iter().position(|p| p.0 == pn) {
                    Some(k) => k,
                    None => {
                        parts.push((pn, [f32::MAX; 3], [f32::MIN; 3]));
                        parts.len() - 1
                    }
                };
                for &i in tri {
                    let p = proj.mesh.vertices[i as usize].pos;
                    for a in 0..3 {
                        parts[k].1[a] = parts[k].1[a].min(p[a]);
                        parts[k].2[a] = parts[k].2[a].max(p[a]);
                    }
                }
            }
            for (pn, lo, hi) in &parts {
                println!("part {name} / {pn}: {:.2?} .. {:.2?}", lo, hi);
            }
            println!("uv {name}: u {:.3}..{:.3} v {:.3}..{:.3}", lo[0], hi[0], lo[1], hi[1]);
        }
        let with: Vec<usize> = if with_names.iter().any(|w| w == name) {
            proj.mesh.set_names.iter().enumerate().filter(|(i, n)| *i != set && with_names.contains(n)).map(|(i, _)| i).collect()
        } else {
            Vec::new()
        };
        #[allow(unused_mut)]
        let mut settings = if std::env::var_os("SHARD_BAKE_DEFAULTS").is_some() || std::env::var_os("SHARD_BAKE_SHARED").is_some() {
            settings.clone()
        } else {
            shard_engine::bake::project_settings_for(std::path::Path::new(path), Some(name)).map(|mut st| {
                if let Some(aa) = settings.as_ref().map(|s| s.common.antialiasing).filter(|_| flag("--aa").is_some()) {
                    st.common.antialiasing = aa;
                }
                st
            })
        };
        let auto = args.iter().any(|a| a == "--auto-cage");
        if auto || args.iter().any(|a| a == "--shapes") {
            let t = std::time::Instant::now();
            let st = settings.get_or_insert_with(Default::default);
            let sets: Vec<usize> = std::iter::once(set).chain(with.iter().copied()).collect();
            match shard_engine::bake::Session::new(&proj.mesh, &sets, None).and_then(|s| s.shapes(set, st, high.as_ref(), Default::default())) {
                Ok(s) => {
                    let found = s.auto_distances();
                    println!("shapes in {:.2}s: {} cage edges, {} hard edges without a seam, {} pairs ({} unpaired)", t.elapsed().as_secs_f64(), s.shell.edges.len(), s.shell.missing_seams.len(), s.pairs.len(), s.pairs.iter().filter(|p| p.unpaired()).count());
                    println!("cage {:.4} / {:.4}: misses {:?}; auto {found:?}: misses {:?}", st.cage.max_frontal, st.cage.max_rear, s.missed(st.cage.max_frontal, st.cage.max_rear), found.and_then(|(f, r)| s.missed(f, r)));
                    if let (true, Some((f, r))) = (auto, found) {
                        (st.cage.max_frontal, st.cage.max_rear) = (f, r);
                    }
                }
                Err(e) => println!("shapes: {e}"),
            }
        }
        let t = std::time::Instant::now();
        let baked = match bake_set(&proj.mesh, set, &with, res, &pairs.iter().map(|p| p.0).collect::<Vec<_>>(), settings.as_ref(), high.as_ref(), shard_engine::bake::Paint { skew: skew.as_ref().map(|m| (m, settings.as_ref().map(|s| s.skew).unwrap_or_default())), cage: None }, &shard_engine::bake::BakeProgress::new()) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{name}: {e}");
                continue;
            }
        };
        println!("== {name}  baked {res}x{res} in {:.1}s", t.elapsed().as_secs_f64());
        let cover = proj.mesh_map(set, MeshMap::UvMask, res).or_else(|| {
            proj.mesh_map(set, MeshMap::AmbientOcclusion, res).map(|ao| Image { w: ao.w, h: ao.h, n: 1, data: ao.data.chunks_exact(ao.n).map(|p| if p[0] > 0.004 { 1.0 } else { 0.0 }).collect() })
        });
        for &(ours_id, truth_id) in &pairs {
            let (Some(ours), Some(truth)) = (baked.get(&ours_id), proj.mesh_map(set, truth_id, res)) else {
                println!("  {:<18} no reference map in the project", ours_id.id());
                continue;
            };
            if truth.w != ours.w || truth.h != ours.h {
                println!("  {:<18} reference is {}x{}, skipped", ours_id.id(), truth.w, truth.h);
                continue;
            }
            if let Ok(dir) = std::env::var("SHARD_BAKE_DUMP") {
                for (tag, img) in [("ours", ours), ("truth", &truth)] {
                    let mut b = format!("P6
{} {}
255
", img.w, img.h).into_bytes();
                    for px in img.data.chunks_exact(img.n) {
                        for c in 0..3 {
                            b.push((px[c.min(img.n - 1)].clamp(0.0, 1.0) * 255.0).round() as u8);
                        }
                    }
                    let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{name}_{}_{tag}.ppm", ours_id.id())), b);
                }
            }
            let cov = cover.as_ref().filter(|c| c.w == ours.w && c.h == ours.h);
            let (mae, corr) = stats(ours, &truth, cov);
            let (mae_f, corr_f) = stats(&flip(ours), &truth, cov);
            let (mae, corr, f) = if mae_f < mae { (mae_f, corr_f, " (flipped)") } else { (mae, corr, "") };
            println!("  {:<18} MAE {mae:6.1} of 255   corr {corr:.3}{f}", ours_id.id());
        }
    }
}
