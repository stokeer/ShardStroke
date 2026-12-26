//! Function graphs: the graph inside a pixel processor, a value processor or an FX-map. Its nodes are computed for
//! blocks of samples (pixels, or the pattern instances of an FX-map), one register of up to four components per node.
//! Nodes that read nothing varying are computed once. An unlinked input takes the node's own value of that name.

use std::collections::HashMap;
use std::sync::OnceLock;

use rayon::prelude::*;
use shard_model::penumbra::{MaterialGraph, Node};

use super::nodes::{choice, int, sample};
use super::{value, Kind, ParamKind, ParamSpec};
use crate::native::{hash, perlin};
use crate::Image;

/// Samples computed at once.
pub(super) const BLOCK: usize = 256;
/// Images a function can sample.
pub(super) const IMAGES: &[&str] = &["Input 1", "Input 2", "Input 3", "Input 4"];
const FILTERS: &[&str] = &["Bilinear", "Nearest"];
const STATS: &[&str] = &["Average", "Minimum", "Maximum"];
const COMPONENTS: &[&str] = &["X", "Y", "Z", "W"];
const SWIZZLE: &[&str] = &["X", "Y", "Z", "W", "Unused"];

pub const OUTPUT: &str = "fn_output";
pub const FX_OUTPUT: &str = "fx_output";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Const,
    Position,
    Size,
    Texel,
    Number,
    Depth,
    InstanceRandom,
    Sample,
    Stats,
    Random,
    Perlin,
    Un(Un),
    Bin(Bin),
    Lerp,
    Clamp,
    Smoothstep,
    Remap,
    Vector(usize),
    Component,
    Swizzle,
    Dot,
    Length,
    Distance,
    Normalize,
    Rotate,
    Polar,
    Cartesian,
    If,
    Pass,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Un {
    Negate,
    Abs,
    Floor,
    Ceil,
    Round,
    Fract,
    Sign,
    Sqrt,
    Exp,
    Ln,
    Sin,
    Cos,
    Tan,
    OneMinus,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Bin {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Min,
    Max,
    Atan2,
    Step,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    Equal,
    And,
    Or,
}

type In = &'static [(&'static str, f32)];

const A: In = &[("a", 0.0)];
const AB: In = &[("a", 0.0), ("b", 0.0)];
const AB1: In = &[("a", 1.0), ("b", 1.0)];

