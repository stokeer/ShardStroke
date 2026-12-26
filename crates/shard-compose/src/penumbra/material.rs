//! Material nodes: every channel of a material on one link. A node that takes a picture and is given a material reads
//! its base colour; a node that takes a material and is given a picture takes it as a base colour alone.

use std::sync::Arc;

use rayon::prelude::*;

use super::nodes::{choice, kind};
use super::{colour, float, grey, Kind, OUTPUTS};
use crate::Image;

/// The channels of a material, in the order of [`OUTPUTS`].
pub type Material = [Option<Arc<Image>>; OUTPUTS.len()];

const CHANNELS: &[&str] = &["Base color", "Roughness", "Metallic", "Normal", "Height"];
/// What a channel a material does not have is worth.
const NEUTRAL: [&[f32]; 5] = [&[0.5, 0.5, 0.5], &[0.5], &[0.0], &[0.5, 0.5, 1.0], &[0.5]];
const NORMAL: usize = 3;
const HEIGHT: usize = 4;

pub(super) fn kinds() -> Vec<Kind> {
    vec![
        kind("material", "Material", "material", vec!["base color", "roughness", "metallic", "normal", "height"], vec![]),
        kind("material_channel", "Material channel", "material", vec!["material"], vec![choice("channel", "Channel", CHANNELS, 0)]),
        kind(
            "material_blend",
            "Material blend",
            "material",
            vec!["top", "bottom", "mask"],
            vec![
                float("opacity", "Opacity", 1.0, 0.0, 1.0),
                float("height_blend", "Follow the heights", 0.0, 0.0, 1.0),
                float("height_offset", "Height of the top", 0.0, -1.0, 1.0),
                float("contrast", "Edge contrast", 0.9, 0.0, 1.0),
            ],
        ),
        kind(
            "material_transform",
            "Material transform",
            "material",
            vec!["material"],
            vec![
                float("offset_x", "Offset X", 0.0, -1.0, 1.0),
                float("offset_y", "Offset Y", 0.0, -1.0, 1.0),
                float("rotation", "Rotation", 0.0, -180.0, 180.0),
                float("scale", "Scale", 1.0, 0.05, 8.0),
            ],
        ),
        kind(
            "material_adjust",
            "Material adjust",
            "material",
            vec!["material"],
            vec![
                float("brightness", "Brightness", 0.0, -1.0, 1.0),
                float("saturation", "Saturation", 1.0, 0.0, 2.0),
                float("roughness", "Roughness", 0.0, -1.0, 1.0),
                float("metallic", "Metallic", 0.0, -1.0, 1.0),
                float("normal", "Normal intensity", 1.0, 0.0, 4.0),
                float("height", "Height scale", 1.0, 0.0, 2.0),
            ],
        ),
    ]
}

/// The picture of channel `k` as an output holds it: colour or grey.
pub(super) fn shaped(k: usize, img: &Arc<Image>) -> Arc<Image> {
    let coloured = NEUTRAL[k].len() == 3;
    match (coloured, img.n) {
        (true, 3) | (false, 1) => img.clone(),
        (true, _) => Arc::new(colour(img)),
        (false, _) => Arc::new(grey(img)),
    }
}

pub(super) fn neutral(k: usize, side: u32) -> Arc<Image> {
    Arc::new(Image::filled(side, side, NEUTRAL[k]))
}

/// What stands for the material where one picture is shown.
pub(super) fn face(m: &Material, side: u32) -> Arc<Image> {
    m[0].clone().or_else(|| m.iter().flatten().next().cloned()).unwrap_or_else(|| neutral(0, side))
}

fn normals(img: &Image, f: impl Fn([f32; 3]) -> [f32; 3] + Sync) -> Image {
    let mut out = img.clone();
    out.data.par_chunks_mut(3).for_each(|c| {
        let v = f([c[0] * 2.0 - 1.0, c[1] * 2.0 - 1.0, c[2] * 2.0 - 1.0]);
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
        (0..3).for_each(|i| c[i] = v[i] / l * 0.5 + 0.5);
    });
    out
}

