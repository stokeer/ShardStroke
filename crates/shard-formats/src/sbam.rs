//! `SBAM` (`.sbsasm` inside a `.sbsar`): the compiled procedural graph. Layout notes in `docs/SBAM.md`.
//!
//! * [`Sbam::parse`]: header and node table (each node's words, its class byte).
//! * [`eval_function`]: the bytecode the node parameters are written in (numbered values).
//!
//! Read from the data file only (word comparison between graphs of known behaviour).

use std::collections::HashMap;

/// Where the node offsets are relative to.
const NODE_BASE: usize = 0x34;
/// First entry of the node offset table.
const NODE_TABLE: usize = 0x38;

#[derive(Debug, Clone)]
pub struct Node {
    /// File offset of the node's first word.
    pub offset: usize,
    /// Low byte of the first word: the node class (`0x02` blend, `0x16` blur, `0x1e` levels, `0x20` image input,
    /// `0x28` pixel processor, `0x04` FX-map...).
    pub class: u8,
    /// The node's words, up to the next node.
    pub words: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct Sbam {
    pub version: u32,
    pub asm_uid: u32,
    pub nodes: Vec<Node>,
    words: Vec<u32>,
}

impl Sbam {
    pub fn parse(b: &[u8]) -> Result<Sbam, String> {
        if b.len() < NODE_TABLE + 4 || &b[..4] != b"SBAM" {
            return Err("not an SBAM graph".into());
        }
        let words: Vec<u32> = b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let w = |o: usize| words.get(o / 4).copied();
        let size = w(0x10).unwrap_or(0) as usize;
        if size > b.len() {
            return Err(format!("truncated: {} of {size} bytes", b.len()));
        }
        // The node table: a run of growing offsets (relative to 0x34), one flag word, then the number of entries
        // minus one, and its first entry points at a node word. It sits right after the header in small graphs, after
        // a data block in some version-5 ones (~32 KB in `3D_perlin_noise`) and after the nodes in others
        // (`alpha_dirt_03`).
        let looks_like_node = |x: u32| matches!((x >> 16) & 0xF, 8 | 9);
        let n = words.len();
        let run_at = |t: usize| -> Option<Vec<usize>> {
            let first = words[t];
            if first == 0 || first as usize + NODE_BASE >= b.len() || !w(NODE_BASE + first as usize).is_some_and(looks_like_node) {
                return None;
            }
            let mut r = 1;
            while t + r < n && words[t + r] > words[t + r - 1] && (words[t + r] as usize) + NODE_BASE < b.len() {
                r += 1;
            }
            // the flag word may itself continue the run (`0x1c0` after `0x240` does not, `0x1c0` after `0x100` would)
            let len = if t + r + 1 < n && words[t + r + 1] as usize + 1 == r {
                r
            } else if r >= 2 && t + r < n && words[t + r] as usize + 1 == r - 1 {
                r - 1
            } else {
                return None;
            };
            (len >= 2).then(|| words[t..t + len].iter().map(|v| NODE_BASE + *v as usize).collect())
        };
        let (table, offs) = (NODE_TABLE / 4..n.saturating_sub(2))
            .find_map(|t| run_at(t).filter(|o| o.iter().all(|x| *x < b.len())).map(|o| (t * 4, o)))
            .ok_or("no node table")?;
        let end_of_nodes = (NODE_BASE + w(0x2c).unwrap_or(0) as usize).min(b.len());
        let nodes = offs
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let last_end = if table > s { table } else { end_of_nodes.max(s) };
                let e = offs.get(i + 1).copied().unwrap_or(last_end).min(b.len());
                let ws = words[s / 4..e / 4].to_vec();
                Node { offset: s, class: ws.first().map_or(0, |x| (*x & 0xFF) as u8), words: ws }
            })
            .collect();
        Ok(Sbam { version: w(4).unwrap_or(0), asm_uid: w(0x0c).unwrap_or(0), nodes, words })
    }

    /// The bitmap an image node refers to by offset (from 0x34) when its reference is not an interface input:
    /// a byte count then the encoded file.
    pub fn bitmap(&self, reference: u32) -> Option<crate::sbsar::EmbeddedImage> {
        crate::sbsar::decode_jpeg(&self.bitmap_bytes(reference)?)
    }

    /// The encoded file of [`Sbam::bitmap`] (a JPEG), without decoding it.
    pub fn bitmap_bytes(&self, reference: u32) -> Option<Vec<u8>> {
        let at = NODE_BASE.checked_add(reference as usize)?;
        if at % 4 != 0 {
            return None;
        }
        let len = *self.words.get(at / 4)? as usize;
        let body = self.words.get(at / 4 + 1..(at + 4 + len).div_ceil(4))?;
        let bytes: Vec<u8> = body.iter().flat_map(|w| w.to_le_bytes()).take(len).collect();
        bytes.starts_with(&[0xFF, 0xD8, 0xFF]).then_some(bytes)
    }

    /// The graph's words from a file offset (for [`eval_function`]).
    pub fn words_at(&self, offset: usize) -> &[u32] {
        &self.words[(offset / 4).min(self.words.len())..]
    }
}

/// Values the functions read: interface parameters by `uid`.
pub type Params = HashMap<u32, f32>;

