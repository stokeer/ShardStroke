//! Text node: a line font drawn as round strokes.
//!
//! The font ([`GLYPHS`]) is adapted from MaterialCraft (`crates/nodes/src/atomic/text.rs`), Copyright (c) 2026
//! ArtCraft Team and the MaterialCraft contributors, MIT OR Apache-2.0
//! (https://github.com/storytold/materialcraft).

use rayon::prelude::*;

use crate::Image;

/// Each glyph is strokes separated by spaces, each stroke a polyline of `xy` digit pairs on a grid 4 wide where y = 0
/// is the cap height, 2 the x-height, 6 the baseline and 8 the descender.
const GLYPHS: &[(char, &str)] = &[
    ('A', "062046 1333"),
    ('B', "06003041423303 3344453606"),
    ('C', "4130100105163645"),
    ('D', "06003041453606"),
    ('E', "40000646 0333"),
    ('F', "400006 0333"),
    ('G', "41301001051636454323"),
    ('H', "0006 4046 0343"),
    ('I', "1030 2026 1636"),
    ('J', "4045361605"),
    ('K', "0006 4004 1346"),
    ('L', "000646"),
    ('M', "0600234046"),
    ('N', "06004640"),
    ('O', "103041453616050110"),
    ('P', "06003041423303"),
    ('Q', "103041453616050110 2446"),
    ('R', "06003041423303 2346"),
    ('S', "413010010213334445361605"),
    ('T', "0040 2026"),
    ('U', "000516364540"),
    ('V', "002640"),
    ('W', "0016233640"),
    ('X', "0046 4006"),
    ('Y', "002340 2326"),
    ('Z', "00400646"),
    ('a', "4246 4332120305163645"),
    ('b', "0006 0312324345361605"),
    ('c', "4332120305163645"),
    ('d', "4046 4332120305163645"),
    ('e', "04444332120305163645"),
    ('f', "4130201116 0232"),
    ('g', "4247381807 4332120305163645"),
    ('h', "0006 0312324346"),
    ('i', "2226 20"),
    ('j', "3237281807 30"),
    ('k', "0006 3205 1436"),
    ('l', "10202536"),
    ('m', "0206 03122326 23324346"),
    ('n', "0206 0312324346"),
    ('o', "123243453616050312"),
    ('p', "0208 0312324345361605"),
    ('q', "4248 4332120305163645"),
    ('r', "0206 04223243"),
    ('s', "43321203143445361605"),
    ('t', "10152636 0232"),
    ('u', "0205163645 4246"),
    ('v', "022642"),
    ('w', "0216243642"),
    ('x', "0246 4206"),
    ('y', "0226 4218"),
    ('z', "02420646"),
    ('0', "103041453616050110 3115"),
    ('1', "112026 1636"),
    ('2', "01103041420646"),
    ('3', "01103041423313 334445361605"),
    ('4', "36300444"),
    ('5', "400003334445361605"),
    ('6', "30100105163645443303"),
    ('7', "004016"),
    ('8', "13020110304142331304051636454433"),
    ('9', "43130201103041453616"),
    ('.', "26"),
    (',', "2617"),
    ('!', "2024 26"),
    ('?', "0110304142332324 26"),
    (':', "22 26"),
    (';', "22 2617"),
    ('-', "1333"),
    ('+', "1333 2224"),
    ('=', "1232 1434"),
    ('*', "1135 3115 0333"),
    ('/', "4006"),
    ('\\', "0046"),
    ('(', "30212536"),
    (')', "10212516"),
    ('[', "30202636"),
    (']', "10202616"),
    ('<', "410345"),
    ('>', "014305"),
    ('\'', "2021"),
    ('"', "1011 3031"),
    ('_', "0747"),
    ('#', "1115 3135 0242 0444"),
    ('%', "4006 01 45"),
    (' ', ""),
];

/// Letters drawn at most.
const MAX_CHARS: usize = 2000;

fn glyph(c: char) -> &'static str {
    let find = |c: char| GLYPHS.iter().find(|(g, _)| *g == c).map(|(_, s)| *s);
    find(c).or_else(|| find('?')).unwrap_or("")
}

pub(super) struct Style {
    /// Height of a line as a part of the image.
    pub size: f32,
    /// Stroke width as a part of the letter's height.
    pub weight: f32,
    pub spacing: f32,
    pub offset: [f32; 2],
    pub rotation: f32,
    /// Left, centre or right.
    pub align: usize,
}

