//! OpenColorIO configurations (`config.ocio`, profile versions 1 and 2): color spaces, roles, displays and views, and
//! the transforms between them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::ops::{invert, mul, Curve, Negative, Op, Transform, M34};
use crate::primaries::{self as pr, Primaries};
use crate::yaml::{self, Node, Value};

#[derive(Debug, Clone, Default)]
pub struct Space {
    pub name: String,
    pub aliases: Vec<String>,
    pub family: String,
    /// Holds data: never converted.
    pub data: bool,
    /// Described from the display side.
    display: bool,
    to_ref: Option<Node>,
    from_ref: Option<Node>,
}

#[derive(Debug, Clone, Default)]
struct View {
    name: String,
    space: String,
    transform: String,
    looks: String,
}

#[derive(Default)]
pub struct Config {
    pub name: String,
    version: u32,
    dirs: Vec<PathBuf>,
    roles: HashMap<String, String>,
    pub spaces: Vec<Space>,
    displays: Vec<(String, Vec<View>)>,
    inactive: Vec<String>,
    view_transforms: Vec<(String, Node)>,
    default_view: String,
    looks: Vec<Node>,
    files: Mutex<HashMap<(PathBuf, bool), Vec<Op>>>,
}

const ACES: &str = include_str!("aces.ocio");
const STANDARD: &str = include_str!("standard.ocio");
/// The configurations that come with the program: `(id, name shown)`.
pub const BUILT_IN: &[(&str, &str)] = &[("aces", "ACES"), ("standard", "Standard (sRGB)")];

/// The built-in configuration a project's `path` stands for (`ocio/aces_1.2` and the like).
pub fn built_in(path: &str) -> Option<&'static str> {
    let p = path.replace('\\', "/").to_ascii_lowercase();
    if Path::new(path).is_absolute() || p.ends_with(".ocio") {
        return None;
    }
    let last = p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    if last.is_empty() || last.starts_with("aces") {
        return Some("aces");
    }
    (last == "standard" || p.starts_with("ocio/")).then_some("standard")
}

const DEPTH: usize = 16;

impl Config {
    /// The configuration `path` names: a built-in one, a file, or a folder with a `config.ocio`.
    pub fn open(path: &str) -> Result<Arc<Config>, String> {
        type Known = (Option<std::time::SystemTime>, Arc<Config>);
        static OPEN: std::sync::OnceLock<Mutex<HashMap<String, Known>>> = std::sync::OnceLock::new();
        let open = OPEN.get_or_init(Default::default);
        let id = built_in(path);
        let file = PathBuf::from(path);
        let file = if file.is_dir() { file.join("config.ocio") } else { file };
        let time = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let key = id.map_or_else(|| path.to_string(), str::to_string);
        if let Some(c) = open.lock().ok().and_then(|m| m.get(&key).filter(|k| k.0 == time).map(|k| k.1.clone())) {
            return Ok(c);
        }
        let c = match id {
            Some("aces") => Config::parse(ACES, Path::new("")),
            Some(_) => Config::parse(STANDARD, Path::new("")),
            None => {
                let text = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
                Config::parse(&String::from_utf8_lossy(&text), file.parent().unwrap_or(Path::new("")))
            }
        }?;
        let c = Arc::new(c);
        if let Ok(mut m) = open.lock() {
            m.insert(key, (time, c.clone()));
        }
        Ok(c)
    }

