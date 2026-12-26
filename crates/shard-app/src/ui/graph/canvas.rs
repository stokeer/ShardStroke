//! The graph canvas of MATERIAL mode: zoom and pan, selection (click, Ctrl toggle, marquee), moving, frames,
//! links (drag from a pin, snapping to the nearest input of the node under the pointer, Ctrl / Alt on a connector,
//! Dot nodes, cut tool), nodes dragged in from the library, the node finder and the graph's keys. Mouse and keys
//! follow the reference node editor's list (`docs/PENUMBRA.md`, "Atalhos do grafo").

use super::*;
use shard_model::penumbra::Link;
use winit::keyboard::{Key, ModifiersState, NamedKey};

pub(super) const GRID: f32 = 24.0;
const HEAD: f32 = 26.0;
const DOT: egui::Vec2 = egui::Vec2::new(16.0, 16.0);

/// Graph units between two grid marks at zoom `z`: `GRID` doubled or halved until the marks are 16-64 px apart.
pub(super) fn grid_step(z: f32) -> f32 {
    let mut step = GRID;
    while step * z < 16.0 {
        step *= 2.0;
    }
    while step * z >= 64.0 && step > GRID / 8.0 {
        step /= 2.0;
    }
    step
}

/// The background marks (dots, or lines), the minor ones fading in as they open up; `o` is where graph (0, 0) is.
fn draw_grid(p: &egui::Painter, full: Rect, o: Pos2, z: f32, lines: bool) {
    let step = grid_step(z);
    let cell = step * z;
    let fade = ((cell - 16.0) / 24.0).clamp(0.0, 1.0);
    let (minor, major) = if lines { (0x1c, 0x26) } else { (0x22, 0x30) };
    let minor = w::mix(Color32::from_gray(0x14), Color32::from_gray(minor), fade);
    let major = Color32::from_gray(major);
    let first = |a: f32, from: f32| ((from - a) / cell).floor() as i64;
    let (i0, j0) = (first(o.x, full.min.x), first(o.y, full.min.y));
    let (i1, j1) = (first(o.x, full.max.x) + 1, first(o.y, full.max.y) + 1);
    if lines {
        for i in i0..=i1 {
            let x = o.x + i as f32 * cell;
            p.vline(x, full.y_range(), Stroke::new(1.0, if i.rem_euclid(4) == 0 { major } else { minor }));
        }
        for j in j0..=j1 {
            let y = o.y + j as f32 * cell;
            p.hline(full.x_range(), y, Stroke::new(1.0, if j.rem_euclid(4) == 0 { major } else { minor }));
        }
        return;
    }
    for j in j0..=j1 {
        for i in i0..=i1 {
            let big = i.rem_euclid(4) == 0 && j.rem_euclid(4) == 0;
            let d = if big { 2.0 } else { 1.0 };
            let c = pos2(o.x + i as f32 * cell, o.y + j as f32 * cell);
            p.rect_filled(Rect::from_center_size(c, vec2(d, d)), 0.0, if big { major } else { minor });
        }
    }
}

/// A link being drawn: from the output of a node, or into an input of one.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Wire {
    Out(u32),
    In(u32, u8),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Nav {
    Pan,
    Zoom(Pos2),
}

/// Size of a node with `ins` inputs: tall enough for their pins.
pub(super) fn node_size(kind: &str, ins: usize, compact: bool) -> egui::Vec2 {
    let tall = HEAD + 10.0 + 18.0 * ins.max(1) as f32;
    match kind {
        "dot" => DOT,
        _ if compact => vec2(NODE.x, tall),
        _ => vec2(NODE.x, NODE.y.max(tall)),
    }
}

/// What the canvas shows of a node.
pub(super) struct Card {
    id: u32,
    kind: String,
    label: String,
    pos: [f32; 2],
    disabled: bool,
    ins: usize,
    outs: usize,
}

impl Card {
    fn new(n: &Node) -> Card {
        Card { id: n.id, kind: n.kind.clone(), label: node_label(n), pos: n.pos, disabled: n.disabled, ins: pn::input_count(n), outs: outputs(&n.kind) }
    }
}

pub(super) const LINK_STYLES: [&str; 3] = ["Curved", "Straight", "Angled"];

/// The points of a link from output `s` to input `e` in the chosen style.
fn link_path(s: Pos2, e: Pos2, z: f32, style: u8) -> Vec<Pos2> {
    match style {
        1 => vec![s, e],
        2 => {
            let mx = if e.x > s.x + 24.0 * z { (s.x + e.x) * 0.5 } else { s.x + 16.0 * z };
            if e.x > s.x + 24.0 * z {
                vec![s, pos2(mx, s.y), pos2(mx, e.y), e]
            } else {
                let my = (s.y + e.y) * 0.5;
                vec![s, pos2(mx, s.y), pos2(mx, my), pos2(e.x - 16.0 * z, my), pos2(e.x - 16.0 * z, e.y), e]
            }
        }
        _ => {
            let dx = ((e.x - s.x) * 0.5).abs().max(40.0 * z);
            let b = [s, s + vec2(dx, 0.0), e - vec2(dx, 0.0), e];
            (0..=24)
                .map(|i| {
                    let t = i as f32 / 24.0;
                    let u = 1.0 - t;
                    (b[0].to_vec2() * (u * u * u) + b[1].to_vec2() * (3.0 * u * u * t) + b[2].to_vec2() * (3.0 * u * t * t) + b[3].to_vec2() * (t * t * t)).to_pos2()
                })
                .collect()
        }
    }
}

/// Corner radius of the nodes and frames: the theme's (square in the Pixel style), scaled by the zoom.
fn corner(z: f32) -> egui::CornerRadius {
    egui::CornerRadius::same((theme::radius_card() as f32 * z.min(1.5)).round() as u8)
}

fn segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(1e-6)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

fn segments_cross(a: Pos2, b: Pos2, c: Pos2, d: Pos2) -> bool {
    let cross = |o: Pos2, p: Pos2, q: Pos2| (p.x - o.x) * (q.y - o.y) - (p.y - o.y) * (q.x - o.x);
    let (d1, d2, d3, d4) = (cross(c, d, a), cross(c, d, b), cross(a, b, c), cross(a, b, d));
    (d1 > 0.0) != (d2 > 0.0) && (d3 > 0.0) != (d4 > 0.0)
}

impl Graph {
    pub(in crate::ui) fn to_screen(&self, g: [f32; 2]) -> Pos2 {
        self.origin + self.pan + vec2(g[0], g[1]) * self.zoom
    }

    pub(in crate::ui) fn to_graph(&self, s: Pos2) -> [f32; 2] {
        let v = (s - self.origin - self.pan) / self.zoom;
        [v.x, v.y]
    }

    /// Middle of a node in graph units.
    fn middle(&self, n: &Node) -> Pos2 {
        pos2(n.pos[0], n.pos[1]) + self.size_of(n) * 0.5
    }

    fn size_of(&self, n: &Node) -> egui::Vec2 {
        node_size(&n.kind, pn::input_count(n), self.compact)
    }

    fn card_rect(&self, c: &Card) -> Rect {
        Rect::from_min_size(self.to_screen(c.pos), node_size(&c.kind, c.ins, self.compact) * self.zoom)
    }

    /// Where input `k` of a node is, or its output (`None`).
    fn port(&self, c: &Card, input: Option<usize>) -> Pos2 {
        let r = self.card_rect(c);
        let (k, count) = input.map_or((0, 1), |k| (k, c.ins));
        let y = if c.kind == "dot" {
            r.center().y
        } else {
            let top = r.min.y + (HEAD + 4.0) * self.zoom;
            top + (r.max.y - top) * (k as f32 + 1.0) / (count.max(1) as f32 + 1.0)
        };
        pos2(if input.is_none() { r.max.x } else { r.min.x }, y)
    }

    fn zoom_at(&mut self, c: Pos2, z: f32) {
        let g = self.to_graph(c);
        self.zoom = z.clamp(0.1, 3.0);
        self.pan = c - self.origin - vec2(g[0], g[1]) * self.zoom;
    }

    pub(in crate::ui) fn select_only(&mut self, id: u32) {
        self.selected.clear();
        self.selected.insert(id);
        self.sel = Some(id);
        self.sel_link = None;
        self.sel_frame = None;
        self.refresh = true;
    }

