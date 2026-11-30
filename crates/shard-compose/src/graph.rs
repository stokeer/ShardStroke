//! Native evaluation of compiled procedural graphs (`shard_formats::sbam`): the node network runs here instead of
//! in the external engine. Node kinds are added one by one, each measured against the external engine
//! (`docs/SBAM.md`); a graph with a kind not yet known is refused ([`run`] returns an error) so the caller falls back.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use shard_formats::sbam::{eval_in, Context, Node, Params, Sbam, Val};

use crate::Image;

const NODE_BASE: usize = 0x34;
/// Output-size reference that ends every node's parameter area.
const OUTPUT_SIZE: u32 = 0x0a42_0001;

/// Interface values and image inputs of one evaluation.
pub struct Inputs<'a> {
    pub params: Params,
    /// Image inputs by interface `uid` (grey: `n` = 1).
    pub images: HashMap<u32, &'a Image>,
    pub w: u32,
    pub h: u32,
}

/// One parameter slot of a node: absent (default), an inline constant, or a function.
#[derive(Clone, Copy, Debug)]
enum Slot {
    Default,
    Const(f32),
    /// A function's first word.
    Func(usize),
}

/// Evaluate the graph; returns the image of the last node (the graph's `output`). Lazy: only the nodes the output
/// depends on run, and a switch evaluates the branch it picks only (whole branches of the mask generators sit
/// behind switches that their defaults turn off).
pub fn run(g: &Sbam, inp: &Inputs) -> Result<Image, String> {
    run_with(g, inp, None).map(|i| (*i).clone())
}

/// [`run`] through a node cache shared across runs: a node is reused when the parameters it read, the image it was
/// bound to and the fingerprints of the inputs it read are unchanged, so an edit re-runs only the nodes downstream of
/// what changed. `graph` identifies the compiled graph; `images` holds a content key per bound image (a node reading an
/// image without a key is never reused).
pub fn run_cached(g: &Sbam, inp: &Inputs, cache: &Mutex<NodeCache>, graph: u64, images: &HashMap<u32, u64>) -> Result<Arc<Image>, String> {
    let tick = cache.lock().map(|mut c| {
        c.tick += 1;
        c.tick
    });
    let out = run_with(g, inp, Some(Shared { cache, graph, images, tick: tick.unwrap_or(0) }));
    if let Ok(mut c) = cache.lock() {
        c.trim();
    }
    out
}

fn run_with(g: &Sbam, inp: &Inputs, shared: Option<Shared>) -> Result<Arc<Image>, String> {
    let last = g.nodes.len().checked_sub(1).ok_or("no nodes")?;
    // `$outputsize` (int2, log2) is the one parameter loaded with 0x0a42
    let mut vectors = HashMap::new();
    let log2 = Val::of(&[(inp.w.max(1) as f32).log2(), (inp.h.max(1) as f32).log2()]);
    for nd in &g.nodes {
        for pair in nd.words.windows(2) {
            if pair[0] >> 16 == 0x0a42 {
                vectors.insert(pair[1], log2);
            }
        }
    }
    let mut pending = vec![0u32; g.nodes.len()];
    for nd in &g.nodes {
        for i in node_inputs(nd) {
            if let Some(c) = pending.get_mut(i as usize) {
                *c += 1;
            }
        }
    }
    let n = g.nodes.len();
    let mut ev = Lazy {
        g,
        inp,
        memo: vec![None; n],
        stack: Vec::new(),
        vectors,
        child: std::time::Duration::ZERO,
        pending,
        shared,
        prints: vec![None; n],
        reads: Vec::new(),
        stats: (0, 0),
    };
    let out = ev.input(last as u32);
    if std::env::var_os("SHARD_TRACE_CHIMERA_CACHE").is_some() && ev.shared.is_some() {
        eprintln!("[chimera cache] {} nodes reused, {} run", ev.stats.0, ev.stats.1);
    }
    out
}

type NodeKey = (u64, u32, u32, usize);

/// Results of graph nodes kept across runs (see [`run_cached`]). The fingerprint of every evaluated node is kept; images
/// within a byte budget, dropping first those not used by the last run and cheapest to recompute per byte.
pub struct NodeCache {
    entries: HashMap<NodeKey, Vec<Entry>>,
    bytes: usize,
    budget: usize,
    tick: u64,
}

#[derive(Clone)]
struct Entry {
    reads: Vec<(u32, u32)>,
    image: u64,
    deps: Vec<(u32, u64)>,
    print: u64,
    img: Option<Arc<Image>>,
    cost: f64,
    used: u64,
}

/// Versions kept per node: undo and toggling a value back find earlier results.
const VERSIONS: usize = 8;

impl NodeCache {
    pub fn new(budget: usize) -> NodeCache {
        NodeCache { entries: HashMap::new(), bytes: 0, budget, tick: 0 }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    fn insert(&mut self, key: NodeKey, e: Entry) {
        let list = self.entries.entry(key).or_default();
        let mut freed = 0;
        if let Some(old) = list.iter().position(|x| x.print == e.print) {
            freed += list.remove(old).img.map_or(0, |i| bytes_of(&i));
        }
        if list.len() >= VERSIONS {
            let oldest = (0..list.len()).min_by_key(|i| list[*i].used).unwrap_or(0);
            freed += list.remove(oldest).img.map_or(0, |i| bytes_of(&i));
        }
        let added = e.img.as_ref().map_or(0, |i| bytes_of(i));
        list.push(e);
        self.bytes = self.bytes - freed + added;
    }

    fn trim(&mut self) {
        if self.bytes <= self.budget {
            return;
        }
        let tick = self.tick;
        let mut held: Vec<(bool, f64, NodeKey, u64)> = self
            .entries
            .iter()
            .flat_map(|(k, list)| list.iter().filter_map(move |e| e.img.as_ref().map(|i| (e.used == tick, e.cost / bytes_of(i).max(1) as f64, *k, e.print))))
            .collect();
        held.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        for (_, _, k, print) in held {
            if self.bytes <= self.budget {
                break;
            }
            if let Some(e) = self.entries.get_mut(&k).and_then(|l| l.iter_mut().find(|e| e.print == print)) {
                if let Some(i) = e.img.take() {
                    self.bytes -= bytes_of(&i);
                }
            }
        }
    }
}

fn bytes_of(i: &Image) -> usize {
    i.data.len() * 4
}

struct Shared<'a> {
    cache: &'a Mutex<NodeCache>,
    graph: u64,
    images: &'a HashMap<u32, u64>,
    tick: u64,
}

struct Lazy<'a> {
    g: &'a Sbam,
    inp: &'a Inputs<'a>,
    memo: Vec<Option<Arc<Image>>>,
    stack: Vec<usize>,
    vectors: HashMap<u32, Val>,
    /// Time spent in the inputs of the node being evaluated (`SHARD_GRAPH_TIME`).
    child: std::time::Duration,
    /// Per node: how many evaluated consumers still need its picture; it is dropped from the memo at zero.
    pending: Vec<u32>,
    shared: Option<Shared<'a>>,
    /// Per node, once known this run: its fingerprint (`Some(None)`: not reusable).
    prints: Vec<Option<Option<u64>>>,
    /// The inputs read by each node being evaluated, innermost last.
    reads: Vec<Vec<u32>>,
    stats: (usize, usize),
}