    pub fn parse(text: &str, dir: &Path) -> Result<Config, String> {
        let root = yaml::parse(text)?;
        let version = root.text("ocio_profile_version").split('.').next().and_then(|v| v.trim().parse().ok()).ok_or("not a color configuration")?;
        let mut c = Config { name: root.text("name").to_string(), version, ..Default::default() };
        let search = root.get("search_path").map(|n| n.strings()).unwrap_or_default();
        c.dirs = search
            .iter()
            .flat_map(|s| split_paths(s))
            .map(|s| dir.join(s))
            .chain([dir.to_path_buf()])
            .collect();
        c.roles = root.get("roles").map(|r| r.entries().iter().map(|(k, v)| (k.to_lowercase(), v.str().to_string())).collect()).unwrap_or_default();
        for (key, display) in [("colorspaces", false), ("display_colorspaces", true)] {
            for n in root.get(key).map(|n| n.items()).unwrap_or_default() {
                let any = |keys: &[&str]| keys.iter().find_map(|k| n.get(k).filter(|t| !matches!(t.v, Value::Null) || !t.tag.is_empty()).cloned());
                c.spaces.push(Space {
                    name: n.text("name").to_string(),
                    aliases: n.get("aliases").map(|a| a.strings()).unwrap_or_default(),
                    family: n.text("family").to_string(),
                    data: n.text("isdata") == "true",
                    display,
                    to_ref: any(&["to_reference", "to_scene_reference", "to_display_reference"]),
                    from_ref: any(&["from_reference", "from_scene_reference", "from_display_reference"]),
                });
            }
        }
        if c.spaces.is_empty() {
            return Err("the configuration has no color spaces".into());
        }
        let view = |n: &Node| View {
            name: n.text("name").to_string(),
            space: [n.text("colorspace"), n.text("display_colorspace")].into_iter().find(|s| !s.is_empty()).unwrap_or("").to_string(),
            transform: n.text("view_transform").to_string(),
            looks: n.text("looks").to_string(),
        };
        let shared: Vec<View> = root.get("shared_views").map(|n| n.items()).unwrap_or_default().iter().map(view).collect();
        let active = |key: &str| root.get(key).map(|n| n.strings()).unwrap_or_default();
        let (on_displays, on_views) = (active("active_displays"), active("active_views"));
        for (name, views) in root.get("displays").map(|n| n.entries()).unwrap_or_default() {
            let mut out = Vec::new();
            for n in views.items() {
                match n.tag.as_str() {
                    "Views" => out.extend(n.strings().iter().filter_map(|s| shared.iter().find(|v| v.name == *s)).map(|v| {
                        let own = v.space == "<USE_DISPLAY_NAME>";
                        View { space: if own { name.clone() } else { v.space.clone() }, ..v.clone() }
                    })),
                    _ => out.push(view(n)),
                }
            }
            out.retain(|v| on_views.is_empty() || on_views.contains(&v.name));
            if !out.is_empty() && (on_displays.is_empty() || on_displays.contains(name)) {
                c.displays.push((name.clone(), out));
            }
        }
        c.inactive = active("inactive_colorspaces");
        c.default_view = root.text("default_view_transform").to_string();
        c.view_transforms = root.get("view_transforms").map(|n| n.items()).unwrap_or_default().iter().map(|n| (n.text("name").to_string(), n.clone())).collect();
        c.looks = root.get("looks").map(|n| n.items().to_vec()).unwrap_or_default();
        Ok(c)
    }

    pub fn role(&self, name: &str) -> Option<&str> {
        self.roles.get(name).map(String::as_str)
    }

    /// The space of the role whose name ends with `end` (`..._bitmap_import_8bit`).
    pub fn role_ending(&self, end: &str) -> Option<String> {
        let name = self.roles.iter().find(|r| r.0.ends_with(end))?.1;
        self.space(name).map(|s| s.name.clone())
    }

    /// The space called `name`: its name, one of its other names, or a role.
    pub fn space(&self, name: &str) -> Option<&Space> {
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let find = |name: &str| self.spaces.iter().find(|s| same(&s.name, name)).or_else(|| self.spaces.iter().find(|s| s.aliases.iter().any(|a| same(a, name))));
        find(name).or_else(|| find(self.roles.get(&name.to_lowercase())?))
    }

    /// The space whose name appears in `text` (a file name): the one that ends furthest right, then the longest.
    pub fn space_in(&self, text: &str) -> Option<&Space> {
        let text = text.to_lowercase();
        let mut best: Option<((usize, usize), &Space)> = None;
        for s in &self.spaces {
            for n in std::iter::once(&s.name).chain(&s.aliases) {
                let Some(at) = text.rfind(&n.to_lowercase()).filter(|_| !n.is_empty()) else { continue };
                let k = (at + n.len(), n.len());
                if best.as_ref().is_none_or(|b| k > b.0) {
                    best = Some((k, s));
                }
            }
        }
        best.map(|b| b.1)
    }

    /// The spaces to choose from: the ones that can be read, or with `write` written.
    pub fn names(&self, write: bool) -> Vec<&Space> {
        self.spaces
            .iter()
            .filter(|s| !self.inactive.contains(&s.name))
            .filter(|s| {
                let (own, other) = if write { (&s.from_ref, &s.to_ref) } else { (&s.to_ref, &s.from_ref) };
                match (own, other) {
                    (Some(t), _) => known(t, false),
                    (None, Some(t)) => known(t, true),
                    _ => true,
                }
            })
            .collect()
    }