/// Id, label, category, inputs with the value they take when not linked, operation.
#[rustfmt::skip]
const DEFS: &[(&str, &str, &str, In, Op)] = &[
    ("fn_float", "Number", "constants", &[], Op::Const),
    ("fn_vec2", "Vector 2", "constants", &[], Op::Const),
    ("fn_vec3", "Vector 3", "constants", &[], Op::Const),
    ("fn_color", "Color", "constants", &[], Op::Const),
    ("fn_position", "Position", "variables", &[], Op::Position),
    ("fn_size", "Image size", "variables", &[], Op::Size),
    ("fn_texel", "Texel size", "variables", &[], Op::Texel),
    ("fn_number", "Iteration number", "variables", &[], Op::Number),
    ("fn_depth", "Octave", "variables", &[], Op::Depth),
    ("fn_instance_random", "Random per pattern", "variables", &[], Op::InstanceRandom),
    ("fn_sample", "Sample image", "sampling", &[("position", 0.0)], Op::Sample),
    ("fn_stats", "Image statistics", "sampling", &[], Op::Stats),
    ("fn_random", "Random", "sampling", &[("seed", 0.0)], Op::Random),
    ("fn_perlin", "Noise", "sampling", &[("position", 0.0)], Op::Perlin),
    ("fn_add", "Add", "math", AB, Op::Bin(Bin::Add)),
    ("fn_sub", "Subtract", "math", AB, Op::Bin(Bin::Sub)),
    ("fn_mul", "Multiply", "math", AB1, Op::Bin(Bin::Mul)),
    ("fn_div", "Divide", "math", AB1, Op::Bin(Bin::Div)),
    ("fn_mod", "Modulo", "math", &[("a", 0.0), ("b", 1.0)], Op::Bin(Bin::Mod)),
    ("fn_pow", "Power", "math", &[("a", 0.0), ("b", 2.0)], Op::Bin(Bin::Pow)),
    ("fn_min", "Minimum", "math", AB1, Op::Bin(Bin::Min)),
    ("fn_max", "Maximum", "math", AB, Op::Bin(Bin::Max)),
    ("fn_lerp", "Linear interpolation", "math", &[("a", 0.0), ("b", 1.0), ("x", 0.5)], Op::Lerp),
    ("fn_clamp", "Clamp", "math", &[("x", 0.0), ("min", 0.0), ("max", 1.0)], Op::Clamp),
    ("fn_smoothstep", "Smoothstep", "math", &[("from", 0.0), ("to", 1.0), ("x", 0.0)], Op::Smoothstep),
    ("fn_step", "Step", "math", &[("edge", 0.5), ("x", 0.0)], Op::Bin(Bin::Step)),
    ("fn_remap", "Remap range", "math", &[("x", 0.0), ("from low", 0.0), ("from high", 1.0), ("to low", 0.0), ("to high", 1.0)], Op::Remap),
    ("fn_one_minus", "One minus", "math", A, Op::Un(Un::OneMinus)),
    ("fn_negate", "Negate", "math", A, Op::Un(Un::Negate)),
    ("fn_abs", "Absolute", "math", A, Op::Un(Un::Abs)),
    ("fn_floor", "Floor", "math", A, Op::Un(Un::Floor)),
    ("fn_ceil", "Ceil", "math", A, Op::Un(Un::Ceil)),
    ("fn_round", "Round", "math", A, Op::Un(Un::Round)),
    ("fn_fract", "Fraction", "math", A, Op::Un(Un::Fract)),
    ("fn_sign", "Sign", "math", A, Op::Un(Un::Sign)),
    ("fn_sqrt", "Square root", "math", A, Op::Un(Un::Sqrt)),
    ("fn_exp", "Exponential", "math", A, Op::Un(Un::Exp)),
    ("fn_ln", "Logarithm", "math", &[("a", 1.0)], Op::Un(Un::Ln)),
    ("fn_sin", "Sine", "math", A, Op::Un(Un::Sin)),
    ("fn_cos", "Cosine", "math", A, Op::Un(Un::Cos)),
    ("fn_tan", "Tangent", "math", A, Op::Un(Un::Tan)),
    ("fn_atan2", "Arc tangent 2", "math", &[("y", 0.0), ("x", 1.0)], Op::Bin(Bin::Atan2)),
    ("fn_combine2", "Combine 2", "vector", &[("x", 0.0), ("y", 0.0)], Op::Vector(2)),
    ("fn_combine3", "Combine 3", "vector", &[("x", 0.0), ("y", 0.0), ("z", 0.0)], Op::Vector(3)),
    ("fn_component", "Component", "vector", &[("vector", 0.0)], Op::Component),
    ("fn_swizzle", "Swizzle", "vector", &[("vector", 0.0)], Op::Swizzle),
    ("fn_dot", "Dot product", "vector", AB, Op::Dot),
    ("fn_length", "Length", "vector", &[("vector", 0.0)], Op::Length),
    ("fn_distance", "Distance", "vector", AB, Op::Distance),
    ("fn_normalize", "Normalize", "vector", &[("vector", 0.0)], Op::Normalize),
    ("fn_rotate", "Rotate 2D", "vector", &[("vector", 0.0), ("degrees", 0.0), ("center", 0.5)], Op::Rotate),
    ("fn_polar", "To polar", "vector", &[("vector", 0.0)], Op::Polar),
    ("fn_cartesian", "To cartesian", "vector", &[("radius", 1.0), ("radians", 0.0)], Op::Cartesian),
    ("fn_greater", "Greater", "logic", AB, Op::Bin(Bin::Greater)),
    ("fn_greater_equal", "Greater or equal", "logic", AB, Op::Bin(Bin::GreaterEq)),
    ("fn_less", "Less", "logic", AB, Op::Bin(Bin::Less)),
    ("fn_less_equal", "Less or equal", "logic", AB, Op::Bin(Bin::LessEq)),
    ("fn_equal", "Equal", "logic", AB, Op::Bin(Bin::Equal)),
    ("fn_and", "And", "logic", AB, Op::Bin(Bin::And)),
    ("fn_or", "Or", "logic", AB, Op::Bin(Bin::Or)),
    ("fn_not", "Not", "logic", A, Op::Un(Un::Not)),
    ("fn_if", "If / else", "logic", &[("condition", 0.0), ("then", 1.0), ("else", 0.0)], Op::If),
    (OUTPUT, "Result", "result", &[("value", 0.0)], Op::Pass),
    (FX_OUTPUT, "Pattern result", "result", &[("color", 1.0), ("offset", 0.0), ("size", 1.0), ("rotation", 0.0), ("opacity", 1.0)], Op::Pass),
];

