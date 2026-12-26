//! Bitmap resources of a project (`resources/<hash>.image`) for the compositor.
//!
//! The document references a bitmap by URL (`/Name?version=<sha1>.image`); the embedded resource is
//! stored as `resources/<sha1>.image`. Images are decoded on first use, reduced with a 2x2 box filter
//! until they fit `max_dim`, and cached.


use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use shard_color::{Depth, Manager};
use shard_compose::{BitmapProvider, Image, Stored};
use shard_formats::image::{self as spp, PixelFormat};
use shard_formats::Container;

pub struct ProjectBitmaps {
    container: std::sync::RwLock<Option<Container>>,
    cache: std::sync::RwLock<HashMap<String, Option<Arc<Image>>>>,
    max_dim: u32,
    key: String,
}

/// Decoded bitmaps shared by every worker and every job (decoding big JP2 bakes is the slow part of
/// a mask preview): `(project, max_dim, resource)`.
type SharedKey = (String, u32, String);
static SHARED: std::sync::OnceLock<std::sync::Mutex<HashMap<SharedKey, Option<Arc<Image>>>>> =
    std::sync::OnceLock::new();

static KEPT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Where resources that travelled with layers from other files are kept (named by their hash).
pub fn set_kept_resources(dir: std::path::PathBuf) {
    let _ = KEPT.set(dir);
}

fn keep(member: &str, bytes: &[u8]) -> bool {
    let Some(to) = KEPT.get().and_then(|d| Some(d.join(member.strip_prefix("resources/")?))) else { return false };
    to.is_file() || (to.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok()) && std::fs::write(&to, bytes).is_ok())
}

/// Keep the resources a smart material or mask file carries.
pub fn keep_resources_of(file: &Path) {
    let Ok(mut c) = shard_formats::Container::open(file) else { return };
    let members: Vec<String> = c.members().map(|d| d.path.trim_start_matches('/').to_string()).filter(|m| m.strip_prefix("resources/").is_some_and(|n| !n.contains('/'))).collect();
    for m in members {
        if let Ok(b) = c.read(&m) {
            keep(&m, &b);
        }
    }
}

impl ProjectBitmaps {
    pub fn open(path: &Path, max_dim: u32) -> Option<Self> {
        Some(Self {
            container: std::sync::RwLock::new(Some(Container::open(path).ok()?)),
            cache: std::sync::RwLock::new(HashMap::new()),
            max_dim,
            key: path.to_string_lossy().into_owned(),
        })
    }

    /// A provider with no project behind it (an imported mesh): it serves `file:` and baked bitmaps only.
    pub fn detached(max_dim: u32) -> Self {
        Self { container: std::sync::RwLock::new(None), cache: std::sync::RwLock::new(HashMap::new()), max_dim, key: String::new() }
    }

    /// The project's provider, or a detached one when there is no project.
    pub fn open_or_detached(path: Option<&Path>, max_dim: u32) -> Option<Self> {
        match path {
            Some(p) => Self::open(p, max_dim),
            None => Some(Self::detached(max_dim)),
        }
    }

    fn read(&self, member: &str) -> Option<Vec<u8>> {
        let own = self.container.write().unwrap().as_mut().and_then(|c| c.read(member).ok());
        own.or_else(|| std::fs::read(KEPT.get()?.join(member.strip_prefix("resources/")?)).ok())
    }

    /// Copy the file behind `resource` to the kept resources, so that layers taken to another project find it.
    /// True when it is there (or is a file or built in).
    pub fn keep_resource(&self, resource: &str) -> bool {
        if resource.starts_with("file:") || !resource.contains("version=") {
            return true;
        }
        let Some(image) = Self::member_for(resource) else { return false };
        let sbsar = format!("{}.sbsar", image.trim_end_matches(".image"));
        [sbsar, image].iter().any(|m| self.read(m).is_some_and(|b| keep(m, &b)))
    }

    /// The color management of the project this provider reads.
    pub fn colour(&self) -> Arc<Manager> {
        crate::colour::of(&self.key, || {
            let root = self.container.write().unwrap().as_mut()?.decode("paint/document.bin").ok()?;
            Some(crate::colour::settings_in(root.as_object()?))
        })
    }

