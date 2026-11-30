//! ShardStroke's own filters and generators (`docs/FILTERS_2.md`): a procedural whose resource is `shard:<id>`. Each one has its
//! parameter list (shown by the same properties panel as a compiled graph's interface) and a CPU version that is
//! the reference for the GPU one. Distances are in texels of a 1024 texture, so a preview at a lower resolution
//! looks the same; borders wrap (tileable).

use rayon::prelude::*;
use shard_formats::sbsar::{DefaultValue, Interface, Param, Widget};
use shard_model::{Procedural, Tweak};

pub const SCHEME: &str = "shard:";

struct Spec {
    id: &'static str,
    label: &'static str,
    /// Works on the three colour components together (others run on every component alone).
    colour: bool,
    params: &'static [(&'static str, &'static str, f32, f32, f32)],
}

const CATALOG: &[Spec] = &[
    Spec { id: "blur", label: "Blur", colour: false, params: &[("radius", "Radius", 4.0, 0.0, 64.0)] },
    Spec {
        id: "directional_blur",
        label: "Directional blur",
        colour: false,
        params: &[("radius", "Radius", 8.0, 0.0, 64.0), ("angle", "Angle", 0.0, -180.0, 180.0)],
    },
    Spec {
        id: "sharpen",
        label: "Sharpen",
        colour: false,
        params: &[("amount", "Amount", 0.5, 0.0, 4.0), ("radius", "Radius", 1.0, 0.25, 16.0)],
    },
    Spec { id: "highpass", label: "Highpass", colour: false, params: &[("radius", "Radius", 8.0, 0.25, 64.0)] },
    Spec {
        id: "contrast",
        label: "Contrast / brightness",
        colour: false,
        params: &[("contrast", "Contrast", 0.0, -1.0, 1.0), ("brightness", "Brightness", 0.0, -1.0, 1.0)],
    },
    Spec {
        id: "threshold",
        label: "Threshold",
        colour: false,
        params: &[("position", "Position", 0.5, 0.0, 1.0), ("softness", "Softness", 0.1, 0.0, 1.0)],
    },
    Spec { id: "invert", label: "Invert", colour: false, params: &[] },
    Spec {
        id: "hsl",
        label: "Hue / saturation / lightness",
        colour: true,
        params: &[("hue", "Hue", 0.0, -180.0, 180.0), ("saturation", "Saturation", 0.0, -1.0, 1.0), ("lightness", "Lightness", 0.0, -1.0, 1.0)],
    },
];

/// `(id, label)` of every native filter, in menu order.
pub fn filters() -> impl Iterator<Item = (&'static str, &'static str)> {
    CATALOG.iter().map(|s| (s.id, s.label))
}

/// `(id, label)` of every native generator, in menu order.
pub fn generators() -> impl Iterator<Item = (&'static str, &'static str)> {
    GENERATORS.iter().map(|s| (s.id, s.label))
}

/// `(id, label)` of every native brush alpha, in menu order.
pub fn alphas() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALPHAS.iter().map(|s| (s.id, s.label))
}

fn find(id: &str) -> Option<&'static Spec> {
    CATALOG.iter().chain(GENERATORS).chain(ALPHAS).find(|s| s.id == id)
}

fn listed(s: &Spec, list: &[Spec]) -> bool {
    list.iter().any(|g| g.id == s.id)
}

fn spec(p: &Procedural) -> Option<&'static Spec> {
    find(p.resource.as_deref()?.strip_prefix(SCHEME)?)
}

pub fn is_generator(p: &Procedural) -> bool {
    spec(p).is_some_and(|s| listed(s, GENERATORS))
}

pub fn is_alpha(p: &Procedural) -> bool {
    spec(p).is_some_and(|s| listed(s, ALPHAS))
}

/// Display name of a native filter.
pub fn label(p: &Procedural) -> Option<&'static str> {
    spec(p).map(|s| s.label)
}

pub fn is_native(p: &Procedural) -> bool {
    spec(p).is_some()
}

/// A new procedural for filter or generator `id` at its defaults.
pub fn procedural(id: &str) -> Option<Procedural> {
    find(id).is_some().then(|| Procedural { resource: Some(format!("{SCHEME}{id}")), ..Default::default() })
}

/// The parameter list in the form the properties panel draws.
pub fn interface(resource: &str) -> Option<Interface> {
    let s = find(resource.strip_prefix(SCHEME)?)?;
    let category = if listed(s, GENERATORS) {
        "generator"
    } else if listed(s, ALPHAS) {
        "alpha"
    } else {
        "filter"
    };
    let params = s
        .params
        .iter()
        .map(|&(id, label, def, min, max)| Param {
            identifier: id.into(),
            label: label.into(),
            ty: if INT_PARAMS.contains(&id) { 4 } else { 0 },
            default: if INT_PARAMS.contains(&id) { DefaultValue::Int(vec![def as i32]) } else { DefaultValue::Float(vec![def]) },
            widget: Widget::Slider { min, max, step: if INT_PARAMS.contains(&id) { 1.0 } else { 0.01 }, clamp: true },
            group: None,
            pin: false,
            visible_if: None,
            comps: 1,
        })
        .collect();
    Some(Interface {
        label: s.label.into(),
        category: category.into(),
        values: s.params.iter().map(|&(id, _, def, ..)| (id.to_string(), vec![def])).collect(),
        params,
        outputs: vec!["output".into()],
        ..Default::default()
    })
}

