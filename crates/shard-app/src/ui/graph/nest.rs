//! Graphs inside nodes: a function (pixel processor, value processor, FX-map) or a subgraph opens in the same canvas,
//! with a path of buttons back to the graphs around it. `Graph::doc` is the graph on the canvas; the ones around it
//! wait in `Graph::levels`, and `Graph::root` puts them together again.

use super::*;
use shard_model::penumbra::{GRAPH_INPUT, GRAPH_OUTPUT, SUBGRAPH};

/// A graph left on the way in: the node entered and where the canvas was.
pub(super) struct Level {
    doc: MaterialGraph,
    host: u32,
    pan: egui::Vec2,
    zoom: f32,
}

impl Graph {
    /// The whole graph: the outermost one, with every edit made inside its nodes.
    pub(in crate::ui) fn root(&self) -> MaterialGraph {
        self.levels.iter().rev().fold(self.doc.clone(), |inner, l| {
            let mut g = l.doc.clone();
            g.set_inner(l.host, inner);
            g
        })
    }

    /// The outermost graph's own settings (name, size, seed); its nodes may miss the edits made inside them.
    pub(in crate::ui) fn root_mut(&mut self) -> &mut MaterialGraph {
        self.levels.first_mut().map_or(&mut self.doc, |l| &mut l.doc)
    }

    pub(in crate::ui) fn root_ref(&self) -> &MaterialGraph {
        self.levels.first().map_or(&self.doc, |l| &l.doc)
    }

    /// Replace the whole graph, staying inside the nodes it still has.
    pub(super) fn set_root(&mut self, g: MaterialGraph) {
        let mut doc = g;
        let mut kept = Vec::new();
        for l in std::mem::take(&mut self.levels) {
            let Some(inner) = doc.node(l.host).and_then(|n| n.inner.clone()) else { break };
            kept.push(Level { doc: std::mem::replace(&mut doc, *inner), ..l });
        }
        self.levels = kept;
        self.doc = doc;
    }

    /// Nodes entered, from the outermost graph.
    pub(super) fn path(&self) -> Vec<u32> {
        self.levels.iter().map(|l| l.host).collect()
    }

    /// What the graph on the canvas is made of.
    pub(super) fn scope(&self) -> pn::Scope {
        self.levels.last().and_then(|l| pn::inner_scope(&l.doc.node(l.host)?.kind)).unwrap_or(pn::Scope::Graph)
    }

    /// The kind of the node entered.
    pub(super) fn host_kind(&self) -> Option<&str> {
        let l = self.levels.last()?;
        l.doc.node(l.host).map(|n| n.kind.as_str())
    }

    /// Results on their way are of the graph shown until now.
    fn forget_results(&mut self) {
        self.thumbs.clear();
        self.hists.clear();
        self.errors.clear();
        self.view_tex = None;
        self.shown = self.sent;
        self.shown_view = self.sent;
        self.refresh = true;
    }

    /// Open the graph inside node `id`.
    pub(super) fn enter(&mut self, id: u32) -> bool {
        let Some(node) = self.doc.node(id) else { return false };
        if pn::inner_scope(&node.kind).is_none() {
            return false;
        }
        let Some(inner) = node.inner.as_deref().cloned().or_else(|| pn::starting_inner(&node.kind)) else { return false };
        let doc = std::mem::replace(&mut self.doc, inner);
        self.levels.push(Level { doc, host: id, pan: self.pan, zoom: self.zoom });
        self.clear_selection();
        (self.viewed, self.quick) = (None, None);
        self.forget_results();
        true
    }

    /// Back to the graph `depth` nodes deep (0: the outermost).
    pub(super) fn leave_to(&mut self, depth: usize) {
        let mut host = None;
        while self.levels.len() > depth {
            let Some(l) = self.levels.pop() else { break };
            let inner = std::mem::replace(&mut self.doc, l.doc);
            self.doc.set_inner(l.host, inner);
            (self.pan, self.zoom) = (l.pan, l.zoom);
            host = Some(l.host);
        }
        if let Some(h) = host {
            self.select_only(h);
            (self.viewed, self.quick) = (None, None);
            self.forget_results();
        }
    }

