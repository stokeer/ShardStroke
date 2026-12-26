//! ICC profiles: reading one as a transform to linear sRGB, the ones installed on the computer, and the profile of an
//! exported picture.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use moxcms::{ColorProfile, DataColorSpace, Layout, ProfileText, RenderingIntent, ToneReprCurve, TransformExecutor, TransformOptions};

use crate::lut::Lut1d;
use crate::ops::{invert, mul, Negative, Op, Transform, M33};
use crate::primaries::{self as pr, Primaries};

/// A profile made of tables (a printer's, a scanner's), evaluated by the ICC engine.
pub struct Profile(Arc<dyn TransformExecutor<f32> + Send + Sync>);

impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Profile")
    }
}

impl Profile {
    pub fn table_to_linear(&self, p: &mut [f32; 3]) {
        let mut out = [0.0; 3];
        if self.0.transform(p, &mut out).is_ok() {
            *p = out;
            decode_srgb().run(p);
        }
    }
}

pub fn decode_srgb() -> Op {
    Op::MonCurve { gamma: [2.4; 3], offset: [0.055; 3], inverse: false, mirror: true }
}

/// Linear sRGB to the connection space (D50).
fn srgb_d50() -> M33 {
    mul(&pr::adapt(pr::D65, pr::D50), &pr::to_xyz(&pr::REC709))
}

/// The profiles that need no file: `(name, primaries, curve to linear)`.
fn standard() -> Vec<(&'static str, Primaries, Vec<Op>)> {
    let power = |e: f32| vec![Op::Power { e: [e; 3], neg: Negative::Mirror }];
    let mon = |g: f32, o: f32| vec![Op::MonCurve { gamma: [g; 3], offset: [o; 3], inverse: false, mirror: true }];
    vec![
        (SRGB, pr::REC709, vec![decode_srgb()]),
        (LINEAR_SRGB, pr::REC709, vec![]),
        ("Display P3", pr::P3, vec![decode_srgb()]),
        ("Linear Display P3", pr::P3, vec![]),
        ("Adobe RGB (1998)", pr::ADOBE, power(2.199_218_8)),
        ("Linear Adobe RGB (1998)", pr::ADOBE, vec![]),
        ("ProPhoto RGB", pr::PROPHOTO, vec![Op::Param { p: [[1.8, 1.0, 0.0, 1.0 / 16.0, 16.0 / 512.0, 0.0, 0.0]; 3], inverse: false }]),
        ("Linear ProPhoto RGB", pr::PROPHOTO, vec![]),
        ("Rec. 709", pr::REC709, mon(1.0 / 0.45, 0.099)),
        ("Rec. 2020", pr::REC2020, mon(1.0 / 0.45, 0.0993)),
        ("Linear Rec. 2020", pr::REC2020, vec![]),
        ("ACEScg", pr::AP1, vec![]),
        ("ACES2065-1", pr::AP0, vec![]),
    ]
}

pub const SRGB: &str = "sRGB IEC61966-2.1";
pub const LINEAR_SRGB: &str = "Linear sRGB IEC61966-2.1";

/// Every profile to choose from by name: the standard ones, then the installed ones.
pub fn names() -> Vec<String> {
    let mut out: Vec<String> = standard().iter().map(|s| s.0.to_string()).collect();
    for (n, _) in installed() {
        if !out.contains(n) {
            out.push(n.clone());
        }
    }
    out
}

/// The transform from profile `name` (a standard one, an installed one or a file) to linear sRGB.
pub fn named(name: &str) -> Result<Transform, String> {
    if let Some((_, p, curve)) = standard().into_iter().find(|s| s.0.eq_ignore_ascii_case(name)) {
        let mut ops = curve;
        ops.push(Op::matrix3(&pr::between(&p, &pr::REC709)));
        return Ok(Transform::new(ops));
    }
    let path = installed().iter().find(|i| i.0 == name).map_or_else(|| PathBuf::from(name), |i| i.1.clone());
    let bytes = std::fs::read(&path).map_err(|_| format!("no color profile named {name}"))?;
    to_linear(&bytes)
}

pub fn description(bytes: &[u8]) -> Option<String> {
    let p = ColorProfile::new_from_slice(bytes).ok()?;
    let s = match p.description? {
        ProfileText::PlainString(s) => s,
        ProfileText::Localizable(l) => l.iter().find(|s| s.language == "en").or(l.first())?.value.clone(),
        ProfileText::Description(d) => [d.ascii_string, d.unicode_string].into_iter().find(|s| !s.is_empty())?,
    };
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
    (!s.is_empty()).then_some(s)
}

