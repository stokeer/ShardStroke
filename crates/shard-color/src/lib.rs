//! Color management: which color space every picture, channel and export of a project is in, and the conversions
//! between them, from an OpenColorIO configuration or from ICC profiles.
//!
//! Colors reach the rest of the program in linear sRGB. A project may blend its layers in another linear space (its
//! *working space*): [`Manager`] holds the matrices between the two and every conversion in and out.

mod aces;
mod aces2;
pub mod icc;
mod lut;
pub mod ocio;
pub mod ops;
pub mod primaries;
mod yaml;

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use ocio::Config;
use ops::Op;
pub use ops::Transform;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Linear sRGB with fixed rules.
    #[default]
    Legacy,
    Ocio,
    Icc,
}

/// The color settings of a project. An empty name: what the configuration says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub engine: Engine,
    /// A built-in configuration ([`ocio::BUILT_IN`]), or the path of a `config.ocio`.
    pub config: String,
    pub working: String,
    pub standard_srgb: String,
    /// 8-bit, 16-bit and floating point pictures.
    pub import: [String; 3],
    pub procedural: String,
    pub export: [String; 3],
    /// A picture whose file name holds the name of a color space is in that space.
    pub detect_names: bool,
    /// A picture with an ICC profile is in the space of its profile.
    pub embedded_icc: bool,
    pub embed_on_export: bool,
    /// What the viewport shows through; empty: plain sRGB.
    pub display: String,
    pub view: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            engine: Engine::Legacy,
            config: String::new(),
            working: String::new(),
            standard_srgb: String::new(),
            import: Default::default(),
            procedural: String::new(),
            export: Default::default(),
            detect_names: true,
            embedded_icc: false,
            embed_on_export: false,
            display: String::new(),
            view: String::new(),
        }
    }
}