fn value(p: &Procedural, s: &Spec, name: &str) -> f32 {
    let def = s.params.iter().find(|q| q.0 == name).map_or(0.0, |q| q.2);
    match p.tweaks.get(name) {
        Some(Tweak::Float(f)) => *f,
        Some(Tweak::Int(i)) => *i as f32,
        _ => def,
    }
}

/// Run the filter on `data` (`n` components per texel, `w` x `h`). `None` when `p` is not a native filter.
pub fn apply(p: &Procedural, data: &mut [f32], n: usize, w: u32, h: u32) -> Option<String> {
    let s = spec(p).filter(|s| listed(s, CATALOG))?;
    let v = |name: &str| value(p, s, name);
    let (w, h) = (w as usize, h as usize);
    let texels = |r: f32| r * w as f32 / 1024.0;
    if s.colour {
        if n >= 3 {
            hsl(data, n, v("hue"), v("saturation"), v("lightness"));
        } else {
            data.par_iter_mut().for_each(|x| *x = lighten(*x, v("lightness")));
        }
        return Some(format!("{} (native)", s.label));
    }
    let point: Option<Box<dyn Fn(f32) -> f32 + Sync>> = match s.id {
        "contrast" => {
            let k = ((v("contrast").clamp(-0.999, 0.999) + 1.0) * std::f32::consts::FRAC_PI_4).tan();
            let b = v("brightness");
            Some(Box::new(move |x| ((x - 0.5) * k + 0.5 + b).clamp(0.0, 1.0)))
        }
        "threshold" => {
            let (pos, soft) = (v("position"), v("softness").max(1e-4));
            Some(Box::new(move |x| {
                let t = ((x - pos) / soft + 0.5).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }))
        }
        "invert" => Some(Box::new(|x| 1.0 - x)),
        _ => None,
    };
    if let Some(f) = point {
        data.par_chunks_mut(4096).for_each(|c| c.iter_mut().for_each(|x| *x = f(*x)));
        return Some(format!("{} (native)", s.label));
    }
    let spatial = match s.id {
        "blur" => blur_plan(texels(v("radius")) / 2.0).map(|b| Op::Blur(b, Post::None)),
        "sharpen" => blur_plan(texels(v("radius")).max(0.25)).map(|b| Op::Blur(b, Post::Sharpen(v("amount")))),
        "highpass" => blur_plan(texels(v("radius")).max(0.25)).map(|b| Op::Blur(b, Post::Highpass)),
        "directional_blur" => taps(w, h, texels(v("radius")), v("angle").to_radians()).map(Op::Directional),
        _ => return None,
    };
    let Some(op) = spatial else { return Some(format!("{} (native)", s.label)) };
    if w * h >= 256 * 256 {
        if let Some(gpu) = accel() {
            let done = match &op {
                Op::Blur(b, post) => gpu.blur(data, n, w, h, b, *post),
                Op::Directional(t) => gpu.directional(data, n, w, h, t),
            };
            if done {
                return Some(format!("{} (native, GPU)", s.label));
            }
        }
    }
    for c in 0..n {
        let mut plane: Vec<f32> = if n == 1 { data.to_vec() } else { data.iter().skip(c).step_by(n).copied().collect() };
        match &op {
            Op::Blur(b, post) => {
                let mut blurred = plane.clone();
                gaussian_with(&mut blurred, w, h, b);
                match *post {
                    Post::None => plane = blurred,
                    Post::Sharpen(k) => plane.par_iter_mut().zip(blurred.par_iter()).for_each(|(x, b)| *x = (*x + k * (*x - b)).clamp(0.0, 1.0)),
                    Post::Highpass => plane.par_iter_mut().zip(blurred.par_iter()).for_each(|(x, b)| *x = (*x - b + 0.5).clamp(0.0, 1.0)),
                }
            }
            Op::Directional(t) => plane = directional(&plane, w, h, t),
        }
        if n == 1 {
            data.copy_from_slice(&plane);
        } else {
            for (i, x) in plane.into_iter().enumerate() {
                data[i * n + c] = x;
            }
        }
    }
    Some(format!("{} (native)", s.label))
}

enum Op {
    Blur(Blur, Post),
    Directional(Vec<Tap>),
}

/// How a Gaussian of a given sigma is run (the GPU runs the same plan, so both give the same picture).
#[derive(Clone, Debug, PartialEq)]
pub enum Blur {
    /// Separable weights, `2r+1` of them.
    Kernel(Vec<f32>),
    /// Radii of three box passes per axis.
    Boxes([usize; 3]),
}