    /// Project file and size class of this provider (what its decoded bitmaps depend on).
    pub fn identity(&self) -> (&str, u32) {
        (&self.key, self.max_dim)
    }

    /// Decode several resources at once into the shared cache (each worker opens its own container: this
    /// provider is single-threaded). Baked mesh maps are big JP2 / PNG files, a second or more in sequence.
    pub fn preload(&self, resources: &[String]) {
        let shared = SHARED.get_or_init(Default::default);
        let todo: Vec<&String> = {
            let Ok(m) = shared.lock() else { return };
            resources
                .iter()
                .filter(|r| !m.contains_key(&(self.key.clone(), self.max_dim, (*r).clone())) && !self.cache.read().unwrap().contains_key(*r))
                .collect()
        };
        if todo.len() < 2 || self.key.is_empty() {
            return;
        }
        let path = std::path::PathBuf::from(&self.key);
        let max_dim = self.max_dim;
        std::thread::scope(|s| {
            for r in todo {
                let path = &path;
                s.spawn(move || {
                    if let Some(p) = ProjectBitmaps::open(path, max_dim) {
                        let _ = p.bitmap(r);
                    }
                });
            }
        });
    }

    /// Every `.image` resource URL listed in the project's `resources.toc` (UTF-16BE strings).
    pub fn resource_urls(&self) -> Vec<String> {
        let Some(bytes) = self.read("resources.toc") else { return Vec::new() };
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        let text = String::from_utf16_lossy(&units);
        let mut out: Vec<String> = Vec::new();
        let mut cur = String::new();
        for ch in text.chars().chain(std::iter::once('\0')) {
            if ch == ' ' || ch.is_ascii_graphic() {
                cur.push(ch);
            } else {
                if cur.starts_with('/') && cur.contains("?version=") && !out.contains(&cur) {
                    out.push(cur.clone());
                }
                cur.clear();
            }
        }
        out
    }

    /// Parameter interface of a procedural resource (the `.sbsar` embedded in the project).
    pub fn sbsar_interface(&self, resource: &str) -> Option<shard_formats::sbsar::Interface> {
        if let Some(path) = resource.strip_prefix("file:") {
            let bytes = std::fs::read(path).ok()?;
            return shard_formats::sbsar::Interface::from_sbsar(&bytes).ok();
        }
        let member = Self::member_for(resource)?;
        let member = format!("{}.sbsar", member.trim_end_matches(".image"));
        let bytes = self.read(&member)?;
        shard_formats::sbsar::Interface::from_sbsar(&bytes).ok()
    }

    fn member_for(resource: &str) -> Option<String> {
        let v = resource.split("version=").nth(1)?;
        let hash: String = v.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        (!hash.is_empty()).then(|| format!("resources/{hash}.image"))
    }

    /// Decode `resource` at up to `max_dim` without touching any cache (one-off, large uploads).
    pub fn bitmap_full(&self, resource: &str, max_dim: u32) -> Option<Image> {
        self.load_with(resource, max_dim)
    }

    fn load(&self, resource: &str) -> Option<Image> {
        self.load_with(resource, self.max_dim)
    }

    /// The `.sbsar` archive of a procedural resource (project member or shelf file).
    pub fn sbsar_bytes(&self, resource: &str) -> Option<Vec<u8>> {
        if let Some(path) = resource.strip_prefix("file:") {
            return std::fs::read(path).ok();
        }
        let member = Self::member_for(resource)?;
        let member = format!("{}.sbsar", member.trim_end_matches(".image"));
        self.read(&member)
    }

    /// Bitmap `index` embedded in the compiled graph of a procedural resource (`<resource>#e<index>`).
    fn load_embedded(&self, resource: &str, index: usize, max_dim: u32) -> Option<Image> {
        let bytes = if let Some(path) = resource.strip_prefix("file:") {
            std::fs::read(path).ok()?
        } else {
            let member = Self::member_for(resource)?;
            let member = format!("{}.sbsar", member.trim_end_matches(".image"));
            self.read(&member)?
        };
        let imgs = shard_formats::sbsar::embedded_images(&bytes);
        let e = imgs.get(index)?;
        let mut out = Image { w: e.w, h: e.h, n: e.comps, data: e.data.iter().map(|b| *b as f32 / 255.0).collect() };
        while out.w > max_dim || out.h > max_dim {
            out = halve(&out);
        }
        Some(out)
    }