    /// `(display, view)` of every view that can be computed.
    pub fn views(&self) -> Vec<(String, String)> {
        let vt = |v: &View| {
            let n = self.view_transforms.iter().find(|t| t.0 == v.transform);
            v.transform.is_empty() || n.is_some_and(|t| t.1.get("from_scene_reference").or(t.1.get("from_reference")).is_none_or(|t| known(t, false)))
        };
        let ends = |v: &View| self.space(&v.space).is_some_and(|s| s.data || s.from_ref.as_ref().map_or_else(|| s.to_ref.as_ref().is_none_or(|t| known(t, true)), |t| known(t, false)));
        self.displays.iter().flat_map(|(d, vs)| vs.iter().filter(|v| vt(v) && ends(v)).map(|v| (d.clone(), v.name.clone()))).collect()
    }

    pub fn convert(&self, from: &str, to: &str) -> Result<Transform, String> {
        Ok(Transform::new(self.convert_ops(from, to, 0)?))
    }

    fn convert_ops(&self, from: &str, to: &str, depth: usize) -> Result<Vec<Op>, String> {
        let find = |n: &str| self.space(n).ok_or_else(|| format!("no color space named {n}"));
        let (a, b) = (find(from)?, find(to)?);
        if a.data || b.data || a.name == b.name {
            return Ok(Vec::new());
        }
        let mut ops = self.to_ref(a, depth)?;
        if a.display != b.display {
            let view = self.view_transforms.iter().find(|t| t.0 == self.default_view).or(self.view_transforms.first()).ok_or("no view transform between scene and display")?;
            ops.extend(self.view_ops(&view.1, a.display, depth)?);
        }
        ops.extend(self.from_ref(b, depth)?);
        Ok(ops)
    }

    fn view_ops(&self, n: &Node, to_scene: bool, depth: usize) -> Result<Vec<Op>, String> {
        let (own, other) = match to_scene {
            false => (["from_scene_reference", "from_reference"], ["to_scene_reference", "to_reference"]),
            true => (["to_scene_reference", "to_reference"], ["from_scene_reference", "from_reference"]),
        };
        if let Some(t) = own.iter().find_map(|k| n.get(k)) {
            return self.ops(t, false, depth);
        }
        other.iter().find_map(|k| n.get(k)).map_or(Ok(Vec::new()), |t| self.ops(t, true, depth))
    }

    fn to_ref(&self, s: &Space, depth: usize) -> Result<Vec<Op>, String> {
        match (&s.to_ref, &s.from_ref) {
            (Some(t), _) => self.ops(t, false, depth),
            (None, Some(t)) => self.ops(t, true, depth),
            _ => Ok(Vec::new()),
        }
        .map_err(|e| format!("{}: {e}", s.name))
    }

    fn from_ref(&self, s: &Space, depth: usize) -> Result<Vec<Op>, String> {
        match (&s.from_ref, &s.to_ref) {
            (Some(t), _) => self.ops(t, false, depth),
            (None, Some(t)) => self.ops(t, true, depth),
            _ => Ok(Vec::new()),
        }
        .map_err(|e| format!("{}: {e}", s.name))
    }

    /// From space `from` to the picture `view` of `display` shows, encoded for that display.
    pub fn view(&self, from: &str, display: &str, view: &str) -> Result<Transform, String> {
        let v = self.displays.iter().find(|d| d.0 == display).and_then(|d| d.1.iter().find(|v| v.name == view)).ok_or_else(|| format!("no view {view} on {display}"))?;
        let mut ops = Vec::new();
        let mut at = from.to_string();
        for l in v.looks.split(',').map(str::trim).filter(|l| !l.is_empty()) {
            let (undo, name) = (l.starts_with('-'), l.trim_start_matches(['+', '-']));
            let look = self.looks.iter().find(|n| n.text("name") == name).ok_or_else(|| format!("no look named {name}"))?;
            let space = look.text("process_space").to_string();
            ops.extend(self.convert_ops(&at, &space, 0)?);
            let (key, undo) = if undo && look.get("inverse_transform").is_some() { ("inverse_transform", false) } else { ("transform", undo) };
            if let Some(t) = look.get(key) {
                ops.extend(self.ops(t, undo, 0)?);
            }
            at = space;
        }
        if v.transform.is_empty() {
            ops.extend(self.convert_ops(&at, &v.space, 0)?);
        } else {
            let find = |n: &str| self.space(n).ok_or_else(|| format!("no color space named {n}"));
            let t = self.view_transforms.iter().find(|t| t.0 == v.transform).ok_or_else(|| format!("no view transform named {}", v.transform))?;
            let (a, b) = (find(&at)?, find(&v.space)?);
            ops.extend(self.to_ref(a, 0)?);
            ops.extend(self.view_ops(&t.1, false, 0)?);
            ops.extend(self.from_ref(b, 0)?);
        }
        Ok(Transform::new(ops))
    }