/// What follows the blur: nothing, `x + k (x - blur)` or `x - blur + 0.5` (clamped).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Post {
    None,
    Sharpen(f32),
    Highpass,
}

/// One read of the directional blur: offset (wrapped) and the four bilinear weights, already divided by the tap count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tap {
    pub ix: u32,
    pub iy: u32,
    pub w: [f32; 4],
}

/// Runs spatial filters on a GPU; `false` leaves the work to the CPU.
pub trait Accel: Send + Sync {
    fn blur(&self, data: &mut [f32], n: usize, w: usize, h: usize, plan: &Blur, post: Post) -> bool;
    fn directional(&self, data: &mut [f32], n: usize, w: usize, h: usize, taps: &[Tap]) -> bool;
}

static FACTORY: std::sync::OnceLock<fn() -> Option<Box<dyn Accel>>> = std::sync::OnceLock::new();

/// Where the GPU comes from (the engine registers it; the device is made on the first spatial filter).
/// `SHARD_NATIVE_CPU=1` keeps every filter on the CPU.
pub fn register_accel(f: fn() -> Option<Box<dyn Accel>>) {
    let _ = FACTORY.set(f);
}

fn accel() -> Option<&'static dyn Accel> {
    static A: std::sync::OnceLock<Option<Box<dyn Accel>>> = std::sync::OnceLock::new();
    if std::env::var_os("SHARD_NATIVE_CPU").is_some() {
        return None;
    }
    A.get_or_init(|| FACTORY.get().and_then(|f| f())).as_deref()
}

pub fn blur_plan(sigma: f32) -> Option<Blur> {
    if sigma < 0.05 {
        None
    } else if sigma <= 3.0 {
        Some(Blur::Kernel(kernel(sigma)))
    } else {
        Some(Blur::Boxes(box_sizes(sigma)))
    }
}

/// Gaussian blur of standard deviation `sigma` texels: an exact separable kernel up to 3 texels, three box passes
/// (same variance) above, each pass O(1) per texel.
pub fn gaussian(v: &mut [f32], w: usize, h: usize, sigma: f32) {
    if let Some(b) = blur_plan(sigma) {
        gaussian_with(v, w, h, &b);
    }
}

/// [`gaussian`] on every component of interleaved data, on the CPU.
pub fn gaussian_planes(data: &mut [f32], n: usize, w: usize, h: usize, sigma: f32) {
    for c in 0..n {
        let mut plane: Vec<f32> = data.iter().skip(c).step_by(n).copied().collect();
        gaussian(&mut plane, w, h, sigma);
        for (i, x) in plane.into_iter().enumerate() {
            data[i * n + c] = x;
        }
    }
}

fn gaussian_with(v: &mut [f32], w: usize, h: usize, plan: &Blur) {
    if w == 0 || h == 0 {
        return;
    }
    let mut t = vec![0.0; v.len()];
    match plan {
        Blur::Kernel(k) => {
            kernel_rows(v, &mut t, w, k);
            kernel_cols(&t, v, w, h, k);
        }
        Blur::Boxes(rs) => {
            for &r in rs {
                box_rows(v, &mut t, w, r);
                box_cols(&t, v, w, h, r);
            }
        }
    }
}

/// Columns are processed in blocks whose rows sit next to each other in memory.
const COLS: usize = 64;

fn kernel(sigma: f32) -> Vec<f32> {
    let r = (3.0 * sigma).ceil() as isize;
    let mut k: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = k.iter().sum();
    k.iter_mut().for_each(|x| *x /= sum);
    k
}

fn kernel_rows(src: &[f32], dst: &mut [f32], w: usize, k: &[f32]) {
    let r = (k.len() / 2) as isize;
    dst.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(o, row)| {
        for (x, out) in o.iter_mut().enumerate() {
            let mut acc = 0.0;
            for (j, kw) in k.iter().enumerate() {
                acc += kw * row[(x as isize + j as isize - r).rem_euclid(w as isize) as usize];
            }
            *out = acc;
        }
    });
}

fn kernel_cols(src: &[f32], dst: &mut [f32], w: usize, h: usize, k: &[f32]) {
    let r = (k.len() / 2) as isize;
    let out = SyncPtr(dst.as_mut_ptr());
    (0..w.div_ceil(COLS)).into_par_iter().for_each(|b| {
        let (x0, x1) = (b * COLS, ((b + 1) * COLS).min(w));
        let mut acc = [0.0f32; COLS];
        for y in 0..h {
            acc[..x1 - x0].fill(0.0);
            for (j, kw) in k.iter().enumerate() {
                let row = &src[(y as isize + j as isize - r).rem_euclid(h as isize) as usize * w..];
                for (a, s) in acc.iter_mut().zip(&row[x0..x1]) {
                    *a += kw * s;
                }
            }
            // SAFETY: blocks write disjoint columns of every row
            unsafe { std::ptr::copy_nonoverlapping(acc.as_ptr(), out.get().add(y * w + x0), x1 - x0) };
        }
    });
}