thread_local! {
    static READS: std::cell::RefCell<Option<Vec<u32>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` and return the interface parameters its functions compiled on this thread read (nested calls keep their
/// own reads).
pub fn record_reads<T>(f: impl FnOnce() -> T) -> (T, Vec<u32>) {
    let outer = READS.with(|r| r.replace(Some(Vec::new())));
    let out = f();
    let mut reads = READS.with(|r| r.replace(outer)).unwrap_or_default();
    reads.sort_unstable();
    reads.dedup();
    (out, reads)
}

fn note_read(uid: u32) {
    READS.with(|r| {
        if let Some(v) = r.borrow_mut().as_mut() {
            v.push(uid);
        }
    });
}

/// A function value: up to four components (`n` used).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Val {
    pub n: usize,
    pub c: [f32; 4],
}

impl Val {
    pub fn scalar(v: f32) -> Val {
        Val { n: 1, c: [v, 0.0, 0.0, 0.0] }
    }
    pub fn of(c: &[f32]) -> Val {
        let mut v = Val { n: c.len().clamp(1, 4), c: [0.0; 4] };
        v.c[..v.n].copy_from_slice(&c[..v.n]);
        v
    }
    pub fn get(&self, k: usize) -> f32 {
        self.c[if self.n == 1 { 0 } else { k.min(self.n - 1) }]
    }
    /// Component-wise, a scalar spread over the other side's components.
    fn zip(a: Val, b: Val, f: impl Fn(f32, f32) -> f32) -> Val {
        let n = a.n.max(b.n);
        let mut out = Val { n, c: [0.0; 4] };
        for k in 0..n {
            out.c[k] = f(a.get(k), b.get(k));
        }
        out
    }
    fn map(a: Val, f: impl Fn(f32) -> f32) -> Val {
        let mut out = a;
        for k in 0..a.n {
            out.c[k] = f(a.c[k]);
        }
        out
    }
}

/// What a function can read besides the interface parameters: vector parameters (`$outputsize`, int2 log2) by
/// `uid` and the size of the node it computes for.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub vectors: HashMap<u32, Val>,
    /// The node's output size in texels.
    pub size: (u32, u32),
}

/// Literal loads by code (in the high half, or in the low half like the operations: `00001540 0.5 0.5`): `(words of
/// payload, integer)`. The type is the code's top byte.
fn literal(code: u32) -> Option<(usize, bool)> {
    if code == 0x0440 || !matches!(code & 0xff, 0x00 | 0x40 | 0x80 | 0xc0) {
        return None;
    }
    Some(match code >> 8 {
        0x09 => (1, false),
        0x0a | 0x08 => (1, true),
        0x11 | 0x15 => (2, false),
        0x12 | 0x16 => (2, true),
        0x13 | 0x17 => (3, false),
        0x14 | 0x18 => (4, false),
        0x19.. => (((code & 0xff) >> 6) as usize + 1, false),
        _ => return None,
    })
}

const IMMEDIATE: u32 = 0x0000_0d00;
const IMMEDIATE_INT: u32 = 0x0000_0e00;
const IMMEDIATE_PARAM: u32 = 0x0000_0d02;
const IMMEDIATE_INT_PARAM: u32 = 0x0000_0e02;
const IMMEDIATE_BOOL_PARAM: u32 = 0x0000_0c42;
/// Built-in variable, its index in the low half (`0x09` the output size in log2, `0x06` / `0x0a` in texels).
const BUILTIN: u32 = 0x0541;

/// Operation by the low byte of its code (the high byte is the value type), and its operand count. Logic and
/// comparisons follow the order of the format's function nodes (and, or, not, ==, !=, >, >=, <, <=); `and` / `or`
/// are read from `mg_curvature`, `==` from `highpass`.
/// Element-wise operations: the low 6 bits of the code's low byte are the operation, the top 2 the number of
/// components - 1 (`0x12` / `0x52` / `0x92` / `0xd2` add 1-4 components).
const ELEMENTWISE: [u32; 21] = [0x09, 0x0c, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2f, 0x30, 0x31];

fn op_key(op: u32) -> u32 {
    if ELEMENTWISE.contains(&(op & 0x3f)) {
        op & 0x3f
    } else {
        op & 0xff
    }
}

fn arity(op: u32) -> Option<usize> {
    Some(match op_key(op) {
        0x11 | 0x51 | 0x17 | 0x23 | 0x24 | 0x25 | 0x26 | 0x27 | 0x28 | 0x29 | 0x2a | 0x2b | 0x2c | 0x5c | 0x10 | 0x50 | 0x90 | 0xd0 => 1,
        0x18 | 0x58 | 0x98 | 0xd8 | 0x0c => 2,
        0x12 | 0x13 | 0x14 | 0x15 | 0x16 | 0x30 | 0x31 | 0x4d | 0x8d | 0xcd | 0x6e | 0x5a | 0x5b | 0x5d | 0x5e | 0x5f | 0x60 | 0x61 | 0x62 => 2,
        0x09 | 0x2f => 3,
        _ => return None,
    })
}

fn apply(op: u32, ops: &[Val], comp: usize) -> Option<Val> {
    let b2 = |x: bool| if x { 1.0 } else { 0.0 };
    Some(match (op_key(op), ops) {
        (0x11 | 0x51, [a]) => *a,
        // measured on constants through a patched pixel processor: abs, floor, ceil, sqrt, ln, exp, exp2, tan, fmod;
        // negation read from `bevel_smooth` (inside ? -d : d)
        (0x17, [a]) => Val::map(*a, |x| -x),
        (0x23, [a]) => Val::map(*a, f32::abs),
        (0x24, [a]) => Val::map(*a, f32::floor),
        (0x25, [a]) => Val::map(*a, f32::ceil),
        (0x29, [a]) => Val::map(*a, f32::ln),
        (0x2a, [a]) => Val::map(*a, f32::exp),
        (0x2c, [a]) => Val::map(*a, f32::tan),
        (0x16, [a, b]) => Val::zip(*a, *b, |x, y| x % y),
        (0x28, [a]) => Val::map(*a, f32::sqrt),
        (0x26, [a]) => Val::map(*a, f32::cos),
        (0x2b, [a]) => Val::map(*a, f32::exp2),
        // sequence: the first is evaluated for its effect (a variable set), the value is the second
        (0x0c, [_, b]) => *b,
        (0x27, [a]) => Val::map(*a, f32::sin),
        (0x18 | 0x58 | 0x98 | 0xd8, [a, b]) => Val::scalar((0..a.n.max(b.n)).map(|k| a.get(k) * b.get(k)).sum()),
        (0x5c, [a]) => Val::map(*a, |x| b2(x == 0.0)),
        (0x10 | 0x50 | 0x90 | 0xd0, [a]) => {
            let k = ((op & 0xff) >> 6) as usize + 1;
            let c: Vec<f32> = (0..k).map(|j| a.get((comp >> (2 * j)) & 3)).collect();
            Val::of(&c)
        }
        (0x12, [a, b]) => Val::zip(*a, *b, |x, y| x + y),
        (0x13, [a, b]) => Val::zip(*a, *b, |x, y| x - y),
        (0x14, [a, b]) => Val::zip(*a, *b, |x, y| x * y),
        (0x15, [a, b]) => {
            if op >> 8 == 0x0a {
                Val::zip(*a, *b, |x, y| (x as i32).checked_div(y as i32).unwrap_or(0) as f32)
            } else {
                Val::zip(*a, *b, |x, y| x / y)
            }
        }
        (0x30, [a, b]) => Val::zip(*a, *b, f32::min),
        (0x31, [a, b]) => Val::zip(*a, *b, f32::max),
        // concatenation into 2, 3 or 4 components
        (0x6e, [r, t]) => Val::of(&[r.c[0] * t.c[0].cos(), r.c[0] * t.c[0].sin()]),
        (0x4d | 0x8d | 0xcd, [a, b]) => {
            let want = match op & 0xff {
                0x4d => 2,
                0x8d => 3,
                _ => 4,
            };
            let mut c: Vec<f32> = a.c[..a.n].to_vec();
            c.extend_from_slice(&b.c[..b.n]);
            c.resize(want, 0.0);
            Val::of(&c)
        }
        (0x5a, [a, b]) => Val::zip(*a, *b, |x, y| b2(x != 0.0 && y != 0.0)),
        (0x5b, [a, b]) => Val::zip(*a, *b, |x, y| b2(x != 0.0 || y != 0.0)),
        (0x5d, [a, b]) => Val::zip(*a, *b, |x, y| b2(x == y)),
        (0x5e, [a, b]) => Val::zip(*a, *b, |x, y| b2(x != y)),
        (0x5f, [a, b]) => Val::zip(*a, *b, |x, y| b2(x > y)),
        (0x60, [a, b]) => Val::zip(*a, *b, |x, y| b2(x >= y)),
        (0x61, [a, b]) => Val::zip(*a, *b, |x, y| b2(x < y)),
        (0x62, [a, b]) => Val::zip(*a, *b, |x, y| b2(x <= y)),
        (0x09, [c, a, b]) => {
            if c.c[0] != 0.0 {
                *a
            } else {
                *b
            }
        }
        (0x2f, [a, b, t]) => lerp(*a, *b, *t),
        _ => return None,
    })
}

fn lerp(a: Val, b: Val, t: Val) -> Val {
    let n = a.n.max(b.n).max(t.n);
    let mut out = Val { n, c: [0.0; 4] };
    for k in 0..n {
        out.c[k] = a.get(k) + (b.get(k) - a.get(k)) * t.get(k);
    }
    out
}

fn builtin(index: u32, ctx: &Context) -> Option<Val> {
    let (w, h) = (ctx.size.0.max(1) as f32, ctx.size.1.max(1) as f32);
    Some(match index {
        0x01 => Val::of(&[w, h]),
        0x03 => Val::of(&[w.log2(), h.log2()]),
        _ => return None,
    })
}

/// Evaluate one parameter function (`docs/SBAM.md`) to its first component.
pub fn eval_function(words: &[u32], params: &Params) -> Result<(f32, usize), String> {
    eval_in(words, params, &Context::default()).map(|(v, n)| (v.c[0], n))
}

/// On-demand evaluation state: each value once per pass (a loop clears its body's values before every pass).
struct Demand {
    memo: Vec<Option<Val>>,
}

/// The operand that names no value.
const NONE: usize = usize::MAX;

/// One compiled instruction: operands resolved to value numbers.
#[derive(Clone, Debug)]
pub enum Ins {
    /// A value known before any pixel (constants, parameters, size built-ins).
    Lit(Val),
    /// The pixel position (built-in `0x08`), texel centres in 0..1.
    Pos,
    /// Sample input `input` at the position held by value `pos`; `filter` 1 bilinear, 0 nearest.
    Sample { pos: usize, input: usize, filter: u32 },
    Op { op: u32, args: [usize; 3], n: usize, comp: usize },
    /// Store value `val` (`n` components) in the float slots from `slot`; makes that value.
    Set { val: usize, slot: usize, n: usize },
    /// Read `n` components from the float slots from `slot`.
    Get { slot: usize, n: usize },
    /// Evaluate `init`, then `body` up to `count` times until `cond` (when there is one) holds; count 0 loops on the
    /// condition alone.
    Loop { init: usize, cond: usize, body: usize, count: u32, scope: Vec<usize> },
}

/// A compiled function: run it once (parameter functions) or once per pixel (pixel processors).
#[derive(Clone, Debug)]
pub struct Program {
    pub ins: Vec<Ins>,
    /// Words the function took.
    pub used: usize,
    /// Variables or loops: evaluated on demand from the result (sequence order, the picked branch of a select, loop
    /// bodies again on each pass) instead of in stream order.
    pub effects: bool,
}

/// What a pixel provides to a program: its position and the sampling of the node's inputs.
pub struct Pixel<'a> {
    pub pos: (f32, f32),
    pub sample: &'a dyn Fn(usize, f32, f32, u32) -> Val,
}

impl Program {
    pub fn run(&self, px: Option<&Pixel>, vals: &mut Vec<Val>) -> Result<Val, String> {
        self.run_with(px, vals, &mut Vec::new())
    }

    /// Run with variable slots that persist across calls (a pixel processor's size function sets them first).
    pub fn run_with(&self, px: Option<&Pixel>, vals: &mut Vec<Val>, vars: &mut Vec<f32>) -> Result<Val, String> {
        if self.effects {
            let mut st = Demand { memo: vec![None; self.ins.len()] };
            let r = self.demand(self.ins.len().checked_sub(1).ok_or("empty function")?, px, &mut st, vars);
            if let (Some(p), Ok(at)) = (px, std::env::var("SHARD_PP_DUMP")) {
                let xy: Vec<f32> = at.split(',').filter_map(|t| t.parse().ok()).collect();
                if xy.len() == 3 && (p.pos.0 - xy[0]).abs() < 1e-4 && (p.pos.1 - xy[1]).abs() < 1e-4 && self.ins.len() == xy[2] as usize {
                    for (k, m) in st.memo.iter().enumerate() {
                        eprintln!("v{k} {:?} = {:?}", self.ins[k], m.map(|v| v.c[..v.n].to_vec()));
                    }
                    eprintln!("vars {vars:?}");
                }
            }
            return r;
        }
        vals.clear();
        for ins in &self.ins {
            let v = match ins {
                Ins::Lit(v) => *v,
                Ins::Pos => {
                    let p = px.ok_or("pixel position outside a pixel processor")?;
                    Val::of(&[p.pos.0, p.pos.1])
                }
                Ins::Sample { pos, input, filter } => {
                    let p = px.ok_or("sampling outside a pixel processor")?;
                    let at = vals[*pos];
                    (p.sample)(*input, at.c[0], at.get(1), *filter)
                }
                Ins::Op { op, args, n, comp } => {
                    let ops: Vec<Val> = args[..*n].iter().map(|k| vals.get(*k).copied().unwrap_or(Val::scalar(0.0))).collect();
                    apply(*op, &ops, *comp).ok_or_else(|| format!("operation {op:#06x} with {n} operands"))?
                }
                Ins::Set { val, slot, n } => {
                    let v = vals[*val];
                    if vars.len() < slot + n {
                        vars.resize(slot + n, 0.0);
                    }
                    for k in 0..*n {
                        vars[slot + k] = v.get(k);
                    }
                    v
                }
                Ins::Get { slot, n } => Val::of(&(0..*n).map(|k| vars.get(slot + k).copied().unwrap_or(0.0)).collect::<Vec<_>>()),
                Ins::Loop { .. } => return Err("loop outside on-demand evaluation".into()),
            };
            vals.push(v);
        }
        vals.last().copied().ok_or_else(|| "empty function".into())
    }

    fn demand(&self, k: usize, px: Option<&Pixel>, st: &mut Demand, vars: &mut Vec<f32>) -> Result<Val, String> {
        if k == NONE {
            return Ok(Val::scalar(0.0));
        }
        if let Some(v) = st.memo[k] {
            return Ok(v);
        }
        let v = match &self.ins[k] {
            Ins::Lit(v) => *v,
            Ins::Pos => {
                let p = px.ok_or("pixel position outside a pixel processor")?;
                Val::of(&[p.pos.0, p.pos.1])
            }
            Ins::Sample { pos, input, filter } => {
                let p = px.ok_or("sampling outside a pixel processor")?;
                let at = self.demand(*pos, px, st, vars)?;
                (p.sample)(*input, at.c[0], at.get(1), *filter)
            }
            Ins::Op { op, args, n, .. } if op_key(*op) == 0x09 && *n == 3 => {
                let c = self.demand(args[0], px, st, vars)?;
                self.demand(if c.c[0] != 0.0 { args[1] } else { args[2] }, px, st, vars)?
            }
            Ins::Op { op, args, n, comp } => {
                let mut ops = [Val::scalar(0.0); 3];
                for j in 0..*n {
                    ops[j] = self.demand(args[j], px, st, vars)?;
                }
                apply(*op, &ops[..*n], *comp).ok_or_else(|| format!("operation {op:#06x} with {n} operands"))?
            }
            Ins::Set { val, slot, n } => {
                let v = self.demand(*val, px, st, vars)?;
                if vars.len() < slot + n {
                    vars.resize(slot + n, 0.0);
                }
                for j in 0..*n {
                    vars[slot + j] = v.get(j);
                }
                v
            }
            Ins::Get { slot, n } => Val::of(&(0..*n).map(|j| vars.get(slot + j).copied().unwrap_or(0.0)).collect::<Vec<_>>()),
            Ins::Loop { init, cond, body, count, scope } => {
                self.demand(*init, px, st, vars)?;
                // count 0: a while loop on the condition
                let passes = if *count == 0 && *cond != NONE { 1 << 16 } else { *count };
                for _ in 0..passes {
                    for j in scope {
                        st.memo[*j] = None;
                    }
                    if *cond != NONE && self.demand(*cond, px, st, vars)?.c[0] != 0.0 {
                        break;
                    }
                    self.demand(*body, px, st, vars)?;
                }
                Val::scalar(0.0)
            }
        };
        st.memo[k] = Some(v);
        Ok(v)
    }

    /// Does it read the pixel (position or samples)?
    pub fn per_pixel(&self) -> bool {
        self.ins.iter().any(|i| matches!(i, Ins::Pos | Ins::Sample { .. }))
    }
}

/// Evaluate one parameter function (`docs/SBAM.md`). Every instruction, the immediates included, makes one value,
/// numbered in order; operations name their operands by those numbers. Returns the value and the number of words it
/// took, or the first word it cannot read.
pub fn eval_in(words: &[u32], params: &Params, ctx: &Context) -> Result<(Val, usize), String> {
    let prog = compile(words, params, ctx)?;
    let v = prog.run(None, &mut Vec::new())?;
    Ok((v, prog.used))
}

/// Compile a function: literals, parameters and size built-ins become values, operands become value numbers.
pub fn compile(words: &[u32], params: &Params, ctx: &Context) -> Result<Program, String> {
    let f = f32::from_bits;
    let half = |k: usize| -> Result<usize, String> {
        let w = *words.get(k / 2).ok_or("truncated function")?;
        Ok((if k % 2 == 0 { w & 0xFFFF } else { w >> 16 }) as usize)
    };
    let count = half(0)?;
    let mut ins: Vec<Ins> = Vec::new();
    let mut h = 1;
    let param = |uid: Option<&u32>| -> Result<Val, String> {
        let uid = *uid.ok_or("truncated parameter")?;
        if let Some(v) = ctx.vectors.get(&uid) {
            return Ok(*v);
        }
        note_read(uid);
        params.get(&uid).map(|v| Val::scalar(*v)).ok_or_else(|| format!("unknown parameter uid {uid}"))
    };
    while ins.len() < count {
        let code = half(h)? as u32;
        let me = ins.len();
        let at = h;
        let operand = |k: usize| -> Result<usize, String> {
            // 0xffff: no value (the start of a sequence)
            match half(k)? {
                0xffff => Ok(NONE),
                v if v < me => Ok(v),
                v => Err(format!("operand {v} not computed yet at half {at}")),
            }
        };
        // payloads are whole words, from the word after the code
        let payload = (h + 2) / 2;
        if let Some((k, int)) = literal(code).or(match code {
            IMMEDIATE => Some((1, false)),
            IMMEDIATE_INT => Some((1, true)),
            _ => None,
        }) {
            let pay = words.get(payload..payload + k).ok_or("truncated constant")?;
            let c: Vec<f32> = pay.iter().map(|x| if int { *x as i32 as f32 } else { f(*x) }).collect();
            ins.push(Ins::Lit(Val::of(&c)));
            h = 2 * (payload + k);
            continue;
        }
        if code == 0x0440 {
            ins.push(Ins::Lit(Val::scalar(if half(h + 1)? != 0 { 1.0 } else { 0.0 })));
            h += 2;
            continue;
        }
        if matches!(code & 0xff, 0x02 | 0x42) && code >= 0x0800 || code == IMMEDIATE_PARAM || code == IMMEDIATE_INT_PARAM || code == IMMEDIATE_BOOL_PARAM {
            ins.push(Ins::Lit(param(words.get(payload))?));
            h = 2 * (payload + 1);
            continue;
        }
        if code == BUILTIN {
            let index = half(h + 1)? as u32;
            ins.push(if index == 0x08 { Ins::Pos } else { Ins::Lit(builtin(index, ctx).ok_or_else(|| format!("unknown built-in {index:#x} at half {h}"))?) });
            h += 2;
            continue;
        }
        // grey sample: position, input, filtering; colour sample: position, input
        // grey sample `0x0d33` names its filtering (1 bilinear); the other samples read the nearest texel (jump-flood
        // seeds in `bevel_smooth` are coordinates)
        if code & 0xff == 0x33 {
            let filter = if code >> 8 == 0x0d { half(h + 3)? as u32 } else { 0 };
            ins.push(Ins::Sample { pos: operand(h + 1)?, input: half(h + 2)?, filter });
            h += if code >> 8 == 0x0d { 4 } else { 3 };
            continue;
        }
        if code & 0xff == 0xf4 {
            ins.push(Ins::Sample { pos: operand(h + 1)?, input: half(h + 2)?, filter: 0 });
            h += 3;
            continue;
        }
        let op = code;
        // variables: set (value, slot) and get (slot), `n` components from the top bits of the low byte
        if op & 0x3f == 0x07 {
            let n = ((op & 0xff) >> 6) as usize + 1;
            ins.push(Ins::Set { val: operand(h + 1)?, slot: half(h + 2)?, n });
            h += 3;
            continue;
        }
        if op & 0x3f == 0x0b {
            let count = half(h + 4)? as u32 | (half(h + 5)? as u32) << 16;
            ins.push(Ins::Loop { init: operand(h + 1)?, cond: operand(h + 2)?, body: operand(h + 3)?, count, scope: Vec::new() });
            h += 6;
            continue;
        }
        if op & 0x3f == 0x04 {
            let n = ((op & 0xff) >> 6) as usize + 1;
            ins.push(Ins::Get { slot: half(h + 1)?, n });
            h += 2;
            continue;
        }
        if op & 0x3f == 0x10 {
            ins.push(Ins::Op { op, args: [operand(h + 1)?, 0, 0], n: 1, comp: half(h + 2)? });
            h += 3;
            continue;
        }
        let n = arity(op).ok_or_else(|| format!("unknown operation {op:#06x} at half {h}"))?;
        let mut args = [0usize; 3];
        for (j, a) in args.iter_mut().enumerate().take(n) {
            *a = operand(h + 1 + j)?;
        }
        ins.push(Ins::Op { op, args, n, comp: 0 });
        h += 1 + n;
    }
    if ins.is_empty() {
        return Err("empty function".into());
    }
    // the end mark, when the function has one (a single load has none: the next block follows)
    if half(h).is_ok_and(|x| x == 0) && (h % 2 == 1 || words.get(h / 2).is_some_and(|w| *w >> 16 < 0x100)) {
        h += 1;
    }
    let effects = ins.iter().any(|i| matches!(i, Ins::Set { .. } | Ins::Get { .. } | Ins::Loop { .. }));
    let mut volatile = vec![false; ins.len()];
    for k in 0..ins.len() {
        let dep = |a: usize| a != NONE && volatile[a];
        volatile[k] = match &ins[k] {
            Ins::Set { .. } | Ins::Get { .. } | Ins::Loop { .. } => true,
            Ins::Sample { pos, .. } => dep(*pos),
            Ins::Op { args, n, .. } => args[..*n].iter().any(|a| dep(*a)),
            Ins::Lit(_) | Ins::Pos => false,
        };
    }
    // each loop pass evaluates its body afresh: the variable-dependent values under its body and condition
    let mut ins = ins;
    for k in 0..ins.len() {
        let (body, cond) = match &ins[k] {
            Ins::Loop { body, cond, .. } => (*body, *cond),
            _ => continue,
        };
        let mut seen = vec![false; ins.len()];
        let mut todo = vec![body, cond];
        let mut scope = Vec::new();
        while let Some(j) = todo.pop() {
            if j == NONE || seen[j] || !volatile[j] {
                continue;
            }
            seen[j] = true;
            scope.push(j);
            match &ins[j] {
                Ins::Op { args, n, .. } => todo.extend_from_slice(&args[..*n]),
                Ins::Sample { pos, .. } => todo.push(*pos),
                Ins::Set { val, .. } => todo.push(*val),
                Ins::Loop { init, cond, body, .. } => todo.extend([*init, *cond, *body]),
                _ => {}
            }
        }
        if let Ins::Loop { scope: s, .. } = &mut ins[k] {
            *s = scope;
        }
    }
    Ok(Program { ins, used: h.div_ceil(2), effects })
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: u32 = 1001;
    const L: u32 = 1002;
    const INV: u32 = 1003;
    const POS: u32 = 1004;

    fn k(v: f32) -> u32 {
        v.to_bits()
    }

    /// The four levels functions of `contrast_luminosity` as the file has them (input low / high, output low / high).
    fn contrast_luminosity() -> [Vec<u32>; 4] {
        [
            vec![0x0902_0007, C, 0x0d00, k(2.0), 0x0000_0915, 0x0900_0001, k(0.5), 0x0002_0930, 0x0900_0003, k(0.0), 0x0004_0931, 5],
            vec![0x0902_0009, C, 0x0d00, k(2.0), 0x0000_0915, 0x0900_0001, k(1.0), 0x0003_0913, 0x0900_0002, k(1.0), 0x0004_0930, 0x0900_0005, k(0.5), 0x0006_0931, 7],
            vec![
                0x0902_0010, C, 0x0d00, k(0.0), 0x0000_0930, 0x0900_0001, k(2.0), 0x0002_0915, 0x0523_0003, 0x0900_0004, k(0.5), 0x0005_0930, 0x0900_0006, k(0.0),
                0x0007_0931, 0x0902_0008, L, 0x0009_0912, 0x0900_000a, k(1.0), 0x000b_0930, 0x0900_000c, k(0.0), 0x000d_0931, 0x0e,
            ],
            vec![
                0x0902_0012, L, 0x0d00, k(1.0), 0x0001_0912, 0x0902_0000, C, 0x0d00, k(0.0), 0x0003_0930, 0x0900_0004, k(2.0), 0x0005_0915, 0x0523_0006, 0x0900_0007,
                k(0.5), 0x0008_0930, 0x0900_0009, k(0.0), 0x000a_0931, 0x0913_000b, 0x000c_0002, 0x0d00, k(1.0), 0x000d_0930, 0x0900_000e, k(0.0), 0x000f_0931, 0x10,
            ],
        ]
    }

    /// Values are numbered in order (immediates included) and operations name their operands by number: the file's
    /// `contrast_luminosity` gives the semantics measured on the external engine.
    #[test]
    fn contrast_luminosity_functions() {
        let fs = contrast_luminosity();
        for c in [-0.9f32, -0.5, 0.0, 0.17, 0.4, 0.9] {
            for l in [-0.7f32, 0.0, 0.3] {
                let p = Params::from([(C, c), (L, l)]);
                let (ilo, ihi) = if c > 0.0 { (c / 2.0, 1.0 - c / 2.0) } else { (0.0, 1.0) };
                let (olo, ohi) = if c < 0.0 { (-c / 2.0, 1.0 + c / 2.0) } else { (0.0, 1.0) };
                let want = [ilo, ihi, (olo + l).clamp(0.0, 1.0), (ohi + l).clamp(0.0, 1.0)];
                for (f, w) in fs.iter().zip(want) {
                    let (v, used) = eval_function(f, &p).unwrap();
                    assert!((v - w).abs() < 1e-6, "C {c} L {l}: {v} vs {w}");
                    assert_eq!(used, f.len());
                }
            }
        }
    }

    /// `histogram_scan`'s levels input range, read from the file: an operand named by number far back (the
    /// `Position` select), a select and a lerp with operand words. Measured on the external engine (ramp input):
    /// low = lerp(max(0, 2q - 1), min(1, 2q), C / 2), high the other way round, q = Invert ? Position : 1 - Position.
    #[test]
    fn histogram_scan_functions() {
        let head = [0x0842_0017, INV, 0x0d02, POS, 0x0d00, k(1.0), 0x0002_0913, 0x0d09_0001, 0x0001_0000];
        let tail = [0x0902_000d, C, 0x0d00, k(0.5), 0x000f_0914, 0x0900_0010, k(1.0), 0x0011_0930, 0x0900_0012, k(0.0), 0x0013_0931, 0x0d2f_0014];
        let mut low = head.to_vec();
        low.extend([0x0900_0003, k(0.5), 0x0004_0931, 0x0900_0005, k(0.5), 0x0006_0913, 0x0900_0007, k(2.0), 0x0008_0914, 0x0900_0009, k(2.0), 0x0004_0914, 0x0900_000b, k(1.0), 0x000c_0930]);
        low.extend(tail);
        low.extend([0x000e_000a, 0x15]);
        let mut high = head.to_vec();
        high.extend([0x0900_0003, k(2.0), 0x0004_0914, 0x0900_0005, k(1.0), 0x0006_0930, 0x0900_0007, k(0.5), 0x0004_0931, 0x0900_0009, k(0.5), 0x000a_0913, 0x0900_000b, k(2.0), 0x000c_0914]);
        high.extend(tail);
        high.extend([0x000e_0008, 0x15]);
        for inv in [0.0f32, 1.0] {
            for pos in [0.0f32, 0.1, 0.3, 0.45, 0.5, 0.6, 0.9, 1.0] {
                for c in [0.0f32, 0.25, 0.5, 0.9, 1.0] {
                    let p = Params::from([(INV, inv), (POS, pos), (C, c)]);
                    let q = if inv != 0.0 { pos } else { 1.0 - pos };
                    let (a, b) = ((2.0 * q - 1.0).max(0.0), (2.0 * q).min(1.0));
                    let lerp = |x: f32, y: f32| x + (y - x) * (c / 2.0);
                    let (lo, hi) = (eval_function(&low, &p).unwrap().0, eval_function(&high, &p).unwrap().0);
                    assert!((lo - lerp(a, b)).abs() < 1e-6 && (hi - lerp(b, a)).abs() < 1e-6, "inv {inv} pos {pos} C {c}: {lo} {hi}");
                }
            }
        }
    }

    /// `highpass`: switch on `Radius == 0` (equality, then a select whose operands come in an operand word).
    #[test]
    fn equality_and_select() {
        const R: u32 = 1005;
        let f = [0x0902_0006, R, 0x0d00, k(0.0), 0x0000_085d, 0x0900_0001, k(1.0), 0x0d00, k(0.0), 0x0002_0d09, 0x0004_0003, 5];
        assert_eq!(eval_function(&f, &Params::from([(R, 0.0)])).unwrap().0, 1.0);
        assert_eq!(eval_function(&f, &Params::from([(R, 0.4)])).unwrap().0, 0.0);
    }

    /// `blur_slope`'s blend switch: an immediate int parameter, its conversion to float (operand named in the
    /// field), a division and an equality.
    #[test]
    fn int_parameter_conversion() {
        const P: u32 = 1006;
        const N: u32 = 1007;
        let f = [0x0902_0009, P, 0x0e02, N, 0x0001_0511, 0x0000_0915, 0x0900_0002, k(0.0), 0x0003_085d, 0x0900_0004, k(1.0), 0x0d00, k(0.0), 0x0005_0d09, 0x0007_0006, 9];
        assert_eq!(eval_function(&f, &Params::from([(P, 0.0), (N, 4.0)])).unwrap().0, 1.0);
        assert_eq!(eval_function(&f, &Params::from([(P, 2.0), (N, 4.0)])).unwrap().0, 0.0);
    }

    /// The stream is read in halves: the value count, then each code followed by its operands, a binary operation's
    /// second operand in the low half of the next word whose high half starts the next code; payloads are whole
    /// words. `|(3, 4)|` through a dot product and a square root, minus the second component picked by a swizzle mask.
    #[test]
    fn halfword_stream() {
        let f = [0x1140_0005, k(3.0), k(4.0), 0x0000_0918, 0x0528_0000, 0x0910_0001, 0x0001_0000, 0x0002_0913, 0x0000_0003];
        let (v, used) = eval_function(&f, &Params::new()).unwrap();
        assert_eq!((v, used), (1.0, f.len()));
    }

    /// Variables, a sequence and a loop: `slot0 = 0; repeat 3 { slot0 = slot0 + 1 }; slot0` is 3 (the loop body is
    /// evaluated again on every pass, `bevel_smooth`'s jump flood).
    #[test]
    fn variables_and_loop() {
        let f = [
            0x0900_0009, k(0.0), 0x0000_0907, 0x0904_0000, 0x0900_0000, k(1.0), 0x0002_0912, 0x0907_0003, 0x0000_0004, 0x0001_150b,
            0x0005_ffff, 0x0000_0003, 0x0000_0904, 0x0006_090c, 0x0000_0007,
        ];
        let prog = compile(&f, &Params::new(), &Context::default()).unwrap();
        assert!(prog.effects);
        assert_eq!(prog.run(None, &mut Vec::new()).unwrap().c[0], 3.0);
    }

    /// Unary and binary operations measured on constants through a patched pixel processor of the external engine.
    #[test]
    fn measured_operations() {
        let un = |op: u32, x: f32| apply(op, &[Val::scalar(x)], 0).unwrap().c[0];
        assert_eq!(un(0x0523, -0.3), 0.3);
        assert_eq!(un(0x0517, 0.3), -0.3);
        assert_eq!((un(0x0524, 2.5), un(0x0525, 2.5)), (2.0, 3.0));
        assert!((un(0x0529, 2.5) - 0.9163).abs() < 1e-4 && (un(0x052c, 0.7) - 0.8423).abs() < 1e-4);
        let bin = |op: u32, x: f32, y: f32| apply(op, &[Val::scalar(x), Val::scalar(y)], 0).unwrap().c[0];
        assert!((bin(0x0916, 2.5, 1.0) - 0.5).abs() < 1e-6);
        assert_eq!((bin(0x085f, 0.7, 0.3), bin(0x0860, 0.5, 0.5), bin(0x0861, 0.5, 0.5), bin(0x0862, 0.5, 0.5)), (1.0, 1.0, 0.0, 1.0));
    }

    #[test]
    fn unknown_parameter_and_operation_are_errors() {
        assert!(eval_function(&[0x0902_0001, 77, 2], &Params::new()).is_err());
        assert!(eval_function(&[0x0900_0003, k(1.0), 0x0000_0900, k(1.0), 0x0000_0999, 1], &Params::new()).is_err());
    }

    /// `SHARD_SBAM_DIR=<folder of extracted .sbsasm + .xml> cargo test -p shard-formats sbam_corpus -- --ignored
    /// --nocapture`: every graph parses into nodes, and the levels functions of `contrast_luminosity` give the
    /// measured semantics.
    #[test]
    #[ignore]
    fn sbam_corpus() {
        let Some(dir) = std::env::var_os("SHARD_SBAM_DIR") else { return };
        let mut graphs = 0;
        let mut by_version = std::collections::BTreeMap::new();
        let mut census = std::collections::BTreeMap::new();
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("sbsasm") {
                continue;
            }
            let b = std::fs::read(&p).unwrap();
            let version = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) >> 16;
            let e = by_version.entry(version).or_insert((0, 0, Vec::new()));
            match Sbam::parse(&b) {
                Ok(g) if !g.nodes.is_empty() => {
                    for nd in &g.nodes {
                        let c = census.entry(nd.class).or_insert((0usize, std::collections::BTreeSet::new()));
                        c.0 += 1;
                        c.1.insert(p.file_stem().unwrap().to_string_lossy().into_owned());
                    }
                    e.0 += 1;
                    graphs += 1;
                }
                _ => {
                    e.1 += 1;
                    e.2.push(p.file_stem().unwrap().to_string_lossy().into_owned());
                }
            }
        }
        for (v, (ok, bad, names)) in &by_version {
            eprintln!("version {v}: {ok} parsed, {bad} not ({:?})", &names[..names.len().min(4)]);
        }
        eprintln!("{graphs} graphs parsed");
        let mut rows: Vec<_> = census.iter().collect();
        rows.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
        for (class, (n, gs)) in rows {
            let smallest = gs.iter().min_by_key(|g| std::fs::metadata(std::path::Path::new(&dir).join(format!("{g}.sbsasm"))).map(|m| m.len()).unwrap_or(u64::MAX));
            eprintln!("class {class:#04x}: {n} nodes in {} graphs, smallest {smallest:?}", gs.len());
        }
        let path = std::path::Path::new(&dir).join("contrast_luminosity.sbsasm");
        let Ok(b) = std::fs::read(&path) else { return };
        let xml = std::fs::read_to_string(path.with_extension("xml")).unwrap();
        let uid = |id: &str| -> u32 {
            let at = xml.find(&format!("identifier=\"{id}\"")).unwrap();
            let head = &xml[..at];
            let u = head.rfind("uid=\"").unwrap() + 5;
            head[u..u + head[u..].find('"').unwrap()].parse().unwrap()
        };
        let g = Sbam::parse(&b).unwrap();
        let lv = g.nodes.iter().find(|n| n.class == 0x1e).expect("levels node");
        // the levels node's four function offsets follow its class, atomic id, input and output offset words
        let starts: Vec<usize> = lv.words[4..8].iter().map(|o| NODE_BASE + *o as usize).collect();
        for c in [-0.9f32, -0.5, 0.0, 0.17, 0.4, 0.9] {
            for l in [-0.7f32, 0.0, 0.3] {
                let p = Params::from([(uid("Contrast"), c), (uid("Luminosity"), l)]);
                let got: Vec<f32> = starts.iter().map(|s| eval_function(g.words_at(*s), &p).unwrap().0).collect();
                let (ilo, ihi) = if c > 0.0 { (c / 2.0, 1.0 - c / 2.0) } else { (0.0, 1.0) };
                let (olo, ohi) = if c < 0.0 { (-c / 2.0, 1.0 + c / 2.0) } else { (0.0, 1.0) };
                let want = [ilo, ihi, (olo + l).clamp(0.0, 1.0), (ohi + l).clamp(0.0, 1.0)];
                for (g, w) in got.iter().zip(want) {
                    assert!((g - w).abs() < 1e-6, "C {c} L {l}: {got:?} vs {want:?}");
                }
            }
        }
        eprintln!("contrast_luminosity: levels functions match");
    }
}
