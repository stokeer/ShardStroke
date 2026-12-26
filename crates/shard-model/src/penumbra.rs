//! Penumbra material graphs (`docs/PENUMBRA.md`): nodes, the links between them and their parameters, stored in the
//! project. What each node kind does lives in `shard_compose::penumbra`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{EffectKind, Layer, Tweak};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MaterialGraph {
    pub id: u64,
    pub name: String,
    /// Output size as log2 (9 = 512 .. 12 = 4096).
    pub size_log2: u32,
    /// Added to the seed of every random node.
    pub seed: u32,
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    /// Parameters shown on the layer (`(node, parameter)`), in order.
    #[serde(default)]
    pub exposed: Vec<(u32, String)>,
    /// The shelf material file a layer was made from: the layer uses that material and its graph is not edited.
    #[serde(default)]
    pub source: Option<String>,
    /// Id of the graph this one is a copy of (a duplicated procedural layer): it follows that graph, except for
    /// `overrides`.
    #[serde(default)]
    pub inherits: Option<u64>,
    /// `(node, parameter, value)` set on this copy, kept when the original changes.
    #[serde(default)]
    pub overrides: Vec<(u32, String, Tweak)>,
    /// Titled boxes drawn behind the nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<Frame>,
    /// Places on the canvas to jump between, in graph units.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<[f32; 2]>,
    #[serde(default)]
    next: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Frame {
    pub id: u32,
    pub title: String,
    /// `(x, y, width, height)` in graph units.
    pub rect: [f32; 4],
    /// sRGB tint; none: neutral.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 3]>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Node {
    pub id: u32,
    pub kind: String,
    /// Position on the canvas, in graph units.
    pub pos: [f32; 2],
    /// Values that differ from the kind's defaults.
    pub params: BTreeMap<String, Tweak>,
    /// Passes its first input through unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// The user's name for it; none: the kind's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The function of a processor node or the graph of a subgraph node. Its exposed parameters are parameters of
    /// this node, named `<inner node>.<parameter>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner: Option<Box<MaterialGraph>>,
    /// Parameters read from a link: one more input each, after the kind's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<String>,
}

/// Kinds that hold or bound a graph inside another.
pub const SUBGRAPH: &str = "subgraph";
pub const GRAPH_INPUT: &str = "graph_input";
pub const GRAPH_OUTPUT: &str = "graph_output";

impl Node {
    /// The inner graph with this node's values of its exposed parameters.
    pub fn instance(&self) -> Option<MaterialGraph> {
        let mut g = (**self.inner.as_ref()?).clone();
        for (k, t) in &self.params {
            if let Some((n, p)) = k.split_once('.') {
                if let Some(node) = n.parse().ok().and_then(|n| g.node_mut(n)) {
                    node.params.insert(p.to_string(), t.clone());
                }
            }
        }
        Some(g)
    }
}

/// The output of `from` feeds input `input` of `to`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub from: u32,
    pub to: u32,
    pub input: u8,
}

impl MaterialGraph {
    pub fn new(id: u64, name: &str) -> MaterialGraph {
        MaterialGraph {
            id,
            name: name.into(),
            size_log2: 10,
            seed: 0,
            nodes: Vec::new(),
            links: Vec::new(),
            exposed: Vec::new(),
            source: None,
            inherits: None,
            overrides: Vec::new(),
            frames: Vec::new(),
            marks: Vec::new(),
            next: 1,
        }
    }

    fn fresh_id(&mut self) -> u32 {
        let used = self.nodes.iter().map(|n| n.id).chain(self.frames.iter().map(|f| f.id)).max().map_or(1, |m| m + 1);
        let id = self.next.max(used);
        self.next = id + 1;
        id
    }

    pub fn add(&mut self, kind: &str, pos: [f32; 2]) -> u32 {
        let id = self.fresh_id();
        self.nodes.push(Node { id, kind: kind.into(), pos, params: BTreeMap::new(), disabled: false, name: None, inner: None, pins: Vec::new() });
        id
    }

    pub fn add_frame(&mut self, title: &str, rect: [f32; 4]) -> u32 {
        let id = self.fresh_id();
        self.frames.push(Frame { id, title: title.into(), rect, color: None });
        id
    }