    /// The graph and its path, for the bar and the buttons back.
    fn trail(&self) -> Vec<String> {
        let mut v = vec![self.root_ref().name.clone()];
        v.extend(self.levels.iter().filter_map(|l| l.doc.node(l.host)).map(node_label));
        v
    }
}

/// The name shown for a node: the user's or its kind's.
pub(super) fn node_label(n: &Node) -> String {
    n.name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| label(&n.kind))
}

impl AppState {
    pub(super) fn open_inner_graph(&mut self, id: u32) {
        if self.graph.enter(id) {
            self.fit_graph();
        }
    }

    pub(super) fn leave_inner_graph(&mut self, depth: usize) {
        self.graph.leave_to(depth);
    }

    /// The way back, over the graph's top left corner, while the graph of a node is open.
    pub(super) fn graph_trail(&mut self, ctx: &egui::Context) {
        let free = self.free_area;
        if self.graph.levels.is_empty() || !free.is_finite() {
            return;
        }
        let trail = self.graph.trail();
        let mut go = None;
        egui::Area::new(egui::Id::new("graph_trail")).order(egui::Order::Middle).fixed_pos(pos2(free.min.x + 12.0, free.min.y + 44.0)).fade_in(false).show(ctx, |ui| {
            let font = FontId::proportional(9.0);
            let widths: Vec<f32> = trail.iter().map(|t| ui.fonts(|f| f.layout_no_wrap(t.to_uppercase(), font.clone(), theme::TEXT).size().x) + 20.0).collect();
            let total = widths.iter().sum::<f32>() + 14.0 * (trail.len() - 1) as f32;
            let (r, _) = ui.allocate_exact_size(vec2(total, 26.0), Sense::hover());
            let p = ui.painter().clone();
            p.rect_filled(r, theme::radius(), theme::PANEL);
            p.rect_stroke(r, theme::radius(), Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
            let mut x = r.min.x;
            for (k, (t, ww)) in trail.iter().zip(&widths).enumerate() {
                let last = k + 1 == trail.len();
                let br = Rect::from_min_size(pos2(x, r.min.y), vec2(*ww, r.height()));
                let resp = ui.interact(br, ui.id().with(("trail", k)), if last { Sense::hover() } else { Sense::click() });
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() && !last, theme::anim(0.16));
                p.rect_filled(br.shrink(1.0), theme::radius(), w::mix(Color32::TRANSPARENT, theme::TEXT, h));
                let col = if last { theme::accent() } else { w::mix(theme::TEXT, theme::BG_VIEWPORT, h) };
                p.text(br.center(), Align2::CENTER_CENTER, t.to_uppercase(), font.clone(), col);
                x += ww;
                if !last {
                    crate::icons::draw(&p, Rect::from_center_size(pos2(x + 7.0, r.center().y), vec2(9.0, 9.0)), Icon::ChevronRight, theme::TEXT_DIM);
                    x += 14.0;
                    if resp.on_hover_text("Back to this graph").clicked() {
                        go = Some(k);
                    }
                }
            }
        });
        if let Some(k) = go {
            self.leave_inner_graph(k);
        }
    }

    /// The selected nodes become a subgraph node.
    pub(super) fn group_selection(&mut self) {
        let ids: Vec<u32> = self.graph.selected.iter().copied().collect();
        if self.graph.scope() == pn::Scope::Function {
            self.status = "A function cannot hold a subgraph".into();
            return;
        }
        match self.graph.doc.group(&ids, "Subgraph") {
            Ok(id) => {
                self.graph.select_only(id);
                self.graph.touch();
            }
            Err(e) => self.status = format!("Subgraph: {e}"),
        }
    }

    /// A copy of `g` as a subgraph node at `screen`: its outputs come out as a material (or the picture of its graph
    /// output).
    pub(super) fn insert_graph(&mut self, g: &MaterialGraph, screen: Pos2) {
        let at = self.graph.to_graph(screen);
        let id = self.graph.doc.add(SUBGRAPH, at);
        if let Some(n) = self.graph.doc.node_mut(id) {
            let mut inner = g.clone();
            (inner.source, inner.inherits) = (None, None);
            inner.overrides.clear();
            n.name = Some(g.name.clone());
            n.inner = Some(Box::new(inner));
        }
        self.graph.select_only(id);
        self.graph.touch();
    }