fn box_rows(src: &[f32], dst: &mut [f32], w: usize, r: usize) {
    let inv = 1.0 / (2 * r + 1) as f32;
    dst.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(o, row)| {
        let at = |i: isize| row[i.rem_euclid(w as isize) as usize];
        let mut acc: f32 = (-(r as isize)..=r as isize).map(at).sum();
        for (x, out) in o.iter_mut().enumerate() {
            *out = acc * inv;
            acc += at(x as isize + r as isize + 1) - at(x as isize - r as isize);
        }
    });
}

fn box_cols(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let inv = 1.0 / (2 * r + 1) as f32;
    let out = SyncPtr(dst.as_mut_ptr());
    let row = |y: isize| y.rem_euclid(h as isize) as usize * w;
    (0..w.div_ceil(COLS)).into_par_iter().for_each(|b| {
        let (x0, x1) = (b * COLS, ((b + 1) * COLS).min(w));
        let mut acc = [0.0f32; COLS];
        for y in -(r as isize)..=r as isize {
            for (a, s) in acc.iter_mut().zip(&src[row(y) + x0..row(y) + x1]) {
                *a += s;
            }
        }
        let mut line = [0.0f32; COLS];
        for y in 0..h as isize {
            for (l, a) in line.iter_mut().zip(&acc) {
                *l = a * inv;
            }
            // SAFETY: blocks write disjoint columns of every row
            unsafe { std::ptr::copy_nonoverlapping(line.as_ptr(), out.get().add(y as usize * w + x0), x1 - x0) };
            let (add, sub) = (row(y + r as isize + 1), row(y - r as isize));
            for (i, a) in acc[..x1 - x0].iter_mut().enumerate() {
                *a += src[add + x0 + i] - src[sub + x0 + i];
            }
        }
    });
}

#[derive(Clone, Copy)]
struct SyncPtr(*mut f32);
unsafe impl Send for SyncPtr {}
unsafe impl Sync for SyncPtr {}
impl SyncPtr {
    fn get(self) -> *mut f32 {
        self.0
    }
}

/// Radii of three box passes whose variances add up to `sigma²` (sizes 2r+1).
fn box_sizes(sigma: f32) -> [usize; 3] {
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let lo = ((ideal - 1.0) / 2.0).floor().max(0.0) as usize;
    let wl = (2 * lo + 1) as f32;
    let m = ((12.0 * sigma * sigma - 3.0 * wl * wl - 12.0 * wl - 9.0) / (-4.0 * wl - 4.0)).round().clamp(0.0, 3.0) as usize;
    [0, 1, 2].map(|i| if i < m { lo } else { lo + 1 })
}

/// The reads of a directional blur of `len` texels at angle `a`: one texel apart along the segment, each a
/// bilinear read at the same offset for every texel.
pub fn taps(w: usize, h: usize, len: f32, a: f32) -> Option<Vec<Tap>> {
    if len < 0.5 {
        return None;
    }
    let count = (len.ceil() as usize).max(1) * 2 + 1;
    let half = (count / 2) as f32;
    let step = len / (count - 1) as f32;
    let inv = 1.0 / count as f32;
    Some(
        (0..count)
            .map(|i| {
                let t = (i as f32 - half) * step;
                let (ox, oy) = (t * a.cos(), t * a.sin());
                let (fx, fy) = (ox.floor(), oy.floor());
                let (tx, ty) = (ox - fx, oy - fy);
                Tap {
                    ix: (fx as isize).rem_euclid(w as isize) as u32,
                    iy: (fy as isize).rem_euclid(h as isize) as u32,
                    w: [(1.0 - tx) * (1.0 - ty) * inv, tx * (1.0 - ty) * inv, (1.0 - tx) * ty * inv, tx * ty * inv],
                }
            })
            .collect(),
    )
}

pub(crate) fn directional(src: &[f32], w: usize, h: usize, taps: &[Tap]) -> Vec<f32> {
    let mut out = vec![0.0; src.len()];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for t in taps {
            let (ix, iy) = (t.ix as usize, t.iy as usize);
            let r0 = &src[((y + iy) % h) * w..][..w];
            let r1 = &src[((y + iy + 1) % h) * w..][..w];
            let [w00, w10, w01, w11] = t.w;
            for (x, o) in row.iter_mut().enumerate() {
                let x0 = if x + ix >= w { x + ix - w } else { x + ix };
                let x1 = if x0 + 1 == w { 0 } else { x0 + 1 };
                *o += w00 * r0[x0] + w10 * r0[x1] + w01 * r1[x0] + w11 * r1[x1];
            }
        }
    });
    out
}

fn lighten(x: f32, l: f32) -> f32 {
    if l < 0.0 {
        x * (1.0 + l)
    } else {
        x + (1.0 - x) * l
    }
}