fn number(id: &str, label: &str, default: f32) -> ParamSpec {
    ParamSpec { id: id.into(), label: label.into(), default: vec![default], kind: ParamKind::Float { min: -10.0, max: 10.0, int: false } }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// Every node of a function graph, in menu order.
pub fn kinds() -> &'static [Kind] {
    static K: OnceLock<Vec<Kind>> = OnceLock::new();
    K.get_or_init(|| {
        let mut out: Vec<Kind> = DEFS
            .iter()
            .map(|(id, label, category, inputs, _)| {
                let mut params: Vec<ParamSpec> = match *id {
                    "fn_float" => vec![number("value", "Value", 1.0)],
                    "fn_vec2" => vec![number("x", "X", 0.0), number("y", "Y", 0.0)],
                    "fn_vec3" => vec![number("x", "X", 0.0), number("y", "Y", 0.0), number("z", "Z", 0.0)],
                    "fn_color" => vec![ParamSpec { id: "color".into(), label: "Color".into(), default: vec![1.0; 3], kind: ParamKind::Color }],
                    "fn_sample" => vec![choice("image", "Image", IMAGES, 0), choice("filter", "Filter", FILTERS, 0)],
                    "fn_stats" => vec![choice("image", "Image", IMAGES, 0), choice("stat", "Value", STATS, 0)],
                    "fn_instance_random" | "fn_random" => vec![int("salt", "Seed", 0.0, 0.0, 1000.0)],
                    "fn_perlin" => vec![int("scale", "Scale", 8.0, 1.0, 256.0), int("salt", "Seed", 0.0, 0.0, 1000.0)],
                    "fn_component" => vec![choice("component", "Component", COMPONENTS, 0)],
                    "fn_swizzle" => (0..4).map(|k| choice(COMPONENTS[k], COMPONENTS[k], SWIZZLE, if k < 2 { k } else { 4 })).collect(),
                    _ => Vec::new(),
                };
                // the position of a sampler is the pixel's own when nothing is linked
                params.extend(inputs.iter().filter(|i| i.0 != "position").map(|(n, d)| number(n, &capital(n), *d)));
                Kind { id: (*id).into(), label: (*label).into(), category, inputs: inputs.iter().map(|i| i.0).collect(), params, channel: None }
            })
            .collect();
        out.push(Kind { id: "dot".into(), label: "Dot".into(), category: "logic", inputs: vec!["input"], params: vec![], channel: None });
        out
    })
}

pub fn kind(id: &str) -> Option<&'static Kind> {
    kinds().iter().find(|k| k.id == id)
}

/// What a sample stands for.
pub(super) struct Samples {
    pub pos: [Vec<f32>; 2],
    pub number: Vec<f32>,
    pub depth: Vec<f32>,
}

impl Samples {
    pub fn new() -> Samples {
        Samples { pos: [vec![0.5; BLOCK], vec![0.5; BLOCK]], number: vec![0.0; BLOCK], depth: vec![0.0; BLOCK] }
    }
}

struct Reg {
    n: usize,
    d: Vec<f32>,
}

static ZERO: [f32; BLOCK] = [0.0; BLOCK];

impl Reg {
    /// Component `c` for the whole block: a single number stands for every component.
    fn comp(&self, c: usize) -> &[f32] {
        if self.n == 1 {
            &self.d[..BLOCK]
        } else if c < self.n {
            &self.d[c * BLOCK..(c + 1) * BLOCK]
        } else {
            &ZERO
        }
    }

    fn set(&mut self, n: usize, f: impl Fn(usize, usize) -> f32) {
        self.n = n;
        for c in 0..n {
            for (i, o) in self.d[c * BLOCK..(c + 1) * BLOCK].iter_mut().enumerate() {
                *o = f(c, i);
            }
        }
    }
}

struct Step {
    op: Op,
    inputs: Vec<usize>,
    out: usize,
    k: [f32; 4],
    n: usize,
}

pub(super) struct Program<'a> {
    /// Computed once, then for every block.
    once: Vec<Step>,
    each: Vec<Step>,
    regs: usize,
    of: HashMap<u32, usize>,
    images: &'a [Option<&'a Image>],
    side: u32,
    seed: u32,
}

/// The registers of one thread.
pub(super) struct State {
    regs: Vec<Reg>,
}

impl State {
    /// Component `c` of register `r` at sample `i`.
    pub fn at(&self, r: usize, c: usize, i: usize) -> f32 {
        let v = self.regs[r].comp(c)[i];
        if v.is_finite() { v } else { 0.0 }
    }

    pub fn width(&self, r: usize) -> usize {
        self.regs[r].n
    }
}

struct Builder<'g> {
    g: &'g MaterialGraph,
    steps: Vec<(Step, bool)>,
    varies: Vec<bool>,
    of: HashMap<u32, usize>,
    open: Vec<u32>,
}