    /// Graphs that can go into this one: the project's others and the shelf's materials.
    pub(super) fn insertable_graphs(&self) -> (Vec<(usize, String)>, Vec<(std::path::PathBuf, String)>) {
        let loose = self.graph.looses.iter().enumerate().filter(|(i, _)| self.graph.link.is_some() || *i != self.graph.current).map(|(i, g)| (i, g.name.clone())).collect();
        let shelf = self.assets.iter().filter(|a| a.path.extension().is_some_and(|x| x.eq_ignore_ascii_case("shardmat"))).map(|a| (a.path.clone(), a.name.clone())).collect();
        (loose, shelf)
    }

    /// The menu entries that put another graph in this one; whether one was picked.
    pub(super) fn insert_graph_menu(&mut self, ui: &mut egui::Ui, at: Pos2) -> bool {
        if self.graph.scope() == pn::Scope::Function {
            return false;
        }
        let (loose, shelf) = self.insertable_graphs();
        let mut pick: Option<MaterialGraph> = None;
        ui.add_enabled_ui(!loose.is_empty() || !shelf.is_empty(), |ui| {
            ui.menu_button("Insert a graph", |ui| {
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for (i, name) in &loose {
                        if ui.button(name).clicked() {
                            pick = self.graph.looses.get(*i).cloned();
                        }
                    }
                    if !shelf.is_empty() {
                        ui.label(RichText::new("SHELF MATERIALS").size(8.0).color(theme::TEXT_DIM));
                    }
                    for (path, name) in &shelf {
                        if ui.button(name).clicked() {
                            match std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
                                Ok(g) => pick = Some(g),
                                Err(e) => self.status = format!("{name}: {e}"),
                            }
                        }
                    }
                });
            });
        });
        let Some(g) = pick else { return false };
        self.insert_graph(&g, at);
        true
    }

    /// F2: the next navigation pin in the middle of the view.
    pub(super) fn next_mark(&mut self) {
        let g = &mut self.graph;
        if g.doc.marks.is_empty() {
            self.status = "No navigation pins: right click the graph to add one".into();
            return;
        }
        g.mark = (g.mark + 1) % g.doc.marks.len();
        let m = g.doc.marks[g.mark];
        g.pan = self.free_area.center() - g.origin - vec2(m[0], m[1]) * g.zoom;
    }

    /// The navigation pins on the canvas; right click removes one.
    pub(super) fn draw_marks(&mut self, ui: &mut egui::Ui, p: &egui::Painter) {
        let mut remove = None;
        for (k, m) in self.graph.doc.marks.iter().enumerate() {
            let c = self.graph.to_screen(*m);
            let r = Rect::from_center_size(c, vec2(18.0, 18.0));
            let resp = ui.interact(r, ui.id().with(("gmark", k)), Sense::click());
            crate::icons::draw(p, r, Icon::Pin, if resp.hovered() { theme::TEXT } else { theme::accent() });
            p.text(pos2(r.max.x + 2.0, c.y), Align2::LEFT_CENTER, (k + 1).to_string(), FontId::proportional(9.0), theme::TEXT_DIM);
            if resp.on_hover_text("Navigation pin: F2 goes through them, right click removes it").secondary_clicked() {
                remove = Some(k);
            }
        }
        if let Some(k) = remove {
            self.graph.doc.marks.remove(k);
            self.graph.moved = true;
        }
    }
}