    /// Remove node `id`, linking what fed its first connected input to everything it fed.
    pub fn remove_keeping_links(&mut self, id: u32) {
        let src = self.links.iter().filter(|l| l.to == id).min_by_key(|l| l.input).map(|l| l.from);
        let fed: Vec<(u32, u8)> = self.links.iter().filter(|l| l.from == id).map(|l| (l.to, l.input)).collect();
        self.remove(id);
        if let Some(src) = src {
            for (to, input) in fed {
                self.connect(src, to, input);
            }
        }
    }

    /// The nodes `ids` and the links between them (and, with `inputs`, the links feeding them from other nodes).
    pub fn extract(&self, ids: &[u32], inputs: bool) -> (Vec<Node>, Vec<Link>) {
        let nodes: Vec<Node> = self.nodes.iter().filter(|n| ids.contains(&n.id)).cloned().collect();
        let links = self.links.iter().filter(|l| ids.contains(&l.to) && (inputs || ids.contains(&l.from))).copied().collect();
        (nodes, links)
    }

    /// Insert copies of `nodes` moved by `offset`, with `links` between them; a link from a node that is not among
    /// them is kept when that node is in this graph. Returns the ids of the copies, in order.
    pub fn insert_copies(&mut self, nodes: &[Node], links: &[Link], offset: [f32; 2]) -> Vec<u32> {
        let mut map = Vec::with_capacity(nodes.len());
        for n in nodes {
            let id = self.fresh_id();
            let mut c = n.clone();
            c.id = id;
            c.pos = [n.pos[0] + offset[0], n.pos[1] + offset[1]];
            self.nodes.push(c);
            map.push((n.id, id));
        }
        let new = |old: u32| map.iter().find(|m| m.0 == old).map(|m| m.1);
        for l in links {
            let Some(to) = new(l.to) else { continue };
            let from = new(l.from).or_else(|| self.node(l.from).map(|_| l.from));
            if let Some(from) = from {
                self.connect(from, to, l.input);
            }
        }
        map.into_iter().map(|m| m.1).collect()
    }

    pub fn node(&self, id: u32) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn node_mut(&mut self, id: u32) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    pub fn remove(&mut self, id: u32) {
        self.nodes.retain(|n| n.id != id);
        self.links.retain(|l| l.from != id && l.to != id);
        self.exposed.retain(|e| e.0 != id);
    }

    /// Show parameter `param` of node `id` on the layer, or stop showing it.
    pub fn toggle_exposed(&mut self, id: u32, param: &str) {
        match self.exposed.iter().position(|e| e.0 == id && e.1 == param) {
            Some(i) => {
                self.exposed.remove(i);
            }
            None => self.exposed.push((id, param.to_string())),
        }
    }

    /// The node feeding input `input` of `to`.
    pub fn source(&self, to: u32, input: u8) -> Option<u32> {
        self.links.iter().find(|l| l.to == to && l.input == input).map(|l| l.from)
    }

    /// Whether `a` is computed from `b` (directly or through other nodes).
    pub fn depends_on(&self, a: u32, b: u32) -> bool {
        let mut stack = vec![a];
        let mut seen = Vec::new();
        while let Some(n) = stack.pop() {
            if n == b {
                return true;
            }
            if seen.contains(&n) {
                continue;
            }
            seen.push(n);
            stack.extend(self.links.iter().filter(|l| l.to == n).map(|l| l.from));
        }
        false
    }

    /// Link `from` into input `input` of `to`, replacing what fed that input. Refused when it would close a loop.
    pub fn connect(&mut self, from: u32, to: u32, input: u8) -> bool {
        if from == to || self.depends_on(from, to) || self.node(from).is_none() || self.node(to).is_none() {
            return false;
        }
        self.links.retain(|l| !(l.to == to && l.input == input));
        self.links.push(Link { from, to, input });
        true
    }

    pub fn disconnect(&mut self, to: u32, input: u8) {
        self.links.retain(|l| !(l.to == to && l.input == input));
    }

    /// Exchange what feeds the first two inputs of `id`.
    pub fn swap_inputs(&mut self, id: u32) -> bool {
        let mut any = false;
        for l in self.links.iter_mut().filter(|l| l.to == id && l.input < 2) {
            l.input = 1 - l.input;
            any = true;
        }
        any
    }

    /// Nodes `graph_input` of this graph, in the order of the inputs of the node that holds it.
    pub fn input_nodes(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.nodes.iter().filter(|n| n.kind == GRAPH_INPUT).map(|n| n.id).collect();
        v.sort_unstable();
        v
    }