impl Builder<'_> {
    fn push(&mut self, op: Op, inputs: Vec<usize>, k: [f32; 4], n: usize) -> usize {
        let varies = matches!(op, Op::Position | Op::Number | Op::Depth | Op::InstanceRandom) || inputs.iter().any(|i| self.varies[*i]);
        let out = self.varies.len();
        self.varies.push(varies);
        self.steps.push((Step { op, inputs, out, k, n }, varies));
        out
    }

    fn input(&mut self, node: &Node, kind: &Kind, k: usize) -> Result<usize, String> {
        if let Some(src) = self.g.source(node.id, k as u8) {
            return self.node(src);
        }
        let name = kind.inputs[k];
        if name == "position" {
            return Ok(self.push(Op::Position, vec![], [0.0; 4], 2));
        }
        let v = kind.params.iter().find(|p| p.id == name).map(|p| value(node, p)).unwrap_or_default();
        Ok(self.push(Op::Const, vec![], [v.first().copied().unwrap_or(0.0); 4], 1))
    }

    fn node(&mut self, id: u32) -> Result<usize, String> {
        if let Some(r) = self.of.get(&id) {
            return Ok(*r);
        }
        if self.open.contains(&id) {
            return Err("loop".into());
        }
        self.open.push(id);
        let node = self.g.node(id).ok_or("no such node")?;
        let kind = kind(&node.kind).ok_or_else(|| format!("{} is not a function node", node.kind))?;
        let r = if node.disabled || node.kind == "dot" || node.kind == OUTPUT || node.kind == FX_OUTPUT {
            match kind.inputs.is_empty() || (self.g.source(id, 0).is_none() && node.kind != FX_OUTPUT) {
                true => return Err("input not connected".into()),
                false => self.input(node, kind, 0)?,
            }
        } else {
            let op = DEFS.iter().find(|d| d.0 == node.kind).map(|d| d.4).ok_or("not a function node")?;
            let mut inputs = Vec::with_capacity(kind.inputs.len());
            for k in 0..kind.inputs.len() {
                inputs.push(self.input(node, kind, k)?);
            }
            let p = |name: &str| kind.params.iter().find(|p| p.id == name).map(|p| value(node, p)).unwrap_or_default();
            let f = |name: &str| p(name).first().copied().unwrap_or(0.0);
            let (k, n) = match node.kind.as_str() {
                "fn_float" => ([f("value"); 4], 1),
                "fn_vec2" => ([f("x"), f("y"), 0.0, 0.0], 2),
                "fn_vec3" => ([f("x"), f("y"), f("z"), 0.0], 3),
                "fn_color" => {
                    let c = p("color");
                    ([c[0], c[1], c[2], 0.0], 3)
                }
                "fn_sample" => ([f("image"), f("filter"), 0.0, 0.0], 0),
                "fn_stats" => ([f("image"), f("stat"), 0.0, 0.0], 0),
                "fn_random" | "fn_instance_random" => ([f("salt"), 0.0, 0.0, 0.0], 1),
                "fn_perlin" => ([f("scale").max(1.0), f("salt"), 0.0, 0.0], 1),
                "fn_component" => ([f("component"), 0.0, 0.0, 0.0], 1),
                "fn_swizzle" => {
                    let k = [f("X"), f("Y"), f("Z"), f("W")];
                    (k, k.iter().take_while(|c| **c < 3.5).count().max(1))
                }
                _ => ([0.0; 4], 0),
            };
            self.push(op, inputs, k, n)
        };
        self.open.pop();
        self.of.insert(id, r);
        Ok(r)
    }
}