fn hsl(data: &mut [f32], n: usize, hue: f32, sat: f32, light: f32) {
    data.par_chunks_mut(n).for_each(|c| {
        let (r, g, b) = (c[0], c[1], c[2]);
        let (mx, mn) = (r.max(g).max(b), r.min(g).min(b));
        let l = (mx + mn) * 0.5;
        let d = mx - mn;
        let (mut hh, mut s) = (0.0, 0.0);
        if d > 1e-6 {
            s = d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-6);
            hh = 60.0
                * if mx == r {
                    ((g - b) / d).rem_euclid(6.0)
                } else if mx == g {
                    (b - r) / d + 2.0
                } else {
                    (r - g) / d + 4.0
                };
        }
        let hh = (hh + hue).rem_euclid(360.0);
        let s = (s * (1.0 + sat)).clamp(0.0, 1.0);
        let l = lighten(l, light).clamp(0.0, 1.0);
        let q = (1.0 - (2.0 * l - 1.0).abs()) * s;
        let x = q * (1.0 - ((hh / 60.0).rem_euclid(2.0) - 1.0).abs());
        let m = l - q / 2.0;
        let (r, g, b) = match (hh / 60.0) as u32 {
            0 => (q, x, 0.0),
            1 => (x, q, 0.0),
            2 => (0.0, q, x),
            3 => (0.0, x, q),
            4 => (x, 0.0, q),
            _ => (q, 0.0, x),
        };
        c[0] = r + m;
        c[1] = g + m;
        c[2] = b + m;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variance(v: &[f32], w: usize) -> f32 {
        let row = &v[..w];
        let (mut m, mut s) = (0.0, 0.0);
        for (i, x) in row.iter().enumerate() {
            let d = if i > w / 2 { i as f32 - w as f32 } else { i as f32 };
            m += x;
            s += x * d * d;
        }
        s / m
    }

    #[test]
    fn gaussian_variance_and_mass() {
        let (w, h) = (128, 64);
        for sigma in [1.0f32, 2.5, 6.0, 15.0] {
            let mut v = vec![0.0; w * h];
            for y in 0..h {
                v[y * w] = 1.0;
            }
            gaussian(&mut v, w, h, sigma);
            assert!((v[..w].iter().sum::<f32>() - 1.0).abs() < 1e-4, "mass at sigma {sigma}");
            let var = variance(&v, w);
            assert!((var.sqrt() - sigma).abs() < 0.12 * sigma.max(1.0), "sigma {sigma}: measured {}", var.sqrt());
            assert!(v[(h / 2) * w + 3] > 0.0 && (v[3] - v[(h - 1) * w + 3]).abs() < 1e-5);
        }
    }

    #[test]
    fn filters_apply_by_resource() {
        let mut p = procedural("invert").unwrap();
        let mut px = vec![0.25, 0.5, 1.0];
        assert!(apply(&p, &mut px, 3, 1, 1).is_some());
        assert_eq!(px, vec![0.75, 0.5, 0.0]);
        p.resource = Some("shard:nope".into());
        assert!(apply(&p, &mut px, 3, 1, 1).is_none());
        let iface = interface("shard:sharpen").unwrap();
        assert_eq!(iface.params.len(), 2);
        let mut hp = procedural("hsl").unwrap();
        hp.tweaks.insert("hue".into(), Tweak::Float(120.0));
        let mut c = vec![1.0, 0.0, 0.0];
        apply(&hp, &mut c, 3, 1, 1);
        assert!((c[1] - 1.0).abs() < 1e-5 && c[0].abs() < 1e-5);
    }
}

#[cfg(test)]
mod bench {
    /// `cargo test --release -p shard-compose native_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn native_timing() {
        let side = 2048u32;
        for n in [1usize, 3] {
            let base: Vec<f32> = (0..(side * side) as usize * n).map(|i| ((i * 2654435761) % 1000) as f32 / 1000.0).collect();
            for (id, _) in super::filters() {
                let p = super::procedural(id).unwrap();
                let mut d = base.clone();
                let t = std::time::Instant::now();
                super::apply(&p, &mut d, n, side, side).unwrap();
                eprintln!("{id} n={n} {side}²: {:?}", t.elapsed());
            }
        }
        for (id, _) in super::generators() {
            let p = super::procedural(id).unwrap();
            let t = std::time::Instant::now();
            super::generate(&p, side, side).unwrap();
            eprintln!("generator {id} {side}²: {:?}", t.elapsed());
        }
    }
}

/// Parameters edited as whole numbers.
const INT_PARAMS: [&str; 3] = ["scale", "octaves", "seed"];

const ALPHAS: &[Spec] = &[
    Spec {
        id: "alpha_ellipse",
        label: "Ellipse",
        colour: false,
        params: &[("hardness", "Hardness", 0.5, 0.0, 1.0), ("roundness", "Roundness", 0.4, 0.05, 1.0)],
    },
    Spec {
        id: "alpha_square",
        label: "Square",
        colour: false,
        params: &[("hardness", "Hardness", 0.8, 0.0, 1.0), ("roundness", "Roundness", 1.0, 0.05, 1.0)],
    },
    Spec {
        id: "alpha_spray",
        label: "Spray",
        colour: false,
        params: &[("density", "Density", 0.35, 0.01, 1.0), ("grain", "Grain", 0.06, 0.01, 0.3), ("seed", "Seed", 0.0, 0.0, 1000.0)],
    },
    Spec {
        id: "alpha_scratch",
        label: "Scratch",
        colour: false,
        params: &[("width", "Width", 0.06, 0.01, 0.5), ("waviness", "Waviness", 0.3, 0.0, 1.0), ("seed", "Seed", 0.0, 0.0, 1000.0)],
    },
];