    /// Select `id` (or nothing) as the only node.
    pub(in crate::ui) fn pick(&mut self, id: Option<u32>) {
        match id {
            Some(id) => self.select_only(id),
            None => self.clear_selection(),
        }
    }

    pub(in crate::ui) fn clear_selection(&mut self) {
        self.selected.clear();
        self.sel = None;
        self.sel_link = None;
        self.sel_frame = None;
        self.refresh = true;
    }

    fn toggle_selected(&mut self, id: u32) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
            self.sel = Some(id);
        } else if self.sel == Some(id) {
            self.sel = self.selected.iter().next().copied();
        }
        self.sel_link = None;
        self.refresh = true;
    }

    /// Drop selected ids the graph no longer has.
    pub(in crate::ui) fn prune_selection(&mut self) {
        let doc = &self.doc;
        self.selected.retain(|id| doc.node(*id).is_some());
        if self.sel.is_some_and(|id| doc.node(id).is_none()) {
            self.sel = self.selected.iter().next().copied();
        }
        if self.sel_link.is_some_and(|l| !doc.links.contains(&l)) {
            self.sel_link = None;
        }
        if self.sel_frame.is_some_and(|f| !doc.frames.iter().any(|x| x.id == f)) {
            self.sel_frame = None;
        }
        for v in [&mut self.viewed, &mut self.quick] {
            if v.is_some_and(|id| doc.node(id).is_none()) {
                *v = None;
            }
        }
    }

    fn picked(&self) -> Vec<u32> {
        self.doc.nodes.iter().filter(|n| self.selected.contains(&n.id)).map(|n| n.id).collect()
    }

    /// Bounds of `ids` (every node when empty) in graph units.
    fn bounds(&self, ids: &[u32]) -> Option<Rect> {
        self.doc
            .nodes
            .iter()
            .filter(|n| ids.is_empty() || ids.contains(&n.id))
            .map(|n| Rect::from_min_size(pos2(n.pos[0], n.pos[1]), self.size_of(n)))
            .reduce(|a, b| a.union(b))
    }
}

impl AppState {
    pub(crate) fn in_graph(&self) -> bool {
        self.material && !self.baking
    }

    pub(in crate::ui) fn add_graph_node(&mut self, kind: &str, screen: Pos2) {
        let g = self.graph.to_graph(screen);
        let half = node_size(kind, pins(kind).0, self.graph.compact) * 0.5;
        let id = self.graph.doc.add(kind, [g[0] - half.x, g[1] - half.y]);
        if let Some(n) = self.graph.doc.node_mut(id) {
            n.inner = pn::starting_inner(kind).map(Box::new);
        }
        if let Some(w) = self.graph.add_wire.take() {
            let (ins, outs) = pins(kind);
            let ok = match w {
                Wire::Out(from) => ins > 0 && self.graph.doc.connect(from, id, 0),
                Wire::In(to, input) => outs > 0 && self.graph.doc.connect(id, to, input),
            };
            if !ok {
                self.status = format!("{} has no pin for that link", label(kind));
            }
        }
        self.graph.select_only(id);
        self.graph.touch();
        self.dock_mat.show(Pane::NodeProperties);
    }

    /// Fit the selected nodes (every node when none is selected) in the free area.
    pub(in crate::ui) fn fit_graph(&mut self) {
        let free = self.free_area;
        let Some(b) = self.graph.bounds(&self.graph.picked()) else { return };
        if !free.is_finite() {
            return;
        }
        let avail = free.shrink2(vec2(60.0, 80.0));
        let z = (avail.width() / b.width().max(1.0)).min(avail.height() / b.height().max(1.0)).clamp(0.1, 1.0);
        self.graph.zoom = z;
        self.graph.pan = free.center() - self.graph.origin - b.center().to_vec2() * z;
    }

    fn reset_graph_zoom(&mut self) {
        let c = self.graph.hover.unwrap_or(self.free_area.center());
        self.graph.zoom_at(c, 1.0);
    }

    fn graph_delete(&mut self, keep_links: bool) {
        let g = &mut self.graph;
        if let Some(l) = g.sel_link.take() {
            g.doc.disconnect(l.to, l.input);
            g.touch();
            return;
        }
        if let Some(f) = g.sel_frame.take() {
            g.doc.frames.retain(|x| x.id != f);
            g.moved = true;
            return;
        }
        let ids = g.picked();
        if ids.is_empty() {
            return;
        }
        for id in ids {
            if keep_links {
                g.doc.remove_keeping_links(id);
            } else {
                g.doc.remove(id);
            }
        }
        g.clear_selection();
        g.prune_selection();
        g.touch();
    }

    fn graph_copy(&mut self) {
        let ids = self.graph.picked();
        if !ids.is_empty() {
            self.graph.clip = Some(self.graph.doc.extract(&ids, false));
        }
    }

    fn graph_paste(&mut self) {
        let Some((nodes, links)) = self.graph.clip.clone() else { return };
        let lo = nodes.iter().fold([f32::MAX, f32::MAX], |a, n| [a[0].min(n.pos[0]), a[1].min(n.pos[1])]);
        let at = self.graph.hover.map(|h| self.graph.to_graph(h)).unwrap_or([lo[0] + 40.0, lo[1] + 40.0]);
        let ids = self.graph.doc.insert_copies(&nodes, &links, [at[0] - lo[0], at[1] - lo[1]]);
        self.graph_select_many(ids);
    }

    fn graph_duplicate(&mut self, links: bool) {
        let ids = self.graph.picked();
        if ids.is_empty() {
            return;
        }
        let (nodes, l) = self.graph.doc.extract(&ids, links);
        let new = self.graph.doc.insert_copies(&nodes, &l, [GRID * 2.0, GRID * 2.0]);
        self.graph_select_many(new);
    }

    pub(super) fn graph_select_many(&mut self, ids: Vec<u32>) {
        let g = &mut self.graph;
        g.clear_selection();
        g.sel = ids.last().copied();
        g.selected.extend(ids);
        g.touch();
    }

    /// `H`: the selected nodes on one row (the picked node's); `V`: in one column.
    pub(in crate::ui) fn graph_align(&mut self, horizontal: bool) {
        let g = &mut self.graph;
        let ids = g.picked();
        let Some(anchor) = g.sel.or(ids.first().copied()).and_then(|id| g.doc.node(id)).map(|n| n.pos) else { return };
        if ids.len() < 2 {
            return;
        }
        for id in ids {
            if let Some(n) = g.doc.node_mut(id) {
                if horizontal {
                    n.pos[1] = anchor[1];
                } else {
                    n.pos[0] = anchor[0];
                }
            }
        }
        g.moved = true;
    }

    /// Even spacing between the selected nodes, from the first to the last along x (or y).
    pub(in crate::ui) fn graph_distribute(&mut self, horizontal: bool) {
        let g = &mut self.graph;
        let k = if horizontal { 0 } else { 1 };
        let mut ids: Vec<(u32, f32)> = g.picked().into_iter().filter_map(|id| g.doc.node(id).map(|n| (id, n.pos[k]))).collect();
        if ids.len() < 3 {
            return;
        }
        ids.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (a, b) = (ids[0].1, ids[ids.len() - 1].1);
        let step = (b - a) / (ids.len() - 1) as f32;
        for (i, (id, _)) in ids.iter().enumerate() {
            if let Some(n) = g.doc.node_mut(*id) {
                n.pos[k] = a + step * i as f32;
            }
        }
        g.moved = true;
    }

    pub(in crate::ui) fn graph_snap(&mut self) {
        let g = &mut self.graph;
        for id in g.picked() {
            if let Some(n) = g.doc.node_mut(id) {
                n.pos = n.pos.map(|v| (v / GRID).round() * GRID);
            }
        }
        g.moved = true;
    }

    fn graph_toggle_disabled(&mut self) {
        let g = &mut self.graph;
        let ids = g.picked();
        let off = ids.iter().any(|id| g.doc.node(*id).is_some_and(|n| !n.disabled));
        for id in ids {
            if let Some(n) = g.doc.node_mut(id) {
                n.disabled = off;
            }
        }
        g.touch();
    }