    fn load_with(&self, resource: &str, max_dim: u32) -> Option<Image> {
        if let Some((base, idx)) = resource.rsplit_once("#e") {
            if let Ok(i) = idx.parse::<usize>() {
                return self.load_embedded(base, i, max_dim);
            }
        }
        if let Some(path) = resource.strip_prefix("file:") {
            let mut img = read_image_file(Path::new(path))?;
            while img.w.max(img.h) > max_dim {
                img = halve(&img);
            }
            remember(resource, stored_in(Path::new(path)));
            return Some(img);
        }
        if let Some(path) = resource.strip_prefix(crate::bake::BAKED) {
            let mut img = read_image_file(Path::new(path))?;
            while img.w.max(img.h) > max_dim {
                img = halve(&img);
            }
            return Some(img);
        }
        let member = Self::member_for(resource)?;
        // some resources (Painter-baked mesh maps) are stored under the bare hash, without `.image`
        let bare = member.trim_end_matches(".image").to_string();
        let bytes = self.read(&member).or_else(|| self.read(&bare))?;
        let mut img = spp::decode(&bytes).ok()?;
        drop(bytes);
        let rgba = img.to_rgba_f32().ok()?;
        let depth = match img.format {
            PixelFormat::Lum8 | PixelFormat::Bgra8 => Depth::Int8,
            PixelFormat::Lum16 | PixelFormat::Rgba16 => Depth::Int16,
            _ => Depth::Float,
        };
        remember(resource, Stored { depth, icc: img.icc.take().map(Arc::new) });
        let n = if img.format.is_grey() { 1 } else { 3 };
        let mut data = Vec::with_capacity((img.width * img.height) as usize * n);
        for px in rgba.chunks_exact(4) {
            data.extend_from_slice(&px[..n]);
        }
        let mut out = Image { w: img.width, h: img.height, n, data };
        while out.w > max_dim || out.h > max_dim {
            out = halve(&out);
        }
        Some(out)
    }
}

fn remember(resource: &str, how: Stored) {
    if let Ok(mut w) = STORED.get_or_init(Default::default).lock() {
        w.insert(resource.to_string(), how);
    }
}

/// How the decoded resources are stored in the project or on disk.
static STORED: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Stored>>> = std::sync::OnceLock::new();

/// How `resource` is stored, once it was decoded.
pub fn stored(resource: &str) -> Stored {
    STORED.get().and_then(|w| w.lock().ok()).and_then(|w| w.get(resource).cloned()).unwrap_or_default()
}

impl BitmapProvider for ProjectBitmaps {
    fn stored(&self, resource: &str) -> Stored {
        stored(resource)
    }

    fn bitmap(&self, resource: &str) -> Option<Arc<Image>> {
        if let Some(hit) = self.cache.read().unwrap().get(resource) {
            return hit.clone();
        }
        let shared = SHARED.get_or_init(Default::default);
        let k = (self.key.clone(), self.max_dim, resource.to_string());
        if let Some(hit) = shared.lock().ok().and_then(|m| m.get(&k).cloned()) {
            self.cache.write().unwrap().insert(resource.to_string(), hit.clone());
            return hit;
        }
        let loaded = self.load(resource).map(Arc::new);
        if let Ok(mut m) = shared.lock() {
            m.insert(k, loaded.clone());
        }
        self.cache.write().unwrap().insert(resource.to_string(), loaded.clone());
        loaded
    }
}

fn halve(i: &Image) -> Image {
    let (w, h) = ((i.w / 2).max(1), (i.h / 2).max(1));
    let mut data = Vec::with_capacity((w * h) as usize * i.n);
    for y in 0..h {
        for x in 0..w {
            for c in 0..i.n {
                let mut acc = 0.0;
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let sx = (x * 2 + dx).min(i.w - 1);
                    let sy = (y * 2 + dy).min(i.h - 1);
                    acc += i.data[((sy * i.w + sx) as usize) * i.n + c];
                }
                data.push(acc * 0.25);
            }
        }
    }
    Image { w, h, n: i.n, data }
}