/// The alpha's square picture, `n` x `n` (row 0 on top, 0..1), spanning the stamp diameter; `None` when `p` is not
/// a native alpha.
pub fn alpha(p: &Procedural, n: u32) -> Option<Vec<f32>> {
    let s = spec(p).filter(|s| listed(s, ALPHAS))?;
    let v = |name: &str| value(p, s, name);
    let seed = v("seed").max(0.0) as u32;
    let nu = n as usize;
    let mut out = vec![0.0f32; nu * nu];
    let at = |x: usize, y: usize| (2.0 * (x as f32 + 0.5) / n as f32 - 1.0, 1.0 - 2.0 * (y as f32 + 0.5) / n as f32);
    let (hard, round) = (v("hardness").clamp(0.0, 0.999), v("roundness").clamp(0.05, 1.0));
    match s.id {
        "alpha_ellipse" => fill(&mut out, nu, |x, y| {
            let (u, t) = at(x, y);
            edge((u * u + (t / round) * (t / round)).sqrt(), hard)
        }),
        "alpha_square" => fill(&mut out, nu, |x, y| {
            let (u, t) = at(x, y);
            edge(u.abs().max(t.abs() / round), hard)
        }),
        "alpha_spray" => {
            let (density, grain) = (v("density").clamp(0.0, 1.0), v("grain").clamp(0.005, 0.5));
            let cells = (2.0 / grain).ceil() as i32;
            fill(&mut out, nu, |x, y| {
                let (u, t) = at(x, y);
                let (cx, cy) = (((u + 1.0) / grain).floor() as i32, ((t + 1.0) / grain).floor() as i32);
                let mut best = 0.0f32;
                for (dx, dy) in (-1..=1).flat_map(|a| (-1..=1).map(move |b| (a, b))) {
                    let (gx, gy) = (cx + dx, cy + dy);
                    if gx < 0 || gy < 0 || gx > cells || gy > cells {
                        continue;
                    }
                    let (gx, gy) = (gx as u32, gy as u32);
                    if hash01(gx, gy, seed) >= density {
                        continue;
                    }
                    let px = (gx as f32 + hash01(gx, gy, seed ^ 0x51ed) ) * grain - 1.0;
                    let py = (gy as f32 + hash01(gx, gy, seed ^ 0xa3c5)) * grain - 1.0;
                    let r = grain * (0.25 + 0.3 * hash01(gx, gy, seed ^ 0x77f1));
                    let d = ((u - px) * (u - px) + (t - py) * (t - py)).sqrt() / r;
                    best = best.max(edge(d, 0.5));
                }
                best * edge((u * u + t * t).sqrt(), 0.6)
            })
        }
        "alpha_scratch" => {
            let (width, wave) = (v("width").clamp(0.005, 1.0), v("waviness").clamp(0.0, 1.0));
            let ph = [hash01(1, 0, seed), hash01(2, 0, seed), hash01(3, 0, seed)].map(|h| h * std::f32::consts::TAU);
            fill(&mut out, nu, |x, y| {
                let (u, t) = at(x, y);
                let off = wave * 0.25 * (0.6 * (u * 2.1 + ph[0]).sin() + 0.3 * (u * 5.3 + ph[1]).sin() + 0.1 * (u * 11.7 + ph[2]).sin());
                let taper = edge(u.abs(), 0.6);
                edge((t - off).abs() / (width * (0.4 + 0.6 * taper)), 0.3) * taper
            })
        }
        _ => return None,
    }
    Some(out)
}

/// 1 up to `hard`, smooth step down to 0 at 1.
fn edge(d: f32, hard: f32) -> f32 {
    if d >= 1.0 {
        0.0
    } else if d <= hard {
        1.0
    } else {
        let t = (1.0 - d) / (1.0 - hard).max(1e-4);
        t * t * (3.0 - 2.0 * t)
    }
}

const GENERATORS: &[Spec] = &[
    Spec { id: "perlin", label: "Perlin noise", colour: false, params: &[("scale", "Scale", 8.0, 1.0, 64.0), ("seed", "Seed", 0.0, 0.0, 1000.0)] },
    Spec {
        id: "clouds",
        label: "Clouds",
        colour: false,
        params: &[
            ("scale", "Scale", 4.0, 1.0, 64.0),
            ("octaves", "Octaves", 6.0, 1.0, 10.0),
            ("roughness", "Roughness", 0.5, 0.0, 1.0),
            ("seed", "Seed", 0.0, 0.0, 1000.0),
        ],
    },
    Spec {
        id: "cells",
        label: "Cells",
        colour: false,
        params: &[("scale", "Scale", 8.0, 1.0, 64.0), ("jitter", "Jitter", 1.0, 0.0, 1.0), ("seed", "Seed", 0.0, 0.0, 1000.0)],
    },
    Spec { id: "white_noise", label: "White noise", colour: false, params: &[("seed", "Seed", 0.0, 0.0, 1000.0)] },
    Spec { id: "gradient", label: "Linear gradient", colour: false, params: &[("angle", "Angle", 0.0, -180.0, 180.0)] },
];