    /// A frame around the selected nodes (or in the middle of the view).
    pub(in crate::ui) fn graph_add_frame(&mut self) {
        let g = &mut self.graph;
        let rect = match g.bounds(&g.picked()).filter(|_| !g.selected.is_empty()) {
            Some(b) => [b.min.x - GRID, b.min.y - GRID * 2.0, b.width() + GRID * 2.0, b.height() + GRID * 3.0],
            None => {
                let c = g.to_graph(self.free_area.center());
                [c[0] - 160.0, c[1] - 100.0, 320.0, 200.0]
            }
        };
        let id = g.doc.add_frame("Frame", rect);
        g.sel_frame = Some(id);
        g.frame_edit = Some((id, "Frame".into()));
        g.frame_focus = true;
        g.moved = true;
    }

    fn open_add_popup(&mut self, at: Pos2) {
        let g = &mut self.graph;
        g.add = Some(at);
        g.add_k = 0.0;
        g.add_find.clear();
        g.add_sel = 0;
        g.add_top = 0;
    }

    pub(in crate::ui) fn graph_undo(&mut self, redo: bool) {
        let g = &mut self.graph;
        let now = g.root();
        let (from, to) = if redo { (&mut g.redo, &mut g.undo) } else { (&mut g.undo, &mut g.redo) };
        let Some(prev) = from.pop() else { return };
        to.push(now);
        self.graph.set_root(prev.clone());
        let g = &mut self.graph;
        g.last = Some((prev, 0.0));
        g.prune_selection();
        g.touch();
    }

    /// A key while MATERIAL mode shows the graph; `false` leaves it to the rest of the app.
    pub(crate) fn graph_key(&mut self, key: &Key, m: ModifiersState, repeat: bool) -> bool {
        let (ctrl, shift, alt) = (m.control_key(), m.shift_key(), m.alt_key());
        let ch = match key {
            Key::Character(c) => c.to_lowercase().chars().next(),
            _ => None,
        };
        if self.graph.v2.hover && !ctrl && !alt && !repeat {
            let ch = match key {
                Key::Character(c) => c.to_lowercase().chars().next(),
                Key::Named(NamedKey::Space) => Some(' '),
                _ => None,
            };
            match ch {
                Some(' ') => self.graph.v2.tile = !self.graph.v2.tile,
                Some('f') => self.graph.v2.fit(),
                Some('z') => self.graph.v2.actual_size(),
                _ => {}
            }
            if matches!(ch, Some(' ' | 'f' | 'z')) {
                return true;
            }
        }
        if let Key::Named(named) = key {
            match named {
                NamedKey::Escape => {
                    let g = &mut self.graph;
                    (g.wire, g.marquee, g.cut, g.add, g.find, g.lib_drag, g.add_wire, g.frame_edit) = (None, None, None, None, None, None, None, None);
                }
                NamedKey::F2 if !ctrl && !alt && !shift => self.next_mark(),
                NamedKey::Delete => self.graph_delete(false),
                NamedKey::Backspace => self.graph_delete(true),
                NamedKey::Space if !ctrl && !alt && !shift && !repeat => {
                    let at = self.graph.hover.unwrap_or(self.free_area.center());
                    self.open_add_popup(at);
                }
                _ => return false,
            }
            return true;
        }
        let Some(c) = ch else { return false };
        if repeat && !(ctrl && matches!(c, 'z' | 'y')) {
            return matches!(c, 'a' | 'c' | 'v' | 'd' | 'f' | 'z' | 'h' | 's' | 'x' | 'g' | '1' | '2' | '3');
        }
        match (c, ctrl, shift) {
            ('z' | 'y', true, _) if self.graph.link.is_some() => return false,
            ('z', true, _) => self.graph_undo(false),
            ('y', true, _) => self.graph_undo(true),
            ('a', true, _) => {
                let ids = self.graph.doc.nodes.iter().map(|n| n.id).collect();
                self.graph_select_many(ids);
                self.graph.changed = false;
            }
            ('c', true, _) => self.graph_copy(),
            ('v', true, _) => self.graph_paste(),
            ('d', true, shift) => self.graph_duplicate(!shift),
            ('d', false, true) => self.graph_toggle_disabled(),
            ('f', true, _) => self.graph.find = Some((String::new(), 0)),
            ('f', false, false) => self.fit_graph(),
            ('z', false, false) => self.reset_graph_zoom(),
            ('h', false, false) => self.graph_align(true),
            ('v', false, false) => self.graph_align(false),
            ('s', false, false) => self.graph_snap(),
            ('x', false, false) => {
                if self.graph.sel.is_some_and(|id| self.graph.doc.swap_inputs(id)) {
                    self.graph.touch();
                }
            }
            // layer keys elsewhere; the reference's link modes do not apply to these graphs
            ('x' | 'g', true, _) | ('1' | '2' | '3', false, false) => {}
            _ => return false,
        }
        true
    }

    /// Record the loose graph's state for its own undo (a layer's graph is undone with the layers).
    pub(in crate::ui) fn graph_record_undo(&mut self, now: f64) {
        let g = &mut self.graph;
        if g.link.is_some() {
            g.last = None;
            g.undo.clear();
            g.redo.clear();
            return;
        }
        let root = g.root();
        match &g.last {
            Some((prev, _)) if prev.id != root.id => {
                g.undo.clear();
                g.redo.clear();
                g.last = Some((root, now));
            }
            Some((prev, t)) if *prev != root => {
                if now - t > 0.7 || g.undo.is_empty() {
                    g.undo.push(prev.clone());
                    if g.undo.len() > 200 {
                        g.undo.remove(0);
                    }
                }
                g.redo.clear();
                g.last = Some((root, now));
            }
            Some(_) => {}
            None => g.last = Some((root, now)),
        }
    }