/// The ICC profile of a TIFF file (tag 34675, which the `image` crate does not read when it is typed as the
/// specification says).
pub fn in_tiff(b: &[u8]) -> Option<Vec<u8>> {
    let little = match b.get(..4)? {
        [b'I', b'I', 42, 0] => true,
        [b'M', b'M', 0, 42] => false,
        _ => return None,
    };
    let int = |at: usize, n: usize| -> Option<usize> {
        let s = b.get(at..at.checked_add(n)?)?;
        let join = |v: usize, x: &u8| v << 8 | *x as usize;
        Some(if little { s.iter().rev().fold(0, join) } else { s.iter().fold(0, join) })
    };
    let ifd = int(4, 4)?;
    let entry = (0..int(ifd, 2)?).map(|k| ifd + 2 + k * 12).find(|e| int(*e, 2) == Some(34675))?;
    let (len, at) = (int(entry + 4, 4)?, int(entry + 8, 4)?);
    b.get(at..at.checked_add(len)?).map(<[u8]>::to_vec)
}

fn folders() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("C:/Windows"), PathBuf::from);
        vec![root.join("System32/spool/drivers/color")]
    } else if cfg!(target_os = "macos") {
        vec!["/System/Library/ColorSync/Profiles".into(), "/Library/ColorSync/Profiles".into(), home.join("Library/ColorSync/Profiles")]
    } else {
        vec!["/usr/share/color/icc".into(), "/usr/local/share/color/icc".into(), home.join(".local/share/icc")]
    }
}

/// The RGB profiles installed on the computer: `(name, file)`.
fn installed() -> &'static [(String, PathBuf)] {
    static FOUND: OnceLock<Vec<(String, PathBuf)>> = OnceLock::new();
    FOUND.get_or_init(|| {
        fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if depth > 0 {
                        walk(&p, depth - 1, out);
                    }
                } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("icc") || x.eq_ignore_ascii_case("icm")) {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        folders().iter().for_each(|d| walk(d, 2, &mut files));
        files.sort();
        let mut out: Vec<(String, PathBuf)> = Vec::new();
        for f in files {
            let Ok(b) = std::fs::read(&f) else { continue };
            if ColorProfile::new_from_slice(&b).is_ok_and(|p| p.color_space == DataColorSpace::Rgb) {
                let name = description(&b).unwrap_or_else(|| f.file_stem().unwrap_or_default().to_string_lossy().into_owned());
                if !out.iter().any(|o| o.0 == name) {
                    out.push((name, f));
                }
            }
        }
        out
    })
}