impl Lazy<'_> {
    fn key(&self, k: usize) -> Option<NodeKey> {
        self.shared.as_ref().map(|s| (s.graph, self.inp.w, self.inp.h, k))
    }

    fn param_bits(&self, uid: u32) -> u32 {
        self.inp.params.get(&uid).map_or(0x7fc0_dead, |v| v.to_bits())
    }

    /// Content key of the image an image-input node is bound to: 0 for none (its embedded bitmap or nothing), `None`
    /// when bound to an image without a key.
    fn image_key(&self, nd: &Node) -> Option<u64> {
        if !matches!(nd.class, 0x20 | 0x21) {
            return Some(0);
        }
        let uid = *nd.words.get(1)?;
        match self.inp.images.get(&uid) {
            None => Some(0),
            Some(_) => self.shared.as_ref()?.images.get(&uid).copied(),
        }
    }

    /// The node's fingerprint: from a stored version that still holds, else by running it.
    fn print(&mut self, k: usize) -> Result<Option<u64>, String> {
        if let Some(p) = self.prints.get(k).copied().flatten() {
            return Ok(p);
        }
        if self.lookup(k)?.is_none() {
            self.input(k as u32)?;
        }
        Ok(self.prints.get(k).copied().flatten().flatten())
    }

    /// A stored version of the node whose reads still hold: its image, if still kept.
    fn lookup(&mut self, k: usize) -> Result<Option<Option<Arc<Image>>>, String> {
        let Some(key) = self.key(k) else { return Ok(None) };
        let Some(image) = self.g.nodes.get(k).and_then(|nd| self.image_key(nd)) else { return Ok(None) };
        let candidates: Vec<Entry> = {
            let Some(s) = self.shared.as_ref() else { return Ok(None) };
            let Ok(c) = s.cache.lock() else { return Ok(None) };
            let Some(list) = c.entries.get(&key) else { return Ok(None) };
            let mut l: Vec<Entry> =
                list.iter().filter(|e| e.image == image && e.reads.iter().all(|(u, b)| self.param_bits(*u) == *b)).cloned().collect();
            l.sort_by_key(|e| std::cmp::Reverse(e.used));
            l
        };
        'next: for e in candidates {
            for (d, p) in &e.deps {
                if self.print(*d as usize)? != Some(*p) {
                    continue 'next;
                }
            }
            self.prints[k] = Some(Some(e.print));
            if let Some(s) = self.shared.as_ref() {
                if let Ok(mut c) = s.cache.lock() {
                    if let Some(x) = c.entries.get_mut(&key).and_then(|l| l.iter_mut().find(|x| x.print == e.print)) {
                        x.used = s.tick;
                    }
                }
            }
            return Ok(Some(e.img));
        }
        Ok(None)
    }

    fn release(&mut self, nd: &Node, k: usize) {
        // the inputs this node read are needed by one consumer less (switches leave the other branch's counts up,
        // which only keeps those pictures)
        for i in node_inputs(nd) {
            let i = i as usize;
            if let Some(c) = self.pending.get_mut(i) {
                *c = c.saturating_sub(1);
                if *c == 0 && i != k {
                    if let Some(m) = self.memo.get_mut(i) {
                        *m = None;
                    }
                }
            }
        }
    }

    fn input(&mut self, idx: u32) -> Result<Arc<Image>, String> {
        let k = idx as usize;
        if let Some(r) = self.reads.last_mut() {
            r.push(idx);
        }
        if let Some(Some(v)) = self.memo.get(k) {
            return Ok(v.clone());
        }
        let nd = self.g.nodes.get(k).ok_or_else(|| format!("no node {k}"))?;
        if self.stack.contains(&k) {
            return Err(format!("cycle at node {k}"));
        }
        let outer_reads = std::mem::take(&mut self.reads);
        let hit = self.lookup(k);
        self.reads = outer_reads;
        if let Some(Some(img)) = hit? {
            self.stats.0 += 1;
            self.release(nd, k);
            self.memo[k] = Some(img.clone());
            return Ok(img);
        }
        self.stats.1 += 1;
        self.stack.push(k);
        self.reads.push(Vec::new());
        let t0 = std::time::Instant::now();
        let outer = std::mem::replace(&mut self.child, std::time::Duration::ZERO);
        let (r, params) = shard_formats::sbam::record_reads(|| {
            eval_node(self.g, nd, self, self.inp).map_err(|e| {
                if e.starts_with("node ") {
                    e
                } else {
                    format!("node {k} (class {:#04x}): {e}", nd.class)
                }
            })
        });
        let deps = self.reads.pop().unwrap_or_default();
        self.stack.pop();
        let mut img = r?.ok_or_else(|| format!("node {k} has no image"))?;
        let total = t0.elapsed();
        let own = total.saturating_sub(self.child);
        if std::env::var_os("SHARD_GRAPH_TIME").is_some() {
            eprintln!("[graph time] class {:#04x} {}x{} {:?}", nd.class, img.w, img.h, own);
        }
        self.child = outer + total;
        self.release(nd, k);
        if let Some(q) = std::env::var("SHARD_GRAPH_Q").ok().and_then(|v| v.parse::<f32>().ok()) {
            Arc::make_mut(&mut img).data.iter_mut().for_each(|x| *x = (*x * q).round() / q);
        }
        let v = img;
        if std::env::var_os("SHARD_GRAPH_TRACE").is_some() {
            let mean = v.data.iter().sum::<f32>() / v.data.len().max(1) as f32;
            let (lo, hi) = v.data.iter().fold((f32::MAX, f32::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
            eprintln!("[graph] node {k} class {:#04x} flags {:#x} {}x{} n={} mean {mean:.4} range {lo:.3}..{hi:.3}", nd.class, nd.words.get(1).copied().unwrap_or(0), v.w, v.h, v.n);
        }
        self.memo[k] = Some(v.clone());
        self.store(k, nd, params, deps, own, &v);
        Ok(v)
    }

    fn store(&mut self, k: usize, nd: &Node, params: Vec<u32>, mut deps: Vec<u32>, own: std::time::Duration, img: &Arc<Image>) {
        let Some(key) = self.key(k) else { return };
        deps.sort_unstable();
        deps.dedup();
        let dep_prints: Option<Vec<(u32, u64)>> =
            deps.iter().map(|d| self.prints.get(*d as usize).copied().flatten().flatten().map(|p| (*d, p))).collect();
        let (Some(image), Some(dep_prints)) = (self.image_key(nd), dep_prints) else {
            self.prints[k] = Some(None);
            return;
        };
        let reads: Vec<(u32, u32)> = params.iter().map(|u| (*u, self.param_bits(*u))).collect();
        let mut h = std::hash::DefaultHasher::new();
        std::hash::Hash::hash(&(key, &reads, image, &dep_prints), &mut h);
        let print = std::hash::Hasher::finish(&h);
        self.prints[k] = Some(Some(print));
        let Some(s) = self.shared.as_ref() else { return };
        let e = Entry { reads, image, deps: dep_prints, print, img: Some(img.clone()), cost: own.as_secs_f64(), used: s.tick };
        if let Ok(mut c) = s.cache.lock() {
            c.insert(key, e);
        }
    }
}

/// The node's resolution: byte 1 of its type word holds log2 offsets (8 = the graph's size) for width and height.
/// The node's output size: its size function (`$outputsize` arithmetic in log2) when it has one, else the relative
/// size in byte 1 of its type word (nibbles: log2 of width and height relative to the graph, 8 = same).
fn node_size(g: &Sbam, nd: &Node, inp: &Inputs, vectors: &HashMap<u32, Val>) -> (u32, u32) {
    let t = nd.words[0];
    let rel = |nib: u32| -> i32 { nib as i32 - 8 };
    let sz = |base: u32, r: i32| -> u32 { if r >= 0 { base << r } else { (base >> (-r)).max(1) } };
    let hint = (sz(inp.w, rel((t >> 12) & 0xF)).min(1 << 13), sz(inp.h, rel((t >> 8) & 0xF)).min(1 << 13));
    if has_size_word(nd) == 1 {
        if let Some(start) = size_function(g, nd) {
            let ctx = Context { vectors: vectors.clone(), size: (inp.w, inp.h) };
            if let Ok((v, _)) = eval_in(g.words_at(start), &inp.params, &ctx) {
                if v.n >= 2 {
                    let p = |x: f32| -> u32 { 1u32 << (x.round().clamp(0.0, 13.0) as u32) };
                    return (p(v.c[0]), p(v.c[1]));
                }
            }
        }
    }
    hint
}

/// File offsets of the blocks inside the node its words point at (its functions): one ends where the next starts.
fn node_blocks(nd: &Node) -> Vec<usize> {
    let (lo, hi) = (nd.offset, nd.offset + 4 * nd.words.len());
    nd.words.iter().skip(2).map(|o| NODE_BASE + *o as usize).filter(|a| *a > lo && *a < hi && (a - lo) % 4 == 0).collect()
}

/// File offset of the node's size function: the word of the node that points at a `$outputsize` load.
fn size_function(g: &Sbam, nd: &Node) -> Option<usize> {
    nd.words.iter().skip(2).map(|o| NODE_BASE + *o as usize).find(|at| g.words_at(*at).first().is_some_and(|w| w >> 16 == 0x0a42))
}

/// The slots of a node whose flags hold 2 bits per parameter (00 default, 01 inline constant, 10 function);
/// constants follow the offset words in order, functions are reached by their offsets.
fn slots(nd: &Node, flags: u32, count: usize, first: usize) -> Result<(Vec<Slot>, usize), String> {
    // the parameters follow in order, each an inline constant or a function offset
    let kinds: Vec<u32> = (0..count).map(|i| (flags >> (2 * i)) & 3).collect();
    let mut at = first;
    let mut raw = Vec::with_capacity(count);
    for k in &kinds {
        raw.push(match k {
            0 => None,
            1 | 2 => {
                let x = *nd.words.get(at).ok_or("truncated parameters")?;
                at += 1;
                Some(x)
            }
            _ => return Err(format!("parameter kind 3 in flags {flags:#x}")),
        });
    }
    let out = kinds
        .iter()
        .zip(raw)
        .map(|(k, x)| match (k, x) {
            (1, Some(v)) => Slot::Const(f32::from_bits(v)),
            (2, Some(o)) => Slot::Func(NODE_BASE + o as usize),
            _ => Slot::Default,
        })
        .collect();
    Ok((out, at))
}

fn value(g: &Sbam, s: Slot, default: f32, p: &Params, ctx: &Context) -> Result<f32, String> {
    Ok(match s {
        Slot::Default => default,
        Slot::Const(v) => v,
        Slot::Func(o) => eval_in(g.words_at(o), p, ctx)?.0.c[0],
    })
}

fn eval_node(g: &Sbam, nd: &Node, ev: &mut Lazy, inp: &Inputs) -> Result<Option<Arc<Image>>, String> {
    let w = |i: usize| nd.words.get(i).copied().ok_or_else(|| format!("truncated at word {i}"));
    let (cw, ch) = node_size(g, nd, inp, &ev.vectors);
    let ctx = Context { vectors: ev.vectors.clone(), size: (cw, ch) };
    let bound = |start: usize| -> &[u32] { g.words_at(start) };
    match nd.class {
        // image input: [type][uid]
        0x20 | 0x21 => {
            let uid = w(1)?;
            Ok(match inp.images.get(&uid) {
                Some(img) => Some(Arc::new(fit(&source(img, cw, ch), nd.class & 1 == 1))),
                None => embedded(g, uid).map(|img| Arc::new(fit(&source(&img, cw, ch), nd.class & 1 == 1))),
            })
        }
        // uniform colour: [type][grey | rgba]
        // a node without its value word has the default colour (black; to be measured)
        0x0c => {
            let k = 1 + has_size_word(nd);
            let v = nd.words.get(k).filter(|x| **x >> 16 != 0x0a42).map_or(0.0, |x| f32::from_bits(*x));
            Ok(Some(Arc::new(Image::filled(cw, ch, &[v]))))
        }
        0x0d => {
            let k = 1 + has_size_word(nd);
            let c = |j: usize| nd.words.get(k + j).filter(|x| **x >> 16 != 0x0a42).map_or(0.0, |x| f32::from_bits(*x));
            Ok(Some(Arc::new(Image::filled(cw, ch, &[c(0), c(1), c(2)]))))
        }
        // levels: [type][flags][input][output-size offset][function offsets...][constants...]
        0x1e | 0x1f => {
            let src = &*resize(&ev.input(w(2)?)?, cw, ch);
            let (s, _) = slots(nd, w(1)?, 5, 3 + has_size_word(nd) + extra_word(nd))?;
            let v = |i: usize, d: f32| value(g, s[i], d, &inp.params, &ctx);
            // the parameters are clamped to 0..1 (`light` n10 computes an output high of 1.225 and gets 1)
            let c = |x: f32| x.clamp(0.0, 1.0);
            let (ilo, ihi, mid, olo, ohi) = (c(v(0, 0.0)?), c(v(1, 1.0)?), c(v(2, 0.5)?), c(v(3, 0.0)?), c(v(4, 1.0)?));
            // mid-tone: t^k, k = 1 + 16 (m - 0.5) above 0.5 and its reciprocal below (gamma 1/9..9); exact against the
            // external renderer (MAE 0.001 of 255 at m 0.1..0.9, through `mg_mask_editor`'s world-space branch)
            let k = if mid >= 0.5 { 1.0 + 16.0 * (mid - 0.5) } else { 1.0 / (1.0 + 16.0 * (0.5 - mid)) };
            let span = if (ihi - ilo).abs() < 1e-9 { 1e-9 } else { ihi - ilo };
            let mut out = src.clone();
            crate::procedural::par_rows(&mut out.data, cw as usize * src.n, |_, row| {
                for x in row.iter_mut() {
                    *x = olo + (ohi - olo) * ((*x - ilo) / span).clamp(0.0, 1.0).powf(k);
                }
            });
            Ok(Some(Arc::new(out)))
        }
        // sharpen: [type][input][output-size offset][intensity function offset] (version-dependent: the input
        // index is the first small word)
        0x1a | 0x1b => {
            let src = &*resize(&ev.input(w(1)?)?, cw, ch);
            let k = match nd.words.iter().position(|x| *x == 0x0902_0001 || (*x >> 16) == 0x0902) {
                Some(at) => eval_in(bound(nd.offset + 4 * at), &inp.params, &ctx)?.0.c[0],
                None => 1.0,
            };
            Ok(Some(Arc::new(sharpen(src, k))))
        }
        // directional blur: [type][flags: intensity, angle (turns)][input][output-size offset][...]; a box 8 x
        // intensity texels long at 1024 (impulse responses, docs/SBAM.md)
        0x16 | 0x17 => {
            let src = &*resize(&ev.input(w(2)?)?, cw, ch);
            let (s, _) = slots(nd, w(1)?, 2, 3 + has_size_word(nd) + extra_word(nd))?;
            let intensity = value(g, s[0], 0.0, &inp.params, &ctx)?;
            let turns = value(g, s[1], 0.0, &inp.params, &ctx)?;
            if std::env::var_os("SHARD_GRAPH_TRACE").is_some() {
                eprintln!("[blur] {}x{} intensity {intensity} turns {turns} length {}", src.w, src.h, intensity * 8.0 * src.w as f32 / 1024.0);
            }
            Ok(Some(Arc::new(directional_blur(src, intensity * 8.0 * src.w as f32 / 1024.0, turns))))
        }
        // blur: [type: top byte 0x13][input][size word][intensity]; a box over [-I, I] texels per axis (end texels
        // half), I = intensity * size / 256 (measured by probing `mg_dirt` n851 on white noise: intensity 1 is
        // [1 2 1] / 4 per axis, 2 [1 2 2 2 1] / 8, 0.5 none)
        0x14 | 0x15 => {
            // intensity kind in bits 28-29 of the type: 1 constant (`0x13` / `0x1b`, after the aspect word when bit 27
            // is set), 2 function (`0x28` / `0x2b`, after the aspect word)
            let src = resize(&ev.input(w(1)?)?, cw, ch);
            let intensity = match (nd.words[0] >> 28) & 3 {
                1 if nd.words[0] >> 24 & 0x04 == 0 => f32::from_bits(w(2 + has_size_word(nd) + extra_word(nd))?),
                2 => eval_in(g.words_at(NODE_BASE + w(3 + has_size_word(nd))? as usize), &inp.params, &ctx)?.0.c[0],
                _ => return Err(format!("blur form {:#x}", nd.words[0] >> 24)),
            };
            if intensity * cw as f32 / 256.0 <= 0.5 {
                return Ok(Some(src));
            }
            Ok(Some(Arc::new(box_blur(&src, intensity))))
        }
        // directional warp: [type][flags: 2 bits per parameter from bit 1, 1 constant, 2 function][image][gradient]
        // [size word][intensity][angle in turns]
        0x18 | 0x19 => {
            let src = resize(&ev.input(w(2)?)?, cw, ch);
            let grad = resize(&ev.input(w(3)?)?, cw, ch);
            let flags = w(1)? >> 1;
            let mut at = 4 + has_size_word(nd);
            let mut p = [0.0f32; 2];
            for (k, v) in p.iter_mut().enumerate() {
                *v = match (flags >> (2 * k)) & 3 {
                    1 => f32::from_bits(w(at)?),
                    2 => eval_in(g.words_at(NODE_BASE + w(at)? as usize), &inp.params, &ctx)?.0.c[0],
                    _ => {
                        continue;
                    }
                };
                at += 1;
            }
            Ok(Some(Arc::new(directional_warp(&src, &grad, p[0], p[1]))))
        }
        // warp: [type: intensity kind in bits 29-30, 1 constant, 2 function][image][gradient][size word][intensity]
        0x0e | 0x0f => {
            let src = resize(&ev.input(w(1)?)?, cw, ch);
            let grad = resize(&ev.input(w(2)?)?, cw, ch);
            let at = 3 + has_size_word(nd);
            let intensity = match (nd.words[0] >> 29) & 3 {
                1 => f32::from_bits(w(at)?),
                2 => eval_in(g.words_at(NODE_BASE + w(at)? as usize), &inp.params, &ctx)?.0.c[0],
                _ => 1.0,
            };
            Ok(Some(Arc::new(warp(&src, &grad, intensity))))
        }
        // normal from height: [type][flags][input][size word][aspect function][intensity]
        0x25 => {
            let src = resize(&ev.input(w(2)?)?, cw, ch);
            let (s, _) = slots(nd, w(1)?, 1, 3 + has_size_word(nd) + extra_word(nd))?;
            let intensity = value(g, s[0], 1.0, &inp.params, &ctx)?;
            Ok(Some(Arc::new(normal_from_height(&src, intensity))))
        }
        // blend: [type][flags: mode in the low nibble, opacity kind in bits 4-5][background][foreground][...]
        0x02 | 0x03 => {
            let flags = w(1)?;
            // the output-size word is there when bit 16 of the type is set
            let at = 4 + has_size_word(nd);
            let op_kind = (flags >> 4) & 3;
            let mut mask: Option<Arc<Image>> = None;
            let opacity = match op_kind {
                0 => 1.0,
                1 => f32::from_bits(w(at)?),
                2 => {
                    eval_in(bound(NODE_BASE + w(at)? as usize), &inp.params, &ctx)?.0.c[0]
                }
                _ => {
                    mask = Some(resize(&ev.input(w(at)?)?, cw, ch));
                    1.0
                }
            };
            let mode = flags & 0xF;
            if std::env::var_os("SHARD_GRAPH_TRACE").is_some() && op_kind == 2 {
                eprintln!("[switch] opacity function {opacity} bg {} fg {}", w(2)?, w(3)?);
            }
            if mode == 7 && mask.is_none() && (opacity == 0.0 || opacity == 1.0) {
                // switch: only the picked input is evaluated; between 0 and 1 it blends like copy (measured on
                // `mg_ambient_occlusion` n68, opacity 0.125: MAE 0.001)
                let pick = if opacity >= 0.5 { w(3)? } else { w(2)? };
                return Ok(Some(resize(&ev.input(pick)?, cw, ch)));
            }
            let (bg, fg) = (resize(&ev.input(w(2)?)?, cw, ch), resize(&ev.input(w(3)?)?, cw, ch));
            let n = bg.n.max(fg.n);
            let fg = if fg.n == n { fg } else { Arc::new(widen(&fg, n)) };
            let mut out = if bg.n == n { (*bg).clone() } else { widen(&bg, n) };
            if !(1..=10).contains(&mode) && mode != 0 {
                return Err(format!("blend mode {mode} not measured yet"));
            }
            let (fgd, maskd): (&[f32], Option<(&[f32], usize)>) = (&fg.data, mask.as_ref().map(|m| (m.data.as_slice(), m.n)));
            crate::procedural::par_rows(&mut out.data, cw as usize * n, |y, row| {
                let base = y * cw as usize * n;
                for (j, o) in row.iter_mut().enumerate() {
                    let i = base + j;
                    let (b, f) = (*o, &fgd[i]);
                    let a = match maskd {
                        Some((m, mn)) => m[(i / n) * mn] * opacity,
                        None => opacity,
                    };
                let r = match mode {
                    0 | 7 => *f,
                    1 => b + f,
                    2 => b - f,
                    3 => b * f,
                    4 => b + 2.0 * f - 1.0,
                    5 => b.max(*f),
                    6 => b.min(*f),
                    8 => {
                        if *f > 0.0 {
                            b / f
                        } else {
                            1.0
                        }
                    }
                    9 => {
                        if b < 0.5 {
                            2.0 * b * f
                        } else {
                            1.0 - 2.0 * (1.0 - b) * (1.0 - f)
                        }
                    }
                    10 => 1.0 - (1.0 - b) * (1.0 - f),
                    _ => b,
                };
                *o = (b + (r - b) * a).clamp(0.0, 1.0);
                }
            });
            Ok(Some(Arc::new(out)))
        }
        // grayscale conversion: [type][input][output-size word if bit 16][weights r g b a] (luminance 0.299 0.587
        // 0.114, or one channel picked); the alpha of our pictures is 1
        0x06 => {
            let src = resize(&ev.input(w(1)?)?, cw, ch);
            let k = 2 + has_size_word(nd);
            // without weights: the node's defaults (to be measured)
            let wt: Vec<f32> = if nd.words.get(k).is_some_and(|x| *x >> 16 == 0x0a42) || nd.words.len() < k + 4 {
                vec![0.33, 0.33, 0.33, 0.0]
            } else {
                (0..4).map(|j| w(k + j).map(f32::from_bits)).collect::<Result<_, _>>()?
            };
            let n = src.n;
            let data = src
                .data
                .chunks_exact(n)
                .map(|px| {
                    let c = |j: usize| if n >= 3 { px[j] } else { px[0] };
                    let alpha = if n >= 4 { px[3] } else { 1.0 };
                    (c(0) * wt[0] + c(1) * wt[1] + c(2) * wt[2] + alpha * wt[3]).clamp(0.0, 1.0)
                })
                .collect();
            Ok(Some(Arc::new(Image { w: cw, h: ch, n: 1, data })))
        }
        // channel shuffle: [type][map: one byte per output channel, 0-3 from the first input, 4-7 from the second]
        // [first][second][output-size word if bit 16]
        0x07 => {
            let map = w(1)?;
            let (a, b) = (resize(&ev.input(w(2)?)?, cw, ch), resize(&ev.input(w(3)?)?, cw, ch));
            let pick = |img: &Image, i: usize, c: u32| -> f32 {
                match c {
                    3 => 1.0,
                    _ if img.n >= 3 => img.data[i * img.n + c as usize],
                    _ => img.data[i * img.n],
                }
            };
            let mut data = Vec::with_capacity((cw * ch) as usize * 3);
            for i in 0..(cw * ch) as usize {
                for k in 0..3 {
                    let sel = (map >> (8 * k)) & 0xff;
                    data.push(if sel < 4 { pick(&a, i, sel) } else { pick(&b, i, sel - 4) });
                }
            }
            Ok(Some(Arc::new(Image { w: cw, h: ch, n: 3, data })))
        }
        // pixel processor: [type][number of inputs][inputs...][output-size word if bit 16][function offsets...]; the
        // function runs once per pixel with the pixel position and samples of the inputs (bilinear, wrapping)
        0x28 | 0x29 => {
            let count = w(1)? as usize;
            if count > 16 {
                return Err(format!("pixel processor with {count} inputs"));
            }
            let inputs: Vec<Arc<Image>> = (0..count).map(|k| ev.input(w(2 + k)?)).collect::<Result<_, _>>()?;
            let size_fn = size_function(g, nd);
            let start = node_blocks(nd).into_iter().filter(|b| Some(*b) != size_fn).min().ok_or("pixel processor without a function")?;
            let prog = shard_formats::sbam::compile(bound(start), &inp.params, &ctx)?;
            // the size function runs first and may set variables the pixel function reads (texel size...)
            let mut init_vars: Vec<f32> = Vec::new();
            if let Some(sf) = size_fn {
                let sp = shard_formats::sbam::compile(g.words_at(sf), &inp.params, &ctx)?;
                sp.run_with(None, &mut Vec::new(), &mut init_vars)?;
            }
            let colour = nd.class & 1 == 1;
            // colour results keep their alpha (`bevel_smooth` reads a pixel processor's alpha through a grayscale node)
            let n = if colour { 4 } else { 1 };
            let mut data = vec![0.0f32; (cw * ch) as usize * n];
            let refs: Vec<&Image> = inputs.iter().map(|i| &**i).collect();
            let err = std::sync::Mutex::new(None);
            crate::procedural::par_rows(&mut data, cw as usize * n, |y, row| {
                let mut vals = Vec::with_capacity(prog.ins.len());
                let mut vars = init_vars.clone();
                let sample = |k: usize, u: f32, v: f32, filter: u32| -> Val {
                    // nearest: the texel under the point, read at its centre
                    let (u, v) = match (filter, refs.get(k)) {
                        (0, Some(img)) => (
                            ((u.rem_euclid(1.0) * img.w as f32).floor() + 0.5) / img.w as f32,
                            ((v.rem_euclid(1.0) * img.h as f32).floor() + 0.5) / img.h as f32,
                        ),
                        _ => (u, v),
                    };
                    match refs.get(k) {
                        Some(img) if img.n >= 3 => Val::of(&[
                            crate::sample(img, u, v, 0, img.n),
                            crate::sample(img, u, v, 1, img.n),
                            crate::sample(img, u, v, 2, img.n),
                            if img.n >= 4 { crate::sample(img, u, v, 3, img.n) } else { 1.0 },
                        ]),
                        Some(img) => Val::scalar(crate::sample(img, u, v, 0, 1)),
                        None => Val::scalar(0.0),
                    }
                };
                for x in 0..cw as usize {
                    let px = shard_formats::sbam::Pixel { pos: ((x as f32 + 0.5) / cw as f32, (y as f32 + 0.5) / ch as f32), sample: &sample };
                    vars.clear();
                    vars.extend_from_slice(&init_vars);
                    match prog.run_with(Some(&px), &mut vals, &mut vars) {
                        Ok(v) => {
                            // pictures hold 0..1: the external renderer clips a pixel processor's result (measured
                            // through `hsl_perceptive`'s saturation, which blends past it)
                            for c in 0..n {
                                row[x * n + c] = v.get(c).clamp(0.0, 1.0);
                            }
                        }
                        Err(e) => {
                            *err.lock().unwrap() = Some(e);
                            return;
                        }
                    }
                }
            });
            if let Some(e) = err.into_inner().unwrap() {
                return Err(e);
            }
            Ok(Some(Arc::new(Image { w: cw, h: ch, n, data })))
        }
        // HSL adjustment: [type: parameter kinds in the top byte, 2 bits each for hue, saturation, lightness][input]
        // [output-size word][parameters]. Read so far: hue 0.5 (neutral), saturation 0.5 (neutral) or 0 (grey at the
        // HSL lightness (max + min) / 2), lightness 0.5 (neutral).
        0x1c | 0x1d => {
            let src = resize(&ev.input(w(1)?)?, cw, ch);
            let (sl, _) = slots(nd, nd.words[0] >> 24, 3, 2 + has_size_word(nd))?;
            let v = |i: usize| value(g, sl[i], 0.5, &inp.params, &ctx);
            let (hue, sat, lum) = (v(0)?, v(1)?, v(2)?);
            if (hue - 0.5).abs() > 1e-6 || (lum - 0.5).abs() > 1e-6 || ((sat - 0.5).abs() > 1e-6 && sat != 0.0) {
                return Err(format!("HSL adjustment {hue} {sat} {lum} not measured yet"));
            }
            if sat != 0.0 || src.n < 3 {
                return Ok(Some(src));
            }
            let data = src
                .data
                .chunks_exact(src.n)
                .flat_map(|p| {
                    let l = 0.5 * (p[0].max(p[1]).max(p[2]) + p[0].min(p[1]).min(p[2]));
                    [l, l, l]
                })
                .collect();
            Ok(Some(Arc::new(Image { w: cw, h: ch, n: 3, data })))
        }
        // 2D transformation and resampling: [type][flags][input][output-size word if bit 16][matrix (flags 0x40)]
        // [offset (flags 0x02000000)]; the low five flag bits are the mipmap level (0x1f automatic). Matrix and offset
        // given by functions (flags 0x80, 0x04000000) are not read yet.
        0x04 | 0x05 => {
            let flags = w(1)?;
            let src = ev.input(w(2)?)?;
            let mut k = 3 + has_size_word(nd);
            let mut m = [1.0f32, 0.0, 0.0, 1.0];
            let mut off = [0.0f32; 2];
            let mut funcs: Vec<(bool, usize)> = Vec::new();
            if flags & 0x80 != 0 {
                funcs.push((true, NODE_BASE + w(k)? as usize));
                k += 1;
            }
            if flags & 0x0400_0000 != 0 {
                funcs.push((false, NODE_BASE + w(k)? as usize));
                k += 1;
            }
            for (is_matrix, start) in &funcs {
                let v = eval_in(g.words_at(*start), &inp.params, &ctx)?.0;
                if *is_matrix {
                    m = [v.c[0], v.c[1], v.c[2], v.c[3]];
                } else {
                    off = [v.c[0], v.c[1]];
                }
            }
            if flags & 0x40 != 0 {
                for v in m.iter_mut() {
                    *v = f32::from_bits(w(k)?);
                    k += 1;
                }
            }
            if flags & 0x0200_0000 != 0 {
                for v in off.iter_mut() {
                    *v = f32::from_bits(w(k)?);
                    k += 1;
                }
            }
            if std::env::var_os("SHARD_GRAPH_TRACE").is_some() {
                eprintln!("[transform] flags {flags:#x} in {}x{} -> {cw}x{ch} m {m:?} off {off:?}", src.w, src.h);
            }
            // the low 5 bits pick the mip level: 0x1f from the matrix scale, below that that very level
            let level = (flags & 0x1f != 0x1f).then_some(flags & 0x1f);
            Ok(Some(transform(&src, cw, ch, m, off, level)))
        }
        c => Err(format!("node class {c:#04x} not implemented")),
    }
    .map(|v| {
        let _ = OUTPUT_SIZE;
        v
    })
}

/// Mean of samples spread evenly along a segment of `length` texels at `turns` of a full turn, bilinear,
/// wrapping.
/// Blur along `turns` (y down) over `length` texels, as measured on impulses (docs/SBAM.md). Along an axis: a box,
/// each texel weighing the part of `[-length / 2, length / 2]` it covers (the identity below one texel). On a
/// diagonal: the same box along the major axis with half-length `0.5 + (length / 2 - 0.5) x |major component|`, one
/// texel per step, and past two texels a `[1/4 1/2 1/4]` along the major axis. Other angles integrate along the line
/// with bilinear samples (not exact yet).
fn directional_blur(src: &Image, length: f32, turns: f32) -> Image {
    if length <= 1.0 {
        return src.clone();
    }
    let quarter = (turns * 4.0).rem_euclid(4.0);
    let eighth = (turns * 8.0).rem_euclid(8.0);
    if (quarter - quarter.round()).abs() < 1e-4 {
        let horizontal = quarter.round() as i64 % 2 == 0;
        return if horizontal { box_rows(src, length / 2.0, length) } else { box_lines(src, 0, length / 2.0, length) };
    }
    if (eighth - eighth.round()).abs() < 1e-4 && src.w == src.h {
        // the major axis of a 45-degree direction is x at 1/8 and 5/8 of a turn, y at 3/8 and 7/8 (measured at the
        // ends of the kernel): one texel per step along the diagonal, then [1/4 1/2 1/4] along that axis past 2 texels
        let slope: i64 = if eighth.round() as i64 % 4 == 1 { 1 } else { -1 };
        let half = 0.5 + (length / 2.0 - 0.5) * std::f32::consts::FRAC_1_SQRT_2;
        let out = box_lines(src, slope, half, 2.0 * half);
        if length <= 2.0 {
            return out;
        }
        return if slope == 1 { tent_rows(&out) } else { tent_columns(&out) };
    }
    line_blur(src, length, turns)
}

/// The normal of a height map, `0.5 + 0.5 * normalize(-dh/dx, -dh/dy, 1)` with central differences and the slope
/// scaled by `intensity * size / 256` (measured through `mg_curvature`'s micro details); wrapping.
fn normal_from_height(src: &Image, intensity: f32) -> Image {
    let (w, h, n) = (src.w as usize, src.h as usize, src.n);
    let at = |x: i64, y: i64| src.data[((y.rem_euclid(h as i64) as usize) * w + x.rem_euclid(w as i64) as usize) * n];
    let scale = intensity * w as f32 / 512.0;
    let mut data = vec![0.0f32; w * h * 3];
    crate::procedural::par_rows(&mut data, w * 3, |y, row| {
        let y = y as i64;
        for x in 0..w as i64 {
            let v = [(at(x - 1, y) - at(x + 1, y)) * scale, (at(x, y - 1) - at(x, y + 1)) * scale, 1.0];
            let l = (v[0] * v[0] + v[1] * v[1] + 1.0).sqrt();
            for c in 0..3 {
                row[x as usize * 3 + c] = v[c] / l * 0.5 + 0.5;
            }
        }
    });
    Image { w: src.w, h: src.h, n: 3, data }
}

/// The atomic directional warp: `out(p) = src(p + intensity · G(p) / 256 · (cos a, sin a))` in UV at any size, `a` in
/// turns (measured by probing the `warp` graph's node at angles 0 / 0.125 / 0.3 and at 256 / 512: MAE 0.002-0.005).
fn directional_warp(src: &Image, grad: &Image, intensity: f32, turns: f32) -> Image {
    let (w, h, n, gn) = (src.w as usize, src.h as usize, src.n, grad.n);
    let a = turns * std::f32::consts::TAU;
    let (dx, dy) = (a.cos() * intensity / 256.0, a.sin() * intensity / 256.0);
    let mut data = vec![0.0f32; w * h * n];
    crate::procedural::par_rows(&mut data, w * n, |y, row| {
        for x in 0..w {
            let g = grad.data[(y * w + x) * gn];
            let (u, v) = ((x as f32 + 0.5) / w as f32 + g * dx, (y as f32 + 0.5) / h as f32 + g * dy);
            for c in 0..n {
                row[x * n + c] = crate::sample(src, u, v, c, n);
            }
        }
    });
    Image { w: src.w, h: src.h, n, data }
}

/// The atomic warp:/// The atomic warp: `out(p) = src(p + intensity · size / 256 · (G(p) - G(p - 1 texel)))` per axis in UV, a backward
/// difference of the gradient input (measured by probing the `warp` graph's node: central differences 1.2, forward 2.4,
/// backward 0.001 of 255; the size factor checked at 512), bilinear and wrapping.
fn warp(src: &Image, grad: &Image, intensity: f32) -> Image {
    let (w, h, n, gn) = (src.w as usize, src.h as usize, src.n, grad.n);
    let at = |x: i64, y: i64| grad.data[((y.rem_euclid(h as i64) as usize) * w + x.rem_euclid(w as i64) as usize) * gn];
    let (kx, ky) = (intensity * w as f32 / 256.0, intensity * h as f32 / 256.0);
    let mut data = vec![0.0f32; w * h * n];
    crate::procedural::par_rows(&mut data, w * n, |y, row| {
        let y = y as i64;
        for x in 0..w as i64 {
            let g = at(x, y);
            let (u, v) = ((x as f32 + 0.5) / w as f32 + kx * (g - at(x - 1, y)), (y as f32 + 0.5) / h as f32 + ky * (g - at(x, y - 1)));
            for c in 0..n {
                row[x as usize * n + c] = crate::sample(src, u, v, c, n);
            }
        }
    });
    Image { w: src.w, h: src.h, n, data }
}

/// The atomic blur:/// The atomic blur: a box over `[-I, I]` texels on each axis, `I = intensity * size / 256`.
fn box_blur(src: &Image, intensity: f32) -> Image {
    let (hx, hy) = (intensity * src.w as f32 / 256.0, intensity * src.h as f32 / 256.0);
    box_lines(&box_rows(src, hx, 2.0 * hx), 0, hy, 2.0 * hy)
}

/// Each row through a box of half-length `half` (each texel weighs the part of `[-half, half]` it covers), divided by
/// `norm`; wrapping. Running sums: the cost does not grow with the length.
fn box_rows(src: &Image, half: f32, norm: f32) -> Image {
    let (w, n) = (src.w as usize, src.n);
    let m = (half - 0.5 + 1e-6).floor().max(0.0) as usize;
    let edge = ((half - (m as f32 + 0.5)) / norm).max(0.0);
    let inner = 1.0 / norm;
    let reach = m + 1;
    let mut out = src.clone();
    crate::procedural::par_rows(&mut out.data, w * n, |y, row| {
        let line = &src.data[y * w * n..(y + 1) * w * n];
        let mut ext = vec![0.0f32; w + 2 * reach];
        for c in 0..n {
            for (i, e) in ext.iter_mut().enumerate() {
                *e = line[((i + w * (reach / w + 1) - reach) % w) * n + c];
            }
            // window [x + 1, x + 2m + 1] of the extended row is texels x - m ..= x + m
            let mut sum: f64 = ext[1..2 * m + 2].iter().map(|v| *v as f64).sum();
            for x in 0..w {
                row[x * n + c] = sum as f32 * inner + (ext[x] + ext[x + 2 * reach]) * edge;
                sum += ext[x + 2 * m + 2] as f64 - ext[x + 1] as f64;
            }
        }
    });
    out
}

/// A box along the direction (dx, 1), dx in -1..=1 (vertical, or a diagonal one texel per row), half-length `half`
/// in rows, divided by `norm`; wrapping. A running sum per line, updated row by row; bands of rows in parallel.
fn box_lines(src: &Image, dx: i64, half: f32, norm: f32) -> Image {
    use rayon::prelude::*;
    let (w, h, n) = (src.w as usize, src.h as usize, src.n);
    let m = (half - 0.5 + 1e-6).floor().max(0.0) as i64;
    let edge = ((half - (m as f32 + 0.5)) / norm).max(0.0);
    let inner = 1.0 / norm;
    let (wi, hi) = (w as i64, h as i64);
    let row_len = w * n;
    // line `u` crosses row `j` at column (u + dx * j) mod w: the row read from that rotation on
    let rot = |j: i64| -> (&[f32], usize) {
        let y = j.rem_euclid(hi) as usize;
        (&src.data[y * row_len..(y + 1) * row_len], (dx * j).rem_euclid(wi) as usize)
    };
    let mut out = vec![0.0f32; w * h * n];
    let band = h.div_ceil(rayon::current_num_threads().max(1) * 2).max(16);
    out.par_chunks_mut(band * row_len).enumerate().for_each(|(bi, chunk)| {
        let y0 = (bi * band) as i64;
        let rows = chunk.len() / row_len;
        let mut acc = vec![0.0f32; row_len];
        // adds `sign` times row j, read along the lines, into acc
        let add = |acc: &mut [f32], j: i64, sign: f32| {
            let (row, r) = rot(j);
            let split = (w - r) * n;
            for (a, v) in acc[..split].iter_mut().zip(&row[r * n..]) {
                *a += sign * v;
            }
            for (a, v) in acc[split..].iter_mut().zip(&row[..r * n]) {
                *a += sign * v;
            }
        };
        for j in y0 - m..=y0 + m {
            add(&mut acc, j, 1.0);
        }
        let mut lo = vec![0.0f32; row_len];
        let mut hi_row = vec![0.0f32; row_len];
        for r in 0..rows {
            let y = y0 + r as i64;
            lo.iter_mut().for_each(|v| *v = 0.0);
            hi_row.iter_mut().for_each(|v| *v = 0.0);
            if edge > 0.0 {
                add(&mut lo, y - m - 1, 1.0);
                add(&mut hi_row, y + m + 1, 1.0);
            }
            // output column x reads line u = (x - dx * y) mod w
            let row = &mut chunk[r * row_len..(r + 1) * row_len];
            let shift = (dx * y).rem_euclid(wi) as usize;
            for x in 0..w {
                let u = if x >= shift { x - shift } else { x + w - shift };
                for c in 0..n {
                    let k = u * n + c;
                    row[x * n + c] = acc[k] * inner + (lo[k] + hi_row[k]) * edge;
                }
            }
            add(&mut acc, y + m + 1, 1.0);
            add(&mut acc, y - m, -1.0);
        }
    });
    Image { w: src.w, h: src.h, n, data: out }
}

/// `[1/4 1/2 1/4]` along each column, wrapping.
fn tent_columns(src: &Image) -> Image {
    let (w, h, n) = (src.w as usize, src.h as usize, src.n);
    let mut out = src.clone();
    crate::procedural::par_rows(&mut out.data, w * n, |y, row| {
        let (up, dn) = (((y + h - 1) % h) * w * n, ((y + 1) % h) * w * n);
        let mid = y * w * n;
        for (i, o) in row.iter_mut().enumerate() {
            *o = 0.25 * src.data[up + i] + 0.5 * src.data[mid + i] + 0.25 * src.data[dn + i];
        }
    });
    out
}

/// `[1/4 1/2 1/4]` along each row, wrapping.
fn tent_rows(src: &Image) -> Image {
    let (w, n) = (src.w as usize, src.n);
    let mut out = src.clone();
    crate::procedural::par_rows(&mut out.data, w * n, |y, row| {
        let line = &src.data[y * w * n..(y + 1) * w * n];
        for x in 0..w {
            for c in 0..n {
                let (l, r) = (line[((x + w - 1) % w) * n + c], line[((x + 1) % w) * n + c]);
                row[x * n + c] = 0.25 * l + 0.5 * line[x * n + c] + 0.25 * r;
            }
        }
    });
    out
}

/// Other angles: the line integral with bilinear samples (not exact yet, docs/SBAM.md).
fn line_blur(src: &Image, length: f32, turns: f32) -> Image {
    let (w, h, n) = (src.w as i64, src.h as i64, src.n);
    let samples = ((length * 2.0).ceil() as usize).clamp(4, 256);
    let a = turns * std::f32::consts::TAU;
    let (ux, uy) = (a.cos(), a.sin());
    let taps: Vec<(f32, f32)> = (0..samples).map(|k| ((k as f32 + 0.5) / samples as f32 - 0.5) * length).map(|t| (ux * t, uy * t)).collect();
    let at = |x: i64, y: i64, c: usize| src.data[((y.rem_euclid(h) * w + x.rem_euclid(w)) as usize) * n + c];
    let mut out = src.clone();
    crate::procedural::par_rows(&mut out.data, w as usize * n, |y, row| {
        for x in 0..w {
            for c in 0..n {
                let mut acc = 0.0;
                for (dx, dy) in &taps {
                    let (sx, sy) = (x as f32 + dx, y as f32 + dy);
                    let (ix, iy) = (sx.floor(), sy.floor());
                    let (fx, fy) = (sx - ix, sy - iy);
                    let (ix, iy) = (ix as i64, iy as i64);
                    let top = at(ix, iy, c) * (1.0 - fx) + at(ix + 1, iy, c) * fx;
                    let bot = at(ix, iy + 1, c) * (1.0 - fx) + at(ix + 1, iy + 1, c) * fx;
                    acc += top * (1.0 - fy) + bot * fy;
                }
                row[x as usize * n + c] = acc / samples as f32;
            }
        }
    });
    out
}

/// The node indices a node reads (by class; the classes Chimera does not run read nothing here).
fn node_inputs(nd: &Node) -> Vec<u32> {
    let w = |i: usize| nd.words.get(i).copied();
    let mut v: Vec<u32> = match nd.class {
        0x1e | 0x1f | 0x16 | 0x17 | 0x25 | 0x04 | 0x05 => w(2).into_iter().collect(),
        0x1c | 0x1d | 0x14 | 0x15 => w(1).into_iter().collect(),
        0x1a | 0x1b | 0x06 => w(1).into_iter().collect(),
        0x02 | 0x03 | 0x07 => [w(2), w(3)].into_iter().flatten().collect(),
        0x0e | 0x0f => [w(1), w(2)].into_iter().flatten().collect(),
        0x18 | 0x19 => [w(2), w(3)].into_iter().flatten().collect(),
        0x28 | 0x29 => (0..w(1).unwrap_or(0).min(16) as usize).filter_map(|k| w(2 + k)).collect(),
        _ => Vec::new(),
    };
    if matches!(nd.class, 0x02 | 0x03) && (w(1).unwrap_or(0) >> 4) & 3 == 3 {
        v.extend(w(4 + has_size_word(nd)));
    }
    v
}

/// 1 when bit 3 of the type's top byte is set: one more function offset (aspect-dependent, `0x0b......` blurs)
/// follows the output-size word, before the parameters.
fn extra_word(nd: &Node) -> usize {
    ((nd.words[0] >> 27) & 1) as usize
}

/// 1 when the node has an output-size word after its inputs (bit 16 of its type word), else 0.
fn has_size_word(nd: &Node) -> usize {
    ((nd.words[0] >> 16) & 1) as usize
}

/// `src` seen through the 2D matrix `m` (row-major) and `offset`, around the centre, tiled, at `w` x `h`. A
/// smaller output first averages the source down (mipmap-like box), then samples bilinearly.
fn transform(src: &Arc<Image>, w: u32, h: u32, m: [f32; 4], offset: [f32; 2], level: Option<u32>) -> Arc<Image> {
    // source texels per output texel: the mip level, blended between the two nearest (trilinear)
    let zoom = (m[0] * m[3] - m[1] * m[2]).abs().sqrt().max(1e-6) * src.w as f32 / w.max(1) as f32;
    let lod = level.map_or(zoom.log2().max(0.0), |l| l as f32);
    let (l0, t) = (lod.floor() as u32, lod - lod.floor());
    if m == [1.0, 0.0, 0.0, 1.0] && offset == [0.0, 0.0] && lod == 0.0 && src.w == w && src.h == h {
        return src.clone();
    }
    let mut levels: Vec<Arc<Image>> = vec![src.clone()];
    while (levels.len() as u32) < l0 + 2 && levels.last().is_some_and(|b| b.w > 1 && b.h > 1) {
        let next = Arc::new(halve(levels.last().unwrap()));
        levels.push(next);
    }
    let a: &Image = &levels[(l0 as usize).min(levels.len() - 1)];
    let b: &Image = &levels[(l0 as usize + 1).min(levels.len() - 1)];
    let t = if std::ptr::eq(a, b) { 0.0 } else { t };
    if m == [1.0, 0.0, 0.0, 1.0] && offset == [0.0, 0.0] && t == 0.0 && a.w == w && a.h == h {
        return levels.swap_remove((l0 as usize).min(levels.len() - 1));
    }
    // the matrix takes the output position to the source one (a scale of 3 repeats the source 3 times)
    let n = src.n;
    let mut data = vec![0.0; (w * h) as usize * n];
    crate::procedural::par_rows(&mut data, w as usize * n, |y, row| {
        for x in 0..w as usize {
            let (u, v) = ((x as f32 + 0.5) / w as f32 - 0.5 - offset[0], (y as f32 + 0.5) / h as f32 - 0.5 - offset[1]);
            let (su, sv) = ((m[0] * u + m[1] * v + 0.5).rem_euclid(1.0), (m[2] * u + m[3] * v + 0.5).rem_euclid(1.0));
            for c in 0..n {
                let va = crate::sample(a, su, sv, c, n);
                row[x * n + c] = if t > 0.0 { va + (crate::sample(b, su, sv, c, n) - va) * t } else { va };
            }
        }
    });
    Arc::new(Image { w, h, n, data })
}

/// One mip level down by 2x2 averages. Measured on white noise through `mg_ambient_occlusion`'s height pyramid
/// (forced level 1 = 2x2 box, then bilinear back up) and its normal-to-height chain (automatic levels: node n66 MAE
/// 3.7 with a [1 3 3 1] filter, 0.005 with this); the worst real request of a test vehicle went 1.63 -> 1.06.
fn halve(img: &Image) -> Image {
    let (w, h, n) = ((img.w / 2).max(1), (img.h / 2).max(1), img.n);
    let iw = img.w as usize;
    let mut data = vec![0.0; (w * h) as usize * n];
    crate::procedural::par_rows(&mut data, w as usize * n, |y, row| {
        for x in 0..w as usize {
            for c in 0..n {
                let at = |dx: usize, dy: usize| img.data[(((2 * y + dy).min(img.h as usize - 1)) * iw + (2 * x + dx).min(iw - 1)) * n + c];
                row[x * n + c] = 0.25 * (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1));
            }
        }
    });
    Image { w, h, n, data }
}