    /// The graph, as the background of MATERIAL mode (under the windows).
    pub(in crate::ui) fn graph_canvas(&mut self, ctx: &egui::Context) {
        self.graph.pump(ctx);
        self.graph_sync_link();
        self.graph.compact = self.config.graph_compact;
        self.graph.link_style = self.config.graph_links.min(2);
        let now = ctx.input(|i| i.time);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG_VIEWPORT)).show(ctx, |ui| {
            let full = ui.max_rect();
            // the work area fades in after a mode switch
            let f = ((now - self.mode_t) / 0.25).clamp(0.0, 1.0) as f32;
            ui.multiply_opacity(if theme::animation() == 0 { 1.0 } else { f * f * (3.0 - 2.0 * f) });
            let p = ui.painter().clone();
            let free = if self.free_area.is_finite() { self.free_area } else { full };
            self.graph.origin = free.min + vec2(30.0, 60.0);
            let (pointer, mods, scroll, zoom_delta, delta, pressed_mid, pressed_sec, sec_down, mid_down, prim_down, released) = ui.input(|i| {
                (
                    i.pointer.latest_pos(),
                    i.modifiers,
                    i.raw_scroll_delta,
                    i.zoom_delta(),
                    i.pointer.delta(),
                    i.pointer.button_pressed(egui::PointerButton::Middle),
                    i.pointer.button_pressed(egui::PointerButton::Secondary),
                    i.pointer.secondary_down(),
                    i.pointer.middle_down(),
                    i.pointer.primary_down(),
                    i.pointer.any_released(),
                )
            });
            let over = pointer.filter(|q| full.contains(*q) && ui.ctx().layer_id_at(*q) == Some(ui.layer_id()));
            self.graph.hover = over;

            // navigation: wheel zooms at the pointer (Shift faster), Alt + right drag zooms, the middle button or
            // Ctrl + right drag pans
            if let Some(q) = over {
                let wheel = scroll.y + scroll.x;
                if wheel != 0.0 && self.graph.add.is_none() {
                    let k = if mods.shift { 0.006 } else { 0.002 };
                    self.graph.zoom_at(q, self.graph.zoom * (wheel * k).exp());
                }
                if zoom_delta != 1.0 {
                    self.graph.zoom_at(q, self.graph.zoom * zoom_delta);
                }
                if pressed_mid || (pressed_sec && mods.ctrl) {
                    self.graph.nav = Some(Nav::Pan);
                } else if pressed_sec && mods.alt {
                    self.graph.nav = Some(Nav::Zoom(q));
                }
            }
            if !sec_down && !mid_down {
                self.graph.nav = None;
            }
            match self.graph.nav {
                Some(Nav::Pan) => self.graph.pan += delta,
                Some(Nav::Zoom(c)) => {
                    let k = if mods.shift { 0.015 } else { 0.005 };
                    self.graph.zoom_at(c, self.graph.zoom * ((delta.x - delta.y) * k).exp());
                }
                None => {}
            }
            let z = self.graph.zoom;

            draw_grid(&p, full, self.graph.origin + self.graph.pan, z, self.config.graph_grid == 1);

            // background: double-click (Space, the add tool) adds a node, a drag draws a marquee (Ctrl adds,
            // Shift removes) or cuts links with the cut tool
            let bg = ui.interact(full, ui.id().with("graph_bg"), Sense::click_and_drag());
            if bg.secondary_clicked() {
                self.graph.menu_at = pointer;
            }

            // links, and the one under the pointer
            let nodes: Vec<Card> = self.graph.doc.nodes.iter().map(Card::new).collect();
            let place = |id: u32| nodes.iter().find(|n| n.id == id);
            let style = self.graph.link_style;
            let curves: Vec<(Link, Vec<Pos2>)> = self
                .graph
                .doc
                .links
                .iter()
                .filter_map(|l| {
                    let s = self.graph.port(place(l.from)?, None);
                    let e = self.graph.port(place(l.to)?, Some(l.input as usize));
                    Some((*l, link_path(s, e, z, style)))
                })
                .collect();
            let busy = self.graph.wire.is_some() || self.graph.marquee.is_some() || self.graph.cut.is_some() || self.graph.lib_drag.is_some();
            let link_hover = over.filter(|_| !busy).and_then(|q| {
                curves
                    .iter()
                    .filter_map(|(l, pts)| {
                        let pts = pts.clone();
                        let d = pts.windows(2).map(|w| segment_distance(q, w[0], w[1])).fold(f32::MAX, f32::min);
                        (d < 5.0).then_some((d, *l, pts))
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))
            });
            let hovered_link = link_hover.as_ref().map(|h| h.1);
            if bg.double_clicked() || (bg.clicked() && self.graph.tool == 2) {
                if let Some(q) = bg.interact_pointer_pos() {
                    self.open_add_popup(q);
                }
            } else if bg.clicked() && self.graph.tool == 0 {
                match (&link_hover, mods.alt) {
                    (Some((_, l, _)), true) => {
                        // Alt + click on a link: a Dot node on it
                        if let Some(q) = bg.interact_pointer_pos() {
                            let g = self.graph.to_graph(q);
                            let dot = self.graph.doc.add("dot", [g[0] - DOT.x * 0.5, g[1] - DOT.y * 0.5]);
                            self.graph.doc.connect(dot, l.to, l.input);
                            self.graph.doc.connect(l.from, dot, 0);
                            self.graph.select_only(dot);
                            self.graph.touch();
                        }
                    }
                    (Some((_, l, _)), false) => {
                        self.graph.clear_selection();
                        self.graph.sel_link = Some(*l);
                    }
                    (None, _) if !mods.ctrl && !mods.shift => self.graph.clear_selection(),
                    _ => {}
                }
            }
            if self.graph.tool == 1 && bg.dragged_by(egui::PointerButton::Primary) {
                self.graph.pan += bg.drag_delta();
            }
            if bg.drag_started_by(egui::PointerButton::Primary) {
                if let Some(o) = bg.interact_pointer_pos() {
                    match self.graph.tool {
                        0 => self.graph.marquee = Some((o, if mods.ctrl { 1 } else if mods.shift { 2 } else { 0 })),
                        4 => self.graph.cut = Some(vec![o]),
                        _ => {}
                    }
                }
            }
            bg.context_menu(|ui| self.graph_canvas_menu(ui));

            // frames, under everything else
            self.draw_frames(ui, &p, mods);
            self.draw_marks(ui, &p);

            let sel_k: HashMap<u32, f32> = nodes
                .iter()
                .map(|c| (c.id, ui.ctx().animate_bool_with_time(ui.id().with(("gsel", c.id)), self.graph.selected.contains(&c.id), theme::anim(0.16))))
                .collect();
            for (l, b) in &curves {
                let hot = sel_k.get(&l.from).copied().unwrap_or(0.0).max(sel_k.get(&l.to).copied().unwrap_or(0.0));
                let picked = self.graph.sel_link == Some(*l);
                let col = if picked {
                    theme::TEXT
                } else if hovered_link == Some(*l) {
                    w::mix(Color32::from_gray(0x88), theme::accent(), hot)
                } else {
                    w::mix(Color32::from_gray(0x55), theme::accent(), hot)
                };
                let width = if picked || hovered_link == Some(*l) { 2.5 } else { 1.5 } * z.clamp(0.6, 1.5);
                p.add(egui::Shape::line(b.clone(), Stroke::new(width, col)));
            }

            // nodes
            let mut start_wire: Option<Wire> = None;
            let mut drag_by: Option<egui::Vec2> = None;
            let mut drag_done = false;
            let mut quick = None;
            let mut menu_node = None;
            let text = z >= 0.45;
            for card in &nodes {
                let Card { id, ref kind, disabled, ins, outs, .. } = *card;
                let r = self.graph.card_rect(card);
                if !r.expand(40.0).intersects(full) {
                    continue;
                }
                let resp = ui.interact(r, ui.id().with(("gnode", id)), Sense::click_and_drag());
                if mods.alt && resp.is_pointer_button_down_on() && prim_down {
                    quick = Some(id);
                }
                if resp.drag_started_by(egui::PointerButton::Primary) && !mods.alt {
                    if !self.graph.selected.contains(&id) {
                        if mods.ctrl {
                            self.graph.toggle_selected(id);
                        } else {
                            self.graph.select_only(id);
                        }
                    }
                    self.graph.sel = Some(id);
                }
                if resp.dragged_by(egui::PointerButton::Primary) && !mods.alt && self.graph.selected.contains(&id) {
                    drag_by = Some(resp.drag_delta() / z);
                }
                if resp.drag_stopped() {
                    drag_done = true;
                }
                if resp.clicked() && !mods.alt {
                    if mods.ctrl {
                        self.graph.toggle_selected(id);
                    } else {
                        self.graph.select_only(id);
                    }
                }
                if resp.double_clicked() {
                    self.graph.viewed = if self.graph.viewed == Some(id) { None } else { Some(id) };
                    self.graph.refresh = true;
                }
                if resp.secondary_clicked() && !self.graph.selected.contains(&id) {
                    self.graph.select_only(id);
                }
                resp.context_menu(|ui| menu_node = self.graph_node_menu(ui, id).or(menu_node));
                let s = sel_k.get(&id).copied().unwrap_or(0.0);
                let h = ui.ctx().animate_bool_with_time(resp.id.with("h"), resp.hovered(), theme::anim(0.16));
                let error = self.graph.errors.get(&id);
                let cr = corner(z);
                if kind == "dot" {
                    let round = if theme::radius_card() > 0 { egui::CornerRadius::same((r.width() * 0.5) as u8) } else { egui::CornerRadius::ZERO };
                    p.rect_filled(r, round, w::mix(theme::PANEL_ALT, theme::accent(), s));
                    p.rect_stroke(r, round, Stroke::new(1.0, w::mix(theme::BORDER_STRONG, theme::TEXT, h.max(s))), egui::StrokeKind::Inside);
                } else {
                    theme::glow(&p, r, theme::accent(), 0.5 * s, 8);
                    p.rect_filled(r, cr, theme::PANEL_ALT);
                    let edge = if error.is_some() && !disabled { theme::ERROR } else { w::mix(w::mix(theme::BORDER_STRONG, theme::TEXT_DIM, h), theme::accent(), s) };
                    let hd = Rect::from_min_size(r.min, vec2(r.width(), HEAD * z));
                    let top = egui::CornerRadius { nw: cr.nw, ne: cr.ne, sw: 0, se: 0 };
                    p.rect_filled(hd.shrink(1.0), top, w::mix(theme::PANEL, theme::SELECTED, s));
                    p.rect_stroke(r, cr, Stroke::new(1.0, edge), egui::StrokeKind::Inside);
                    if text {
                        let name = card.label.to_uppercase();
                        p.with_clip_rect(hd.shrink(2.0)).text(pos2(hd.min.x + 8.0 * z, hd.center().y), Align2::LEFT_CENTER, name, FontId::proportional(10.0 * z), theme::TEXT);
                        let tag = if self.graph.viewed == Some(id) { "2D" } else { "" };
                        p.text(pos2(hd.max.x - 6.0 * z, hd.center().y), Align2::RIGHT_CENTER, tag, FontId::proportional(8.0 * z), theme::accent());
                    }
                    let tr = Rect::from_min_size(pos2(r.min.x + 30.0 * z, hd.max.y + 8.0 * z), vec2(r.width() - 60.0 * z, r.height() - (HEAD + 16.0) * z));
                    let side = tr.width().min(tr.height());
                    let tr = Rect::from_center_size(tr.center(), vec2(side, side));
                    let thumb = if self.graph.compact { None } else { Some(()) };
                    match (thumb.and(self.graph.thumbs.get(&id)), error) {
                        _ if self.graph.compact => {}
                        (Some(t), _) => {
                            p.image(t.id(), tr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                        }
                        (None, Some(e)) if text => {
                            p.rect_filled(tr, 0.0, theme::WELL);
                            p.text(tr.center(), Align2::CENTER_CENTER, e.to_uppercase(), FontId::proportional(7.0 * z), theme::ERROR);
                        }
                        _ => {
                            p.rect_filled(tr, 0.0, theme::WELL);
                        }
                    }
                    if disabled {
                        p.rect_filled(r.shrink(1.0), cr, Color32::from_black_alpha(150));
                        if text {
                            p.text(tr.center(), Align2::CENTER_CENTER, "DISABLED", FontId::proportional(9.0 * z), theme::TEXT_DIM);
                        }
                    }
                }

                // pins: drag from one to link; on a fed input a drag moves the link (Ctrl: a new link from the same
                // source), Alt + click removes it; Alt + click on an output removes all its links
                let names = self.graph.doc.node(id).map(pn::input_names).unwrap_or_default();
                let pin = (11.0 * z).clamp(6.0, 15.0);
                let hit = (20.0 * z).clamp(14.0, 26.0);
                let pin_round = if theme::radius_card() > 0 { egui::CornerRadius::same((pin * 0.5) as u8) } else { egui::CornerRadius::ZERO };
                let show_names = text && (h > 0.0 || self.graph.wire.is_some_and(|w| matches!(w, Wire::Out(_))) && r.expand(30.0).contains(pointer.unwrap_or(Pos2::ZERO)));
                for k in 0..ins {
                    let c = self.graph.port(card, Some(k));
                    let pr = ui.interact(Rect::from_center_size(c, vec2(hit, hit)), ui.id().with(("gin", id, k)), Sense::click_and_drag());
                    let fed = self.graph.doc.source(id, k as u8);
                    let col = if pr.hovered() { theme::accent() } else if fed.is_some() { theme::TEXT } else { theme::TEXT_DIM };
                    p.rect_filled(Rect::from_center_size(c, vec2(pin, pin)), pin_round, col);
                    p.rect_stroke(Rect::from_center_size(c, vec2(pin, pin)), pin_round, Stroke::new(1.0, theme::BG_VIEWPORT), egui::StrokeKind::Outside);
                    let name = names.get(k).map_or("input", |n| n.as_ref());
                    if show_names && kind != "dot" {
                        p.text(c - vec2(8.0 * z, 0.0), Align2::RIGHT_CENTER, name.to_uppercase(), FontId::proportional(8.0 * z), theme::TEXT_DIM);
                    }
                    let pr = pr.on_hover_text(name);
                    if pr.clicked() && mods.alt && fed.is_some() {
                        self.graph.doc.disconnect(id, k as u8);
                        self.graph.touch();
                    }
                    if pr.drag_started_by(egui::PointerButton::Primary) && !mods.alt {
                        start_wire = Some(match fed {
                            Some(src) if mods.ctrl => Wire::Out(src),
                            Some(src) => {
                                self.graph.doc.disconnect(id, k as u8);
                                self.graph.touch();
                                Wire::Out(src)
                            }
                            None => Wire::In(id, k as u8),
                        });
                    }
                }
                for k in 0..outs {
                    let c = self.graph.port(card, None);
                    let pr = ui.interact(Rect::from_center_size(c, vec2(hit, hit)), ui.id().with(("gout", id, k)), Sense::click_and_drag());
                    let col = if pr.hovered() { theme::accent() } else { w::mix(theme::TEXT, theme::accent(), s) };
                    p.rect_filled(Rect::from_center_size(c, vec2(pin, pin)), pin_round, col);
                    p.rect_stroke(Rect::from_center_size(c, vec2(pin, pin)), pin_round, Stroke::new(1.0, theme::BG_VIEWPORT), egui::StrokeKind::Outside);
                    if pr.clicked() && mods.alt {
                        self.graph.doc.links.retain(|l| l.from != id);
                        self.graph.touch();
                    }
                    if pr.drag_started_by(egui::PointerButton::Primary) && !mods.alt {
                        start_wire = Some(Wire::Out(id));
                    }
                }
            }
            if quick != self.graph.quick {
                self.graph.quick = quick;
                self.graph.refresh = true;
            }
            if let Some(d) = drag_by {
                for id in self.graph.picked() {
                    if let Some(n) = self.graph.doc.node_mut(id) {
                        n.pos[0] += d.x;
                        n.pos[1] += d.y;
                    }
                }
            }
            if drag_done {
                if self.graph.snap {
                    for id in self.graph.picked() {
                        if let Some(n) = self.graph.doc.node_mut(id) {
                            n.pos = n.pos.map(|v| (v / GRID).round() * GRID);
                        }
                    }
                }
                self.graph.moved = true;
            }
            if let Some(act) = menu_node {
                self.graph_node_act(act);
            }

            // the link being drawn snaps to the nearest pin of the node under the pointer
            if let Some(w) = start_wire {
                self.graph.wire = Some(w);
            }
            if let (Some(w), Some(q)) = (self.graph.wire, pointer) {
                let doc = &self.graph.doc;
                let target = nodes
                    .iter()
                    .filter(|c| match w {
                        Wire::Out(from) => c.ins > 0 && c.id != from && !doc.depends_on(from, c.id),
                        Wire::In(to, _) => c.outs > 0 && c.id != to && !doc.depends_on(c.id, to),
                    })
                    .filter_map(|c| {
                        let r = self.graph.card_rect(c).expand(12.0 * z);
                        let best = match w {
                            Wire::Out(_) => (0..c.ins).map(|k| (self.graph.port(c, Some(k)), k as u8)).min_by(|a, b| a.0.distance(q).total_cmp(&b.0.distance(q)))?,
                            Wire::In(..) => (self.graph.port(c, None), 0),
                        };
                        (r.contains(q) || best.0.distance(q) < 16.0).then_some((c.id, best.1, best.0))
                    })
                    .min_by(|a, b| a.2.distance(q).total_cmp(&b.2.distance(q)));
                let anchor = match w {
                    Wire::Out(from) => place(from).map(|c| self.graph.port(c, None)),
                    Wire::In(to, k) => place(to).map(|c| self.graph.port(c, Some(k as usize))),
                };
                if let Some(a) = anchor {
                    let end = target.map_or(q, |t| t.2);
                    let b = match w {
                        Wire::Out(_) => link_path(a, end, z, style),
                        Wire::In(..) => link_path(end, a, z, style),
                    };
                    p.add(egui::Shape::line(b, Stroke::new(2.0, theme::accent())));
                    if let Some(t) = target {
                        p.rect_stroke(Rect::from_center_size(t.2, vec2(20.0, 20.0) * z.clamp(0.7, 1.4)), 0.0, Stroke::new(1.5, theme::accent()), egui::StrokeKind::Outside);
                    }
                }
                if released {
                    self.graph.wire = None;
                    match (w, target) {
                        (Wire::Out(from), Some((to, input, _))) | (Wire::In(to, input), Some((from, _, _))) => {
                            if self.graph.doc.connect(from, to, input) {
                                self.graph.touch();
                            } else {
                                self.status = "That link would make a loop".into();
                            }
                        }
                        _ if over.is_some() => {
                            // dropped on the empty graph: pick the node to link it to
                            self.open_add_popup(q);
                            self.graph.add_wire = Some(w);
                        }
                        _ => {}
                    }
                }
            }

            // marquee and cut tool
            if let (Some((a, mode)), Some(q)) = (self.graph.marquee, pointer) {
                let mr = Rect::from_two_pos(a, q);
                p.rect_filled(mr, 0.0, w::mix(Color32::TRANSPARENT, theme::accent(), 0.08));
                p.rect_stroke(mr, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
                if !prim_down {
                    self.graph.marquee = None;
                    let hits: Vec<u32> = nodes.iter().filter(|c| self.graph.card_rect(c).intersects(mr)).map(|c| c.id).collect();
                    if mode == 0 {
                        self.graph.clear_selection();
                    }
                    for id in hits {
                        if mode == 2 {
                            self.graph.selected.remove(&id);
                        } else {
                            self.graph.selected.insert(id);
                        }
                    }
                    self.graph.sel = self.graph.sel.filter(|id| self.graph.selected.contains(id)).or(self.graph.selected.iter().next().copied());
                    self.graph.refresh = true;
                }
            }
            if let Some(path) = &mut self.graph.cut {
                if let Some(q) = pointer {
                    if path.last().is_none_or(|l| l.distance(q) > 3.0) {
                        path.push(q);
                    }
                }
                p.add(egui::Shape::line(path.clone(), Stroke::new(1.5, theme::ERROR)));
                if !prim_down {
                    let path = self.graph.cut.take().unwrap_or_default();
                    let cut: Vec<Link> = curves
                        .iter()
                        .filter(|(_, pts)| {
                            pts.windows(2).any(|s| path.windows(2).any(|c| segments_cross(s[0], s[1], c[0], c[1])))
                        })
                        .map(|c| c.0)
                        .collect();
                    if !cut.is_empty() {
                        self.graph.doc.links.retain(|l| !cut.contains(l));
                        self.graph.touch();
                    }
                }
            }

            // zoom indicator
            let zr = Rect::from_min_size(pos2(free.min.x + 12.0, free.max.y - 38.0), vec2(170.0, 26.0));
            p.rect_filled(zr, theme::radius(), theme::PANEL);
            p.rect_stroke(zr, theme::radius(), Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
            let parts: [(&str, f32, &str); 4] = [("-", 26.0, "Zoom out (wheel)"), ("", 62.0, "100% (Z)"), ("+", 26.0, "Zoom in (wheel)"), ("FIT", 56.0, "Fit in view (F)")];
            let mut x = zr.min.x;
            for (k, (t, ww, tip)) in parts.into_iter().enumerate() {
                let br = Rect::from_min_size(pos2(x, zr.min.y), vec2(ww, zr.height()));
                x += ww;
                let resp = ui.interact(br, ui.id().with(("gzoom", k)), Sense::click()).on_hover_text(tip);
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), theme::anim(0.16));
                p.rect_filled(br.shrink(1.0), 0.0, w::mix(Color32::TRANSPARENT, theme::TEXT, h));
                let label = if k == 1 { format!("{:.0}%", self.graph.zoom * 100.0) } else { t.to_string() };
                p.text(br.center(), Align2::CENTER_CENTER, label, FontId::proportional(if k == 1 { 10.0 } else { 9.0 }), w::mix(theme::TEXT, theme::BG_VIEWPORT, h));
                if resp.clicked() {
                    let c = free.center();
                    match k {
                        0 => self.graph.zoom_at(c, self.graph.zoom / 1.25),
                        1 => self.graph.zoom_at(c, 1.0),
                        2 => self.graph.zoom_at(c, self.graph.zoom * 1.25),
                        _ => self.fit_graph(),
                    }
                }
            }

            // a node dragged in from the library
            if let Some(kind) = self.graph.lib_drag.clone() {
                if let Some(q) = pointer {
                    let gp = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("graph_lib_drag")));
                    let gr = Rect::from_center_size(q, node_size(&kind, pins(&kind).0, self.graph.compact) * z);
                    gp.rect_filled(gr, 0.0, w::mix(Color32::TRANSPARENT, theme::PANEL_ALT, 0.8));
                    gp.rect_stroke(gr, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
                    gp.text(gr.center(), Align2::CENTER_CENTER, label(&kind).to_uppercase(), FontId::proportional((10.0 * z).max(8.0)), theme::TEXT);
                }
                if released {
                    self.graph.lib_drag = None;
                    if let Some(q) = over {
                        self.add_graph_node(&kind, q);
                    }
                }
            }
        });
        self.graph_record_undo(now);
        self.graph_after_frame();
    }

    fn draw_frames(&mut self, ui: &mut egui::Ui, p: &egui::Painter, mods: egui::Modifiers) {
        let z = self.graph.zoom;
        let frames = self.graph.doc.frames.clone();
        for fr in frames {
            let r = Rect::from_min_size(self.graph.to_screen([fr.rect[0], fr.rect[1]]), vec2(fr.rect[2], fr.rect[3]) * z);
            let picked = self.graph.sel_frame == Some(fr.id);
            let tint = fr.color.map(|c| Color32::from_rgb(c[0], c[1], c[2]));
            let cr = corner(z);
            p.rect_filled(r, cr, tint.map_or(Color32::from_white_alpha(6), |c| c.gamma_multiply(0.10)));
            let edge = if picked { theme::accent() } else { tint.map_or(theme::BORDER_STRONG, |c| c.gamma_multiply(0.7)) };
            p.rect_stroke(r, cr, Stroke::new(1.0, edge), egui::StrokeKind::Inside);
            let hd = Rect::from_min_size(r.min, vec2(r.width(), (22.0 * z).max(10.0)));
            p.rect_filled(hd.shrink(1.0), egui::CornerRadius { nw: cr.nw, ne: cr.ne, sw: 0, se: 0 }, tint.map_or(Color32::from_white_alpha(10), |c| c.gamma_multiply(0.35)));
            let head = ui.interact(hd, ui.id().with(("gframe", fr.id)), Sense::click_and_drag());
            let editing = self.graph.frame_edit.as_ref().is_some_and(|e| e.0 == fr.id);
            if editing {
                let mut t = self.graph.frame_edit.as_ref().map(|e| e.1.clone()).unwrap_or_default();
                let te = ui.put(hd.shrink2(vec2(6.0, 2.0)), egui::TextEdit::singleline(&mut t).frame(false).font(FontId::proportional((10.0 * z).max(8.0))));
                if std::mem::take(&mut self.graph.frame_focus) {
                    te.request_focus();
                    // the whole name is picked: typing replaces it
                    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), te.id).unwrap_or_default();
                    let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(t.chars().count()));
                    state.cursor.set_char_range(Some(all));
                    state.store(ui.ctx(), te.id);
                }
                let done = te.lost_focus() || (!te.has_focus() && ui.input(|i| i.pointer.any_pressed()));
                if done {
                    if let Some(f) = self.graph.doc.frames.iter_mut().find(|f| f.id == fr.id) {
                        f.title = if t.trim().is_empty() { "Frame".into() } else { t.trim().to_string() };
                    }
                    self.graph.frame_edit = None;
                    self.graph.moved = true;
                } else if let Some(e) = &mut self.graph.frame_edit {
                    e.1 = t;
                }
            } else if z >= 0.3 {
                p.with_clip_rect(hd).text(pos2(hd.min.x + 8.0 * z, hd.center().y), Align2::LEFT_CENTER, fr.title.to_uppercase(), FontId::proportional((10.0 * z).max(6.0)), theme::TEXT_DIM);
            }
            if head.clicked() || head.drag_started() {
                self.graph.clear_selection();
                self.graph.sel_frame = Some(fr.id);
            }
            if head.double_clicked() {
                self.graph.frame_edit = Some((fr.id, fr.title.clone()));
                self.graph.frame_focus = true;
            }
            let mut act = None;
            head.context_menu(|ui| {
                ui.set_min_width(190.0);
                if ui.button("Rename").clicked() {
                    act = Some(FrameAct::Rename);
                    ui.close_menu();
                }
                ui.label(RichText::new("COLOR").size(8.0).color(theme::TEXT_DIM));
                ui.horizontal(|ui| {
                    for c in FRAME_COLORS {
                        let (sr, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                        ui.painter().rect_filled(sr.shrink(2.0), 0.0, Color32::from_rgb(c[0], c[1], c[2]));
                        if fr.color == Some(c) {
                            ui.painter().rect_stroke(sr, 0.0, Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Inside);
                        }
                        if resp.clicked() {
                            act = Some(FrameAct::Color(Some(c)));
                            ui.close_menu();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let mut c = fr.color.map_or(Color32::GRAY, |c| Color32::from_rgb(c[0], c[1], c[2]));
                    if ui.color_edit_button_srgba(&mut c).on_hover_text("Any color").changed() {
                        act = Some(FrameAct::Color(Some([c.r(), c.g(), c.b()])));
                    }
                    if ui.small_button("No color").clicked() {
                        act = Some(FrameAct::Color(None));
                        ui.close_menu();
                    }
                });
                ui.separator();
                if ui.button("Select the nodes inside").clicked() {
                    act = Some(FrameAct::Select);
                    ui.close_menu();
                }
                if ui.button(RichText::new("Delete frame   Del").color(theme::ERROR)).clicked() {
                    act = Some(FrameAct::Delete);
                    ui.close_menu();
                }
            });
            match act {
                Some(FrameAct::Rename) => {
                    self.graph.frame_edit = Some((fr.id, fr.title.clone()));
                    self.graph.frame_focus = true;
                }
                Some(FrameAct::Color(c)) => {
                    if let Some(f) = self.graph.doc.frames.iter_mut().find(|f| f.id == fr.id) {
                        f.color = c;
                    }
                    self.graph.moved = true;
                }
                Some(FrameAct::Select) => {
                    let area = Rect::from_min_size(pos2(fr.rect[0], fr.rect[1]), vec2(fr.rect[2], fr.rect[3]));
                    let ids: Vec<u32> = self.graph.doc.nodes.iter().filter(|n| area.contains(self.graph.middle(n))).map(|n| n.id).collect();
                    self.graph_select_many(ids);
                    self.graph.changed = false;
                }
                Some(FrameAct::Delete) => {
                    self.graph.doc.frames.retain(|f| f.id != fr.id);
                    self.graph.sel_frame = None;
                    self.graph.moved = true;
                }
                None => {}
            }
            if head.drag_started_by(egui::PointerButton::Primary) {
                // the nodes inside move with it
                let inside: Vec<u32> = self
                    .graph
                    .doc
                    .nodes
                    .iter()
                    .filter(|n| {
                        Rect::from_min_size(pos2(fr.rect[0], fr.rect[1]), vec2(fr.rect[2], fr.rect[3])).contains(self.graph.middle(n))
                    })
                    .map(|n| n.id)
                    .collect();
                self.graph.frame_drag = Some((fr.id, inside));
            }
            if head.dragged_by(egui::PointerButton::Primary) && !mods.alt {
                let d = head.drag_delta() / z;
                if let Some(f) = self.graph.doc.frames.iter_mut().find(|f| f.id == fr.id) {
                    f.rect[0] += d.x;
                    f.rect[1] += d.y;
                }
                if let Some((_, ids)) = self.graph.frame_drag.clone() {
                    for id in ids {
                        if let Some(n) = self.graph.doc.node_mut(id) {
                            n.pos[0] += d.x;
                            n.pos[1] += d.y;
                        }
                    }
                }
            }
            let grip = Rect::from_min_size(r.max - vec2(12.0, 12.0), vec2(12.0, 12.0));
            let gresp = ui.interact(grip, ui.id().with(("gframe_size", fr.id)), Sense::drag());
            if gresp.hovered() || gresp.dragged() || picked {
                p.line_segment([grip.left_bottom(), grip.right_top()], Stroke::new(1.0, theme::TEXT_DIM));
            }
            if gresp.dragged() {
                let d = gresp.drag_delta() / z;
                if let Some(f) = self.graph.doc.frames.iter_mut().find(|f| f.id == fr.id) {
                    f.rect[2] = (f.rect[2] + d.x).max(80.0);
                    f.rect[3] = (f.rect[3] + d.y).max(60.0);
                }
            }
            if head.drag_stopped() || gresp.drag_stopped() {
                self.graph.frame_drag = None;
                self.graph.moved = true;
            }
        }
    }

    fn graph_canvas_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(200.0);
        let at = self.graph.menu_at.unwrap_or(self.free_area.center());
        if ui.button("Add node...   Space").clicked() {
            self.open_add_popup(at);
            ui.close_menu();
        }
        if ui.add_enabled(self.graph.clip.is_some(), egui::Button::new("Paste   Ctrl+V")).clicked() {
            self.graph.hover = Some(at);
            self.graph_paste();
            ui.close_menu();
        }
        if ui.button("Add frame").clicked() {
            self.graph_add_frame();
            ui.close_menu();
        }
        if ui.button("Add navigation pin   F2 visits").clicked() {
            let g = self.graph.to_graph(at);
            self.graph.doc.marks.push(g);
            self.graph.moved = true;
            ui.close_menu();
        }
        if self.insert_graph_menu(ui, at) {
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Select all   Ctrl+A").clicked() {
            let ids = self.graph.doc.nodes.iter().map(|n| n.id).collect();
            self.graph_select_many(ids);
            self.graph.changed = false;
            ui.close_menu();
        }
        if ui.button("Fit in view   F").clicked() {
            self.fit_graph();
            ui.close_menu();
        }
        if ui.button("Reset zoom   Z").clicked() {
            self.graph.hover = Some(at);
            self.reset_graph_zoom();
            ui.close_menu();
        }
    }

    fn graph_node_menu(&mut self, ui: &mut egui::Ui, id: u32) -> Option<NodeAct> {
        ui.set_min_width(220.0);
        let mut act = None;
        let viewed = self.graph.viewed == Some(id);
        let disabled = self.graph.doc.node(id).is_some_and(|n| n.disabled);
        let inner = self.graph.doc.node(id).and_then(|n| pn::inner_scope(&n.kind));
        if let Some(sc) = inner {
            if ui.button(if sc == pn::Scope::Function { "Edit the function" } else { "Open the subgraph" }).clicked() {
                act = Some(NodeAct::Open(id));
                ui.close_menu();
            }
            ui.separator();
        }
        if self.graph.scope() == pn::Scope::Graph && ui.button("Group in a subgraph").clicked() {
            act = Some(NodeAct::Group);
            ui.close_menu();
        }
        let items: [(&str, NodeAct); 10] = [
            (if viewed { "Stop showing in 2D view" } else { "Show in 2D view" }, NodeAct::View(id)),
            (if disabled { "Enable   Shift+D" } else { "Disable   Shift+D" }, NodeAct::Disable),
            ("Duplicate   Ctrl+D", NodeAct::Duplicate(true)),
            ("Duplicate without links   Ctrl+Shift+D", NodeAct::Duplicate(false)),
            ("Copy   Ctrl+C", NodeAct::Copy),
            ("Swap the first two links   X", NodeAct::Swap(id)),
            ("Frame around the selection", NodeAct::Frame),
            ("Align horizontally   H", NodeAct::Align(true)),
            ("Align vertically   V", NodeAct::Align(false)),
            ("Delete, keep the links   Backspace", NodeAct::Delete(true)),
        ];
        for (k, (name, a)) in items.into_iter().enumerate() {
            if k == 2 || k == 5 || k == 9 {
                ui.separator();
            }
            if ui.button(name).clicked() {
                act = Some(a);
                ui.close_menu();
            }
        }
        if ui.button(RichText::new("Delete   Del").color(theme::ERROR)).clicked() {
            act = Some(NodeAct::Delete(false));
            ui.close_menu();
        }
        act
    }

    fn graph_node_act(&mut self, act: NodeAct) {
        match act {
            NodeAct::View(id) => {
                self.graph.viewed = if self.graph.viewed == Some(id) { None } else { Some(id) };
                self.graph.refresh = true;
            }
            NodeAct::Open(id) => self.open_inner_graph(id),
            NodeAct::Group => self.group_selection(),
            NodeAct::Swap(id) => {
                if self.graph.doc.swap_inputs(id) {
                    self.graph.touch();
                }
            }
            NodeAct::Disable => self.graph_toggle_disabled(),
            NodeAct::Duplicate(links) => self.graph_duplicate(links),
            NodeAct::Copy => self.graph_copy(),
            NodeAct::Frame => self.graph_add_frame(),
            NodeAct::Align(h) => self.graph_align(h),
            NodeAct::Delete(keep) => self.graph_delete(keep),
        }
    }

    /// Ctrl+F: find a node of the graph by name and bring it into view.
    pub(in crate::ui) fn graph_finder(&mut self, ctx: &egui::Context) {
        let Some((mut q, mut at)) = self.graph.find.clone() else { return };
        let free = self.free_area;
        if !free.is_finite() {
            return;
        }
        let r = Rect::from_min_size(pos2(free.center().x - 180.0, free.min.y + 44.0), vec2(360.0, 220.0));
        let needle = q.to_lowercase();
        let hits: Vec<(u32, String)> = self
            .graph
            .doc
            .nodes
            .iter()
            .map(|n| (n.id, node_label(n)))
            .filter(|(_, l)| needle.split_whitespace().all(|t| l.to_lowercase().contains(t)))
            .collect();
        let (up, down, enter, esc) = ctx.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
        if up {
            at = at.saturating_sub(1);
        }
        if down {
            at = (at + 1).min(hits.len().saturating_sub(1));
        }
        let mut go = enter.then_some(at);
        egui::Area::new(egui::Id::new("graph_find")).order(egui::Order::Foreground).fixed_pos(r.min).show(ctx, |ui| {
            let (_, _) = ui.allocate_exact_size(r.size(), Sense::hover());
            let p = ui.painter().clone();
            theme::glow(&p, r, Color32::BLACK, 0.6, 20);
            p.rect_filled(r, 0.0, theme::PANEL);
            p.rect_stroke(r, 0.0, Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG), egui::StrokeKind::Inside);
            p.text(pos2(r.min.x + 12.0, r.min.y + 16.0), Align2::LEFT_CENTER, "FIND IN GRAPH >", FontId::proportional(10.0), theme::TEXT);
            let fr = Rect::from_min_size(pos2(r.min.x + 10.0, r.min.y + 30.0), vec2(r.width() - 20.0, 24.0));
            p.rect_filled(fr, 0.0, theme::WELL);
            p.rect_stroke(fr, 0.0, Stroke::new(1.0, theme::accent()), egui::StrokeKind::Inside);
            ui.put(fr.shrink2(vec2(8.0, 3.0)), egui::TextEdit::singleline(&mut q).frame(false).hint_text("NODE NAME")).request_focus();
            let mut y = fr.max.y + 6.0;
            for (k, (_, l)) in hits.iter().enumerate().skip(at.saturating_sub(5)).take(6) {
                let ir = Rect::from_min_size(pos2(r.min.x + 2.0, y), vec2(r.width() - 4.0, 24.0));
                y += 24.0;
                let resp = ui.interact(ir, ui.id().with(("gfind", k)), Sense::click());
                let on = k == at || resp.hovered();
                p.rect_filled(ir, 0.0, if on { theme::TEXT } else { Color32::TRANSPARENT });
                p.text(pos2(ir.min.x + 12.0, ir.center().y), Align2::LEFT_CENTER, l.to_uppercase(), FontId::proportional(10.0), if on { theme::BG_VIEWPORT } else { theme::TEXT });
                if resp.clicked() {
                    go = Some(k);
                }
            }
            p.text(pos2(r.min.x + 12.0, r.max.y - 10.0), Align2::LEFT_CENTER, format!("ENTER SHOWS · ESC CLOSES · {} FOUND", hits.len()), FontId::proportional(8.0), theme::TEXT_DISABLED);
        });
        self.graph.find = Some((q, at));
        if let Some((id, _)) = go.and_then(|k| hits.get(k)) {
            self.graph.select_only(*id);
            if let Some(n) = self.graph.doc.node(*id) {
                let c = self.graph.middle(n);
                self.graph.pan = free.center() - self.graph.origin - c.to_vec2() * self.graph.zoom;
            }
            self.graph.find = None;
        }
        if esc {
            self.graph.find = None;
        }
    }
}

