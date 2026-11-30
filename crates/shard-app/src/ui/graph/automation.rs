//! The commands of the automation connection (`crate::control`): read the app and the graph, edit the graph the
//! same way the canvas does (so a linked layer, the thumbnails, the 2D and 3D views follow at once), render a node,
//! picture the window.

use super::*;
use serde_json::{json, Map, Value};
use shard_model::Tweak;

fn num(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

fn id_of(v: &Value, key: &str) -> Result<u32, String> {
    v.get(key).and_then(Value::as_u64).map(|x| x as u32).ok_or_else(|| format!("'{key}' (a node id) is missing"))
}

fn hex(s: &str) -> Option<[f32; 3]> {
    let v = u32::from_str_radix(s.trim().trim_start_matches('#'), 16).ok()?;
    Some([(v >> 16 & 255) as f32 / 255.0, (v >> 8 & 255) as f32 / 255.0, (v & 255) as f32 / 255.0])
}

fn rgb(v: &Value) -> Option<[f32; 3]> {
    match v {
        Value::String(s) => hex(s),
        Value::Array(a) if a.len() >= 3 => Some([a[0].as_f64()? as f32, a[1].as_f64()? as f32, a[2].as_f64()? as f32]),
        _ => None,
    }
}

/// The value `v` given for parameter `spec`, as stored.
fn tweak(spec: &pn::ParamSpec, v: &Value) -> Result<Tweak, String> {
    let bad = || format!("bad value for '{}': {v}", spec.id);
    Ok(match &spec.kind {
        pn::ParamKind::Float { min, max, int } => {
            let x = v.as_f64().ok_or_else(bad)? as f32;
            let x = if *int { x.round() } else { x };
            Tweak::Float(x.clamp(min.min(*max), max.max(*min)))
        }
        pn::ParamKind::Choice(items) => match v {
            Value::String(s) => Tweak::Float(items.iter().position(|i| i.eq_ignore_ascii_case(s)).ok_or_else(|| format!("'{}' is one of {:?}", spec.id, items))? as f32),
            _ => Tweak::Float((v.as_f64().ok_or_else(bad)? as f32).round().clamp(0.0, items.len().saturating_sub(1) as f32)),
        },
        pn::ParamKind::Color => Tweak::Float3(rgb(v).ok_or_else(bad)?),
        pn::ParamKind::Gradient => {
            let a = v.as_array().ok_or_else(bad)?;
            let mut keys = Vec::new();
            if a.iter().all(Value::is_number) {
                keys = a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect();
            } else {
                for k in a {
                    let pos = k.get("pos").or(k.get(0)).and_then(Value::as_f64).ok_or_else(bad)? as f32;
                    let c = k.get("color").or(k.get(1)).and_then(rgb).ok_or_else(bad)?;
                    keys.extend([pos, c[0], c[1], c[2]]);
                }
            }
            if keys.len() < 4 || keys.len() % 4 != 0 {
                return Err(bad());
            }
            Tweak::List(keys)
        }
        pn::ParamKind::Curve => {
            let a = v.as_array().ok_or_else(bad)?;
            let pts: Vec<f32> = if a.iter().all(Value::is_number) {
                a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect()
            } else {
                a.iter().filter_map(|p| Some([p.get(0)?.as_f64()? as f32, p.get(1)?.as_f64()? as f32])).flatten().collect()
            };
            if pts.len() < 4 || pts.len() % 2 != 0 {
                return Err(bad());
            }
            Tweak::List(pts)
        }
    })
}

fn param_json(spec: &pn::ParamSpec) -> Value {
    let (ty, extra) = match &spec.kind {
        pn::ParamKind::Float { min, max, int } => (if *int { "int" } else { "float" }, json!({ "min": min, "max": max })),
        pn::ParamKind::Choice(items) => ("choice", json!({ "choices": items })),
        pn::ParamKind::Color => ("color", json!({ "note": "[r, g, b] 0..1 (sRGB) or \"#rrggbb\"" })),
        pn::ParamKind::Gradient => ("gradient", json!({ "note": "[{\"pos\": 0..1, \"color\": \"#rrggbb\" or [r,g,b]}, ...]" })),
        pn::ParamKind::Curve => ("curve", json!({ "note": "[[x, y], ...] 0..1, monotone cubic through the points" })),
    };
    let mut o = json!({ "id": spec.id, "label": spec.label, "type": ty, "default": spec.default });
    if let (Some(o), Some(e)) = (o.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    o
}

impl AppState {
    /// Settings > Automation, or `SHARD_CONTROL=1`.
    pub(crate) fn automation_wanted(&self) -> bool {
        self.config.automation || std::env::var("SHARD_CONTROL").is_ok_and(|v| v == "1")
    }

    /// Run the automation requests waiting (start of every frame).
    pub(crate) fn control_poll(&mut self) {
        let reqs = crate::control::pending();
        if reqs.is_empty() {
            return;
        }
        for r in reqs {
            if r.cmd == "app.screenshot" {
                self.graph.shots.push(r.reply);
                continue;
            }
            // a render can take seconds at the graph's full size: off the UI thread, so the window keeps drawing
            if r.cmd == "graph.render_node" {
                match self.control_render_args(&r.args) {
                    Ok((id, side)) => {
                        let (doc, ev, reply) = (self.graph.doc.clone(), self.graph.ctl_eval.clone(), r.reply);
                        let _ = std::thread::Builder::new().name("control-render".into()).spawn(move || {
                            let out = ev.lock().map_err(|e| e.to_string()).and_then(|mut ev| render_node(&mut ev, &doc, id, side));
                            let _ = reply.send(out);
                        });
                    }
                    Err(e) => {
                        let _ = r.reply.send(Err(e));
                    }
                }
                continue;
            }
            let out = self.control_cmd(&r.cmd, &r.args);
            let _ = r.reply.send(out);
        }
        self.graph_record_undo(self.mode_t.max(0.0) + self.edit_rev as f64 * 1e-3);
        self.graph_after_frame();
    }

    /// Screenshot requests for the next frame (answered by the window loop).
    pub(crate) fn take_shots(&mut self) -> Vec<std::sync::mpsc::Sender<Result<Value, String>>> {
        std::mem::take(&mut self.graph.shots)
    }

    fn control_cmd(&mut self, cmd: &str, a: &Value) -> Result<Value, String> {
        match cmd {
            "app.state" => Ok(self.control_state()),
            "app.set_mode" => {
                let m = a.get("mode").and_then(Value::as_str).unwrap_or("material");
                self.material = m.eq_ignore_ascii_case("material");
                self.baking = false;
                Ok(json!({ "mode": if self.material { "material" } else { "texture" } }))
            }
            "app.new_project" => {
                let mesh = a.get("mesh").and_then(Value::as_str).ok_or("'mesh' (a mesh file) is missing")?;
                let size = num(a, "size").map_or(crate::scene::TEX_SIZE, |s| (s as u32).clamp(256, 8192).next_power_of_two());
                self.new_project = super::super::new_project::NewProjectState { mesh: Some(mesh.into()), size, ..Default::default() };
                self.create_new_project()?;
                self.material = a.get("material").and_then(Value::as_bool).unwrap_or(true);
                Ok(json!({ "mesh": mesh, "texture_sets": self.stacks.len(), "status": self.status }))
            }
            "app.save_project" => {
                let path = a.get("path").and_then(Value::as_str).ok_or("'path' (a .shard file) is missing")?;
                self.save_project(std::path::Path::new(path))?;
                Ok(json!({ "path": path }))
            }
            "graph.preview" => {
                use crate::renderer::Shape;
                let shape = match a.get("shape").and_then(Value::as_str).unwrap_or("mesh") {
                    "sphere" => Shape::Sphere,
                    "plane" => Shape::Plane,
                    _ => Shape::Mesh,
                };
                let pv = &mut self.graph.preview;
                pv.shape = shape;
                pv.dirty = true;
                if let Some(z) = num(a, "zoom") {
                    pv.zoom = (z as f32).clamp(0.2, 5.0);
                }
                Ok(json!({ "shape": format!("{shape:?}") }))
            }
            "layer.add_material" => {
                let path = a.get("path").and_then(Value::as_str).ok_or("'path' (a .shardmat file) is missing")?;
                self.insert_shelf_material(std::path::Path::new(path), None);
                self.material = false;
                Ok(json!({ "status": self.status }))
            }
            "app.layers" => {
                self.sync_stacks();
                let a = self.active();
                let st = &self.stacks[a];
                let layers: Vec<Value> = st
                    .layers
                    .iter()
                    .map(|l| json!({ "name": l.name, "visible": l.visible, "children": l.children.len(), "procedural": has_editor(l) || l.content.iter().any(|e| matches!(&e.kind, EffectKind::Fill(f) if f.graph.is_some())) }))
                    .collect();
                Ok(json!({ "texture_set": st.name, "selected": st.selected, "layers": layers, "loading": self.loading_sets() != 0, "status": self.status }))
            }
            "graph.node_types" => {
                let cat = a.get("category").and_then(Value::as_str);
                let list: Vec<Value> = pn::kinds()
                    .iter()
                    .filter(|k| cat.is_none_or(|c| k.category == c))
                    .map(|k| json!({ "kind": k.id, "label": k.label, "category": k.category, "inputs": k.inputs, "output_channel": k.channel, "params": k.params.iter().map(param_json).collect::<Vec<_>>() }))
                    .collect();
                Ok(json!({ "count": list.len(), "categories": CATS[1..].to_vec(), "kinds": list }))
            }
            "graph.get" => Ok(self.control_graph()),
            "graph.list" => Ok(json!({
                "linked_layer": self.graph.link.and_then(|(s, u)| self.layer_name(s, u)),
                "current": if self.graph.link.is_none() { Some(self.graph.current) } else { None },
                "graphs": self.graph.looses.iter().enumerate().map(|(i, g)| json!({ "index": i, "name": g.name, "nodes": g.nodes.len() })).collect::<Vec<_>>(),
            })),
            "graph.new" => {
                self.material = true;
                self.new_loose_graph();
                if a.get("empty").and_then(Value::as_bool).unwrap_or(false) {
                    self.graph.doc.nodes.clear();
                    self.graph.doc.links.clear();
                    self.graph.doc.exposed.clear();
                    self.graph.doc.frames.clear();
                }
                if let Some(n) = a.get("name").and_then(Value::as_str) {
                    self.graph.doc.name = n.to_string();
                }
                self.graph.touch();
                Ok(json!({ "index": self.graph.current, "name": self.graph.doc.name, "nodes": self.graph.doc.nodes.len() }))
            }
            "graph.show" => {
                let i = num(a, "index").ok_or("'index' is missing")? as usize;
                if i >= self.graph.looses.len() {
                    return Err(format!("there are {} graphs", self.graph.looses.len()));
                }
                self.material = true;
                self.show_loose_graph(i);
                Ok(json!({ "name": self.graph.doc.name }))
            }
            "graph.settings" => {
                if let Some(n) = a.get("name").and_then(Value::as_str) {
                    self.graph.doc.name = n.to_string();
                }
                if let Some(s) = num(a, "size") {
                    let l = (s.max(256.0).log2().round() as u32).clamp(8, 12);
                    self.graph.doc.size_log2 = l;
                }
                if let Some(s) = num(a, "seed") {
                    self.graph.doc.seed = s.max(0.0) as u32;
                }
                self.graph.touch();
                Ok(json!({ "name": self.graph.doc.name, "size": 1u32 << self.graph.doc.size_log2, "seed": self.graph.doc.seed }))
            }
            "graph.add_node" => {
                let kind = a.get("kind").and_then(Value::as_str).ok_or("'kind' is missing")?;
                let k = pn::kind(kind).ok_or_else(|| format!("unknown kind '{kind}' (graph.node_types lists them)"))?;
                let pos = [num(a, "x").unwrap_or(0.0) as f32, num(a, "y").unwrap_or(0.0) as f32];
                let id = self.graph.doc.add(kind, pos);
                if let Some(ps) = a.get("params").and_then(Value::as_object) {
                    if let Err(e) = self.control_set_params(id, ps) {
                        self.graph.doc.remove(id);
                        return Err(e);
                    }
                }
                self.graph.select_only(id);
                self.graph.touch();
                Ok(json!({ "id": id, "kind": k.id, "inputs": k.inputs }))
            }
            "graph.set_params" => {
                let id = id_of(a, "id")?;
                let ps = a.get("params").and_then(Value::as_object).ok_or("'params' (an object) is missing")?;
                self.control_set_params(id, ps)?;
                self.graph.touch();
                Ok(json!({ "id": id }))
            }
            "graph.reset_params" => {
                let id = id_of(a, "id")?;
                let n = self.graph.doc.node_mut(id).ok_or("no such node")?;
                match a.get("params").and_then(Value::as_array) {
                    Some(list) => list.iter().filter_map(Value::as_str).for_each(|p| {
                        n.params.remove(p);
                    }),
                    None => n.params.clear(),
                }
                self.graph.touch();
                Ok(json!({ "id": id }))
            }
            "graph.connect" => {
                let (from, to) = (id_of(a, "from")?, id_of(a, "to")?);
                let input = self.control_input(to, a.get("input"))?;
                if !self.graph.doc.connect(from, to, input) {
                    return Err("refused: a node or the link is missing, or it would make a loop".into());
                }
                self.graph.touch();
                Ok(json!({ "from": from, "to": to, "input": input }))
            }
            "graph.disconnect" => {
                let to = id_of(a, "to")?;
                let input = self.control_input(to, a.get("input"))?;
                self.graph.doc.disconnect(to, input);
                self.graph.touch();
                Ok(json!({ "to": to, "input": input }))
            }
            "graph.delete" => {
                let ids: Vec<u32> = a.get("ids").and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_u64).map(|x| x as u32).collect()).unwrap_or_default();
                let keep = a.get("keep_links").and_then(Value::as_bool).unwrap_or(false);
                for id in &ids {
                    if keep {
                        self.graph.doc.remove_keeping_links(*id);
                    } else {
                        self.graph.doc.remove(*id);
                    }
                }
                self.graph.prune_selection();
                self.graph.touch();
                Ok(json!({ "deleted": ids }))
            }
            "graph.move" => {
                let id = id_of(a, "id")?;
                let n = self.graph.doc.node_mut(id).ok_or("no such node")?;
                n.pos = [num(a, "x").unwrap_or(n.pos[0] as f64) as f32, num(a, "y").unwrap_or(n.pos[1] as f64) as f32];
                self.graph.moved = true;
                Ok(json!({ "id": id }))
            }
            "graph.arrange" => {
                self.control_arrange();
                self.fit_graph();
                Ok(json!({ "nodes": self.graph.doc.nodes.len() }))
            }
            "graph.select" => {
                let ids: Vec<u32> = a.get("ids").and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_u64).map(|x| x as u32).collect()).unwrap_or_default();
                self.graph_select_many(ids);
                self.graph.changed = false;
                Ok(json!({ "selected": self.graph.selected.iter().collect::<Vec<_>>() }))
            }
            "graph.view" => {
                let id = a.get("id").and_then(Value::as_u64).map(|x| x as u32);
                if let Some(id) = id {
                    self.graph.doc.node(id).ok_or("no such node")?;
                    self.graph.select_only(id);
                }
                self.graph.viewed = id;
                self.graph.refresh = true;
                Ok(json!({ "viewed": id }))
            }
            "graph.fit" => {
                self.fit_graph();
                Ok(json!({ "zoom": self.graph.zoom }))
            }
            "graph.frame" => {
                let ids: Vec<u32> = a.get("ids").and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_u64).map(|x| x as u32).collect()).unwrap_or_default();
                self.graph_select_many(ids);
                self.graph.changed = false;
                self.graph_add_frame();
                self.graph.frame_edit = None;
                self.graph.frame_focus = false;
                let fid = self.graph.sel_frame.ok_or("no frame")?;
                if let Some(f) = self.graph.doc.frames.iter_mut().find(|f| f.id == fid) {
                    if let Some(t) = a.get("title").and_then(Value::as_str) {
                        f.title = t.to_string();
                    }
                    f.color = a.get("color").and_then(rgb).map(|c| c.map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8));
                }
                Ok(json!({ "frame": fid }))
            }
            "graph.render_node" => self.control_render(a),
            "graph.undo" | "graph.redo" => {
                if self.graph.link.is_some() {
                    if cmd == "graph.undo" {
                        self.undo();
                    } else {
                        self.redo();
                    }
                } else {
                    self.graph_undo(cmd == "graph.redo");
                }
                Ok(json!({ "nodes": self.graph.doc.nodes.len() }))
            }
            "graph.save_material" => {
                let name = a.get("name").and_then(Value::as_str).unwrap_or(&self.graph.doc.name).to_string();
                self.graph.doc.name = name;
                self.graph.keep_loose();
                let g = self.graph.doc.clone();
                let path = self.save_graph_material(&g).ok_or_else(|| self.status.clone())?;
                Ok(json!({ "path": path.to_string_lossy() }))
            }
            "graph.batch" => {
                let ops = a.get("ops").and_then(Value::as_array).ok_or("'ops' (a list of {cmd, args}) is missing")?;
                let mut results: Vec<Value> = Vec::new();
                for (k, op) in ops.iter().enumerate() {
                    let c = op.get("cmd").and_then(Value::as_str).unwrap_or("");
                    if matches!(c, "app.screenshot" | "graph.batch" | "graph.render_node") {
                        return Err(format!("op {k}: {c} cannot be batched"));
                    }
                    let mut args = op.get("args").cloned().unwrap_or(json!({}));
                    resolve_refs(&mut args, &results);
                    match self.control_cmd(c, &args) {
                        Ok(v) => results.push(v),
                        Err(e) => return Err(format!("op {k} ({c}): {e}; the ops before it were done")),
                    }
                }
                Ok(json!({ "results": results }))
            }
            _ => Err(format!("unknown command '{cmd}'")),
        }
    }

    fn control_input(&self, to: u32, v: Option<&Value>) -> Result<u8, String> {
        let node = self.graph.doc.node(to).ok_or("no such node")?;
        let k = pn::kind(&node.kind).ok_or("unknown kind")?;
        let i = match v {
            None => 0,
            Some(Value::String(s)) => k.inputs.iter().position(|n| n.eq_ignore_ascii_case(s)).ok_or_else(|| format!("{} has the inputs {:?}", k.id, k.inputs))?,
            Some(x) => x.as_u64().ok_or("bad 'input'")? as usize,
        };
        if i >= k.inputs.len() {
            return Err(format!("{} has the inputs {:?}", k.id, k.inputs));
        }
        Ok(i as u8)
    }

    fn control_set_params(&mut self, id: u32, ps: &Map<String, Value>) -> Result<(), String> {
        let kind = self.graph.doc.node(id).ok_or("no such node")?.kind.clone();
        let k = pn::kind(&kind).ok_or("unknown kind")?;
        let mut set = Vec::new();
        for (name, v) in ps {
            if name == "disabled" {
                continue;
            }
            let spec = k.params.iter().find(|p| &p.id == name).ok_or_else(|| format!("{kind} has the parameters {:?}", k.params.iter().map(|p| p.id.as_str()).collect::<Vec<_>>()))?;
            set.push((name.clone(), tweak(spec, v)?));
        }
        let n = self.graph.doc.node_mut(id).ok_or("no such node")?;
        if let Some(d) = ps.get("disabled").and_then(Value::as_bool) {
            n.disabled = d;
        }
        for (name, t) in set {
            n.params.insert(name, t);
        }
        Ok(())
    }

    fn control_state(&self) -> Value {
        json!({
            "mode": if self.baking { "bake" } else if self.material { "material" } else { "texture" },
            "project": self.project_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "graph": self.graph.doc.name,
            "linked_layer": self.graph.link.and_then(|(s, u)| self.layer_name(s, u)),
            "nodes": self.graph.doc.nodes.len(),
            "selected": self.graph.selected.iter().collect::<Vec<_>>(),
            "viewed": self.graph.view_node(),
            "zoom": self.graph.zoom,
            "evaluating": !self.graph.settled(),
            "last_eval_ms": self.graph.ms,
            "status": self.status,
            "node_kinds": pn::kinds().len(),
        })
    }

    fn control_graph(&self) -> Value {
        let g = &self.graph.doc;
        let nodes: Vec<Value> = g
            .nodes
            .iter()
            .map(|n| {
                let k = pn::kind(&n.kind);
                let params: Map<String, Value> = k.map(|k| k.params.iter().map(|s| (s.id.clone(), json!(pn::value(n, s)))).collect()).unwrap_or_default();
                let inputs: Vec<Value> = k.map(|k| k.inputs.iter().enumerate().map(|(i, name)| json!({ "input": i, "name": name, "from": g.source(n.id, i as u8) })).collect()).unwrap_or_default();
                json!({
                    "id": n.id, "kind": n.kind, "label": label(&n.kind), "pos": n.pos, "disabled": n.disabled,
                    "changed": n.params.keys().collect::<Vec<_>>(), "params": params, "inputs": inputs,
                    "error": self.graph.errors.get(&n.id),
                })
            })
            .collect();
        json!({
            "name": g.name, "size": 1u32 << g.size_log2, "seed": g.seed,
            "linked_layer": self.graph.link.and_then(|(s, u)| self.layer_name(s, u)),
            "nodes": nodes,
            "links": g.links.iter().map(|l| json!({ "from": l.from, "to": l.to, "input": l.input })).collect::<Vec<_>>(),
            "frames": g.frames.iter().map(|f| json!({ "id": f.id, "title": f.title, "rect": f.rect, "color": f.color })).collect::<Vec<_>>(),
            "exposed": g.exposed,
        })
    }

    /// Node `id` and the side to render it at (512 by default, at most the graph's size).
    fn control_render_args(&self, a: &Value) -> Result<(u32, u32), String> {
        let id = id_of(a, "id")?;
        self.graph.doc.node(id).ok_or("no such node")?;
        Ok((id, (num(a, "size").unwrap_or(512.0) as u32).clamp(32, 1u32 << self.graph.doc.size_log2).next_power_of_two()))
    }

    fn control_render(&mut self, a: &Value) -> Result<Value, String> {
        let (id, side) = self.control_render_args(a)?;
        let mut ev = self.graph.ctl_eval.lock().map_err(|e| e.to_string())?;
        render_node(&mut ev, &self.graph.doc, id, side)
    }

    /// Columns by depth (sources on the left), rows in link order.
    fn control_arrange(&mut self) {
        let g = &self.graph.doc;
        let mut depth: HashMap<u32, usize> = g.nodes.iter().map(|n| (n.id, 0)).collect();
        for _ in 0..g.nodes.len() {
            let mut moved = false;
            for l in &g.links {
                let d = depth[&l.from] + 1;
                if depth[&l.to] < d {
                    depth.insert(l.to, d);
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
        // output nodes in the last column
        let last = depth.values().copied().max().unwrap_or(0);
        for n in &g.nodes {
            if pn::kind(&n.kind).is_some_and(|k| k.channel.is_some()) {
                depth.insert(n.id, last.max(1));
            }
        }
        let mut rows: HashMap<usize, f32> = HashMap::new();
        let ids: Vec<(u32, usize, f32)> = g.nodes.iter().map(|n| (n.id, depth[&n.id], n.pos[1])).collect();
        let mut sorted = ids.clone();
        sorted.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.total_cmp(&b.2)));
        for (id, d, _) in sorted {
            let y = rows.entry(d).or_insert(0.0);
            if let Some(n) = self.graph.doc.node_mut(id) {
                n.pos = [d as f32 * 216.0, *y];
            }
            *y += if self.graph.compact { 96.0 } else { 144.0 };
        }
        self.graph.moved = true;
    }
}