    fn ops(&self, n: &Node, undo: bool, depth: usize) -> Result<Vec<Op>, String> {
        if depth > DEPTH {
            return Err("transforms refer to each other in a circle".into());
        }
        let undo = undo != (n.text("direction") == "inverse");
        let mut ops = match n.tag.as_str() {
            "GroupTransform" => {
                let mut out = Vec::new();
                for c in n.get("children").map(|c| c.items()).unwrap_or_default() {
                    out.extend(self.ops(c, false, depth + 1)?);
                }
                out
            }
            "ColorSpaceTransform" => {
                let (a, b) = (n.text("src"), n.text("dst"));
                return if undo { self.convert_ops(b, a, depth + 1) } else { self.convert_ops(a, b, depth + 1) };
            }
            "FileTransform" => self.file(n.text("src"), matches!(n.text("interpolation"), "best" | "tetrahedral"))?,
            _ => simple(n, self.version)?,
        };
        if undo {
            ops = ops.iter().rev().map(|o| o.inverted()).collect::<Result<_, _>>()?;
        }
        Ok(ops)
    }

    fn file(&self, src: &str, tetrahedral: bool) -> Result<Vec<Op>, String> {
        let path = self.dirs.iter().map(|d| d.join(src)).find(|p| p.is_file()).ok_or_else(|| format!("{src} not found"))?;
        let key = (path, tetrahedral);
        if let Some(ops) = self.files.lock().ok().and_then(|m| m.get(&key).cloned()) {
            return Ok(ops);
        }
        let ops = crate::lut::load(&key.0, tetrahedral)?;
        if let Ok(mut m) = self.files.lock() {
            m.insert(key, ops.clone());
        }
        Ok(ops)
    }
}

/// `a:b:c`, without splitting a drive letter off.
fn split_paths(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in s.split(':') {
        match out.last_mut() {
            Some(l) if l.len() == 1 && part.starts_with(['/', '\\']) => *l = format!("{l}:{part}"),
            _ => out.push(part.to_string()),
        }
    }
    out.retain(|p| !p.is_empty());
    out
}

/// Whether transform `n` can be computed, without reading its files.
fn known(n: &Node, undo: bool) -> bool {
    let undo = undo != (n.text("direction") == "inverse");
    match n.tag.as_str() {
        "GroupTransform" => n.get("children").map(|c| c.items()).unwrap_or_default().iter().all(|c| known(c, undo)),
        "ColorSpaceTransform" => true,
        "FileTransform" => {
            let ext = n.text("src").rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            matches!(ext.as_str(), "spi1d" | "spimtx") || (!undo && matches!(ext.as_str(), "spi3d" | "cube"))
        }
        _ => simple(n, 2).is_ok_and(|ops| !undo || ops.iter().all(|o| o.inverted().is_ok())),
    }
}

fn three(n: &Node, key: &str, default: f32) -> [f32; 3] {
    let v = n.get(key).map(|v| v.numbers()).unwrap_or_default();
    match v[..] {
        [a] => [a as f32; 3],
        [r, g, b, ..] => [r as f32, g as f32, b as f32],
        _ => [default; 3],
    }
}