    /// Put `inner` back into node `host`: links to inputs it no longer has go away, the others follow their input.
    pub fn set_inner(&mut self, host: u32, inner: MaterialGraph) {
        let Some(node) = self.nodes.iter_mut().find(|n| n.id == host) else { return };
        if node.kind == SUBGRAPH {
            let old = node.inner.as_ref().map(|g| g.input_nodes()).unwrap_or_default();
            let new = inner.input_nodes();
            let pins = node.pins.len();
            self.links.retain_mut(|l| {
                if l.to != host {
                    return true;
                }
                let k = l.input as usize;
                let at = match old.get(k) {
                    Some(id) => new.iter().position(|n| n == id),
                    None => (k - old.len() < pins).then(|| k - old.len() + new.len()),
                };
                l.input = at.unwrap_or(0) as u8;
                at.is_some()
            });
        }
        node.params.retain(|k, _| match k.split_once('.') {
            Some((n, p)) => n.parse::<u32>().is_ok_and(|n| inner.exposed.iter().any(|e| e.0 == n && e.1 == p)),
            None => true,
        });
        node.inner = Some(Box::new(inner));
    }

    /// Read parameter `param` of node `id` from a link (one more input), or from its own value again. `base`: how
    /// many inputs the node has before its parameters' ones.
    pub fn toggle_pin(&mut self, id: u32, param: &str, base: usize) {
        let Some(node) = self.nodes.iter_mut().find(|n| n.id == id) else { return };
        match node.pins.iter().position(|p| p == param) {
            Some(i) => {
                node.pins.remove(i);
                let at = (base + i) as u8;
                self.links.retain(|l| !(l.to == id && l.input == at));
                self.links.iter_mut().filter(|l| l.to == id && l.input > at).for_each(|l| l.input -= 1);
            }
            None => node.pins.push(param.to_string()),
        }
    }

    /// Move the nodes `ids` into a new subgraph node: what fed them from outside becomes its inputs, the one node
    /// read from outside its output. The new node, or why it cannot be done.
    pub fn group(&mut self, ids: &[u32], name: &str) -> Result<u32, &'static str> {
        let ids: Vec<u32> = ids.iter().copied().filter(|id| self.node(*id).is_some_and(|n| n.kind != GRAPH_INPUT && n.kind != GRAPH_OUTPUT && !n.kind.starts_with("out_"))).collect();
        if ids.is_empty() {
            return Err("select the nodes to put in the subgraph");
        }
        let (nodes, inside) = self.extract(&ids, false);
        let mut outs: Vec<u32> = self.links.iter().filter(|l| ids.contains(&l.from) && !ids.contains(&l.to)).map(|l| l.from).collect();
        if outs.is_empty() {
            outs = ids.iter().copied().filter(|id| !inside.iter().any(|l| l.from == *id)).collect();
        }
        outs.sort_unstable();
        outs.dedup();
        let [out] = outs[..] else { return Err("only one of the nodes can be read from outside the subgraph") };
        // the subgraph is one step: a node outside that is both fed by it and feeds it would close a loop
        if self.links.iter().any(|l| ids.contains(&l.to) && !ids.contains(&l.from) && ids.iter().any(|i| self.depends_on(l.from, *i))) {
            return Err("a node outside is between the selected ones: select it too");
        }
        let lo = nodes.iter().fold([f32::MAX; 2], |a, n| [a[0].min(n.pos[0]), a[1].min(n.pos[1])]);
        let hi = nodes.iter().fold([f32::MIN; 2], |a, n| [a[0].max(n.pos[0]), a[1].max(n.pos[1])]);
        let mut inner = MaterialGraph::new(0, name);
        inner.next = nodes.iter().map(|n| n.id).max().unwrap_or(0) + 1;
        inner.nodes = nodes;
        inner.links = inside;
        let feeds: Vec<Link> = self.links.iter().filter(|l| ids.contains(&l.to) && !ids.contains(&l.from)).copied().collect();
        let mut srcs: Vec<(u32, u32)> = Vec::new();
        for l in &feeds {
            let pin = match srcs.iter().find(|s| s.0 == l.from) {
                Some(s) => s.1,
                None => {
                    let pin = inner.add(GRAPH_INPUT, [lo[0] - 216.0, lo[1] + srcs.len() as f32 * 144.0]);
                    srcs.push((l.from, pin));
                    pin
                }
            };
            inner.connect(pin, l.to, l.input);
        }
        let end = inner.add(GRAPH_OUTPUT, [hi[0] + 216.0, lo[1]]);
        inner.connect(out, end, 0);
        let fed: Vec<Link> = self.links.iter().filter(|l| l.from == out && !ids.contains(&l.to)).copied().collect();
        for id in &ids {
            self.remove(*id);
        }
        let host = self.add(SUBGRAPH, [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5]);
        if let Some(n) = self.node_mut(host) {
            n.name = Some(name.to_string());
            n.inner = Some(Box::new(inner));
        }
        for (k, (src, _)) in srcs.iter().enumerate() {
            self.connect(*src, host, k as u8);
        }
        for l in fed {
            self.connect(host, l.to, l.input);
        }
        Ok(host)
    }

    /// This copy as `original` is now, with its own id, name and overrides.
    pub fn resolved_from(&self, original: &MaterialGraph) -> MaterialGraph {
        let mut g = original.clone();
        g.id = self.id;
        g.name = self.name.clone();
        g.source = None;
        g.inherits = self.inherits;
        g.overrides = self.overrides.clone();
        for (n, p, t) in &self.overrides {
            if let Some(node) = g.node_mut(*n) {
                node.params.insert(p.clone(), t.clone());
            }
        }
        g
    }

    pub fn is_overridden(&self, node: u32, param: &str) -> bool {
        self.overrides.iter().any(|o| o.0 == node && o.1 == param)
    }

    /// Set a parameter of this copy (kept when the original changes).
    pub fn set_override(&mut self, node: u32, param: &str, value: Tweak) {
        self.overrides.retain(|o| !(o.0 == node && o.1 == param));
        self.overrides.push((node, param.to_string(), value.clone()));
        if let Some(n) = self.node_mut(node) {
            n.params.insert(param.to_string(), value);
        }
    }

    /// Back to the original's value (applied at the next resolution).
    pub fn clear_override(&mut self, node: u32, param: &str) {
        self.overrides.retain(|o| !(o.0 == node && o.1 == param));
    }
}

