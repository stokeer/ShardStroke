//! The parts the ACES 1 output transforms are made of, computed instead of read from tables. The tone curves are the
//! knots published with OpenColorIO (BSD-3-Clause, Copyright Contributors to the OpenColorIO Project).

const AP0_TO_AP1: [[f64; 3]; 3] = [[1.4514393161, -0.2365107469, -0.2149285693], [-0.0765537734, 1.1762296998, -0.0996759264], [0.0083161484, -0.0060324498, 0.9977163014]];
const Y: [f64; 3] = [0.2722287168, 0.6740817658, 0.0536895174];

/// A curve of `[x, y, slope]` knots, a parabola between two of them, both axes in log10.
pub type Knots = &'static [[f32; 3]];

pub const RRT: Knots = &[[-5.26017743, -4.0, 0.0], [-3.75502745, -3.57868829, 0.55982688], [-2.24987747, -1.82131329, 1.77532247], [-0.74472749, 0.68124124, 1.55], [1.06145248, 2.87457742, 0.8787017], [2.86763245, 3.83406206, 0.18374463], [4.67381243, 4.0, 0.0]];
pub const ODT_48: Knots = &[
    [-2.54062362, -1.69897, 0.0],
    [-2.08035721, -1.588435, 0.4803088],
    [-1.6200908, -1.3535, 0.5405565],
    [-1.15982439, -1.04695, 0.79149813],
    [-0.69955799, -0.6564, 0.9055625],
    [-0.23929158, -0.22141, 0.98460368],
    [0.22097483, 0.22814402, 0.96884766],
    [0.68124124, 0.68124124, 1.0],
    [1.01284632, 0.99142189, 0.87078346],
    [1.3444514, 1.258, 0.73702127],
    [1.67605648, 1.44995, 0.42068113],
    [2.00766156, 1.5591, 0.23763206],
    [2.33926665, 1.6226, 0.14535362],
    [2.67087173, 1.66065457, 0.08416378],
    [3.00247681, 1.68124124, 0.04],
];
pub const HDR_108: Knots = &[[-5.37852506, -4.0, 0.0], [-3.87337508, -3.57868829, 0.55982688], [-2.3682251, -1.82131329, 1.77532247], [-0.86307513, 0.68124124, 1.55], [-0.0355771, 1.60464482, 0.68179646], [0.79192092, 1.96008059, 0.17726487], [1.61941895, 2.03342376, 0.0]];
pub const HDR_1000: Knots = &[[-5.60050155, -4.0, 0.0], [-4.09535157, -3.57868829, 0.55982688], [-2.59020159, -1.82131329, 1.77532247], [-1.08505161, 0.68124124, 1.55], [0.22347059, 2.22673503, 0.81219728], [1.53199279, 2.87906206, 0.1848466], [2.840515, 3.0, 0.0]];
pub const HDR_2000: Knots = &[[-5.59738488, -4.0, 0.0], [-4.0922349, -3.57868829, 0.55982688], [-2.58708492, -1.82131329, 1.77532247], [-1.08193494, 0.68124124, 1.55], [0.37639718, 2.42130131, 0.83637009], [1.8347293, 3.16609199, 0.18505799], [3.29306142, 3.30103, 0.0]];
pub const HDR_4000: Knots = &[[-5.59503319, -4.0, 0.0], [-4.08988322, -3.57868829, 0.55982688], [-2.58473324, -1.82131329, 1.77532247], [-1.07958326, 0.68124124, 1.55], [0.52855878, 2.61625839, 0.85652519], [2.13670081, 3.45351273, 0.18474395], [3.74484285, 3.60205999, 0.0]];

pub fn tone(knots: Knots, v: f32) -> f32 {
    let x = v.max(f32::MIN_POSITIVE).log10();
    let i = knots.partition_point(|k| k[0] <= x);
    let y = if i == 0 {
        knots[0][1] + (x - knots[0][0]) * knots[0][2]
    } else {
        let [x0, y0, m0] = knots[i - 1];
        let bend = knots.get(i).map_or(0.0, |k| (k[2] - m0) * 0.5 / (k[0] - x0));
        y0 + (x - x0) * (m0 + bend * (x - x0))
    };
    10f32.powf(y)
}

fn saturation(p: [f64; 3]) -> f64 {
    let (hi, lo) = (p[0].max(p[1]).max(p[2]), p[0].min(p[1]).min(p[2]));
    (hi.max(1e-10) - lo.max(1e-10)) / hi.max(1e-2)
}