fn simple(n: &Node, version: u32) -> Result<Vec<Op>, String> {
    let one = |key: &str, default: f64| n.get(key).and_then(|v| v.numbers().first().copied()).unwrap_or(default);
    let mirror = n.text("style") == "mirror";
    Ok(match n.tag.as_str() {
        "MatrixTransform" => {
            let m = n.get("matrix").map(|v| v.numbers()).unwrap_or_default();
            let o = n.get("offset").map(|v| v.numbers()).unwrap_or_default();
            let mut out: M34 = std::array::from_fn(|r| std::array::from_fn(|c| f64::from(r == c)));
            for (r, row) in out.iter_mut().enumerate() {
                if m.len() == 16 {
                    row[..3].copy_from_slice(&m[r * 4..r * 4 + 3]);
                }
                row[3] = o.get(r).copied().unwrap_or(0.0);
            }
            vec![Op::matrix(out)]
        }
        "ExponentTransform" => {
            let neg = match n.text("style") {
                "mirror" => Negative::Mirror,
                "pass_thru" => Negative::Pass,
                _ => Negative::Clamp,
            };
            vec![Op::Power { e: three(n, "value", 1.0), neg }]
        }
        "ExponentWithLinearTransform" => vec![Op::MonCurve { gamma: three(n, "gamma", 1.0), offset: three(n, "offset", 0.0), inverse: false, mirror }],
        "LogTransform" => vec![Op::Log { base: one("base", 2.0) as f32, log_slope: [1.0; 3], log_off: [0.0; 3], lin_slope: [1.0; 3], lin_off: [0.0; 3], brk: None, inverse: false }],
        "LogAffineTransform" | "LogCameraTransform" => vec![Op::Log {
            base: one("base", 2.0) as f32,
            log_slope: three(n, "log_side_slope", 1.0),
            log_off: three(n, "log_side_offset", 0.0),
            lin_slope: three(n, "lin_side_slope", 1.0),
            lin_off: three(n, "lin_side_offset", 0.0),
            brk: n.get("lin_side_break").map(|_| (three(n, "lin_side_break", 0.0), n.get("linear_slope").map(|_| three(n, "linear_slope", 1.0)))),
            inverse: false,
        }],
        "CDLTransform" => vec![Op::Cdl {
            slope: three(n, "slope", 1.0),
            offset: three(n, "offset", 0.0),
            power: three(n, "power", 1.0),
            sat: one("saturation", one("sat", 1.0)) as f32,
            clamp: n.text("style") == "asc" || version < 2,
            inverse: false,
        }],
        "RangeTransform" => {
            let held = n.text("style") != "noClamp";
            let (a, b) = (one("min_in_value", 0.0), one("max_in_value", 1.0));
            let (c, d) = (one("min_out_value", a), one("max_out_value", b));
            let has = |k: &str| held && n.get(k).is_some();
            let scale = if has("min_in_value") && has("max_in_value") && b != a { (d - c) / (b - a) } else { 1.0 };
            vec![Op::Range {
                scale: scale as f32,
                offset: (c - a * scale) as f32,
                lo: if has("min_in_value") { a as f32 } else { f32::MIN },
                hi: if has("max_in_value") { b as f32 } else { f32::MAX },
            }]
        }
        "AllocationTransform" => {
            let v = n.get("vars").map(|v| v.numbers()).unwrap_or_default();
            let (lo, hi, off) = (v.first().copied().unwrap_or(0.0), v.get(1).copied().unwrap_or(1.0), v.get(2).copied().unwrap_or(0.0));
            let k = 1.0 / (hi - lo);
            let fit: M34 = std::array::from_fn(|r| std::array::from_fn(|c| if c == 3 { -lo * k } else { k * f64::from(r == c) }));
            let log = Op::Log { base: 2.0, log_slope: [1.0; 3], log_off: [0.0; 3], lin_slope: [1.0; 3], lin_off: [off as f32; 3], brk: None, inverse: false };
            if n.text("allocation") == "lg2" { vec![log, Op::matrix(fit)] } else { vec![Op::matrix(fit)] }
        }
        "BuiltinTransform" => built_in_transform(n.text("style"))?,
        "" => Vec::new(),
        t => return Err(format!("{t} is not supported")),
    })
}

fn scale(k: f64) -> Op {
    Op::matrix3(&[[k, 0.0, 0.0], [0.0, k, 0.0], [0.0, 0.0, k]])
}

fn held(lo: f32, hi: f32) -> Op {
    Op::Range { scale: 1.0, offset: 0.0, lo, hi }
}