/// Decoded bitmaps of the graphs, by graph and reference (a grunge source is 2048² and decodes in tens of ms).
fn embedded(g: &Sbam, reference: u32) -> Option<std::sync::Arc<Image>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<((u32, u32, u32), Arc<Image>)>>> = OnceLock::new();
    let key = (g.asm_uid, g.version, reference);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok()?.iter().find(|(k, _)| *k == key) {
        return Some(hit.1.clone());
    }
    let b = g.bitmap(reference)?;
    let img = Arc::new(Image { w: b.w, h: b.h, n: b.comps, data: b.data.iter().map(|v| *v as f32 / 255.0).collect() });
    let mut c = cache.lock().ok()?;
    if c.len() >= 8 {
        c.remove(0);
    }
    c.push((key, img.clone()));
    Some(img)
}

/// An image node's picture at the node size: enlarged by whole factors texel by texel (measured on the bitmap
/// grunges, whose 2048² source sits in a node 8x the graph size), otherwise resampled.
fn source(img: &Image, w: u32, h: u32) -> Image {
    use rayon::prelude::*;
    if img.w == w && img.h == h {
        return img.clone();
    }
    if w % img.w != 0 || h % img.h != 0 {
        return (*resize(&Arc::new(img.clone()), w, h)).clone();
    }
    let (n, fx, fy) = (img.n, (w / img.w) as usize, (h / img.h) as usize);
    let mut data = vec![0.0; (w * h) as usize * n];
    data.par_chunks_mut(w as usize * n).enumerate().for_each(|(y, row)| {
        let src = &img.data[(y / fy) * img.w as usize * n..][..img.w as usize * n];
        for (x, px) in row.chunks_mut(n).enumerate() {
            px.copy_from_slice(&src[(x / fx) * n..][..n]);
        }
    });
    Image { w, h, n, data }
}