/// `material_blend`, `material_transform` and `material_adjust`.
pub(super) fn run(id: &str, p: &dyn Fn(&str) -> f32, side: u32, inputs: &[Option<Material>], mask: Option<&Image>) -> Result<Material, String> {
    let need = |k: usize, name: &str| inputs.get(k).and_then(|m| m.as_ref()).ok_or_else(|| format!("{name} not connected"));
    match id {
        "material_blend" => {
            let (top, bottom) = (need(0, "top")?, need(1, "bottom")?);
            let mask = mask.map(grey);
            let px = (side * side) as usize;
            let mut k = vec![p("opacity"); px];
            if let Some(m) = &mask {
                k.par_iter_mut().zip(&m.data).for_each(|(k, m)| *k *= m.clamp(0.0, 1.0));
            }
            let follow = p("height_blend");
            if follow > 0.0 {
                // the higher surface shows, over a band as narrow as the contrast; the mask raises or sinks the top
                let (a, b) = (top[HEIGHT].clone().unwrap_or_else(|| neutral(HEIGHT, side)), bottom[HEIGHT].clone().unwrap_or_else(|| neutral(HEIGHT, side)));
                let (offset, band) = (p("height_offset"), (1.0 - p("contrast")).max(0.01));
                k.par_iter_mut().enumerate().for_each(|(i, k)| {
                    let rise = (a.data[i] + offset - b.data[i] + (*k * 2.0 - 1.0)) / band + 0.5;
                    let by_height = if *k <= 0.0 { 0.0 } else { rise.clamp(0.0, 1.0) };
                    *k += (by_height - *k) * follow;
                });
            }
            let mut out = Material::default();
            for c in 0..OUTPUTS.len() {
                let (a, b) = match (&top[c], &bottom[c]) {
                    (None, None) => continue,
                    (a, b) => (a.clone().unwrap_or_else(|| neutral(c, side)), b.clone().unwrap_or_else(|| neutral(c, side))),
                };
                let n = b.n;
                let mut img = (*b).clone();
                img.data.par_chunks_mut(n).enumerate().for_each(|(i, o)| {
                    for (j, o) in o.iter_mut().enumerate() {
                        *o = a.data[i * n + j] * k[i] + *o * (1.0 - k[i]);
                    }
                });
                out[c] = Some(Arc::new(if c == NORMAL { normals(&img, |v| v) } else { img }));
            }
            Ok(out)
        }
        "material_transform" => {
            let (offset, angle, scale) = ([p("offset_x"), p("offset_y")], p("rotation"), p("scale"));
            let (sn, cs) = angle.to_radians().sin_cos();
            let mut out = Material::default();
            for (c, img) in need(0, "material")?.iter().enumerate() {
                let Some(img) = img else { continue };
                let moved = super::nodes::transform(img, offset, angle, [scale, scale], true);
                // the directions of a normal map turn with its picture (its green points down, like the picture's Y)
                out[c] = Some(Arc::new(if c == NORMAL { normals(&moved, |v| [cs * v[0] - sn * v[1], sn * v[0] + cs * v[1], v[2]]) } else { moved }));
            }
            Ok(out)
        }
        _ => {
            let mut out = need(0, "material")?.clone();
            let (bright, sat) = (p("brightness"), p("saturation"));
            if let Some(img) = out[0].as_mut().filter(|_| bright != 0.0 || sat != 1.0) {
                Arc::make_mut(img).data.par_chunks_mut(3).for_each(|c| {
                    let l = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
                    c.iter_mut().for_each(|v| *v = (l + (*v - l) * sat + bright).clamp(0.0, 1.0));
                });
            }
            for (c, add) in [(1, p("roughness")), (2, p("metallic"))] {
                if add != 0.0 {
                    let img = out[c].get_or_insert_with(|| neutral(c, side));
                    Arc::make_mut(img).data.par_iter_mut().for_each(|v| *v = (*v + add).clamp(0.0, 1.0));
                }
            }
            let (n, h) = (p("normal"), p("height"));
            if let Some(img) = out[NORMAL].as_mut().filter(|_| n != 1.0) {
                *img = Arc::new(normals(img, |v| [v[0] * n, v[1] * n, v[2]]));
            }
            if let Some(img) = out[HEIGHT].as_mut().filter(|_| h != 1.0) {
                Arc::make_mut(img).data.par_iter_mut().for_each(|v| *v = ((*v - 0.5) * h + 0.5).clamp(0.0, 1.0));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(v: [f32; 3], rough: f32, height: f32) -> Material {
        [Some(Arc::new(Image::filled(4, 4, &v))), Some(Arc::new(Image::filled(4, 4, &[rough]))), None, None, Some(Arc::new(Image::filled(4, 4, &[height])))]
    }

    #[test]
    fn blend_follows_the_mask_or_the_heights() {
        let (a, b) = (flat([1.0, 0.0, 0.0], 0.2, 0.8), flat([0.0, 0.0, 1.0], 0.8, 0.3));
        let mask = Image { w: 4, h: 4, n: 1, data: (0..16).map(|i| if i % 4 < 2 { 1.0 } else { 0.0 }).collect() };
        let p = |follow: f32| move |k: &str| match k { "opacity" => 1.0, "contrast" => 0.9, "height_blend" => follow, _ => 0.0 };
        let r = run("material_blend", &p(0.0), 4, &[Some(a.clone()), Some(b.clone())], Some(&mask)).unwrap();
        assert_eq!(r[0].as_ref().unwrap().data[..3], [1.0, 0.0, 0.0]);
        assert_eq!(r[0].as_ref().unwrap().data[6..9], [0.0, 0.0, 1.0]);
        assert_eq!(r[1].as_ref().unwrap().data[..4], [0.2, 0.2, 0.8, 0.8]);
        assert!(r[2].is_none() && r[3].is_none(), "a channel neither has stays out");
        let half = Image::filled(4, 4, &[0.5]);
        let r = run("material_blend", &p(1.0), 4, &[Some(a.clone()), Some(b.clone())], Some(&half)).unwrap();
        assert_eq!(r[4].as_ref().unwrap().data[0], 0.8, "the higher one wins");
        let r = run("material_blend", &p(1.0), 4, &[Some(b), Some(a)], Some(&half)).unwrap();
        assert_eq!(r[4].as_ref().unwrap().data[0], 0.8);
    }

    #[test]
    fn a_quarter_turn_turns_the_normals() {
        // right-leaning everywhere: after a quarter turn of the picture it leans along the picture's other axis
        let m: Material = [None, None, None, Some(Arc::new(Image::filled(8, 8, &[1.0, 0.5, 0.5]))), None];
        let r = run("material_transform", &|k| match k { "rotation" => 90.0, "scale" => 1.0, _ => 0.0 }, 8, &[Some(m)], None).unwrap();
        let c = &r[3].as_ref().unwrap().data[..3];
        assert!((c[0] - 0.5).abs() < 1e-4 && (c[1] - 0.5).abs() > 0.49, "{c:?}");
    }
}