/// An output transform of ACES 1, from ACES2065-1 to CIE XYZ relative to D65.
fn aces1_output(name: &str) -> Option<Vec<Op>> {
    use crate::aces::{HDR_1000, HDR_108, HDR_2000, HDR_4000, ODT_48, RRT};
    let adapted = |p: &Primaries| Op::matrix3(&mul(&pr::adapt(p[3], pr::D65), &pr::to_xyz(p)));
    let from_black = |white: f64, black: f64| {
        let k = 1.0 / (white - black);
        Op::matrix(std::array::from_fn(|r| std::array::from_fn(|c| if c == 3 { -black * k } else { k * f64::from(r == c) })))
    };
    let mut ops = vec![Op::AcesRender];
    let hdr = [("HDR-VIDEO-1000nit-15nit-", 1000.0, HDR_1000), ("HDR-VIDEO-2000nit-15nit-", 2000.0, HDR_2000), ("HDR-VIDEO-4000nit-15nit-", 4000.0, HDR_4000), ("HDR-CINEMA-108nit-7.2nit-", 108.0, HDR_108)];
    if let Some((limit, (_, peak, knots))) = hdr.into_iter().find_map(|h| Some((name.strip_prefix(h.0)?, h))) {
        let limit = match limit {
            "REC2020lim_1.1" => pr::REC2020,
            "P3lim_1.1" => pr::P3,
            _ => return None,
        };
        let to_limit = invert(&pr::to_xyz(&limit)).map(|m| mul(&m, &pr::to_xyz(&pr::AP1)))?;
        ops.extend([Op::AcesTone(knots), from_black(peak, 0.0001), Op::matrix3(&to_limit), held(0.0, 1.0), Op::matrix3(&pr::to_xyz(&limit)), Op::matrix3(&pr::adapt(pr::D60, pr::D65)), scale(peak * 0.01)]);
        return Some(ops);
    }
    ops.extend([Op::AcesTone(RRT), Op::AcesTone(ODT_48), from_black(48.0, 0.02)]);
    let limited = |p: &Primaries| [Op::matrix3(&pr::between(&pr::AP1, p)), held(0.0, 1.0), Op::matrix3(&pr::to_xyz(p))];
    let d60 = Op::matrix3(&pr::to_xyz(&pr::AP1));
    let from_dci = Op::matrix3(&pr::adapt(pr::DCI, pr::D65));
    let white = |w: f32, k: f64| [held(f32::MIN, w), scale(k)];
    match name {
        "SDR-CINEMA_1.0" => ops.push(adapted(&pr::AP1)),
        "SDR-VIDEO_1.0" => ops.extend([Op::AcesDim, adapted(&pr::AP1)]),
        "SDR-CINEMA-REC709lim_1.1" => ops.extend(limited(&pr::REC709)),
        "SDR-VIDEO-REC709lim_1.1" | "SDR-VIDEO-P3lim_1.1" => {
            ops.push(Op::AcesDim);
            ops.extend(limited(if name.contains("P3") { &pr::P3 } else { &pr::REC709 }));
        }
        "SDR-CINEMA-D60sim-D65_1.1" => {
            ops.extend(white(1.0, 0.964));
            ops.push(d60);
        }
        "SDR-VIDEO-D60sim-D65_1.0" => {
            ops.extend(white(1.0, 0.955));
            ops.extend([Op::AcesDim, d60]);
        }
        "SDR-CINEMA-D60sim-DCI_1.0" => {
            ops.push(Op::AcesRollWhite(0.918));
            ops.extend(white(0.918, 0.96));
            ops.extend([d60, from_dci]);
        }
        "SDR-CINEMA-D65sim-DCI_1.1" => {
            ops.push(Op::AcesRollWhite(0.908));
            ops.extend(white(0.908, 0.9575));
            ops.extend([adapted(&pr::AP1), from_dci]);
        }
        _ => return None,
    }
    Some(ops)
}

/// An output transform of ACES 2, `HDR-1000nit-P3-D65`: the peak and the gamut of the screen; with `-D60-in-`, the
/// gamut has a D60 white shown on the screen named after it.
fn aces2_output(name: &str) -> Option<Vec<Op>> {
    let (range, gamut) = name.strip_suffix("_2.0")?.split_once("nit-")?;
    let (nits, linear) = match range {
        // a cinema screen shows 100 nits as 48
        "HDR-108" => (225.0, 0.48),
        "HDR-300" => (625.0, 0.48),
        "SDR-100" => (100.0, 1.0),
        "HDR-500" => (500.0, 1.0),
        "HDR-1000" => (1000.0, 1.0),
        "HDR-2000" => (2000.0, 1.0),
        "HDR-4000" => (4000.0, 1.0),
        _ => return None,
    };
    let screen = |s: &str| match s {
        "REC709" | "REC709-D65" => Some(pr::REC709),
        "P3-D65" => Some(pr::P3),
        "REC2020" | "REC2020-D65" => Some(pr::REC2020),
        _ => None,
    };
    let mut white = 1.0;
    let limit = match gamut.split_once("-D60-in-") {
        None => screen(gamut)?,
        Some((inner, outer)) => {
            let mut p = screen(inner).or_else(|| (inner == "P3").then_some(pr::P3))?;
            p[3] = pr::D60;
            let shown = if outer == "XYZ-E" { pr::to_xyz(&p) } else { mul(&invert(&pr::to_xyz(&screen(outer)?))?, &pr::to_xyz(&p)) };
            if range != "SDR-100" || outer != "XYZ-E" {
                white = 1.0 / shown.iter().map(|r| r.iter().sum::<f64>()).fold(f64::MIN, f64::max);
            }
            p
        }
    };
    let to_ap1 = Op::matrix3(&pr::between(&pr::AP0, &pr::AP1));
    let bound = 8.0 * (128.0 + 768.0 * ((nits / 100.0f32).ln() / 100f32.ln()));
    Some(vec![to_ap1.clone(), held(0.0, bound), to_ap1.inverted().ok()?, Op::Aces2(crate::aces2::Output::get(nits, limit)), held(0.0, nits / 100.0), scale(white * linear), Op::matrix3(&pr::to_xyz(&limit))])
}