fn curves(t: [&ToneReprCurve; 3]) -> Option<Op> {
    if let [ToneReprCurve::Lut(a), ToneReprCurve::Lut(b), ToneReprCurve::Lut(c)] = t {
        if [a, b, c].iter().all(|l| l.len() > 1) {
            let one = |l: &Vec<u16>| l.iter().map(|v| *v as f32 / 65535.0).collect::<Vec<f32>>();
            let t = if a == b && b == c { vec![one(a)] } else { vec![one(a), one(b), one(c)] };
            return Some(Op::Lut1d { lut: Arc::new(Lut1d { range: [0.0, 1.0], t }), inverse: false });
        }
    }
    let one = |t: &ToneReprCurve| -> Option<[f32; 7]> {
        Some(match t {
            ToneReprCurve::Lut(l) => match l[..] {
                [] => [1.0, 1.0, 0.0, 0.0, f32::MIN, 0.0, 0.0],
                [g] => [g as f32 / 256.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                _ => return None,
            },
            ToneReprCurve::Parametric(p) => match p[..] {
                [g] => [g, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [g, a, b] => [g, a, b, 0.0, -b / a, 0.0, 0.0],
                [g, a, b, c] => [g, a, b, 0.0, -b / a, c, c],
                [g, a, b, c, d] => [g, a, b, c, d, 0.0, 0.0],
                [g, a, b, c, d, e, f] => [g, a, b, c, d, e, f],
                _ => return None,
            },
        })
    };
    Some(Op::Param { p: [one(t[0])?, one(t[1])?, one(t[2])?], inverse: false })
}

/// The transform from the profile in `bytes` to linear sRGB; matrix profiles keep values past 0..1.
pub fn to_linear(bytes: &[u8]) -> Result<Transform, String> {
    let p = ColorProfile::new_from_slice(bytes).map_err(|e| format!("the color profile cannot be read: {e}"))?;
    if let (DataColorSpace::Gray, Some(g)) = (p.color_space, &p.gray_trc) {
        if let Some(op) = curves([g, g, g]) {
            return Ok(Transform::new(vec![op]));
        }
    }
    if p.color_space != DataColorSpace::Rgb {
        return Err("the color profile is not an RGB one".into());
    }
    let table = p.lut_a_to_b_perceptual.is_some() || p.lut_a_to_b_colorimetric.is_some();
    if let (false, Some(r), Some(g), Some(b)) = (table, &p.red_trc, &p.green_trc, &p.blue_trc) {
        if let Some(op) = curves([r, g, b]) {
            let c = [&p.red_colorant, &p.green_colorant, &p.blue_colorant].map(|c| [c.x, c.y, c.z]);
            let m: M33 = std::array::from_fn(|r| std::array::from_fn(|k| c[k][r]));
            let mut m = mul(&invert(&srgb_d50()).unwrap_or(m), &m);
            let near = (0..9).all(|i| (m[i / 3][i % 3] - f64::from(i / 3 == i % 3)).abs() < 4e-3);
            if near {
                m = std::array::from_fn(|r| std::array::from_fn(|c| f64::from(r == c)));
            }
            return Ok(Transform::new(vec![op, Op::matrix3(&m)]));
        }
    }
    let to = ColorProfile::new_srgb();
    let opts = TransformOptions { rendering_intent: RenderingIntent::RelativeColorimetric, prefer_fixed_point: false, ..Default::default() };
    let t = p.create_transform_f32(Layout::Rgb, &to, Layout::Rgb, opts).map_err(|e| format!("the color profile cannot be used: {e}"))?;
    Ok(Transform::new(vec![Op::Icc(Arc::new(Profile(t)))]))
}

/// The ICC profile of a color space, from its transform to linear sRGB: one curve per component and a matrix.
/// `None` for a space of another shape (a display with a tone curve, a log with an offset).
pub fn profile_of(to_linear: &Transform, name: &str) -> Option<Vec<u8>> {
    let white = to_linear.color([1.0; 3]);
    if white.iter().any(|v| (v - 1.0).abs() > 0.02) {
        return None;
    }
    let grey = |v: f32| to_linear.color([v; 3]).iter().sum::<f32>() / 3.0;
    let zero = to_linear.color([0.0; 3]);
    let cols = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]].map(|e| to_linear.color(e));
    let m: M33 = std::array::from_fn(|r| std::array::from_fn(|c| (cols[c][r] - zero[r]) as f64));
    for p in [[0.2f32, 0.5, 0.8], [0.9, 0.3, 0.1], [0.4, 0.45, 0.7]] {
        let (got, k) = (to_linear.color(p), p.map(grey));
        if (0..3).any(|r| (got[r] - (0..3).map(|c| m[r][c] as f32 * k[c]).sum::<f32>()).abs() > 6e-3) {
            return None;
        }
    }
    let same = |f: &dyn Fn(f32) -> f32| (0..=64).all(|i| (grey(i as f32 / 64.0) - f(i as f32 / 64.0)).abs() < 4e-4);
    let srgb = decode_srgb();
    let curve = if same(&|x| x) {
        ToneReprCurve::Parametric(vec![1.0])
    } else if same(&|x| {
        let mut p = [x; 3];
        srgb.run(&mut p);
        p[0]
    }) {
        ToneReprCurve::Parametric(vec![2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045])
    } else {
        ToneReprCurve::Lut((0..4096).map(|i| (grey(i as f32 / 4095.0).clamp(0.0, 1.0) * 65535.0).round() as u16).collect())
    };
    let mut p = ColorProfile::new_srgb();
    let c = mul(&srgb_d50(), &m);
    for (k, to) in [&mut p.red_colorant, &mut p.green_colorant, &mut p.blue_colorant].into_iter().enumerate() {
        (to.x, to.y, to.z) = (c[0][k], c[1][k], c[2][k]);
    }
    p.red_trc = Some(curve.clone());
    p.green_trc = Some(curve.clone());
    p.blue_trc = Some(curve);
    p.cicp = None;
    let text = |s: &str| Some(ProfileText::Localizable(vec![moxcms::LocalizableString::new("en".into(), "US".into(), s.into())]));
    p.description = text(name);
    p.copyright = text("Public domain");
    p.encode().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_profile_reads_back_as_the_same_space() {
        for (name, ..) in standard() {
            let t = named(name).unwrap();
            let bytes = profile_of(&t, name).unwrap_or_else(|| panic!("{name} has no profile"));
            assert_eq!(description(&bytes).as_deref(), Some(name));
            let back = to_linear(&bytes).unwrap();
            for p in [[0.18f32, 0.5, 0.9], [1.0, 1.0, 1.0], [0.6, 0.1, 0.03]] {
                let (a, b) = (t.color(p), back.color(p));
                assert!((0..3).all(|c| (a[c] - b[c]).abs() < 2e-3), "{name} {p:?}: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn standard_profiles_agree_with_the_icc_engine() {
        let known = [
            (SRGB, ColorProfile::new_srgb()),
            ("Display P3", ColorProfile::new_display_p3()),
            ("Adobe RGB (1998)", ColorProfile::new_adobe_rgb()),
            ("ACEScg", ColorProfile::new_aces_cg_linear()),
        ];
        for (name, p) in known {
            let (ours, theirs) = (named(name).unwrap(), to_linear(&p.encode().unwrap()).unwrap());
            for q in [[0.18f32, 0.5, 0.9], [0.6, 0.1, 0.03]] {
                let (a, b) = (ours.color(q), theirs.color(q));
                assert!((0..3).all(|c| (a[c] - b[c]).abs() < 4e-3), "{name} {q:?}: {a:?} {b:?}");
            }
        }
    }
}