/// Kinds the add-node lists offer inside a graph: a function takes the result its host reads, a graph input or output
/// has a use only inside a subgraph.
pub(super) fn offered(kind: &pn::Kind, host: Option<&str>) -> bool {
    match kind.id.as_str() {
        pn::func::OUTPUT => host != Some(pn::FX_MAP),
        pn::func::FX_OUTPUT | "fn_number" | "fn_depth" | "fn_instance_random" => host == Some(pn::FX_MAP),
        GRAPH_INPUT | GRAPH_OUTPUT => host == Some(SUBGRAPH),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shard_model::Tweak;

    #[test]
    fn edits_inside_a_node_reach_the_whole_graph() {
        let mut st = AppState::new();
        st.sync_stacks();
        st.graph.touch();
        st.graph_after_frame();
        let before = st.graph.root();
        st.add_graph_node(pn::PIXEL_PROCESSOR, pos2(0.0, 0.0));
        let host = st.graph.sel.unwrap();
        st.graph_record_undo(0.0);
        st.open_inner_graph(host);
        assert_eq!((st.graph.path(), st.graph.scope()), (vec![host], pn::Scope::Function));
        st.add_graph_node("fn_float", pos2(0.0, 0.0));
        let num = st.graph.sel.unwrap();
        st.graph.doc.node_mut(num).unwrap().params.insert("value".into(), Tweak::Float(0.25));
        st.graph.doc.toggle_exposed(num, "value");
        st.graph.touch();
        st.graph_after_frame();
        let end = st.graph.doc.nodes.iter().find(|n| n.kind == pn::func::OUTPUT).unwrap().id;
        st.graph.doc.connect(num, end, 0);
        st.graph.touch();
        st.graph_record_undo(10.0);
        st.graph_after_frame();

        // saved, listed and undone as one graph, while the function is open
        let docs = st.graph.docs();
        assert_eq!(docs[0].nodes.len(), before.nodes.len() + 1);
        assert_eq!(docs[0].node(host).unwrap().inner.as_ref().unwrap().source(end, 0), Some(num));
        let r = pn::Evaluator::new(1 << 24).run(&docs[0], 32, &[host]);
        assert!(r[&host].as_ref().unwrap().data.iter().all(|v| *v == 0.25));
        st.graph_undo(false);
        assert_eq!(st.graph.path(), vec![host], "undo inside the function stays inside");
        assert!(st.graph.doc.node(num).is_none());
        st.graph_undo(true);
        assert_eq!(st.graph.doc.source(end, 0), Some(num));

        st.leave_inner_graph(0);
        assert!(st.graph.levels.is_empty());
        assert_eq!((st.graph.sel, st.graph.doc.clone()), (Some(host), docs[0].clone()));
        let spec = pn::specs(st.graph.doc.node(host).unwrap()).iter().find(|s| s.id == format!("{num}.value")).cloned();
        assert_eq!(spec.map(|s| s.default), Some(vec![0.25]), "the exposed number is a parameter of the node");

        // the node goes away with an undo: the canvas falls back to the graph around it
        st.open_inner_graph(host);
        st.graph.set_root(before.clone());
        assert!(st.graph.levels.is_empty() && st.graph.doc == before);
    }

    #[test]
    fn a_selection_becomes_a_subgraph_and_opens() {
        let mut st = AppState::new();
        st.sync_stacks();
        let lv = st.graph.doc.nodes.iter().find(|n| n.kind == "levels").unwrap().id;
        let maps = |g: &MaterialGraph| material_maps(g, &mut pn::Evaluator::new(1 << 26), 64);
        let before = maps(&st.graph.root());
        st.graph.select_only(lv);
        st.group_selection();
        let host = st.graph.sel.unwrap();
        assert_eq!(st.graph.doc.node(host).unwrap().kind, SUBGRAPH);
        assert!(maps(&st.graph.root()) == before, "{}", st.status);
        st.open_inner_graph(host);
        assert!(st.graph.doc.node(lv).is_some());
        assert_eq!(st.graph.scope(), pn::Scope::Graph);
        let ids: Vec<&str> = pn::kinds().iter().filter(|k| offered(k, st.graph.host_kind())).map(|k| k.id.as_str()).collect();
        assert!(ids.contains(&GRAPH_INPUT));
        st.leave_inner_graph(0);
        assert!(!pn::kinds().iter().filter(|k| offered(k, st.graph.host_kind())).any(|k| k.id == GRAPH_INPUT));
    }
}