impl Settings {
    /// The settings of a new project: the configuration `OCIO` points to, when it is set.
    pub fn for_new_project() -> Settings {
        match std::env::var("OCIO").ok().filter(|p| !p.is_empty()) {
            Some(config) if Config::open(&config).is_ok() => Settings { engine: Engine::Ocio, config, ..Default::default() },
            _ => Settings::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Depth {
    Int8,
    Int16,
    Float,
}

/// The values a color space choice may hold besides the name of a space.
pub mod choice {
    /// The values as they are.
    pub const RAW: &str = "raw";
    pub const WORKING: &str = "working";
    /// The project's standard sRGB space.
    pub const SRGB: &str = "srgb";
    pub const DATA: &str = "data";
    /// -1..1 stored as 0..1.
    pub const DATA_SIGNED: &str = "data_signed";
    pub const NORMAL_GL: &str = "normal_gl";
    pub const NORMAL_DX: &str = "normal_dx";
}

type M3 = [[f32; 3]; 3];
const SAME: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// The conversions of a project.
pub struct Manager {
    pub settings: Settings,
    config: Option<Arc<Config>>,
    working: String,
    srgb: String,
    linear: String,
    to_working: Option<(M3, M3)>,
    known: Mutex<HashMap<(String, bool), Arc<Transform>>>,
    /// Why the settings could not be used as they are.
    pub problem: Option<String>,
    key: u64,
}

const SRGB_NAMES: &[&str] = &["sRGB", "Utility - sRGB - Texture", "sRGB - Texture", "srgb_texture", "srgb_tx", "sRGB Encoded Rec.709 (sRGB)", "Input - Generic - sRGB - Texture"];
const LINEAR_NAMES: &[&str] = &["Linear", "Utility - Linear - sRGB", "Linear Rec.709 (sRGB)", "Linear Rec.709", "lin_srgb", "lin_rec709", "Linear sRGB"];

impl Manager {
    pub fn new(settings: &Settings) -> Manager {
        let made = match settings.engine {
            Engine::Legacy => Config::open("standard").and_then(|c| Manager::with(settings, Some(c))),
            Engine::Ocio => Config::open(&settings.config).and_then(|c| Manager::with(settings, Some(c))),
            Engine::Icc => Manager::with(settings, None),
        };
        made.unwrap_or_else(|e| {
            let mut m = Manager::new(&Settings { engine: Engine::Legacy, ..settings.clone() });
            m.settings = settings.clone();
            m.problem = Some(e);
            m
        })
    }

    /// Linear sRGB and the default rules.
    pub fn legacy() -> Arc<Manager> {
        static LEGACY: OnceLock<Arc<Manager>> = OnceLock::new();
        LEGACY.get_or_init(|| Arc::new(Manager::new(&Settings::default()))).clone()
    }

    fn with(settings: &Settings, config: Option<Arc<Config>>) -> Result<Manager, String> {
        let legacy = settings.engine == Engine::Legacy;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let view = Settings { display: String::new(), view: String::new(), export: Default::default(), embed_on_export: false, ..settings.clone() };
        format!("{view:?}").hash(&mut h);
        let mut problem = None;
        let mut pick = |chosen: &str, else_: String| {
            let there = |n: &str| match &config {
                Some(c) => c.space(n).is_some(),
                None => icc::named(n).is_ok(),
            };
            if chosen.is_empty() || legacy {
                else_
            } else if there(chosen) {
                chosen.to_string()
            } else {
                problem.get_or_insert(format!("no color space named {chosen}"));
                else_
            }
        };
        let (srgb, linear, working) = match &config {
            None => (pick(&settings.standard_srgb, icc::SRGB.into()), icc::LINEAR_SRGB.to_string(), pick(&settings.working, icc::LINEAR_SRGB.into())),
            Some(c) => {
                let any = |names: &[&str]| names.iter().find_map(|n| c.space(n)).map(|s| s.name.clone());
                let of_role = |r: &str| c.role(r).and_then(|n| c.space(n)).map(|s| s.name.clone());
                let srgb = c.role_ending("standard_srgb").or_else(|| any(SRGB_NAMES)).or_else(|| of_role("color_picking")).ok_or("the configuration has no sRGB color space")?;
                let linear = any(LINEAR_NAMES).or_else(|| of_role("scene_linear")).ok_or("the configuration has no linear color space")?;
                let working = of_role("scene_linear").unwrap_or_else(|| linear.clone());
                (pick(&settings.standard_srgb, srgb), linear, pick(&settings.working, working))
            }
        };
        let mut m = Manager { settings: settings.clone(), config, working, srgb, linear, to_working: None, known: Default::default(), problem, key: 0 };
        let encode = icc::decode_srgb().inverted()?;
        let t = Transform::new(vec![encode]).then(m.between(&m.srgb, &m.working)?);
        let to = t.as_matrix().ok_or_else(|| format!("{} is not a linear color space", m.working))?;
        let from = ops::invert(&to).ok_or_else(|| format!("{} is not a color space", m.working))?;
        let same = (0..9).all(|i| (to[i / 3][i % 3] - f64::from(i / 3 == i % 3)).abs() < 2e-3);
        if !same {
            let f = |m: ops::M33| m.map(|r| r.map(|v| v as f32));
            m.to_working = Some((f(to), f(from)));
        }
        m.working.hash(&mut h);
        m.key = h.finish();
        Ok(m)
    }

    /// Changes with everything that changes a composed channel.
    pub fn key(&self) -> u64 {
        self.key
    }

    /// The matrix from linear sRGB to the working space; `None` when they are the same.
    pub fn to_working(&self) -> Option<&M3> {
        self.to_working.as_ref().map(|m| &m.0)
    }

    /// The matrix from the working space to linear sRGB.
    pub fn from_working(&self) -> Option<&M3> {
        self.to_working.as_ref().map(|m| &m.1)
    }

    pub fn working_name(&self) -> &str {
        &self.working
    }

    pub fn srgb_name(&self) -> &str {
        &self.srgb
    }

    /// Linear sRGB to the working space, one color.
    pub fn enter(&self, p: [f32; 3]) -> [f32; 3] {
        times(self.to_working().unwrap_or(&SAME), p)
    }

    /// The working space to linear sRGB, one color.
    pub fn leave(&self, p: [f32; 3]) -> [f32; 3] {
        times(self.from_working().unwrap_or(&SAME), p)
    }

    fn between(&self, from: &str, to: &str) -> Result<Transform, String> {
        match &self.config {
            Some(c) => c.convert(from, to),
            None => Ok(icc::named(from)?.then(icc::named(to)?.inverted()?)),
        }
    }

    fn data(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(choice::RAW) || self.config.as_ref().and_then(|c| c.space(name)).is_some_and(|s| s.data)
    }

    /// What a choice stands for: a space name, or `None` for values that are never converted.
    fn resolve(&self, chosen: &str) -> Option<String> {
        match chosen {
            choice::RAW | choice::DATA | choice::DATA_SIGNED | choice::NORMAL_GL | choice::NORMAL_DX => None,
            choice::WORKING => Some(self.working.clone()),
            choice::SRGB => Some(self.srgb.clone()),
            n => (!self.data(n)).then(|| n.to_string()),
        }
    }

    /// From color space `chosen` (a name or a [`choice`]) to the working space. A space that cannot be read is taken
    /// for standard sRGB.
    pub fn decode(&self, chosen: &str) -> Arc<Transform> {
        let Some(name) = self.resolve(chosen) else { return Default::default() };
        self.kept(&name, false, || self.between(&name, &self.working).or_else(|_| self.between(&self.srgb, &self.working)).unwrap_or_default())
    }

    /// From linear sRGB to color space `chosen`.
    pub fn encode(&self, chosen: &str) -> Arc<Transform> {
        let Some(name) = self.resolve(chosen) else { return Default::default() };
        let enter = || self.to_working().map(|m| Op::matrix3(&m.map(|r| r.map(f64::from))));
        self.kept(&name, true, || {
            if name == self.srgb {
                return Transform::new(icc::decode_srgb().inverted().into_iter().collect());
            }
            Transform::new(enter().into_iter().collect()).then(self.between(&self.working, &name).or_else(|_| self.between(&self.working, &self.srgb)).unwrap_or_default())
        })
    }

    fn kept(&self, name: &str, out: bool, make: impl FnOnce() -> Transform) -> Arc<Transform> {
        let key = (name.to_string(), out);
        if let Some(t) = self.known.lock().ok().and_then(|m| m.get(&key).cloned()) {
            return t;
        }
        let t = Arc::new(make());
        if let Ok(mut m) = self.known.lock() {
            m.insert(key, t.clone());
        }
        t
    }

    fn default_for(&self, chosen: &str, role: &str, depth: Depth) -> String {
        if !chosen.is_empty() && self.settings.engine != Engine::Legacy {
            return chosen.to_string();
        }
        let role = format!("{role}_{}", ["8bit", "16bit", "floating"][depth as usize]);
        let own = self.config.as_ref().and_then(|c| c.role_ending(&role));
        own.unwrap_or_else(|| if depth == Depth::Float { self.linear.clone() } else { self.srgb.clone() })
    }

    /// The color space of a picture that fills a color channel: the chosen one, the one of its ICC profile, the one its
    /// name holds, or the default for its depth. `None`: that of the profile.
    pub fn picture_space(&self, chosen: Option<&str>, name: &str, depth: Depth, icc: bool) -> Option<String> {
        if let Some(c) = chosen.filter(|c| !c.is_empty()) {
            return Some(c.to_string());
        }
        if icc && self.settings.embedded_icc {
            return None;
        }
        if self.settings.detect_names && self.settings.engine == Engine::Ocio {
            if let Some(s) = self.config.as_ref().and_then(|c| c.space_in(name)) {
                return Some(s.name.clone());
            }
        }
        Some(self.default_for(&self.settings.import[depth as usize], "bitmap_import", depth))
    }

    /// The conversion of that picture to the working space.
    pub fn picture(&self, chosen: Option<&str>, name: &str, depth: Depth, icc: Option<&[u8]>) -> Arc<Transform> {
        if let Some(space) = self.picture_space(chosen, name, depth, icc.is_some()) {
            return self.decode(&space);
        }
        match icc.map(icc::to_linear) {
            Some(Ok(t)) => Arc::new(t.then(Transform::new(self.to_working().map(|m| Op::matrix3(&m.map(|r| r.map(f64::from)))).into_iter().collect()))),
            _ => self.decode(&self.default_for(&self.settings.import[depth as usize], "bitmap_import", depth)),
        }
    }

    /// The color space of what a procedural material gives.
    pub fn procedural_space(&self) -> String {
        if !self.settings.procedural.is_empty() && self.settings.engine != Engine::Legacy {
            return self.settings.procedural.clone();
        }
        self.config.as_ref().and_then(|c| c.role_ending("_material")).unwrap_or_else(|| self.srgb.clone())
    }

    pub fn export_space(&self, depth: Depth) -> String {
        self.default_for(&self.settings.export[depth as usize], "export", depth)
    }

    /// The ICC profile of what [`Manager::encode`] to `chosen` gives.
    pub fn profile(&self, chosen: &str) -> Option<Vec<u8>> {
        icc::profile_of(&self.to_linear(chosen)?, &self.resolve(chosen)?)
    }

    /// Red, green, blue and white `xy` of a linear space.
    pub fn primaries(&self, chosen: &str) -> Option<[[f32; 2]; 4]> {
        let m = self.to_linear(chosen)?.as_matrix()?;
        if let Some(p) = primaries::known(&m) {
            return Some(p.map(|xy| xy.map(|v| v as f32)));
        }
        let m = ops::mul(&primaries::to_xyz(&primaries::REC709), &m);
        let xy = |v: [f64; 3]| [(v[0] / v.iter().sum::<f64>()) as f32, (v[1] / v.iter().sum::<f64>()) as f32];
        Some([xy(m.map(|r| r[0])), xy(m.map(|r| r[1])), xy(m.map(|r| r[2])), xy(m.map(|r| r.iter().sum()))])
    }

    fn to_linear(&self, chosen: &str) -> Option<Transform> {
        let name = self.resolve(chosen)?;
        let leave = Transform::new(self.from_working().map(|m| Op::matrix3(&m.map(|r| r.map(f64::from)))).into_iter().collect());
        Some(if name == self.srgb { Transform::new(vec![icc::decode_srgb()]) } else { self.between(&name, &self.working).ok()?.then(leave) })
    }

    /// The names to choose a color space from; `write`: only the ones a picture can be exported to.
    pub fn spaces(&self, write: bool) -> Vec<String> {
        match &self.config {
            Some(c) => c.names(write).iter().map(|s| s.name.clone()).collect(),
            None => icc::names().into_iter().filter(|n| !write || icc::named(n).is_ok_and(|t| t.inverted().is_ok())).collect(),
        }
    }

    /// The spaces that can be the working space.
    pub fn linear_spaces(&self) -> Vec<String> {
        self.spaces(true).into_iter().filter(|n| !self.data(n) && self.between(n, &self.linear).is_ok_and(|t| t.as_matrix().is_some())).collect()
    }

    /// `(display, view)` choices for the viewport.
    pub fn views(&self) -> Vec<(String, String)> {
        match &self.config {
            Some(c) => c.views(),
            None => self.spaces(true).into_iter().filter(|n| !n.starts_with("Linear ") && !n.starts_with("ACES")).map(|n| (n, "ICC".into())).collect(),
        }
    }

    /// From linear sRGB to what the chosen display and view show; `None` for plain sRGB.
    pub fn view(&self) -> Option<Transform> {
        let (d, v) = (&self.settings.display, &self.settings.view);
        if d.is_empty() || !self.views().iter().any(|x| x.0 == *d && x.1 == *v) {
            return None;
        }
        let enter = Transform::new(self.to_working().map(|m| Op::matrix3(&m.map(|r| r.map(f64::from)))).into_iter().collect());
        match &self.config {
            Some(c) => Some(enter.then(c.view(&self.working, d, v).ok()?)),
            None => Some((*self.encode(d)).clone()),
        }
    }

    /// [`Manager::view`] as a table of `side`³ RGBA entries, red fastest, over [`shaper`].
    pub fn view_table(&self, side: usize) -> Option<Vec<[f32; 4]>> {
        use rayon::prelude::*;
        let t = self.view()?;
        let at = |i: usize| unshape(i as f32 / (side - 1) as f32);
        Some((0..side * side * side).into_par_iter().map(|i| {
            let p = t.color([at(i % side), at(i / side % side), at(i / (side * side))]);
            // not held at 1: the clip is applied after the lookup, exact
            [p[0].clamp(-1.0, 8.0), p[1].clamp(-1.0, 8.0), p[2].clamp(-1.0, 8.0), 1.0]
        }).collect())
    }
}

/// Linear light to the 0..1 a view table is read at: a logarithm from black to 64.
pub fn shaper(x: f32) -> f32 {
    ((x.max(0.0) + SHAPE).log2() - SHAPE.log2()) / ((64.0 + SHAPE).log2() - SHAPE.log2())
}

pub const SHAPE: f32 = 0.004;

fn unshape(y: f32) -> f32 {
    (y * ((64.0 + SHAPE).log2() - SHAPE.log2()) + SHAPE.log2()).exp2() - SHAPE
}

fn times(m: &M3, p: [f32; 3]) -> [f32; 3] {
    m.map(|r| r[0] * p[0] + r[1] * p[1] + r[2] * p[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aces() -> Settings {
        Settings { engine: Engine::Ocio, config: "ocio/aces_1.2".into(), ..Default::default() }
    }

    fn near(a: [f32; 3], b: [f32; 3], t: f32) -> bool {
        (0..3).all(|c| (a[c] - b[c]).abs() < t)
    }

    #[test]
    fn a_picture_gets_its_space_from_choice_name_and_depth() {
        let m = Manager::new(&aces());
        assert_eq!(m.problem, None);
        let of = |chosen: Option<&str>, name: &str, d| m.picture_space(chosen, name, d, false).unwrap();
        assert_eq!(of(None, "wood", Depth::Int8), "Utility - sRGB - Texture");
        assert_eq!(of(None, "wood", Depth::Int16), "Utility - sRGB - Texture");
        assert_eq!(of(None, "sky", Depth::Float), "Utility - Linear - sRGB");
        assert_eq!(of(None, "Hull_Curvature_Utility - Raw", Depth::Int8), "Utility - Raw");
        assert_eq!(of(None, "ACEScg_paint_Utility - Linear - sRGB.exr", Depth::Float), "Utility - Linear - sRGB");
        assert_eq!(of(Some("raw"), "wood", Depth::Int8), "raw");
        assert!(m.decode("Utility - Raw").is_identity());
        let legacy = Manager::legacy();
        assert!(near(legacy.decode(&legacy.picture_space(None, "a_Raw", Depth::Int8, false).unwrap()).color([0.5; 3]), [0.214_041; 3], 1e-5));
    }

    #[test]
    fn colours_enter_and_leave_the_working_space() {
        let m = Manager::new(&aces());
        let (want, red) = ([0.613_097_4, 0.070_193_7, 0.020_615_6], m.decode(choice::SRGB).color([1.0, 0.0, 0.0]));
        assert!(near(red, want, 1e-4), "{red:?}");
        assert!(near(m.leave(m.enter([0.2, 0.5, 0.9])), [0.2, 0.5, 0.9], 1e-5));
        assert!(near(m.encode("ACES - ACEScg").color([1.0, 0.0, 0.0]), want, 1e-4));
        assert!(near(m.encode(choice::SRGB).color([0.214_041; 3]), [0.5; 3], 1e-4));
        assert!(Manager::legacy().to_working().is_none());
        assert_ne!(m.key(), Manager::legacy().key());
    }

    #[test]
    fn a_missing_configuration_falls_back_and_says_so() {
        let m = Manager::new(&Settings { engine: Engine::Ocio, config: "C:/nowhere/config.ocio".into(), ..Default::default() });
        assert!(m.problem.is_some() && m.to_working().is_none());
        let m = Manager::new(&Settings { working: "Nothing".into(), ..aces() });
        assert!(m.problem.is_some() && m.working_name() == "ACES - ACEScg");
    }

    #[test]
    fn icc_spaces_work_like_the_others() {
        let s = Settings { engine: Engine::Icc, working: "Linear Adobe RGB (1998)".into(), embedded_icc: true, ..Default::default() };
        let m = Manager::new(&s);
        assert_eq!(m.problem, None);
        assert!(near(m.enter([0.0, 1.0, 0.0]), [0.284_9, 1.0, 0.041_2], 2e-3), "{:?}", m.enter([0.0, 1.0, 0.0]));
        let icc = Manager::legacy().profile("Display P3").unwrap();
        let red = m.leave(m.picture(None, "a", Depth::Int8, Some(&icc)).color([1.0, 0.0, 0.0]));
        assert!(near(red, [1.224_9, -0.042_1, -0.019_6], 3e-3), "{red:?}");
        assert!(m.linear_spaces().contains(&"ACEScg".to_string()) && !m.linear_spaces().contains(&"Display P3".to_string()));
    }

    #[test]
    fn the_view_table_reads_back_the_view() {
        let side = 65;
        for (display, name) in [("sRGB", "Untouched"), ("sRGB", "ACES 2.0"), ("Rec.2100 PQ", "ACES 2.0 1000 nits")] {
            let m = Manager::new(&Settings { display: display.into(), view: name.into(), ..aces() });
            let (t, view) = (m.view_table(side).unwrap(), m.view().unwrap());
            for x in [0.0f32, 0.01, 0.18, 0.5, 1.0] {
                let k = shaper(x) * (side - 1) as f32;
                let i = (k as usize).min(side - 2);
                let at = |i: usize| t[(i * side + i) * side + i][0];
                let (got, want) = (at(i) + (at(i + 1) - at(i)) * (k - i as f32), view.color([x; 3])[0]);
                assert!((got - want).abs() < 6e-3, "{x}: {got} {want}");
            }
        }
        assert!(Manager::legacy().view_table(side).is_none());
    }

    #[test]
    fn settings_survive_a_file() {
        let s = Settings { export: ["".into(), "ACES - ACEScg".into(), "".into()], ..aces() };
        assert_eq!(serde_json::from_str::<Settings>(&serde_json::to_string(&s).unwrap()).unwrap(), s);
        assert_eq!(serde_json::from_str::<Settings>("{}").unwrap(), Settings::default());
    }
}
