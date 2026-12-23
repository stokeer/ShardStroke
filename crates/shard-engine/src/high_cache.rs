//! High-poly files preprocessed on disk: the geometry as the baker reads it, vertices shared, keyed by the source
//! file's path, size and time. Parsing a mesh file costs far more than reading this back.

use crate::mesh_import::BaseColors;
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use texturecraft_geom::glam::{Vec2, Vec3, Vec4};
use texturecraft_geom::{BaseColor, Mesh, SubMesh};

const MAGIC: &[u8; 8] = b"SHHIGH01";
const EXTENSION: &str = "shardhigh";
/// The oldest files go once the folder holds more than this.
const MAX_BYTES: u64 = 4 << 30;

/// `path` as the baker's mesh, from `dir` when it was read before (`dir` None: always from the file).
pub fn read(path: &Path, dir: Option<&Path>) -> Result<(Mesh, BaseColors), String> {
    let Some((dir, slot)) = dir.and_then(|d| Some((d, d.join(format!("{}.{EXTENSION}", key(path)?))))) else {
        return crate::mesh_import::read_geom(path);
    };
    if let Some(m) = std::fs::read(&slot).ok().and_then(|b| decode(&b)) {
        // the file's time is its last use
        let _ = std::fs::File::options().write(true).open(&slot).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        return Ok(m);
    }
    let (mesh, base) = crate::mesh_import::read_geom(path)?;
    let mesh = share_vertices(mesh);
    if let Err(e) = store(dir, &slot, &encode(&mesh, &base)) {
        eprintln!("[bake] high poly cache: {e}");
    }
    Ok((mesh, base))
}

fn key(path: &Path) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::canonicalize(path).ok()?.hash(&mut h);
    (meta.len(), meta.modified().ok()?).hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

fn store(dir: &Path, slot: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let part = slot.with_extension(format!("part{}", std::process::id()));
    std::fs::File::create(&part)?.write_all(bytes)?;
    std::fs::rename(&part, slot)?;
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == EXTENSION))
        .filter_map(|e| e.metadata().ok().and_then(|m| Some((m.modified().ok()?, m.len(), e.path()))))
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    for (_, len, p) in files.iter().filter(|f| f.2 != slot) {
        if total <= MAX_BYTES {
            break;
        }
        std::fs::remove_file(p)?;
        total -= len;
    }
    Ok(())
}

/// One vertex per distinct corner of every part (the readers give one per corner).
fn share_vertices(m: Mesh) -> Mesh {
    let n = m.positions.len();
    let covered: usize = m.submeshes.iter().map(|s| s.count as usize).sum();
    if covered != m.indices.len() || m.normals.len() != n || m.uvs.len() != n || !(m.colors.is_empty() || m.colors.len() == n) {
        return m;
    }
    let parts: Vec<(Vec<u32>, Vec<u32>)> = m
        .submeshes
        .par_iter()
        .map(|s| {
            let mut seen: HashMap<([u32; 8], [u32; 4]), u32> = HashMap::with_capacity(s.count as usize / 3);
            let mut keep = Vec::new();
            let idx = m.indices[s.start as usize..(s.start + s.count) as usize].iter().map(|&i| {
                let k = i as usize;
                let (p, n, u) = (m.positions[k], m.normals[k], m.uvs[k]);
                let c = m.colors.get(k).map_or([0; 4], |c| c.to_array().map(f32::to_bits));
                *seen.entry(([p.x, p.y, p.z, n.x, n.y, n.z, u.x, u.y].map(f32::to_bits), c)).or_insert_with(|| {
                    keep.push(i);
                    keep.len() as u32 - 1
                })
            });
            (idx.collect(), keep)
        })
        .collect();
    let mut out = Mesh { indices: vec![0; m.indices.len()], submeshes: m.submeshes.clone(), materials: m.materials.clone(), ..Default::default() };
    for (s, (idx, keep)) in m.submeshes.iter().zip(parts) {
        let base = out.positions.len() as u32;
        out.indices[s.start as usize..(s.start + s.count) as usize].iter_mut().zip(idx).for_each(|(o, i)| *o = base + i);
        out.positions.extend(keep.iter().map(|&i| m.positions[i as usize]));
        out.normals.extend(keep.iter().map(|&i| m.normals[i as usize]));
        out.uvs.extend(keep.iter().map(|&i| m.uvs[i as usize]));
        if !m.colors.is_empty() {
            out.colors.extend(keep.iter().map(|&i| m.colors[i as usize]));
        }
    }
    out.tangents = no_tangents(out.positions.len());
    out
}

/// The normal bakes use the low poly's tangents; the high poly's only have to be there.
fn no_tangents(n: usize) -> Vec<Vec4> {
    vec![Vec4::new(1.0, 0.0, 0.0, 1.0); n]
}