impl<'a> Program<'a> {
    /// The steps that compute the nodes `wanted`; a node that cannot be computed comes back with the reason.
    pub fn new(g: &MaterialGraph, wanted: &[u32], images: &'a [Option<&'a Image>], side: u32, seed: u32) -> (Program<'a>, HashMap<u32, String>) {
        let mut b = Builder { g, steps: Vec::new(), varies: Vec::new(), of: HashMap::new(), open: Vec::new() };
        let mut errors = HashMap::new();
        for id in wanted {
            b.open.clear();
            if let Err(e) = b.node(*id) {
                errors.insert(*id, e);
            }
        }
        let (each, once): (Vec<_>, Vec<_>) = b.steps.into_iter().partition(|s| s.1);
        let steps = |v: Vec<(Step, bool)>| v.into_iter().map(|s| s.0).collect();
        (Program { once: steps(once), each: steps(each), regs: b.varies.len(), of: b.of, images, side, seed }, errors)
    }

    /// Registers of the inputs of the pattern result node, in its order.
    pub fn fx(g: &MaterialGraph, images: &'a [Option<&'a Image>], side: u32, seed: u32) -> Result<(Program<'a>, Vec<usize>), String> {
        let mut b = Builder { g, steps: Vec::new(), varies: Vec::new(), of: HashMap::new(), open: Vec::new() };
        let end = g.nodes.iter().find(|n| n.kind == FX_OUTPUT).ok_or("the function has no pattern result")?;
        let k = kind(FX_OUTPUT).ok_or("no result kind")?;
        let mut regs = Vec::new();
        for i in 0..k.inputs.len() {
            regs.push(b.input(end, k, i)?);
        }
        let (each, once): (Vec<_>, Vec<_>) = b.steps.into_iter().partition(|s| s.1);
        let steps = |v: Vec<(Step, bool)>| v.into_iter().map(|s| s.0).collect();
        Ok((Program { once: steps(once), each: steps(each), regs: b.varies.len(), of: b.of, images, side, seed }, regs))
    }

    pub fn reg(&self, node: u32) -> Option<usize> {
        self.of.get(&node).copied()
    }

    pub fn state(&self) -> State {
        let mut st = State { regs: (0..self.regs).map(|_| Reg { n: 1, d: vec![0.0; BLOCK * 4] }).collect() };
        let none = Samples::new();
        for s in &self.once {
            self.step(s, &mut st, &none);
        }
        st
    }

    pub fn block(&self, st: &mut State, at: &Samples) {
        for s in &self.each {
            self.step(s, st, at);
        }
    }

    fn step(&self, s: &Step, st: &mut State, at: &Samples) {
        let mut o = std::mem::replace(&mut st.regs[s.out], Reg { n: 1, d: Vec::new() });
        let r = |k: usize| &st.regs[s.inputs[k]];
        let k = s.k;
        let widest = |n: usize| (0..n).map(|i| r(i).n).max().unwrap_or(1);
        match s.op {
            Op::Const => o.set(s.n, |c, _| k[c]),
            Op::Position => o.set(2, |c, i| at.pos[c][i]),
            Op::Size => o.set(1, |_, _| self.side as f32),
            Op::Texel => o.set(1, |_, _| 1.0 / self.side as f32),
            Op::Number => o.set(1, |_, i| at.number[i]),
            Op::Depth => o.set(1, |_, i| at.depth[i]),
            Op::InstanceRandom => {
                let seed = self.seed ^ (k[0] as u32).wrapping_mul(0x9e37_79b9);
                o.set(1, |_, i| {
                    let cell = hash(at.pos[0][i].to_bits(), at.pos[1][i].to_bits(), seed);
                    unit(hash(cell, at.number[i].to_bits(), at.depth[i].to_bits()))
                });
            }
            Op::Sample => {
                let img = self.images.get(k[0].max(0.0) as usize).copied().flatten();
                let p = r(0);
                let (u, v) = (p.comp(0), p.comp(1));
                match img {
                    None => o.set(1, |_, _| 0.0),
                    Some(img) => {
                        let (w, h) = (img.w as f32, img.h as f32);
                        o.n = img.n.min(4);
                        let mut px = [0.0f32; 4];
                        for i in 0..BLOCK {
                            if u[i].is_finite() && v[i].is_finite() {
                                let (mut x, mut y) = (u[i] * w - 0.5, v[i] * h - 0.5);
                                if k[1] >= 0.5 {
                                    (x, y) = (x.round(), y.round());
                                }
                                sample(img, x, y, &mut px[..img.n.min(4)]);
                            }
                            for c in 0..o.n {
                                o.d[c * BLOCK + i] = px[c];
                            }
                        }
                    }
                }
            }
            Op::Stats => {
                let v = self.images.get(k[0].max(0.0) as usize).copied().flatten().map_or_else(|| vec![0.0], |img| stats(img, k[1].round() as usize));
                o.set(v.len().min(4), |c, _| v[c]);
            }
            Op::Random => {
                let (x, y) = (r(0).comp(0), r(0).comp(1));
                let seed = self.seed ^ (k[0] as u32).wrapping_mul(0x9e37_79b9);
                o.set(1, |_, i| unit(hash(x[i].to_bits(), y[i].to_bits(), seed)));
            }
            Op::Perlin => {
                let (x, y, f) = (r(0).comp(0), r(0).comp(1), k[0].round());
                let seed = self.seed ^ (k[1] as u32).wrapping_mul(0x9e37_79b9);
                o.set(1, |_, i| if x[i].is_finite() && y[i].is_finite() { perlin(x[i] * f, y[i] * f, f as u32, seed) * 0.707 + 0.5 } else { 0.0 });
            }
            Op::Un(op) => {
                let a = r(0);
                macro_rules! un {
                    ($f:expr) => {{
                        o.n = a.n;
                        for c in 0..a.n {
                            for (o, x) in o.d[c * BLOCK..(c + 1) * BLOCK].iter_mut().zip(a.comp(c)) {
                                *o = $f(*x);
                            }
                        }
                    }};
                }
                match op {
                    Un::Negate => un!(|x: f32| -x),
                    Un::Abs => un!(f32::abs),
                    Un::Floor => un!(f32::floor),
                    Un::Ceil => un!(f32::ceil),
                    Un::Round => un!(f32::round),
                    Un::Fract => un!(|x: f32| x - x.floor()),
                    Un::Sign => un!(|x: f32| if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 }),
                    Un::Sqrt => un!(|x: f32| x.max(0.0).sqrt()),
                    Un::Exp => un!(f32::exp),
                    Un::Ln => un!(|x: f32| x.max(1e-12).ln()),
                    Un::Sin => un!(f32::sin),
                    Un::Cos => un!(f32::cos),
                    Un::Tan => un!(f32::tan),
                    Un::OneMinus => un!(|x: f32| 1.0 - x),
                    Un::Not => un!(|x: f32| if x > 0.5 { 0.0 } else { 1.0 }),
                }
            }
            Op::Bin(op) => {
                let (a, b) = (r(0), r(1));
                macro_rules! bin {
                    ($f:expr) => {{
                        o.n = a.n.max(b.n);
                        for c in 0..o.n {
                            for ((o, x), y) in o.d[c * BLOCK..(c + 1) * BLOCK].iter_mut().zip(a.comp(c)).zip(b.comp(c)) {
                                *o = $f(*x, *y);
                            }
                        }
                    }};
                }
                let yes = |b: bool| if b { 1.0f32 } else { 0.0 };
                match op {
                    Bin::Add => bin!(|x: f32, y: f32| x + y),
                    Bin::Sub => bin!(|x: f32, y: f32| x - y),
                    Bin::Mul => bin!(|x: f32, y: f32| x * y),
                    Bin::Div => bin!(|x: f32, y: f32| if y == 0.0 { 0.0 } else { x / y }),
                    Bin::Mod => bin!(|x: f32, y: f32| if y == 0.0 { 0.0 } else { x - y * (x / y).floor() }),
                    Bin::Pow => bin!(|x: f32, y: f32| x.max(0.0).powf(y)),
                    Bin::Min => bin!(f32::min),
                    Bin::Max => bin!(f32::max),
                    Bin::Atan2 => bin!(f32::atan2),
                    Bin::Step => bin!(|e: f32, x: f32| yes(x >= e)),
                    Bin::Greater => bin!(|x: f32, y: f32| yes(x > y)),
                    Bin::GreaterEq => bin!(|x: f32, y: f32| yes(x >= y)),
                    Bin::Less => bin!(|x: f32, y: f32| yes(x < y)),
                    Bin::LessEq => bin!(|x: f32, y: f32| yes(x <= y)),
                    Bin::Equal => bin!(|x: f32, y: f32| yes((x - y).abs() < 1e-6)),
                    Bin::And => bin!(|x: f32, y: f32| yes(x > 0.5 && y > 0.5)),
                    Bin::Or => bin!(|x: f32, y: f32| yes(x > 0.5 || y > 0.5)),
                }
            }
            Op::Lerp => o.set(widest(3), |c, i| {
                let (a, b) = (r(0).comp(c)[i], r(1).comp(c)[i]);
                a + (b - a) * r(2).comp(c)[i]
            }),
            Op::Clamp => o.set(widest(3), |c, i| r(0).comp(c)[i].max(r(1).comp(c)[i]).min(r(2).comp(c)[i])),
            Op::Smoothstep => o.set(widest(3), |c, i| {
                let (a, b) = (r(0).comp(c)[i], r(1).comp(c)[i]);
                let t = ((r(2).comp(c)[i] - a) / if (b - a).abs() < 1e-9 { 1e-9 } else { b - a }).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }),
            Op::Remap => o.set(widest(5), |c, i| {
                let v = |k: usize| r(k).comp(c)[i];
                let span = v(2) - v(1);
                v(3) + (v(4) - v(3)) * (v(0) - v(1)) / if span.abs() < 1e-9 { 1e-9 } else { span }
            }),
            Op::Vector(n) => o.set(n, |c, i| r(c).comp(0)[i]),
            Op::Component => {
                let c = k[0].max(0.0) as usize;
                o.set(1, |_, i| r(0).comp(c)[i]);
            }
            Op::Swizzle => o.set(s.n, |c, i| r(0).comp(k[c].max(0.0) as usize)[i]),
            Op::Dot => {
                let n = widest(2);
                o.set(1, |_, i| (0..n).map(|c| r(0).comp(c)[i] * r(1).comp(c)[i]).sum());
            }
            Op::Length => {
                let n = r(0).n;
                o.set(1, |_, i| (0..n).map(|c| r(0).comp(c)[i].powi(2)).sum::<f32>().sqrt());
            }
            Op::Distance => {
                let n = widest(2);
                o.set(1, |_, i| (0..n).map(|c| (r(0).comp(c)[i] - r(1).comp(c)[i]).powi(2)).sum::<f32>().sqrt());
            }
            Op::Normalize => {
                let n = r(0).n;
                o.set(n, |c, i| r(0).comp(c)[i] / (0..n).map(|c| r(0).comp(c)[i].powi(2)).sum::<f32>().sqrt().max(1e-12));
            }
            Op::Rotate => o.set(2, |c, i| {
                let (sn, cs) = r(1).comp(0)[i].to_radians().sin_cos();
                let (cx, cy) = (r(2).comp(0)[i], r(2).comp(1)[i]);
                let (x, y) = (r(0).comp(0)[i] - cx, r(0).comp(1)[i] - cy);
                if c == 0 { cs * x - sn * y + cx } else { sn * x + cs * y + cy }
            }),
            Op::Polar => o.set(2, |c, i| {
                let (x, y) = (r(0).comp(0)[i], r(0).comp(1)[i]);
                if c == 0 { x.hypot(y) } else { y.atan2(x) }
            }),
            Op::Cartesian => o.set(2, |c, i| {
                let (q, a) = (r(0).comp(0)[i], r(1).comp(0)[i]);
                if c == 0 { q * a.cos() } else { q * a.sin() }
            }),
            Op::If => o.set(r(1).n.max(r(2).n), |c, i| if r(0).comp(0)[i] > 0.5 { r(1).comp(c)[i] } else { r(2).comp(c)[i] }),
            Op::Pass => {}
        }
        st.regs[s.out] = o;
    }
}