/// Every material graph of the layers (content fills, children included).
pub fn graphs<'a>(layers: &'a [Layer], f: &mut impl FnMut(&'a MaterialGraph)) {
    for l in layers {
        for e in &l.content {
            if let EffectKind::Fill(fill) = &e.kind {
                if let Some(g) = &fill.graph {
                    f(g);
                }
            }
        }
        graphs(&l.children, f);
    }
}

pub fn graphs_mut(layers: &mut [Layer], f: &mut impl FnMut(&mut MaterialGraph)) {
    for l in layers {
        for e in &mut l.content {
            if let EffectKind::Fill(fill) = &mut e.kind {
                if let Some(g) = &mut fill.graph {
                    f(g);
                }
            }
        }
        graphs_mut(&mut l.children, f);
    }
}

/// New ids for the graphs of a copied layer; `inherit`: they follow the graphs they were copied from (a shelf
/// material's copy stays a plain copy of the material).
pub fn rekey(layer: &mut Layer, inherit: bool) {
    graphs_mut(std::slice::from_mut(layer), &mut |g| {
        let old = g.id;
        g.id = crate::next_uid();
        if inherit && g.source.is_none() {
            g.inherits = g.inherits.or(Some(old));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_replace_and_refuse_loops() {
        let mut g = MaterialGraph::new(1, "test");
        let (a, b, c) = (g.add("perlin", [0.0, 0.0]), g.add("blur", [0.0, 0.0]), g.add("blur", [0.0, 0.0]));
        assert!(g.connect(a, b, 0));
        assert!(g.connect(b, c, 0));
        assert!(!g.connect(c, b, 0));
        assert!(!g.connect(b, b, 0));
        assert!(g.connect(a, c, 0));
        assert_eq!(g.source(c, 0), Some(a));
        assert_eq!(g.links.len(), 2);
        g.remove(a);
        assert!(g.links.is_empty());
        let d = g.add("levels", [0.0, 0.0]);
        assert!(d > c);
        let back: MaterialGraph = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(back, g);
    }

    #[test]
    fn grouping_keeps_the_links_and_inputs_follow_their_node() {
        let mut g = MaterialGraph::new(1, "test");
        let ids: Vec<u32> = ["perlin", "clouds", "blend", "levels", "blur"].iter().map(|k| g.add(k, [0.0; 2])).collect();
        let [a, b, mix, lv, blur] = ids[..] else { unreachable!() };
        g.connect(a, mix, 0);
        g.connect(b, mix, 1);
        g.connect(mix, lv, 0);
        g.connect(lv, blur, 0);
        let host = g.group(&[mix, lv], "Mix").unwrap();
        assert_eq!((g.source(host, 0), g.source(host, 1), g.source(blur, 0)), (Some(a), Some(b), Some(host)));
        let mut inner = *g.node(host).unwrap().inner.clone().unwrap();
        let pins = inner.input_nodes();
        assert_eq!((inner.source(mix, 0), inner.source(mix, 1)), (Some(pins[0]), Some(pins[1])));
        inner.remove(pins[0]);
        g.set_inner(host, inner);
        assert_eq!((g.source(host, 0), g.source(host, 1)), (Some(b), None));

        // a node outside that sits between two selected ones would close a loop
        let mut g = MaterialGraph::new(1, "test");
        let (a, b, c) = (g.add("perlin", [0.0; 2]), g.add("blur", [0.0; 2]), g.add("levels", [0.0; 2]));
        g.connect(a, b, 0);
        g.connect(b, c, 0);
        assert!(g.group(&[a, c], "x").is_err());
        assert_eq!(g.nodes.len(), 3);
    }

    #[test]
    fn parameter_pins_are_inputs_after_the_kinds_own() {
        let mut g = MaterialGraph::new(1, "test");
        let (a, b, l) = (g.add("perlin", [0.0; 2]), g.add("clouds", [0.0; 2]), g.add("levels", [0.0; 2]));
        g.toggle_pin(l, "gamma", 1);
        g.toggle_pin(l, "out_low", 1);
        g.connect(a, l, 1);
        g.connect(b, l, 2);
        g.toggle_pin(l, "gamma", 1);
        assert_eq!((g.source(l, 1), g.source(l, 2)), (Some(b), None));
        assert!(g.swap_inputs(l));
        assert_eq!(g.source(l, 0), Some(b));
    }

    #[test]
    fn copies_and_removal_keeping_links() {
        let mut g = MaterialGraph::new(1, "test");
        let (a, b, c, d) = (g.add("perlin", [0.0, 0.0]), g.add("blur", [10.0, 0.0]), g.add("levels", [20.0, 0.0]), g.add("blend", [30.0, 0.0]));
        g.connect(a, b, 0);
        g.connect(b, c, 0);
        g.connect(b, d, 1);
        let (nodes, links) = g.extract(&[b, c], true);
        let copies = g.insert_copies(&nodes, &links, [0.0, 50.0]);
        assert_eq!(copies.len(), 2);
        assert_eq!(g.source(copies[0], 0), Some(a), "the outside input is kept");
        assert_eq!(g.source(copies[1], 0), Some(copies[0]));
        assert_eq!(g.node(copies[1]).unwrap().pos, [20.0, 50.0]);
        let (nodes, links) = g.extract(&[b], false);
        let lone = g.insert_copies(&nodes, &links, [0.0, 0.0]);
        assert_eq!(g.source(lone[0], 0), None);
        g.remove_keeping_links(b);
        assert_eq!((g.source(c, 0), g.source(d, 1)), (Some(a), Some(a)));
        let f = g.add_frame("Bricks", [0.0, 0.0, 100.0, 80.0]);
        assert!(g.nodes.iter().all(|n| n.id != f));
        let back: MaterialGraph = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(back, g);
    }

    #[test]
    fn copies_follow_the_original_but_keep_their_overrides() {
        let mut orig = MaterialGraph::new(1, "orig");
        let (a, b) = (orig.add("clouds", [0.0, 0.0]), orig.add("levels", [0.0, 0.0]));
        orig.connect(a, b, 0);
        let mut copy = orig.clone();
        copy.id = 2;
        copy.name = "copy".into();
        copy.inherits = Some(1);
        copy.set_override(b, "gamma", Tweak::Float(2.0));
        orig.node_mut(b).unwrap().params.insert("gamma".into(), Tweak::Float(0.5));
        orig.node_mut(b).unwrap().params.insert("out_low".into(), Tweak::Float(0.3));
        let c = copy.resolved_from(&orig);
        assert_eq!((c.id, c.name.as_str(), c.inherits), (2, "copy", Some(1)));
        assert_eq!(c.node(b).unwrap().params.get("gamma"), Some(&Tweak::Float(2.0)));
        assert_eq!(c.node(b).unwrap().params.get("out_low"), Some(&Tweak::Float(0.3)));
        let mut back = c.clone();
        back.clear_override(b, "gamma");
        assert_eq!(back.resolved_from(&orig).node(b).unwrap().params.get("gamma"), Some(&Tweak::Float(0.5)));
    }
}