/// The picture of node `id` (PNG, base64) at `side`, with its value range and the time it took.
fn render_node(ev: &mut pn::Evaluator, doc: &MaterialGraph, id: u32, side: u32) -> Result<Value, String> {
    let t = std::time::Instant::now();
    let r = ev.run(doc, side, &[id]);
    let img = r.get(&id).ok_or("not evaluated")?.as_ref().map_err(|e| e.clone())?;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let px = rgba(img);
    let (lo, hi, mean) = img.data.iter().fold((f32::MAX, f32::MIN, 0.0f64), |a, v| (a.0.min(*v), a.1.max(*v), a.2 + *v as f64));
    let png = crate::control::png(img.w, img.h, &px)?;
    Ok(json!({
        "id": id, "size": side, "channels": img.n, "ms": ms,
        "min": lo, "max": hi, "mean": mean / img.data.len().max(1) as f64,
        "png_base64": crate::control::base64(&png),
    }))
}

/// `"$k"` (or `"$k.field"`) in batch arguments: the `id` (or `field`) of what op `k` returned.
fn resolve_refs(v: &mut Value, results: &[Value]) {
    match v {
        Value::String(s) if s.starts_with('$') => {
            let (k, field) = s[1..].split_once('.').unwrap_or((&s[1..], "id"));
            if let Some(r) = k.parse::<usize>().ok().and_then(|k| results.get(k)).and_then(|r| r.get(field)) {
                *v = r.clone();
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| resolve_refs(x, results)),
        Value::Object(o) => o.values_mut().for_each(|x| resolve_refs(x, results)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_build_a_graph() {
        let mut st = AppState::new();
        st.sync_stacks();
        let r = st
            .control_cmd(
                "graph.batch",
                &json!({ "ops": [
                    { "cmd": "graph.new", "args": { "name": "Cables", "empty": true } },
                    { "cmd": "graph.add_node", "args": { "kind": "stripes", "params": { "count": 3, "axis": "Horizontal" } } },
                    { "cmd": "graph.add_node", "args": { "kind": "gradient_map", "params": { "gradient": [{ "pos": 0, "color": "#101010" }, { "pos": 1, "color": [0.8, 0.2, 0.1] }] } } },
                    { "cmd": "graph.connect", "args": { "from": "$1", "to": "$2", "input": "input" } },
                    { "cmd": "graph.add_node", "args": { "kind": "out_base_color" } },
                    { "cmd": "graph.connect", "args": { "from": "$2", "to": "$4" } },
                ] }),
            )
            .unwrap();
        assert_eq!(r["results"].as_array().unwrap().len(), 6);
        assert_eq!(st.graph.doc.name, "Cables");
        assert_eq!(st.graph.doc.nodes.len(), 3);
        assert_eq!(st.graph.doc.links.len(), 2);
        let g = st.control_cmd("graph.get", &json!({})).unwrap();
        let gm = g["nodes"].as_array().unwrap().iter().find(|n| n["kind"] == "gradient_map").unwrap();
        assert_eq!(gm["params"]["gradient"].as_array().unwrap().len(), 8);
        let id = gm["id"].as_u64().unwrap();
        let pic = st.control_cmd("graph.render_node", &json!({ "id": id, "size": 64 })).unwrap();
        assert_eq!(pic["channels"], 3);
        assert!(pic["png_base64"].as_str().unwrap().starts_with("iVBORw0KGgo"));
        assert!(st.control_cmd("graph.set_params", &json!({ "id": id, "params": { "nope": 1 } })).is_err());
        assert!(st.control_cmd("graph.connect", &json!({ "from": id, "to": id })).is_err());
        let err = st.control_cmd("graph.batch", &json!({ "ops": [{ "cmd": "graph.add_node", "args": { "kind": "nope" } }] })).unwrap_err();
        assert!(err.contains("unknown kind"));
        st.control_cmd("graph.arrange", &json!({})).unwrap();
        let types = st.control_cmd("graph.node_types", &json!({ "category": "noises" })).unwrap();
        assert!(types["count"].as_u64().unwrap() > 10);
    }
}
