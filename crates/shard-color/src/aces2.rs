//! The ACES 2 output transform: a tone curve on the lightness of a color appearance model, then a compression into
//! the gamut of the screen. Adapted from OpenColorIO (BSD-3-Clause, Copyright Contributors to the OpenColorIO
//! Project), which adapts the Academy's reference code; the searches keep its steps so the results are the same.

use crate::ops::{invert, mul, M33};
use crate::primaries::{self as pr, Primaries};
use std::sync::{Arc, Mutex, OnceLock};

type V3 = [f32; 3];
type M = [[f32; 3]; 3];

const HUES: usize = 360;
const CORNERS: usize = 6;
/// White of the model, in nits.
const REFERENCE: f32 = 100.0;
const SURROUND: V3 = [0.9, 0.59, 0.9];
const CONE_OFFSET: f32 = 0.2713 * REFERENCE;
const SMOOTH_CUSPS: f32 = 0.12;
const CAM16: Primaries = [[0.8336, 0.1735], [2.3854, -1.4659], [0.087, -0.125], [0.333, 0.333]];

fn times(m: &M, v: V3) -> V3 {
    m.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2])
}

fn single(m: &M33) -> M {
    m.map(|r| r.map(|v| v as f32))
}

fn inverse(m: &M) -> M {
    single(&invert(&m.map(|r| r.map(f64::from))).expect("an invertible matrix"))
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

fn mix(a: V3, b: V3, t: f32) -> V3 {
    std::array::from_fn(|c| lerp(a[c], b[c], t))
}

fn cone(v: f32) -> f32 {
    let f = v.abs().powf(0.42);
    (f / (CONE_OFFSET + f)).copysign(v)
}

fn cone_back(v: f32) -> f32 {
    let r = v.abs().min(0.99);
    (CONE_OFFSET * r / (1.0 - r)).powf(1.0 / 0.42).copysign(v)
}

/// The appearance model seen from one set of primaries: lightness, colorfulness and hue in degrees.
#[derive(Debug, Clone)]
struct Model {
    to_cone: M,
    from_cone: M,
    to_opponent: M,
    from_opponent: M,
    flare: f32,
    cz: f32,
    white: f32,
}

fn model_gamma() -> f32 {
    SURROUND[1] * (1.48 + (20.0f32 / REFERENCE).sqrt())
}

impl Model {
    fn new(p: &Primaries) -> Model {
        let to_xyz = pr::to_xyz(p);
        let to_cam = invert(&pr::to_xyz(&CAM16)).expect("invertible primaries");
        let white = times(&single(&to_xyz), [REFERENCE; 3]);
        let lms = times(&single(&to_cam), white);
        let k = 1.0 / (5.0 * REFERENCE + 1.0);
        let k4 = k * k * k * k;
        let fl = 0.2 * k4 * (5.0 * REFERENCE) + 0.1 * (1.0 - k4).powf(2.0) * (5.0 * REFERENCE).powf(1.0 / 3.0);
        let flare = fl / REFERENCE;
        let d = lms.map(|v| flare * white[1] / v);
        let base: M = [[2.0, 1.0, 1.0 / 20.0], [1.0, -12.0 / 11.0, 1.0 / 11.0], [1.0 / 9.0, 1.0 / 9.0, -2.0 / 9.0]].map(|r| r.map(|v: f32| v * 4.0 * REFERENCE));
        let adapted: V3 = std::array::from_fn(|c| cone(d[c] * lms[c]));
        let aw = times(&base, adapted)[0];
        let to_opponent: M = std::array::from_fn(|r| base[r].map(|v| if r == 0 { v / aw } else { v * 43.0 * SURROUND[2] }));
        let rgb = single(&mul(&to_cam, &to_xyz));
        let to_cone: M = std::array::from_fn(|r| rgb[r].map(|v| v * REFERENCE * d[r]));
        Model { from_cone: inverse(&to_cone), to_cone, from_opponent: inverse(&to_opponent), to_opponent, flare, cz: model_gamma(), white: cone(fl) }
    }

    fn opponent(&self, rgb: V3) -> V3 {
        times(&self.to_opponent, times(&self.to_cone, rgb).map(cone))
    }

    fn jmh_of(&self, a: V3) -> V3 {
        if a[0] <= 0.0 {
            return [0.0; 3];
        }
        let h = 180.0 * a[2].atan2(a[1]) / std::f32::consts::PI;
        [100.0 * a[0].powf(self.cz), (a[1] * a[1] + a[2] * a[2]).sqrt(), if h < 0.0 { h + 360.0 } else { h }]
    }

    fn jmh(&self, rgb: V3) -> V3 {
        self.jmh_of(self.opponent(rgb))
    }

    fn achromatic(&self, j: f32) -> f32 {
        (j * 0.01).powf(1.0 / self.cz)
    }

    fn rgb(&self, jmh: V3) -> V3 {
        let h = std::f32::consts::PI * jmh[2] / 180.0;
        self.rgb_at(jmh, h.cos(), h.sin())
    }

    fn rgb_at(&self, [j, m, _]: V3, cos: f32, sin: f32) -> V3 {
        times(&self.from_cone, times(&self.from_opponent, [self.achromatic(j), m * cos, m * sin]).map(cone_back))
    }

    fn luminance(&self, a: f32) -> f32 {
        cone_back(self.white * a) / self.flare
    }

    fn lightness(&self, y: f32) -> f32 {
        (100.0 * (cone(y.abs() * self.flare) / self.white).powf(self.cz)).copysign(y)
    }
}

#[derive(Debug)]
struct Tone {
    toe: f32,
    grey: f32,
    s: f32,
    m: f32,
    reach: f32,
    log_peak: f32,
}

impl Tone {
    fn new(peak: f32) -> Tone {
        let (g, toe) = (1.15f32, 0.04f32);
        let hit = 128.0 + (896.0 - 128.0) * ((peak / 100.0).ln() / 100f32.ln());
        let m0 = peak / 100.0;
        let m1 = 0.5 * (m0 + (m0 * (m0 + 4.0 * toe)).sqrt());
        let u = ((hit / m1) / (hit / m1 + 1.0)).powf(g);
        let m = m1 / u;
        let grey = 10.013 / 100.0 * (1.0 + (peak / 100.0).ln() / 2f32.ln() * 0.14);
        let ip = 0.5 * (grey + (grey * (grey + 4.0 * toe)).sqrt());
        let k = (ip / m).powf(1.0 / g);
        let w = 0.18 / -(m1 * k / (k - 1.0));
        let u2 = ((hit / m1) / (hit / m1 + w)).powf(g);
        Tone { toe, grey, s: w * m1 * REFERENCE, m: m1 / u2, reach: 8.0 * hit, log_peak: (peak / 100.0).log10() }
    }

    fn at(&self, y: f32) -> f32 {
        let f = self.m * (y / (y + self.s)).powf(1.15);
        (f * f / (f + self.toe)).max(0.0) * 100.0
    }
}

/// `J` and `M` where the gamut of the screen is widest for a hue, and the exponent of its top half.
type Cusp = V3;

#[derive(Debug)]
struct Tables {
    from: Model,
    to: Model,
    tone: Tone,
    top: f32,
    reach_m: Vec<f32>,
    saturation: [f32; 4],
    mid: f32,
    focus: f32,
    low: f32,
    hues: Vec<f32>,
    cusps: Vec<Cusp>,
}

/// What an output transform needs, computed the first time a color goes through it.
#[derive(Debug)]
pub struct Output {
    peak: f32,
    limit: Primaries,
    tables: OnceLock<Tables>,
}

impl Output {
    pub fn get(peak: f32, limit: Primaries) -> Arc<Output> {
        static MADE: Mutex<Vec<Arc<Output>>> = Mutex::new(Vec::new());
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(o) = made.iter().find(|o| o.peak == peak && o.limit == limit) {
            return o.clone();
        }
        made.push(Arc::new(Output { peak, limit, tables: OnceLock::new() }));
        made[made.len() - 1].clone()
    }

    /// From ACES2065-1 to the light of the screen, 1 at 100 nits.
    pub fn run(&self, rgb: V3) -> V3 {
        self.tables.get_or_init(|| Tables::new(self.peak, &self.limit)).run(rgb)
    }
}

/// The corners of a unit cube in the order of their hues: red, yellow, green, cyan, blue, magenta.
fn corner(i: usize) -> V3 {
    [1, 5, 3].map(|k| f32::from(u8::from((i + k) % CORNERS < 3)))
}

/// The six corners from the lowest hue on, with the last one before them and the first one after.
fn cycle<T: Copy>(v: &[T; CORNERS], first: usize) -> [T; CORNERS + 2] {
    std::array::from_fn(|i| v[(i + CORNERS - 1 + first) % CORNERS])
}

fn hue_cycle(v: &[V3; CORNERS], first: usize) -> [V3; CORNERS + 2] {
    let mut out = cycle(v, first);
    out[0][2] -= 360.0;
    out[CORNERS + 1][2] += 360.0;
    out
}

fn lowest(v: &[V3; CORNERS]) -> usize {
    (1..CORNERS).fold(0, |m, i| if v[i][2] < v[m][2] { i } else { m })
}

fn gain(j: f32, from: f32, top: f32, focus: f32) -> f32 {
    let g = top * focus;
    if j <= from {
        return g;
    }
    let k = ((top - from) / (top - j).max(0.0001)).log10();
    g * (k * k + 1.0)
}

/// Where the line of compression through (`j`, `m`) meets the grey axis.
fn axis(j: f32, m: f32, focus_j: f32, top: f32, gain: f32) -> f32 {
    let m = m / gain;
    let a = m / focus_j;
    if j < focus_j {
        let b = 1.0 - m;
        2.0 * j / (b + (b * b + 4.0 * a * j).sqrt())
    } else {
        let b = -(1.0 + m + top * a);
        let c = top * m + j;
        -2.0 * c / (b - (b * b - 4.0 * a * c).sqrt())
    }
}

fn slope(at: f32, focus_j: f32, top: f32, gain: f32) -> f32 {
    (if at < focus_j { at } else { top - at }) * (at - focus_j) / (focus_j * gain)
}

fn boundary(at: f32, slope: f32, gamma_inv: f32, j_max: f32, m_max: f32, reference: f32) -> f32 {
    reference * (at / reference).powf(gamma_inv) * m_max / (j_max - slope * m_max)
}

fn gamut_edge(cusp: Cusp, top: f32, low_inv: f32, at: f32, slope: f32, at_cusp: f32) -> f32 {
    let low = boundary(at, slope, low_inv, cusp[0], cusp[1], at_cusp);
    let high = boundary(top - at, -slope, cusp[2], top - cusp[0], cusp[1], top - at_cusp);
    let s = SMOOTH_CUSPS * cusp[1];
    let h = (s - (low - high).abs()).max(0.0) / s;
    low.min(high) - h * h * h * s * (1.0 / 6.0)
}

fn focus_of(cusp_j: f32, mid: f32, top: f32) -> f32 {
    lerp(cusp_j, mid, (1.3 - cusp_j / top).min(1.0))
}

fn toe(x: f32, limit: f32, k1: f32, k2: f32) -> f32 {
    if x > limit {
        return x;
    }
    let k2 = k2.max(0.001);
    let k1 = (k1 * k1 + k2 * k2).sqrt();
    let k3 = (limit + k1) / (limit + k2);
    let b = k3 * x - k1;
    0.5 * (b + (b * b + 4.0 * k2 * k3 * x).sqrt())
}

/// How far the primaries of ACEScg reach at the lightness `top`, per degree of hue.
fn reach_table(m: &Model, top: f32) -> Vec<f32> {
    let outside = |c: f32, h: f32| m.rgb([top, c, h]).iter().any(|v| *v < 0.0);
    let mut t: Vec<f32> = (0..HUES)
        .map(|h| {
            let h = h as f32;
            let (mut low, mut high) = (0.0f32, 50.0f32);
            while high < 1300.0 && !outside(high, h) {
                low = high;
                high += 50.0;
            }
            while f64::from(high - low) > 1e-2 {
                let c = (high + low) / 2.0;
                if outside(c, h) { high = c } else { low = c }
            }
            high
        })
        .collect();
    t.push(t[0]);
    t
}

/// The hues the table of cusps samples, the corners of both gamuts among them.
fn hue_table(corners: &[f32]) -> Vec<f32> {
    let mut at: Vec<usize> = Vec::with_capacity(corners.len());
    let mut last = None;
    let mut least = usize::from(corners[0] != 0.0);
    for (i, h) in corners.iter().enumerate() {
        let mut n = (h.round() as usize).max(least).min(HUES - 1);
        if last == Some(n) {
            if i > 1 && at[i - 2] + 1 != at[i - 1] {
                at[i - 1] -= 1;
            } else {
                n += 1;
            }
        }
        at.push(n.min(HUES - 1));
        last = Some(n);
        least = n;
    }
    let mut out = vec![0.0f32; HUES + 2];
    let mut fill = |from: usize, to: usize, a: f32, b: f32| {
        let step = (b - a) / (to - from) as f32;
        (from..to).for_each(|i| out[i + 1] = a + (i - from) as f32 * step);
    };
    fill(0, at[0], 0.0, corners[0]);
    for i in 1..corners.len() {
        fill(at[i - 1], at[i], corners[i - 1], corners[i]);
    }
    fill(at[at.len() - 1], HUES, corners[corners.len() - 1], 360.0);
    out[0] = out[HUES] - 360.0;
    out[HUES + 1] = out[1] + 360.0;
    out
}

impl Tables {
    fn new(peak: f32, limit: &Primaries) -> Tables {
        let (from, to, reach) = (Model::new(&pr::AP0), Model::new(limit), Model::new(&pr::AP1));
        let tone = Tone::new(peak);
        let top = from.lightness(peak);
        let log = tone.log_peak;
        let mut t = Tables {
            reach_m: reach_table(&reach, top),
            saturation: [(1.3 - 1.3 * 0.69 * log).max(0.2), 0.5 / peak, 2.4 + 2.4 * 3.3 * log, (0.03379 * peak).powf(0.30596) - 0.45135],
            mid: from.lightness(tone.grey * REFERENCE),
            focus: 1.35 + 1.35 * 1.75 * log,
            low: 1.0 / (1.14 + 0.07 * log),
            hues: Vec::new(),
            cusps: Vec::new(),
            from,
            to,
            tone,
            top,
        };
        t.find_cusps(peak, &reach);
        t.find_top_gammas(peak);
        t
    }

    fn find_cusps(&mut self, peak: f32, reach: &Model) {
        let target = reach.achromatic(self.top);
        let far: [V3; CORNERS] = std::array::from_fn(|i| {
            let v = corner(i);
            let (mut low, mut high) = (0.0f32, self.tone.reach);
            while high - low > 1e-3 {
                let k = (low + high) / 2.0;
                let a = reach.opponent(v.map(|c| k * c))[0];
                if a < target { low = k } else { high = k }
                if a == target {
                    break;
                }
            }
            reach.jmh(v.map(|c| high * c))
        });
        let rgb: [V3; CORNERS] = std::array::from_fn(|i| corner(i).map(|c| peak / REFERENCE * c));
        let jmh = rgb.map(|c| self.to.jmh(c));
        let mut hues: Vec<f32> = far.iter().chain(&jmh).map(|c| c[2]).collect();
        hues.sort_by(f32::total_cmp);
        hues.dedup();
        self.hues = hue_table(&hues);

        let first = lowest(&jmh);
        let (rgb, jmh) = (cycle(&rgb, first), hue_cycle(&jmh, first));
        let mut previous = (0, 0.0f32);
        self.cusps = vec![[0.0; 3]; HUES + 2];
        for i in 1..=HUES {
            let hue = self.hues[i];
            let k = (1..jmh.len()).find(|k| jmh[*k][2] > hue).unwrap_or(1);
            let (a, b) = (jmh[k - 1], jmh[k]);
            let found = if a[2] == hue {
                a
            } else {
                let mut low = if previous.0 == k { previous.1 } else { 0.0 };
                let mut high = 1.0f32;
                while high - low > 1e-7 {
                    let t = (low + high) / 2.0;
                    let h = self.to.jmh(mix(rgb[k - 1], rgb[k], t))[2];
                    if h < a[2] || (h < b[2] && h > hue) { high = t } else { low = t }
                }
                let t = (low + high) / 2.0;
                previous = (k, t);
                self.to.jmh(mix(rgb[k - 1], rgb[k], t))
            };
            self.cusps[i] = [found[0], found[1] * (1.0 + 0.27 * SMOOTH_CUSPS), 0.0];
        }
    }

    fn find_top_gammas(&mut self, peak: f32) {
        let (top, edge) = (self.top, peak / REFERENCE);
        for i in 1..=HUES {
            let [j, m, _] = self.cusps[i];
            let from = lerp(j, top, 0.3);
            let focus_j = focus_of(j, self.mid, top);
            let tests = [0.01f32, 0.1, 0.5, 0.8, 0.99].map(|t| {
                let at_j = lerp(j, top, t);
                let g = gain(at_j, from, top, self.focus);
                let at = axis(at_j, m, focus_j, top, g);
                (at, slope(at, focus_j, top, g), axis(j, m, focus_j, top, g))
            });
            let fits = |gamma: f32| {
                tests.iter().all(|(at, slope, at_cusp)| {
                    let m = gamut_edge([j, m, 1.0 / gamma], top, self.low, *at, *slope, *at_cusp);
                    self.to.rgb([at + slope * m, m, self.hues[i]]).iter().any(|v| *v > edge)
                })
            };
            let (mut low, mut high) = (0.0f32, 0.4f32);
            while high < 5.0 && !fits(high) {
                low = high;
                high += 0.4;
            }
            while high - low > 1e-5 {
                let g = (high + low) / 2.0;
                if fits(g) { high = g } else { low = g }
            }
            self.cusps[i][2] = 1.0 / high;
        }
        self.cusps[0] = self.cusps[HUES];
        self.cusps[HUES + 1] = self.cusps[1];
    }

    fn run(&self, rgb: V3) -> V3 {
        let a = self.from.opponent(rgb);
        let jmh = self.from.jmh_of(a);
        let h = jmh[2];
        let rad = std::f32::consts::PI * h / 180.0;
        let (cos, sin) = (rad.cos(), rad.sin());
        let i = (h as usize).min(HUES - 1);
        let reach = lerp(self.reach_m[i], self.reach_m[i + 1], h - i as f32);
        let j = self.from.lightness(self.tone.at(self.from.luminance(a[0]))).copysign(a[0]);
        let m = self.compress_chroma(jmh, j, reach, cos, sin);
        let [j, m] = self.compress_gamut(j, m, h, reach);
        self.to.rgb_at([j, m, h], cos, sin)
    }

    fn compress_chroma(&self, [j0, m, _]: V3, j: f32, reach: f32, cos: f32, sin: f32) -> f32 {
        if m == 0.0 {
            return 0.0;
        }
        let [sat, sat_from, compress, scale] = self.saturation;
        let (cos2, sin2) = (2.0 * cos * cos - 1.0, 2.0 * cos * sin);
        let (cos3, sin3) = (4.0 * cos * cos * cos - 3.0 * cos, 3.0 * sin - 4.0 * sin * sin * sin);
        let norm = (11.34072 * cos + 16.46899 * cos2 + 7.8838 * cos3 + 14.66441 * sin - 6.37224 * sin2 + 9.19364 * sin3 + 77.12896) * scale;
        let n = j / self.top;
        let rest = (1.0 - n).max(0.0);
        let g = 1.0 / model_gamma();
        let limit = n.powf(g) * reach / norm;
        let m = m * (j / j0).powf(g) / norm;
        let m = limit - toe(limit - m, limit - 0.001, rest * sat, (n * n + sat_from).sqrt());
        toe(m, limit, n * compress, rest) * norm
    }

    fn compress_gamut(&self, j: f32, m: f32, h: f32, reach: f32) -> [f32; 2] {
        let top = self.top;
        if j <= 0.0 {
            return [0.0, 0.0];
        }
        if m <= 0.0 || j > top {
            return [j, 0.0];
        }
        let i = self.hues.partition_point(|x| *x < h).clamp(1, HUES + 1);
        let cusp = mix(self.cusps[i - 1], self.cusps[i], (h - self.hues[i - 1]) / (self.hues[i] - self.hues[i - 1]));
        let focus_j = focus_of(cusp[0], self.mid, top);
        let g = gain(j, lerp(cusp[0], top, 0.3), top, self.focus);
        let at = axis(j, m, focus_j, top, g);
        let slope = slope(at, focus_j, top, g);
        let edge = gamut_edge(cusp, top, self.low, at, slope, axis(cusp[0], cusp[1], focus_j, top, g));
        if edge <= 0.0 {
            return [j, 0.0];
        }
        let far = boundary(at, slope, 1.0 / model_gamma(), top, reach, top);
        let part = (edge / far).max(0.75);
        let from = part * edge;
        let m = if m <= from || part >= 1.0 {
            m
        } else {
            let scale = (far - from) / ((far - from) / (edge - from) - 1.0);
            let n = (m - from) / scale;
            from + scale * n / (1.0 + n)
        };
        [at + m * slope, m]
    }
}