/// The generator's picture at `w` x `h` (one component, 0..1), `None` when `p` is not a native generator. Lattice
/// noises repeat a whole number of times across the texture, so they tile.
pub fn generate(p: &Procedural, w: u32, h: u32) -> Option<Vec<f32>> {
    let s = spec(p).filter(|_| is_generator(p))?;
    let v = |name: &str| value(p, s, name);
    let seed = v("seed").max(0.0) as u32;
    let scale = (v("scale").round() as u32).max(1);
    let (wu, hu) = (w as usize, h as usize);
    let mut out = vec![0.0f32; wu * hu];
    let at = |x: usize, y: usize| ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
    match s.id {
        "perlin" => fill(&mut out, wu, |x, y| {
            let (u, t) = at(x, y);
            unit(perlin(u * scale as f32, t * scale as f32, scale, seed))
        }),
        "clouds" => {
            let (oct, rough) = ((v("octaves").round() as u32).clamp(1, 12), v("roughness").clamp(0.0, 1.0));
            fill(&mut out, wu, |x, y| {
                let (u, t) = at(x, y);
                let (mut sum, mut amp, mut norm, mut period) = (0.0, 1.0, 0.0, scale);
                for o in 0..oct {
                    sum += amp * perlin(u * period as f32, t * period as f32, period, seed.wrapping_add(o * 7919));
                    norm += amp;
                    amp *= rough;
                    period *= 2;
                }
                unit(sum / norm.max(1e-6))
            })
        }
        "cells" => {
            let jitter = v("jitter").clamp(0.0, 1.0);
            fill(&mut out, wu, |x, y| {
                let (u, t) = at(x, y);
                worley(u * scale as f32, t * scale as f32, scale, jitter, seed)
            })
        }
        "white_noise" => fill(&mut out, wu, |x, y| hash01(x as u32, y as u32, seed)),
        "gradient" => {
            let a = v("angle").to_radians();
            let (c, sn) = (a.cos(), a.sin());
            let span = c.abs() + sn.abs();
            fill(&mut out, wu, |x, y| {
                let (u, t) = at(x, y);
                (((u - 0.5) * c + (t - 0.5) * sn) / span.max(1e-6) + 0.5).clamp(0.0, 1.0)
            })
        }
        _ => return None,
    }
    Some(out)
}

fn fill(out: &mut [f32], w: usize, f: impl Fn(usize, usize) -> f32 + Sync) {
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            *o = f(x, y);
        }
    });
}

/// Gradient noise spans about +-0.7 in 2D: brought to 0..1.
fn unit(n: f32) -> f32 {
    (n * 0.707 + 0.5).clamp(0.0, 1.0)
}

/// PCG hash (one round of the permuted congruential generator): stateless, the same value on CPU and GPU.
pub(crate) fn pcg(v: u32) -> u32 {
    let s = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let w = ((s >> ((s >> 28) + 4)) ^ s).wrapping_mul(277_803_737);
    (w >> 22) ^ w
}

pub(crate) fn hash(x: u32, y: u32, seed: u32) -> u32 {
    pcg(x ^ pcg(y ^ pcg(seed)))
}

pub(crate) fn hash01(x: u32, y: u32, seed: u32) -> f32 {
    (hash(x, y, seed) >> 8) as f32 / (1u32 << 24) as f32
}

/// Unit gradients every 22.5 degrees, picked by the top bits of the lattice hash.
const GRADIENTS: [(f32, f32); 16] = [
    (1.0, 0.0),
    (0.92388, 0.38268),
    (0.70711, 0.70711),
    (0.38268, 0.92388),
    (0.0, 1.0),
    (-0.38268, 0.92388),
    (-0.70711, 0.70711),
    (-0.92388, 0.38268),
    (-1.0, 0.0),
    (-0.92388, -0.38268),
    (-0.70711, -0.70711),
    (-0.38268, -0.92388),
    (0.0, -1.0),
    (0.38268, -0.92388),
    (0.70711, -0.70711),
    (0.92388, -0.38268),
];