fn glow(p: [f64; 3]) -> f64 {
    let chroma = (p[2] * (p[2] - p[1]) + p[1] * (p[1] - p[0]) + p[0] * (p[0] - p[2])).max(0.0).sqrt();
    let yc = (p[0] + p[1] + p[2] + 1.75 * chroma) / 3.0;
    let x = (saturation(p) - 0.4) / 0.2;
    let t = (1.0 - (x * 0.5).abs()).max(0.0);
    let s = (1.0 + x.signum() * (1.0 - t * t)) * 0.5;
    let gain = 0.05 * s;
    1.0 + if yc <= 2.0 / 3.0 * 0.08 {
        gain
    } else if yc >= 2.0 * 0.08 {
        0.0
    } else {
        gain * (0.08 / yc - 0.5)
    }
}

fn red_weight(p: [f64; 3]) -> f64 {
    if p[0] == p[1] && p[1] == p[2] {
        return 0.0;
    }
    let hue = (3f64.sqrt() * (p[1] - p[2])).atan2(2.0 * p[0] - p[1] - p[2]).to_degrees();
    if hue.abs() >= 67.5 {
        return 0.0;
    }
    let k = (hue + 67.5) / 33.75;
    let (j, t) = (k as usize, k.fract());
    (match j {
        0 => t.powi(3),
        1 => -3.0 * t.powi(3) + 3.0 * t * t + 3.0 * t + 1.0,
        2 => 3.0 * t.powi(3) - 6.0 * t * t + 4.0,
        _ => (1.0 - t).powi(3),
    }) / 6.0
        * 1.5
}

fn desaturated(p: [f64; 3], s: f64) -> [f64; 3] {
    let l = p[0] * Y[0] + p[1] * Y[1] + p[2] * Y[2];
    p.map(|v| l + (v - l) * s)
}

/// The reference rendering up to its tone curve, from ACES2065-1 to ACEScg.
pub fn render(p: [f32; 3]) -> [f32; 3] {
    let mut p = p.map(|v| if v.is_finite() { v as f64 } else { 0.0 });
    let g = glow(p);
    p = p.map(|v| v * g);
    p[0] += red_weight(p) * saturation(p) * (0.03 - p[0]) * (1.0 - 0.82);
    let p = p.map(|v| v.max(0.0));
    let p = AP0_TO_AP1.map(|r| (r[0] * p[0] + r[1] * p[1] + r[2] * p[2]).max(0.0));
    desaturated(p, 0.96).map(|v| v as f32)
}

/// From the dark surround of a cinema to the dim one of a video screen of 100 nits, in ACEScg.
pub fn dim(p: [f32; 3]) -> [f32; 3] {
    let p = p.map(f64::from);
    let k = (p[0] * Y[0] + p[1] * Y[1] + p[2] * Y[2]).max(1e-10).powf(0.9811 - 1.0);
    desaturated(p.map(|v| v * k), 0.93).map(|v| v as f32)
}

/// Whites above `white` roll off below it, for the projectors that simulate another white.
pub fn roll_white(v: f32, white: f32) -> f32 {
    let t = (1.0 - v) / 0.5;
    if t > 1.0 {
        return v;
    }
    let (a, b) = (1.0 - white, 2.0 * (white - 0.5) - 0.5);
    white - if t < 0.0 { t * b } else { (t * a + b) * t }
}

/// The reference gamut compression of ACES 1.3, in ACEScg.
pub fn compress_gamut(p: [f32; 3], inverse: bool) -> [f32; 3] {
    const LIMIT: [f32; 3] = [1.147, 1.264, 1.312];
    const FROM: [f32; 3] = [0.815, 0.803, 0.880];
    const E: f32 = 1.2;
    let top = p[0].max(p[1]).max(p[2]);
    if top == 0.0 {
        return [0.0; 3];
    }
    std::array::from_fn(|c| {
        let (lim, thr) = (LIMIT[c], FROM[c]);
        let d = (top - p[c]) / top.abs();
        let scale = (lim - thr) / (((1.0 - thr) / (lim - thr)).powf(-E) - 1.0).powf(1.0 / E);
        if d < thr || (inverse && d >= thr + scale) {
            return p[c];
        }
        let n = (d - thr) / scale;
        let k = n.powf(E);
        let d = thr + scale * if inverse { (k / (1.0 - k)).powf(1.0 / E) } else { n / (1.0 + k).powf(1.0 / E) };
        top - d * top.abs()
    })
}