fn unit(h: u32) -> f32 {
    (h >> 8) as f32 / (1u32 << 24) as f32
}

/// Average, minimum or maximum of every channel.
fn stats(img: &Image, which: usize) -> Vec<f32> {
    let px = (img.data.len() / img.n).max(1) as f64;
    (0..img.n)
        .map(|c| {
            let it = img.data.par_iter().skip(c).step_by(img.n);
            match which {
                0 => (it.map(|v| *v as f64).sum::<f64>() / px) as f32,
                1 => it.copied().reduce(|| f32::MAX, f32::min),
                _ => it.copied().reduce(|| f32::MIN, f32::max),
            }
        })
        .collect()
}

/// The pictures of the nodes `wanted` of function `g` over the image: grey for a number, colour for a vector.
pub(super) fn pictures(g: &MaterialGraph, wanted: &[u32], images: &[Option<&Image>], side: u32, seed: u32) -> HashMap<u32, Result<Image, String>> {
    let (prog, errors) = Program::new(g, wanted, images, side, seed);
    let mut out: HashMap<u32, Result<Image, String>> = errors.into_iter().map(|(id, e)| (id, Err(e))).collect();
    let probe = {
        let mut st = prog.state();
        prog.block(&mut st, &Samples::new());
        st
    };
    let regs: Vec<(u32, usize, usize)> = wanted.iter().filter_map(|id| prog.reg(*id).map(|r| (*id, r, if probe.width(r) == 1 { 1 } else { 3 }))).collect();
    let s = side as usize;
    let mut data: Vec<Vec<f32>> = regs.iter().map(|r| vec![0.0; s * s * r.2]).collect();
    if s == 0 || regs.is_empty() {
        return out;
    }
    let mut rows: Vec<Vec<&mut [f32]>> = (0..s).map(|_| Vec::with_capacity(regs.len())).collect();
    for (d, r) in data.iter_mut().zip(&regs) {
        for (row, part) in rows.iter_mut().zip(d.chunks_mut(s * r.2)) {
            row.push(part);
        }
    }
    rows.into_par_iter().enumerate().for_each_init(
        || (prog.state(), Samples::new()),
        |(st, at), (y, mut row)| {
            at.pos[1].fill((y as f32 + 0.5) / s as f32);
            for x0 in (0..s).step_by(BLOCK) {
                for (i, u) in at.pos[0].iter_mut().enumerate() {
                    *u = ((x0 + i) as f32 + 0.5) / s as f32;
                }
                prog.block(st, at);
                let n = BLOCK.min(s - x0);
                for (part, (_, r, ch)) in row.iter_mut().zip(&regs) {
                    for i in 0..n {
                        for c in 0..*ch {
                            part[(x0 + i) * ch + c] = st.at(*r, c, i);
                        }
                    }
                }
            }
        },
    );
    for ((id, _, n), data) in regs.into_iter().zip(data) {
        out.insert(id, Ok(Image { w: side, h: side, n, data }));
    }
    out
}