/// Gradient noise on a lattice of `period` cells (wrapping).
pub(crate) fn perlin(x: f32, y: f32, period: u32, seed: u32) -> f32 {
    let (fx, fy) = (x.floor(), y.floor());
    let (tx, ty) = (x - fx, y - fy);
    let (ix, iy) = (fx as i64, fy as i64);
    let p = period as i64;
    let grad = |cx: i64, cy: i64, dx: f32, dy: f32| {
        let (gx, gy) = GRADIENTS[(hash(cx.rem_euclid(p) as u32, cy.rem_euclid(p) as u32, seed) >> 28) as usize];
        gx * dx + gy * dy
    };
    let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let (u, v) = (fade(tx), fade(ty));
    let n00 = grad(ix, iy, tx, ty);
    let n10 = grad(ix + 1, iy, tx - 1.0, ty);
    let n01 = grad(ix, iy + 1, tx, ty - 1.0);
    let n11 = grad(ix + 1, iy + 1, tx - 1.0, ty - 1.0);
    let a = n00 + (n10 - n00) * u;
    let b = n01 + (n11 - n01) * u;
    a + (b - a) * v
}

/// Distance to the nearest feature point (one per cell, moved by `jitter` from the cell centre), in cells.
pub(crate) fn worley(x: f32, y: f32, period: u32, jitter: f32, seed: u32) -> f32 {
    let (cx, cy) = (x.floor() as i64, y.floor() as i64);
    let p = period as i64;
    let mut best = f32::MAX;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let (gx, gy) = (cx + dx, cy + dy);
            let (hx, hy) = (gx.rem_euclid(p) as u32, gy.rem_euclid(p) as u32);
            let ox = 0.5 + (hash01(hx, hy, seed) - 0.5) * jitter;
            let oy = 0.5 + (hash01(hx, hy, seed ^ 0x9e37_79b9) - 0.5) * jitter;
            let (ddx, ddy) = (gx as f32 + ox - x, gy as f32 + oy - y);
            best = best.min(ddx * ddx + ddy * ddy);
        }
    }
    best.sqrt().min(1.0)
}

#[cfg(test)]
mod generator_tests {
    use super::*;

    #[test]
    fn generators_tile_and_stay_in_range() {
        for (id, _) in generators() {
            let p = procedural(id).unwrap();
            let (w, h) = (128usize, 64usize);
            let v = generate(&p, w as u32, h as u32).unwrap();
            assert!(v.iter().all(|x| (0.0..=1.0).contains(x)), "{id} range");
            if id != "white_noise" && id != "gradient" {
                let edge = (0..h).map(|y| (v[y * w] - v[y * w + w - 1]).abs()).sum::<f32>() / h as f32;
                let inner = (0..h).map(|y| (v[y * w + 10] - v[y * w + 11]).abs()).sum::<f32>() / h as f32;
                assert!(edge < 3.0 * inner + 1e-3, "{id} seam {edge} vs {inner}");
                let mean = v.iter().sum::<f32>() / v.len() as f32;
                assert!(mean > 0.15 && mean < 0.85, "{id} mean {mean}");
            }
            if id != "gradient" {
                let mut q = p.clone();
                q.tweaks.insert("seed".into(), Tweak::Int(7));
                assert_ne!(generate(&q, w as u32, h as u32).unwrap(), v, "{id} seed changes it");
            }
        }
        assert!(interface("shard:clouds").is_some_and(|i| i.category == "generator" && i.params[0].ty == 4));
        assert!(apply(&procedural("clouds").unwrap(), &mut [0.5], 1, 1, 1).is_none());
    }
}

#[cfg(test)]
mod alpha_tests {
    use super::*;

    #[test]
    fn alphas_stay_inside_the_stamp() {
        let n = 128usize;
        let mass = |id: &str, tweaks: &[(&str, f32)]| {
            let mut p = procedural(id).unwrap();
            for (k, v) in tweaks {
                p.tweaks.insert((*k).into(), Tweak::Float(*v));
            }
            let v = alpha(&p, n as u32).unwrap();
            assert!(v.iter().all(|x| (0.0..=1.0).contains(x)), "{id} range");
            let corners = v[0] + v[n - 1] + v[(n - 1) * n] + v[n * n - 1];
            assert!(corners == 0.0 || id == "alpha_square", "{id} reaches the corners of its image");
            v.iter().sum::<f32>() / (n * n) as f32
        };
        let disc = mass("alpha_ellipse", &[("hardness", 1.0), ("roundness", 1.0)]);
        assert!((disc - std::f32::consts::FRAC_PI_4).abs() < 0.02, "disc {disc}");
        let flat = mass("alpha_ellipse", &[("hardness", 1.0), ("roundness", 0.25)]);
        assert!((flat / disc - 0.25).abs() < 0.02, "ellipse {flat}");
        assert!(mass("alpha_square", &[("hardness", 0.999)]) > 0.95);
        let spray = mass("alpha_spray", &[]);
        assert!(spray > 0.01 && spray < 0.3, "spray {spray}");
        assert!(mass("alpha_scratch", &[]) < 0.1);
        assert!(interface("shard:alpha_spray").is_some_and(|i| i.category == "alpha"));
        assert!(apply(&procedural("alpha_spray").unwrap(), &mut [0.5], 1, 1, 1).is_none());
        assert!(generate(&procedural("alpha_spray").unwrap(), 4, 4).is_none());
    }
}