/// The image at `w` x `h` (bilinear, wrapping) when it is not already that size.
fn resize(img: &Arc<Image>, w: u32, h: u32) -> Arc<Image> {
    if img.w == w && img.h == h {
        return img.clone();
    }
    let n = img.n;
    let mut data = Vec::with_capacity((w * h) as usize * n);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
            for c in 0..n {
                data.push(crate::sample(img, u, v, c, n));
            }
        }
    }
    Arc::new(Image { w, h, n, data })
}

/// Grey or colour copy of an input image.
fn fit(img: &Image, colour: bool) -> Image {
    widen(img, if colour { 3 } else { 1 })
}

fn widen(img: &Image, n: usize) -> Image {
    if img.n == n {
        return img.clone();
    }
    let npx = (img.w * img.h) as usize;
    let mut data = Vec::with_capacity(npx * n);
    for i in 0..npx {
        for c in 0..n {
            data.push(if n == 1 && img.n >= 3 {
                0.2126 * img.data[i * img.n] + 0.7152 * img.data[i * img.n + 1] + 0.0722 * img.data[i * img.n + 2]
            } else {
                img.data[i * img.n + c.min(img.n - 1)]
            });
        }
    }
    Image { w: img.w, h: img.h, n, data }
}

fn sharpen(src: &Image, k: f32) -> Image {
    let (w, h, n) = (src.w as usize, src.h as usize, src.n);
    let at = |x: usize, y: usize, c: usize| src.data[(y * w + x) * n + c];
    let mut out = src.clone();
    for y in 0..h {
        for x in 0..w {
            for c in 0..n {
                let v = at(x, y, c);
                let lap = 4.0 * v - at((x + w - 1) % w, y, c) - at((x + 1) % w, y, c) - at(x, (y + h - 1) % h, c) - at(x, (y + 1) % h, c);
                out.data[(y * w + x) * n + c] = (v + k * lap).clamp(0.0, 1.0);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// The kernels measured on the external engine (white noise through `mg_dirt` n851, least squares): intensity 1
    /// is [1 2 1] / 4 per axis, 2 is [1 2 2 2 1] / 8, 3 is [1 2 2 2 2 2 1] / 12, at 256.
    #[test]
    fn box_blur_kernel() {
        let mut data = vec![0.0f32; 32 * 32];
        data[16 * 32 + 16] = 1.0;
        let src = super::Image { w: 32, h: 32, n: 1, data };
        // at 32 texels, intensity 8 reaches 1 texel and 16 reaches 2
        for (intensity, row) in [(8.0f32, vec![1.0f32, 2.0, 1.0]), (16.0, vec![1.0, 2.0, 2.0, 2.0, 1.0])] {
            let out = super::box_blur(&src, intensity);
            let sum: f32 = row.iter().sum();
            let r = row.len() as i32 / 2;
            for dy in -r - 1..=r + 1 {
                for dx in -r - 1..=r + 1 {
                    let at = |d: i32| if d.abs() <= r { row[(d + r) as usize] / sum } else { 0.0 };
                    let got = out.data[((16 + dy) * 32 + 16 + dx) as usize];
                    assert!((got - at(dx) * at(dy)).abs() < 1e-6, "intensity {intensity}: ({dx},{dy}) {got}");
                }
            }
        }
    }

    use super::*;

    fn noise(w: u32, h: u32) -> Image {
        let mut seed = 0x1234_5678u32;
        let data = (0..w * h)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed >> 8) as f32 / (1u32 << 24) as f32
            })
            .collect();
        Image { w, h, n: 1, data }
    }

    fn uid(xml: &str, id: &str) -> u32 {
        let at = xml.find(&format!("identifier=\"{id}\"")).unwrap();
        let head = &xml[..at];
        let u = head.rfind("uid=\"").unwrap() + 5;
        head[u..u + head[u..].find('"').unwrap()].parse().unwrap()
    }

    /// `SHARD_SBAM_DIR=<extracted graphs> cargo test -p shard-compose graph_vs_native -- --ignored --nocapture`:
    /// the compiled graphs of the filters already measured, run node by node, against the native versions.
    #[test]
    #[ignore]
    fn graph_vs_native() {
        let Some(dir) = std::env::var_os("SHARD_SBAM_DIR") else { return };
        let dir = std::path::PathBuf::from(dir);
        let load = |g: &str| {
            let b = std::fs::read(dir.join(format!("{g}.sbsasm"))).unwrap();
            (Sbam::parse(&b).unwrap(), std::fs::read_to_string(dir.join(format!("{g}.xml"))).unwrap())
        };
        let (w, h) = (128, 128);
        let src = noise(w, h);
        // contrast_luminosity
        let (g, xml) = load("contrast_luminosity");
        for (c, l) in [(0.17f32, -0.06f32), (-0.5, 0.3), (0.4, -0.4)] {
            let params = Params::from([(uid(&xml, "Contrast"), c), (uid(&xml, "Luminosity"), l)]);
            let out = run(&g, &Inputs { params, images: HashMap::from([(uid(&xml, "input"), &src)]), w, h }).unwrap();
            let (ilo, ihi) = if c > 0.0 { (c / 2.0, 1.0 - c / 2.0) } else { (0.0, 1.0) };
            let (olo, ohi) = if c < 0.0 { (-c / 2.0, 1.0 + c / 2.0) } else { (0.0, 1.0) };
            let (olo, ohi) = ((olo + l).clamp(0.0, 1.0), (ohi + l).clamp(0.0, 1.0));
            let worst = out.data.iter().zip(&src.data).map(|(o, x)| (o - (olo + (ohi - olo) * ((x - ilo) / (ihi - ilo)).clamp(0.0, 1.0))).abs()).fold(0.0f32, f32::max);
            eprintln!("contrast_luminosity C {c} L {l}: worst {worst:e}");
            assert!(worst < 1e-5);
        }
        // sharpen
        let (g, xml) = load("sharpen");
        let params = Params::from([(uid(&xml, "intensity"), 0.35)]);
        let out = run(&g, &Inputs { params, images: HashMap::from([(uid(&xml, "input"), &src)]), w, h }).unwrap();
        let want = sharpen(&src, 0.35);
        let worst = out.data.iter().zip(&want.data).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        eprintln!("sharpen: worst {worst:e}");
        assert!(worst < 1e-6);
    }

    /// `SHARD_SBAM_DIR=... SHARD_FILTER_PROBE_DIR=<sbsrender noise responses> cargo test -p shard-compose
    /// graph_highpass -- --ignored --nocapture`: `highpass` run from its compiled graph against the external engine.
    #[test]
    #[ignore]
    fn graph_highpass() {
        let (Some(dir), Some(probe)) = (std::env::var_os("SHARD_SBAM_DIR"), std::env::var_os("SHARD_FILTER_PROBE_DIR")) else { return };
        let dir = std::path::PathBuf::from(dir);
        let probe = std::path::PathBuf::from(probe);
        let g = Sbam::parse(&std::fs::read(dir.join("highpass.sbsasm")).unwrap()).unwrap();
        let xml = std::fs::read_to_string(dir.join("highpass.xml")).unwrap();
        let rd = |p: std::path::PathBuf| -> Vec<f32> { std::fs::read(p).unwrap().chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect() };
        for r in ["0.4", "1.6", "3.2"] {
            let x = rd(probe.join(format!("highpass_noise_Radius{r}_1024x1024_in.f32")));
            let want = rd(probe.join(format!("highpass_noise_Radius{r}_1024x1024_out.f32")));
            let src = Image { w: 1024, h: 1024, n: 1, data: x.iter().map(|v| (v * 255.0).round() / 255.0).collect() };
            let params = Params::from([(uid(&xml, "Radius"), r.parse::<f32>().unwrap())]);
            let out = run(&g, &Inputs { params, images: HashMap::from([(uid(&xml, "input"), &src)]), w: 1024, h: 1024 }).unwrap();
            let mae = out.data.iter().zip(&want).map(|(a, b)| (a - b).abs()).sum::<f32>() / want.len() as f32 * 255.0;
            eprintln!("highpass Radius {r}: MAE {mae:.3} of 255 against the external engine");
            assert!(mae < 1.5);
        }
    }

    /// Interface defaults of a graph's `.xml` (`uid` -> first component).
    fn defaults(xml: &str) -> Params {
        let mut p = Params::new();
        for part in xml.split("<input ").skip(1) {
            let head = &part[..part.find('>').unwrap_or(part.len())];
            let attr = |k: &str| head.find(&format!("{k}=\"")).map(|a| &head[a + k.len() + 2..]).map(|t| &t[..t.find('"').unwrap()]);
            if let (Some(u), Some(d)) = (attr("uid"), attr("default")) {
                if let (Ok(u), Some(Ok(v))) = (u.parse::<u32>(), d.split(',').next().map(|x| x.trim().parse::<f32>())) {
                    p.insert(u, v);
                }
            }
        }
        p
    }

    /// `SHARD_SBAM_DIR=... SHARD_GRAPH=name cargo test -p shard-compose graph_try -- --ignored --nocapture`: run a
    /// graph at its defaults with noise on every image input and report the first node it cannot evaluate.
    #[test]
    #[ignore]
    fn graph_try() {
        let (Some(dir), Ok(name)) = (std::env::var_os("SHARD_SBAM_DIR"), std::env::var("SHARD_GRAPH")) else { return };
        let dir = std::path::PathBuf::from(dir);
        if name == "*" {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().into_owned()).filter(|_| e.path().extension().is_some_and(|x| x == "sbsasm")))
                .collect();
            names.sort();
            for n in names {
                try_graph(&dir, &n);
            }
            return;
        }
        try_graph(&dir, &name);
    }

    /// Node cache against plain runs over the extracted graphs (`SHARD_SBAM_DIR`, `SHARD_GRAPH` = name or `*`): bit
    /// identical after each single-parameter edit, with the edit's time.
    #[test]
    #[ignore]
    fn graph_cache() {
        let Some(dir) = std::env::var_os("SHARD_SBAM_DIR").map(std::path::PathBuf::from) else { return };
        let only = std::env::var("SHARD_GRAPH").unwrap_or_else(|_| "*".into());
        let side: u32 = std::env::var("SHARD_GRAPH_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(1024);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "sbsasm"))
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .filter(|n| only == "*" || *n == only)
            .collect();
        names.sort();
        let src = noise(side, side);
        for name in names {
            let Ok(g) = Sbam::parse(&std::fs::read(dir.join(format!("{name}.sbsasm"))).unwrap()) else { continue };
            let xml = std::fs::read_to_string(dir.join(format!("{name}.xml"))).unwrap_or_default();
            let base = defaults(&xml);
            let mut images = HashMap::new();
            let mut keys = HashMap::new();
            for part in xml.split("<input ").skip(1) {
                let head = &part[..part.find('>').unwrap_or(part.len())];
                if head.contains("type=\"5\"") || head.contains("type=\"1\"") {
                    if let Some(a) = head.find("uid=\"") {
                        let t = &head[a + 5..];
                        let uid = t[..t.find('"').unwrap()].parse::<u32>().unwrap();
                        images.insert(uid, &src);
                        keys.insert(uid, 1u64);
                    }
                }
            }
            let cache = Mutex::new(NodeCache::new(1 << 30));
            let plain = |p: &Params| {
                let t = std::time::Instant::now();
                let r = run(&g, &Inputs { params: p.clone(), images: images.clone(), w: side, h: side });
                (r, t.elapsed())
            };
            let cached = |p: &Params| {
                let t = std::time::Instant::now();
                let r = run_cached(&g, &Inputs { params: p.clone(), images: images.clone(), w: side, h: side }, &cache, 7, &keys);
                (r.map(|i| (*i).clone()), t.elapsed())
            };
            let (Ok(a), ta) = plain(&base) else {
                eprintln!("{name}: does not run");
                continue;
            };
            let (b, tb) = cached(&base);
            let (c, tc) = cached(&base);
            assert_eq!(b.as_ref().unwrap().data, a.data, "{name}: cold");
            assert_eq!(c.as_ref().unwrap().data, a.data, "{name}: warm");
            eprintln!("{name} {side}: plain {ta:?}, cold {tb:?}, unchanged {tc:?}");
            let mut uids: Vec<u32> = base.keys().copied().collect();
            uids.sort();
            for u in uids {
                let mut p = base.clone();
                let v = p[&u];
                p.insert(u, if v == 0.0 { 1.0 } else if v == 1.0 { 0.0 } else { v * 0.75 });
                let (Ok(d), td) = plain(&p) else { continue };
                let (e, te) = cached(&p);
                let e = e.unwrap();
                assert!(e.data.iter().zip(&d.data).all(|(x, y)| x.to_bits() == y.to_bits()), "{name}: edit of {u}");
                let (back, tback) = cached(&base);
                assert!(back.unwrap().data.iter().zip(&a.data).all(|(x, y)| x.to_bits() == y.to_bits()), "{name}: back from {u}");
                eprintln!("  {u}: plain {td:?}, edit {te:?}, back {tback:?}");
            }
            eprintln!("  cache {} MiB", cache.lock().unwrap().bytes() >> 20);
        }
    }

    fn try_graph(dir: &std::path::Path, name: &str) {
        let Ok(g) = Sbam::parse(&std::fs::read(dir.join(format!("{name}.sbsasm"))).unwrap()) else {
            eprintln!("{name}: does not parse");
            return;
        };
        let xml = std::fs::read_to_string(dir.join(format!("{name}.xml"))).unwrap_or_default();
        let out_dir = std::env::var_os("SHARD_GRAPH_OUT").map(std::path::PathBuf::from);
        let side: u32 = std::env::var("SHARD_GRAPH_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(256);
        let src = if std::env::var_os("SHARD_GRAPH_COLOR").is_some() {
            let tau = std::f32::consts::TAU;
            let mut data = Vec::with_capacity((side * side * 3) as usize);
            for i in 0..side * side {
                let (x, y) = ((i % side) as f32 / side as f32, (i / side) as f32 / side as f32);
                for (fx, fy, ph) in [(1.0f32, 0.0f32, 0.0f32), (0.0, 1.0, 1.3), (1.0, 1.0, 2.6)] {
                    let v = 0.5 + 0.45 * (tau * (fx * x + fy * y) + ph).sin();
                    data.push((v.clamp(0.0, 1.0) * 65535.0).round() / 65535.0);
                }
            }
            Image { w: side, h: side, n: 3, data }
        } else if std::env::var_os("SHARD_GRAPH_RAMP").is_some() {
            let data = (0..side * side).map(|i| ((i % side) as f32 / (side - 1) as f32 * 65535.0).round() / 65535.0).collect();
            Image { w: side, h: side, n: 1, data }
        } else if std::env::var_os("SHARD_GRAPH_SMOOTH").is_some() {
            let tau = std::f32::consts::TAU;
            let data = (0..side * side)
                .map(|i| {
                    let (x, y) = ((i % side) as f32 / side as f32, (i / side) as f32 / side as f32);
                    let amp: f32 = std::env::var("SHARD_GRAPH_AMP").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
                    let v = 0.5 + amp * (0.22 * (tau * 3.0 * x).sin() + 0.18 * (tau * (2.0 * y + x)).cos() + 0.08 * (tau * 11.0 * y).sin());
                    (v.clamp(0.0, 1.0) * 65535.0).round() / 65535.0
                })
                .collect();
            Image { w: side, h: side, n: 1, data }
        } else if out_dir.is_some() {
            let mut n = noise(side, side);
            n.data.iter_mut().for_each(|v| *v = (*v * 65535.0).round() / 65535.0);
            n
        } else {
            noise(side, side)
        };
        let mut params = defaults(&xml);
        for kv in std::env::var("SHARD_GRAPH_PARAMS").unwrap_or_default().split(',').filter(|t| !t.is_empty()) {
            let (k, v) = kv.split_once('=').unwrap();
            let at = xml.find(&format!("identifier=\"{k}\"")).unwrap_or_else(|| panic!("no parameter {k}"));
            let head = &xml[..at];
            let u = head.rfind("uid=\"").unwrap() + 5;
            params.insert(head[u..u + head[u..].find('"').unwrap()].parse().unwrap(), v.parse().unwrap());
        }
        let mut images = HashMap::new();
        for part in xml.split("<input ").skip(1) {
            let head = &part[..part.find('>').unwrap_or(part.len())];
            if head.contains("type=\"5\"") || head.contains("type=\"1\"") {
                if let Some(a) = head.find("uid=\"") {
                    let t = &head[a + 5..];
                    images.insert(t[..t.find('"').unwrap()].parse::<u32>().unwrap(), &src);
                }
            }
        }
        match run(&g, &Inputs { params, images, w: side, h: side }) {
            Ok(img) => {
                eprintln!("{name}: ran, {}x{} n={} mean {:.4}", img.w, img.h, img.n, img.data.iter().sum::<f32>() / img.data.len() as f32);
                if let Some(d) = &out_dir {
                    let raw = |im: &Image| -> Vec<u8> {
                        [im.w, im.h, im.n as u32].iter().flat_map(|v| v.to_le_bytes()).chain(im.data.iter().flat_map(|v| v.to_le_bytes())).collect()
                    };
                    std::fs::create_dir_all(d).unwrap();
                    std::fs::write(d.join(format!("{name}_ours.f32")), raw(&img)).unwrap();
                    std::fs::write(d.join("noise.f32"), raw(&src)).unwrap();
                }
            }
            Err(e) => eprintln!("{name}: {e}"),
        }
    }
}