/// The one value function `g` has (a value processor), as a uniform picture.
pub(super) fn single(g: &MaterialGraph, images: &[Option<&Image>], side: u32, seed: u32) -> Result<Image, String> {
    let end = result_node(g)?;
    let (prog, errors) = Program::new(g, &[end], images, side, seed);
    if let Some(e) = errors.get(&end) {
        return Err(e.clone());
    }
    let r = prog.reg(end).ok_or("no result")?;
    let mut st = prog.state();
    prog.block(&mut st, &Samples::new());
    let n = if st.width(r) == 1 { 1 } else { 3 };
    let v: Vec<f32> = (0..n).map(|c| st.at(r, c, 0)).collect();
    Ok(Image::filled(side, side, &v))
}

pub(super) fn result_node(g: &MaterialGraph) -> Result<u32, String> {
    g.nodes.iter().find(|n| n.kind == OUTPUT).map(|n| n.id).ok_or_else(|| "the function has no result".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shard_model::Tweak;

    fn function() -> (MaterialGraph, u32) {
        let mut g = MaterialGraph::new(0, "f");
        let end = g.add(OUTPUT, [0.0; 2]);
        (g, end)
    }

    fn eval(g: &MaterialGraph, end: u32, images: &[Option<&Image>], side: u32) -> Image {
        pictures(g, &[end], images, side, 0).remove(&end).unwrap().unwrap()
    }

    #[test]
    fn computes_a_formula_of_the_position() {
        let (mut g, end) = function();
        let pos = g.add("fn_position", [0.0; 2]);
        let d = g.add("fn_distance", [0.0; 2]);
        g.node_mut(d).unwrap().params.insert("b".into(), Tweak::Float(0.5));
        let m = g.add("fn_mul", [0.0; 2]);
        g.node_mut(m).unwrap().params.insert("b".into(), Tweak::Float(2.0));
        g.connect(pos, d, 0);
        g.connect(d, m, 0);
        g.connect(m, end, 0);
        let img = eval(&g, end, &[], 300);
        assert_eq!((img.n, img.data.len()), (1, 300 * 300));
        for (x, y) in [(0usize, 0usize), (150, 150), (299, 10)] {
            let (u, v) = ((x as f32 + 0.5) / 300.0, (y as f32 + 0.5) / 300.0);
            let want = (u - 0.5).hypot(v - 0.5) * 2.0;
            assert!((img.data[y * 300 + x] - want).abs() < 1e-5, "{x},{y}");
        }
    }

    #[test]
    fn samples_its_images_and_branches() {
        let src = Image { w: 4, h: 4, n: 3, data: (0..48).map(|v| v as f32 / 48.0).collect() };
        let (mut g, end) = function();
        let s = g.add("fn_sample", [0.0; 2]);
        g.connect(s, end, 0);
        assert_eq!(eval(&g, end, &[Some(&src)], 4).data, src.data, "a sample at the pixel's own position is the image");
        assert!(eval(&g, end, &[], 4).data.iter().all(|v| *v == 0.0), "nothing linked: black");

        let (pos, x, less, pick) = (g.add("fn_position", [0.0; 2]), g.add("fn_component", [0.0; 2]), g.add("fn_less", [0.0; 2]), g.add("fn_if", [0.0; 2]));
        g.node_mut(less).unwrap().params.insert("b".into(), Tweak::Float(0.5));
        g.connect(pos, x, 0);
        g.connect(x, less, 0);
        g.connect(less, pick, 0);
        g.connect(s, pick, 1);
        g.connect(pick, end, 0);
        let img = eval(&g, end, &[Some(&src)], 4);
        assert_eq!(img.data[3..6], src.data[3..6]);
        assert_eq!(img.data[6..12], [0.0; 6]);
    }

    #[test]
    fn every_node_runs_alone_and_reports_loops() {
        let src = Image { w: 8, h: 8, n: 1, data: (0..64).map(|v| v as f32 / 64.0).collect() };
        for k in kinds() {
            let mut g = MaterialGraph::new(0, "f");
            let pos = g.add("fn_position", [0.0; 2]);
            let id = g.add(&k.id, [0.0; 2]);
            for i in 0..k.inputs.len() {
                g.connect(pos, id, i as u8);
            }
            let img = pictures(&g, &[id], &[Some(&src)], 16, 3).remove(&id).unwrap().unwrap_or_else(|e| panic!("{}: {e}", k.id));
            assert!(img.data.iter().all(|v| v.is_finite()), "{}", k.id);
        }
        let (mut g, end) = function();
        let a = g.add("fn_add", [0.0; 2]);
        g.connect(a, end, 0);
        g.links.push(shard_model::penumbra::Link { from: a, to: a, input: 0 });
        assert!(pictures(&g, &[end], &[], 8, 0)[&end].is_err());
    }

    #[test]
    fn statistics_give_one_value() {
        let src = Image { w: 2, h: 2, n: 1, data: vec![0.0, 0.25, 0.5, 1.0] };
        let (mut g, end) = function();
        let s = g.add("fn_stats", [0.0; 2]);
        g.connect(s, end, 0);
        assert_eq!(single(&g, &[Some(&src)], 4, 0).unwrap().data, vec![0.4375; 16]);
        g.node_mut(s).unwrap().params.insert("stat".into(), Tweak::Float(2.0));
        assert_eq!(single(&g, &[Some(&src)], 4, 0).unwrap().data, vec![1.0; 16]);
    }
}