/// A picture file: 16-bit PNG at full precision, any other image (TGA, EXR, JPEG, TIFF...) through
/// `texturecraft-formats`; grey when every texel is.
pub fn read_image_file(path: &Path) -> Option<Image> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")) {
        if let Ok(img) = crate::oracle::read_png(path) {
            return Some(img);
        }
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.starts_with(&EXR) {
        return read_exr(&bytes);
    }
    let d = texturecraft_formats::decode_image(&bytes).ok()?;
    let grey = d.rgba.iter().all(|p| p[0] == p[1] && p[1] == p[2]);
    let n = if grey { 1 } else { 3 };
    let data = d.rgba.iter().flat_map(|p| p[..n].to_vec()).collect();
    Some(Image { w: d.width, h: d.height, n, data })
}

const EXR: [u8; 4] = [0x76, 0x2f, 0x31, 0x01];

/// The color channels of an EXR file, or its first channel when it has no red, green and blue.
fn read_exr(bytes: &[u8]) -> Option<Image> {
    use exr::prelude::{read, ReadChannels, ReadLayers};
    let img = read().no_deep_data().largest_resolution_level().all_channels().first_valid_layer().all_attributes().from_buffered(std::io::Cursor::new(bytes)).ok()?;
    let list = &img.layer_data.channel_data.list;
    let named = |n: &str| list.iter().find(|c| c.name.to_string().eq_ignore_ascii_case(n));
    let used = match (named("R"), named("G"), named("B")) {
        (Some(r), Some(g), Some(b)) => vec![r, g, b],
        _ => vec![named("Y").or_else(|| list.first())?],
    };
    let (w, h, n) = (img.layer_data.size.width(), img.layer_data.size.height(), used.len());
    let mut data = vec![0.0; w * h * n];
    for (k, c) in used.iter().enumerate() {
        data.iter_mut().skip(k).step_by(n).zip(c.sample_data.values_as_f32()).for_each(|(to, v)| *to = v);
    }
    Some(Image { w: w as u32, h: h as u32, n, data })
}

/// The depth and ICC profile of a picture file.
fn stored_in(path: &Path) -> Stored {
    let mut out = Stored::default();
    let Ok(bytes) = std::fs::read(path) else { return out };
    if bytes.starts_with(&EXR) || bytes.starts_with(b"#?") {
        out.depth = Depth::Float;
        return out;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format();
    if let Some(mut dec) = reader.ok().and_then(|r| r.into_decoder().ok()) {
        use image::ImageDecoder;
        out.icc = dec.icc_profile().ok().flatten().or_else(|| shard_color::icc::in_tiff(&bytes)).map(Arc::new);
        out.depth = match dec.color_type() {
            image::ColorType::L16 | image::ColorType::La16 | image::ColorType::Rgb16 | image::ColorType::Rgba16 => Depth::Int16,
            image::ColorType::Rgb32F | image::ColorType::Rgba32F => Depth::Float,
            _ => Depth::Int8,
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_and_color_exr_files_are_read() {
        use exr::prelude::*;
        let written = |channels: AnyChannels<FlatSamples>| {
            let mut out = std::io::Cursor::new(Vec::new());
            exr::prelude::Image::from_channels((2, 1), channels).write().to_buffered(&mut out).unwrap();
            read_exr(&out.into_inner()).unwrap()
        };
        let channel = |n: &str, v: [f32; 2]| AnyChannel::new(n, FlatSamples::F32(v.to_vec()));
        let grey = written(AnyChannels::sort(SmallVec::from_vec(vec![channel("Y", [0.25, 2.0])])));
        assert_eq!((grey.n, grey.data), (1, vec![0.25, 2.0]));
        let rgb = written(AnyChannels::sort(SmallVec::from_vec(vec![channel("R", [1.0, 2.0]), channel("G", [3.0, 4.0]), channel("B", [5.0, 6.0])])));
        assert_eq!((rgb.n, rgb.data), (3, vec![1.0, 3.0, 5.0, 2.0, 4.0, 6.0]));
    }
}