fn encode(m: &Mesh, base: &BaseColors) -> Vec<u8> {
    let mut o = Vec::with_capacity(m.positions.len() * 32 + m.indices.len() * 4 + 4096);
    o.extend(MAGIC);
    let int = |o: &mut Vec<u8>, v: usize| o.extend((v as u64).to_le_bytes());
    let floats = |o: &mut Vec<u8>, v: &mut dyn Iterator<Item = f32>| v.for_each(|f| o.extend(f.to_le_bytes()));
    let text = |o: &mut Vec<u8>, s: &str| {
        o.extend((s.len() as u64).to_le_bytes());
        o.extend(s.as_bytes());
    };
    int(&mut o, m.positions.len());
    floats(&mut o, &mut m.positions.iter().flat_map(|v| v.to_array()));
    floats(&mut o, &mut m.normals.iter().flat_map(|v| v.to_array()));
    floats(&mut o, &mut m.uvs.iter().flat_map(|v| v.to_array()));
    int(&mut o, m.colors.len());
    floats(&mut o, &mut m.colors.iter().flat_map(|v| v.to_array()));
    int(&mut o, m.indices.len());
    m.indices.iter().for_each(|i| o.extend(i.to_le_bytes()));
    int(&mut o, m.submeshes.len());
    for s in &m.submeshes {
        text(&mut o, &s.name);
        [s.material, s.start as usize, s.count as usize].into_iter().for_each(|v| int(&mut o, v));
    }
    int(&mut o, m.materials.len());
    m.materials.iter().for_each(|n| text(&mut o, n));
    int(&mut o, base.len());
    for b in base {
        int(&mut o, b.is_some() as usize);
        if let Some(b) = b {
            floats(&mut o, &mut b.factor.to_array().into_iter());
            [b.width as usize, b.height as usize, b.texels.len()].into_iter().for_each(|v| int(&mut o, v));
            o.extend(b.texels.as_flattened());
        }
    }
    o.extend(MAGIC);
    o
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    fn int(&mut self) -> Option<usize> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?) as usize)
    }
    fn text(&mut self) -> Option<String> {
        let n = self.int()?;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn rows<const N: usize, T: Send>(&mut self, n: usize, f: impl Fn([f32; N]) -> T + Sync) -> Option<Vec<T>> {
        let b = self.take(n.checked_mul(4 * N)?)?;
        Some(b.par_chunks_exact(4 * N).map(|r| f(std::array::from_fn(|k| f32::from_le_bytes(std::array::from_fn(|j| r[4 * k + j]))))).collect())
    }
}

fn decode(b: &[u8]) -> Option<(Mesh, BaseColors)> {
    let mut r = Reader(b.strip_suffix(MAGIC)?.strip_prefix(MAGIC)?);
    let n = r.int()?;
    let mut m = Mesh { positions: r.rows(n, Vec3::from_array)?, normals: r.rows(n, Vec3::from_array)?, uvs: r.rows(n, Vec2::from_array)?, tangents: no_tangents(n), ..Default::default() };
    let n = r.int()?;
    m.colors = r.rows(n, Vec4::from_array)?;
    let n = r.int()?;
    m.indices = r.take(n.checked_mul(4)?)?.par_chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    for _ in 0..r.int()? {
        let name = r.text()?;
        m.submeshes.push(SubMesh { name, material: r.int()?, start: r.int()? as u32, count: r.int()? as u32 });
    }
    for _ in 0..r.int()? {
        m.materials.push(r.text()?);
    }
    let mut base = Vec::new();
    for _ in 0..r.int()? {
        base.push(match r.int()? {
            0 => None,
            _ => {
                let factor = r.rows(1, Vec4::from_array)?[0];
                let (width, height, n) = (r.int()? as u32, r.int()? as u32, r.int()?);
                let texels = r.take(n.checked_mul(4)?)?.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
                Some(Arc::new(BaseColor { factor, width, height, texels }))
            }
        });
    }
    Some((m, base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_comes_back_the_same_from_the_cache() {
        let d = std::env::temp_dir().join(format!("shard_highcache_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (obj, cache) = (d.join("h.obj"), d.join("cache"));
        std::fs::write(&obj, "v 0 0 0\nv 1 0 0\nv 1 0 1\nv 0 0 1\nvt 0 0\nvt 1 1\nvn 0 1 0\no A_high\nusemtl Red\nf 1/1/1 3/2/1 2/1/1\nf 1/1/1 4/2/1 3/2/1\n").unwrap();
        let direct = read(&obj, None).unwrap();
        let (first, second) = (read(&obj, Some(&cache)).unwrap(), read(&obj, Some(&cache)).unwrap());
        assert_eq!(first, second);
        let corners = |m: &Mesh| m.indices.iter().map(|i| (m.positions[*i as usize], m.normals[*i as usize], m.uvs[*i as usize])).collect::<Vec<_>>();
        assert_eq!(corners(&direct.0), corners(&second.0));
        assert_eq!((direct.0.submeshes, direct.0.materials, direct.1), (second.0.submeshes, second.0.materials, second.1));
        assert_eq!(second.0.positions.len(), 4, "corners share their vertices");
        // a damaged file is read again from the source
        let slot = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
        let b = std::fs::read(&slot).unwrap();
        std::fs::write(&slot, &b[..b.len() / 2]).unwrap();
        assert_eq!(read(&obj, Some(&cache)).unwrap(), first);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