const FRAME_COLORS: [[u8; 3]; 6] = [[0x8a, 0x8a, 0x8a], [0xc0, 0x4b, 0x4b], [0xd0, 0x9a, 0x3a], [0x5f, 0xa8, 0x5a], [0x4a, 0x86, 0xc8], [0x93, 0x5c, 0xc8]];

#[derive(Clone, Copy)]
enum FrameAct {
    Rename,
    Color(Option<[u8; 3]>),
    Select,
    Delete,
}

#[derive(Clone, Copy)]
pub(super) enum NodeAct {
    View(u32),
    Open(u32),
    Group,
    Swap(u32),
    Disable,
    Duplicate(bool),
    Copy,
    Frame,
    Align(bool),
    Delete(bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(st: &mut AppState, c: &str, ctrl: bool, shift: bool) -> bool {
        let mut m = ModifiersState::empty();
        m.set(ModifiersState::CONTROL, ctrl);
        m.set(ModifiersState::SHIFT, shift);
        st.graph_key(&Key::Character(c.into()), m, false)
    }

    #[test]
    fn graph_keys_edit_the_graph_not_the_layers() {
        let mut st = AppState::new();
        st.sync_stacks();
        st.material = true;
        let a = st.active();
        let layers = st.stacks[a].layers.len();
        let n0 = st.graph.doc.nodes.len();
        let lv = st.graph.doc.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
        let src = st.graph.doc.source(lv, 0).unwrap();
        st.graph.select_only(lv);
        assert!(press(&mut st, "d", true, false));
        assert_eq!(st.graph.doc.nodes.len(), n0 + 1);
        let copy = st.graph.sel.unwrap();
        assert_eq!(st.graph.doc.source(copy, 0), Some(src), "Ctrl+D keeps the inputs");
        assert!(press(&mut st, "d", true, true));
        assert_eq!(st.graph.doc.source(st.graph.sel.unwrap(), 0), None, "Ctrl+Shift+D drops them");
        assert!(press(&mut st, "d", false, true));
        assert!(st.graph.doc.node(st.graph.sel.unwrap()).unwrap().disabled);
        assert!(st.graph_key(&Key::Named(NamedKey::Delete), ModifiersState::empty(), false));
        assert_eq!(st.graph.doc.nodes.len(), n0 + 1);
        assert_eq!(st.stacks[a].layers.len(), layers, "layers untouched");
        st.graph.select_only(copy);
        assert!(press(&mut st, "c", true, false));
        st.graph.hover = None;
        assert!(press(&mut st, "v", true, false));
        assert_eq!(st.graph.doc.nodes.len(), n0 + 2);
        assert!(!press(&mut st, "s", true, false), "Ctrl+S still saves the project");

        // the loose graph has its own undo
        st.graph_record_undo(0.0);
        let before = st.graph.doc.clone();
        st.graph.select_only(copy);
        st.graph_key(&Key::Named(NamedKey::Backspace), ModifiersState::empty(), false);
        st.graph_record_undo(1.0);
        assert!(st.graph.doc.node(copy).is_none());
        assert!(press(&mut st, "z", true, false));
        assert_eq!(st.graph.doc, before);
        assert!(press(&mut st, "y", true, false));
        assert!(st.graph.doc.node(copy).is_none());
    }

    #[test]
    fn frames_align_and_zoom() {
        let mut st = AppState::new();
        st.sync_stacks();
        st.free_area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0));
        let ids: Vec<u32> = st.graph.doc.nodes.iter().take(3).map(|n| n.id).collect();
        st.graph.clear_selection();
        st.graph.selected.extend(ids.iter().copied());
        st.graph.sel = Some(ids[0]);
        st.graph_align(true);
        let y = st.graph.doc.node(ids[0]).unwrap().pos[1];
        assert!(ids.iter().all(|id| st.graph.doc.node(*id).unwrap().pos[1] == y));
        st.graph_add_frame();
        let f = st.graph.doc.frames[0].rect;
        for id in &ids {
            let n = st.graph.doc.node(*id).unwrap();
            assert!(n.pos[0] >= f[0] && n.pos[0] + NODE.x <= f[0] + f[2] && n.pos[1] >= f[1] && n.pos[1] + NODE.y <= f[1] + f[3]);
        }
        let c = pos2(300.0, 200.0);
        let before = st.graph.to_graph(c);
        st.graph.zoom_at(c, 2.0);
        let after = st.graph.to_graph(c);
        assert!((before[0] - after[0]).abs() < 1e-3 && (before[1] - after[1]).abs() < 1e-3, "zoom keeps the point under the pointer");
        st.fit_graph();
        let b = st.graph.bounds(&ids).unwrap();
        let (lo, hi) = (st.graph.to_screen([b.min.x, b.min.y]), st.graph.to_screen([b.max.x, b.max.y]));
        assert!(st.free_area.contains(lo) && st.free_area.contains(hi), "F fits the selection");
    }
}
