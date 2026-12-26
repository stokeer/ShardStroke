//! Every conversion of a configuration for a few colors, to compare with another implementation.
//! `config_values <config.ocio> [extra colors]`: lines of `in|out|view`, name, input and result, separated by tabs.

use shard_color::ocio::Config;

const COLORS: [[f32; 3]; 14] = [
    [0.18, 0.18, 0.18],
    [0.5, 0.2, 0.05],
    [0.02, 0.6, 0.9],
    [0.9, 0.85, 0.1],
    [0.001, 0.003, 0.002],
    [1.0, 1.0, 1.0],
    [0.0, 0.0, 0.0],
    [8.0, 7.5, 6.0],
    [40.0, 2.0, 0.5],
    [0.8, 0.01, 0.6],
    [0.01, 0.4, 0.02],
    [0.02, 0.03, 1.5],
    [-0.05, 0.3, 0.2],
    [100.0, 120.0, 90.0],
];

fn main() {
    let c = Config::open(&std::env::args().nth(1).expect("a configuration")).expect("readable");
    let scene = c.role("scene_linear").expect("a scene_linear role").to_string();
    let extra = std::env::args().nth(2).and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut seed = 1u32;
    let mut random = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32
    };
    let more: Vec<[f32; 3]> = (0..extra)
        .map(|_| {
            let k = (random() * 14.0 - 9.0).exp2();
            [0; 3].map(|_| k * random())
        })
        .collect();
    let print = |kind: &str, name: &str, t: Result<shard_color::Transform, String>| match t {
        Ok(t) => COLORS.iter().chain(&more).for_each(|p| println!("{kind}\t{name}\t{p:?}\t{:?}", t.color(*p))),
        Err(e) => println!("{kind}\t{name}\terror\t{e}"),
    };
    c.names(false).iter().for_each(|s| print("in", &s.name, c.convert(&s.name, &scene)));
    c.names(true).iter().for_each(|s| print("out", &s.name, c.convert(&scene, &s.name)));
    c.views().iter().for_each(|(d, v)| print("view", &format!("{d}/{v}"), c.view(&scene, d, v)));
}