pub(super) fn draw(text: &str, st: &Style, side: u32) -> Image {
    let s = side as f32;
    let unit = st.size.max(0.0) * s / 8.0;
    let lines: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();
    let advance = 6.0 + st.spacing;
    let top = -((lines.len().max(1) - 1) as f32 * 10.0 + 6.0) * 0.5;
    let (sn, cs) = st.rotation.to_radians().sin_cos();
    let centre = [(0.5 + st.offset[0]) * s, (0.5 + st.offset[1]) * s];
    let mut segments: Vec<[f32; 4]> = Vec::new();
    let mut left = MAX_CHARS;
    for (j, line) in lines.iter().enumerate() {
        let width = if line.is_empty() { 0.0 } else { (line.len() - 1) as f32 * advance + 4.0 };
        let x0 = [0.0, -width * 0.5, -width][st.align.min(2)];
        for (i, c) in line.iter().enumerate().take(left) {
            for stroke in glyph(*c).split_whitespace() {
                let at: Vec<[f32; 2]> = stroke
                    .as_bytes()
                    .chunks_exact(2)
                    .map(|p| {
                        let x = (x0 + i as f32 * advance + (p[0] - b'0') as f32) * unit;
                        let y = (top + j as f32 * 10.0 + (p[1] - b'0') as f32) * unit;
                        [centre[0] + cs * x - sn * y, centre[1] + sn * x + cs * y]
                    })
                    .collect();
                match at[..] {
                    [p] => segments.push([p[0], p[1], p[0], p[1]]),
                    _ => segments.extend(at.windows(2).map(|w| [w[0][0], w[0][1], w[1][0], w[1][1]])),
                }
            }
        }
        left = left.saturating_sub(line.len());
    }
    let r = (st.weight * st.size * s * 0.5).max(0.35);
    let mut out = Image::filled(side, side, &[0.0]);
    const BAND: usize = 32;
    let mut lists: Vec<Vec<u32>> = vec![Vec::new(); (side as usize).div_ceil(BAND)];
    for (k, g) in segments.iter().enumerate() {
        let (lo, hi) = ((g[1].min(g[3]) - r - 1.0).max(0.0), (g[1].max(g[3]) + r + 1.0).min(s - 1.0));
        if lo <= hi {
            (lo as usize / BAND..=hi as usize / BAND).for_each(|b| lists[b].push(k as u32));
        }
    }
    out.data.par_chunks_mut(BAND * side as usize).zip(lists).enumerate().for_each(|(b, (rows, list))| {
        for k in list {
            let [ax, ay, bx, by] = segments[k as usize];
            let (dx, dy) = (bx - ax, by - ay);
            let len = (dx * dx + dy * dy).max(1e-9);
            let (x0, x1) = ((ax.min(bx) - r - 1.0).max(0.0) as usize, (ax.max(bx) + r + 1.0).min(s - 1.0));
            for (y, row) in rows.chunks_mut(side as usize).enumerate() {
                let py = (b * BAND + y) as f32 + 0.5;
                for (x, o) in row.iter_mut().enumerate().take(x1.max(-1.0) as usize + 1).skip(x0) {
                    let px = x as f32 + 0.5;
                    let t = (((px - ax) * dx + (py - ay) * dy) / len).clamp(0.0, 1.0);
                    let d = (px - ax - dx * t).hypot(py - ay - dy * t);
                    *o = o.max((r - d + 0.5).clamp(0.0, 1.0));
                }
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(align: usize) -> Style {
        Style { size: 0.25, weight: 0.09, spacing: 0.0, offset: [0.0; 2], rotation: 0.0, align }
    }

    #[test]
    fn letters_land_where_the_alignment_puts_them() {
        let centre = |img: &Image| {
            let m: f32 = img.data.iter().sum();
            img.data.iter().enumerate().map(|(i, v)| (i as u32 % img.w) as f32 * v).sum::<f32>() / m / img.w as f32
        };
        let c = draw("HOH", &style(1), 256);
        assert!((centre(&c) - 0.5).abs() < 0.01, "{}", centre(&c));
        assert!(centre(&draw("HOH", &style(0), 256)) > 0.55 && centre(&draw("HOH", &style(2), 256)) < 0.45);
        assert!(draw("", &style(1), 64).data.iter().all(|v| *v == 0.0));
        assert!(draw("a\nb", &style(1), 64).data.iter().any(|v| *v > 0.9));
    }
}