fn built_in_transform(style: &str) -> Result<Vec<Op>, String> {
    let (style, mirror) = style.strip_suffix(" - MIRROR NEGS").map_or((style, false), |s| (s, true));
    if let Some(name) = style.strip_prefix("ACES-OUTPUT - ACES2065-1_to_CIE-XYZ-D65 - ") {
        return aces1_output(name).or_else(|| aces2_output(name)).ok_or_else(|| format!("{style} is not supported"));
    }
    let linear = |from: &Primaries, to: &Primaries| Op::matrix3(&pr::between(from, to));
    let curve = |curve, inverse| Op::Curve { curve, inverse };
    let srgb = |mirror| Op::MonCurve { gamma: [2.4; 3], offset: [0.055; 3], inverse: true, mirror };
    let power = |e: f32| Op::Power { e: [1.0 / e; 3], neg: if mirror { Negative::Mirror } else { Negative::Clamp } };
    // CIE XYZ relative to D65 to linear RGB
    let from_xyz = |p: &Primaries| Op::matrix3(&pr::to_xyz(p)).inverted();
    let xyz = |p: &Primaries| Op::matrix3(&mul(&pr::adapt(p[3], pr::D65), &pr::to_xyz(p)));
    let p3 = |white| [pr::P3[0], pr::P3[1], pr::P3[2], white];
    Ok(match style {
        "IDENTITY" => vec![],
        "ACEScg_to_ACES2065-1" => vec![linear(&pr::AP1, &pr::AP0)],
        "ACEScc_to_ACES2065-1" => vec![curve(Curve::AcesCc, true), linear(&pr::AP1, &pr::AP0)],
        "ACEScct_to_ACES2065-1" => vec![curve(Curve::AcesCct, true), linear(&pr::AP1, &pr::AP0)],
        "CURVE - ACEScct-LOG_to_LINEAR" => vec![curve(Curve::AcesCct, true)],
        "UTILITY - ACES-AP0_to_CIE-XYZ-D65_BFD" => vec![xyz(&pr::AP0)],
        "UTILITY - ACES-AP1_to_CIE-XYZ-D65_BFD" => vec![xyz(&pr::AP1)],
        "UTILITY - ACES-AP1_to_LINEAR-REC709_BFD" => vec![linear(&pr::AP1, &pr::REC709)],
        "CURVE - LINEAR_to_ST-2084" => vec![curve(Curve::Pq, false)],
        "CURVE - ST-2084_to_LINEAR" => vec![curve(Curve::Pq, true)],
        "ACES-LMT - ACES 1.3 Reference Gamut Compression" => vec![linear(&pr::AP0, &pr::AP1), Op::AcesGamut { inverse: false }, linear(&pr::AP1, &pr::AP0)],
        "ACES-LMT - BLUE_LIGHT_ARTIFACT_FIX" => vec![Op::matrix3(&[[0.9404372683, -0.0183068787, 0.0778696104], [0.0083786969, 0.8286599939, 0.1629613092], [0.0005471261, -0.0008833746, 1.0003362486]])],
        "DISPLAY - CIE-XYZ-D65_to_sRGB" => vec![from_xyz(&pr::REC709)?, srgb(mirror)],
        "DISPLAY - CIE-XYZ-D65_to_DisplayP3" => vec![from_xyz(&pr::P3)?, srgb(true)],
        "DISPLAY - CIE-XYZ-D65_to_DisplayP3-HDR" => vec![from_xyz(&pr::P3)?, srgb(true)],
        "DISPLAY - CIE-XYZ-D65_to_REC.1886-REC.709" => vec![from_xyz(&pr::REC709)?, power(2.4)],
        "DISPLAY - CIE-XYZ-D65_to_REC.1886-REC.2020" => vec![from_xyz(&pr::REC2020)?, power(2.4)],
        "DISPLAY - CIE-XYZ-D65_to_G2.2-REC.709" => vec![from_xyz(&pr::REC709)?, power(2.2)],
        "DISPLAY - CIE-XYZ-D65_to_G2.6-P3-DCI-BFD" => vec![xyz(&p3(pr::DCI)).inverted()?, power(2.6)],
        "DISPLAY - CIE-XYZ-D65_to_G2.6-P3-D60-BFD" => vec![xyz(&p3(pr::D60)).inverted()?, power(2.6)],
        "DISPLAY - CIE-XYZ-D65_to_DCDM-D65" => vec![scale(48.0 / 52.37), power(2.6)],
        "DISPLAY - CIE-XYZ-D65_to_ST2084-DCDM-D65" => vec![curve(Curve::Pq, false)],
        "DISPLAY - CIE-XYZ-D65_to_G2.6-P3-D65" => vec![from_xyz(&pr::P3)?, power(2.6)],
        "DISPLAY - CIE-XYZ-D65_to_REC.2100-PQ" => vec![from_xyz(&pr::REC2020)?, curve(Curve::Pq, false)],
        "DISPLAY - CIE-XYZ-D65_to_ST2084-P3-D65" => vec![from_xyz(&pr::P3)?, curve(Curve::Pq, false)],
        "DISPLAY - CIE-XYZ-D65_to_REC.2100-HLG-1000nit" => vec![from_xyz(&pr::REC2020)?, curve(Curve::Hlg, false)],
        s => return Err(format!("{s} is not supported")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_transforms_match_the_reference_library() {
        let colors = [[0.18f32, 0.18, 0.18], [8.0, 2.0, 0.3], [0.02, 0.05, 0.9]];
        let known: [(&str, [[f32; 3]; 3]); 8] = [
            ("SDR-VIDEO_1.0", [[0.09891, 0.10406, 0.11333], [0.79639, 0.80975, 0.42088], [0.09882, 0.03526, 0.62389]]),
            ("SDR-CINEMA-D65sim-DCI_1.1", [[0.09638, 0.09559, 0.11866], [0.74194, 0.73221, 0.41852], [0.10735, 0.03600, 0.68552]]),
            ("HDR-VIDEO-1000nit-15nit-REC2020lim_1.1", [[0.14257, 0.15000, 0.16336], [3.56271, 2.60591, 0.53036], [0.16303, 0.05674, 1.02102]]),
            ("HDR-CINEMA-108nit-7.2nit-P3lim_1.1", [[0.06843, 0.07200, 0.07841], [0.71174, 0.66714, 0.25249], [0.07892, 0.03110, 0.42073]]),
            ("SDR-100nit-REC709_2.0", [[0.09504, 0.10000, 0.10890], [0.70281, 0.65719, 0.53639], [0.07107, 0.04680, 0.31762]]),
            ("HDR-1000nit-P3-D65_2.0", [[0.13793, 0.14512, 0.15804], [5.47477, 3.65032, 1.01948], [0.10118, 0.05812, 0.49207]]),
            ("HDR-300nit-P3-D60-in-XYZ-E_2.0", [[0.06175, 0.06482, 0.06539], [1.79237, 1.28815, 0.45549], [0.04432, 0.02620, 0.21381]]),
            ("HDR-4000nit-REC2020-D60-in-REC2020-D65_2.0", [[0.15651, 0.16428, 0.16573], [9.72356, 5.85045, 0.90637], [0.11083, 0.05544, 0.61380]]),
        ];
        for (name, want) in known {
            let t = Transform::new(built_in_transform(&format!("ACES-OUTPUT - ACES2065-1_to_CIE-XYZ-D65 - {name}")).unwrap());
            for (c, want) in colors.iter().zip(want) {
                let got = t.color(*c);
                assert!((0..3).all(|k| (got[k] - want[k]).abs() < 5e-4 * want[k].max(1.0)), "{name} {c:?}: {got:?} {want:?}");
            }
        }
        assert!(built_in_transform("ACES-OUTPUT - ACES2065-1_to_CIE-XYZ-D65 - HDR-123nit-P3-D65_2.0").is_err());
    }

    #[test]
    fn every_view_of_the_built_in_configurations_works() {
        for (id, _) in BUILT_IN {
            let c = Config::open(id).unwrap();
            let scene = c.role("scene_linear").unwrap().to_string();
            for (d, v) in c.views() {
                let p = c.view(&scene, &d, &v).unwrap_or_else(|e| panic!("{d} {v}: {e}")).color([0.18; 3]);
                assert!(p.iter().all(|x| (0.0..1.0).contains(x)), "{d} {v}: {p:?}");
            }
        }
    }
}
