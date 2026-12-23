//! Smart materials and smart masks of our own: layers (or a mask's effects) saved to the shelf as JSON. What belongs
//! to one mesh stays behind: painted strokes and clicks are dropped, baked maps become placeholders that the texture
//! set they land on fills in.

use super::*;
use shard_engine::compose::{baked_usage, baked_url};

#[derive(serde::Serialize, serde::Deserialize)]
struct SmartFile {
    format: String,
    name: String,
    #[serde(default)]
    layers: Vec<Layer>,
    #[serde(default)]
    mask: Option<shard_model::Mask>,
}

const BAKED: &str = "meshmap:";
pub(super) const MATERIAL_EXT: &str = "shardsmart";
pub(super) const MASK_EXT: &str = "shardmask";

fn each_source(es: &mut [Effect], f: &mut impl FnMut(&mut Source)) {
    for e in es {
        match &mut e.kind {
            EffectKind::Fill(x) => x.sources.iter_mut().for_each(|s| source(s, f)),
            EffectKind::Filter { procedural: Some(p) } => p.input_sources.iter_mut().for_each(|s| source(s, f)),
            EffectKind::Group { children } => each_source(children, f),
            _ => {}
        }
    }
    fn source(s: &mut Source, f: &mut impl FnMut(&mut Source)) {
        if let Source::Procedural { procedural, .. } = s {
            procedural.input_sources.iter_mut().for_each(|x| source(x, f));
        }
        f(s);
    }
}

fn each_stack(l: &mut Layer, f: &mut impl FnMut(&mut Vec<Effect>)) {
    f(&mut l.content);
    if let Some(m) = &mut l.mask {
        f(&mut m.effects);
    }
    l.children.iter_mut().for_each(|c| each_stack(c, f));
}

/// Drop strokes and clicks; returns how many effects went.
fn strip_marks(es: &mut Vec<Effect>) -> usize {
    let mut gone = 0;
    es.retain_mut(|e| match &mut e.kind {
        EffectKind::Paint(a) => {
            gone += !a.strokes.is_empty() as usize;
            a.strokes = Vec::new().into();
            true
        }
        EffectKind::Eraser(a) | EffectKind::Smudge(a) => {
            let marks = !a.strokes.is_empty();
            gone += marks as usize;
            !marks
        }
        EffectKind::Decal(_) => {
            gone += 1;
            false
        }
        EffectKind::Group { children } => {
            gone += strip_marks(children);
            true
        }
        _ => true,
    });
    gone
}

impl AppState {
    fn shelf_folder(&mut self, name: &str) -> Option<PathBuf> {
        Some(self.material_dir()?.parent()?.join(name))
    }

    fn generalise(&self, es: &mut Vec<Effect>, wanted: &mut Vec<String>) -> usize {
        let gone = strip_marks(es);
        each_source(es, &mut |s| match s {
            Source::Bitmap { resource: Some(r), .. } => match baked_usage(&self.bake_urls, r) {
                Some(u) => *r = format!("{BAKED}{u}"),
                None => wanted.push(r.clone()),
            },
            Source::Procedural { procedural, .. } => wanted.extend(procedural.resource.clone()),
            _ => {}
        });
        for e in es.iter() {
            if let EffectKind::Filter { procedural: Some(p) } = &e.kind {
                wanted.extend(p.resource.clone());
            }
        }
        gone
    }

    /// The set's own baked maps in place of the placeholders.
    fn settle(&self, es: &mut Vec<Effect>, set: usize) {
        let name = &self.stacks[set].name;
        each_source(es, &mut |s| {
            if let Source::Bitmap { resource, .. } = s {
                if let Some(u) = resource.as_deref().and_then(|r| r.strip_prefix(BAKED)).and_then(|u| u.parse().ok()) {
                    *resource = baked_url(&self.bake_urls, name, u).map(str::to_string);
                }
            }
        });
    }

    /// Save the selected layers as a smart material, or the selected layer's mask as a smart mask.
    pub(super) fn save_smart(&mut self, mask: bool) {
        use shard_model::edit as ed;
        let a = self.active();
        let layers: Vec<Layer> = self.picked_layers().iter().filter_map(|u| ed::path_of_uid(&self.stacks[a].layers, *u)).filter_map(|p| ed::layer_at(&self.stacks[a].layers, &p).cloned()).collect();
        let Some(first) = layers.first() else { return };
        let mut file = SmartFile { format: "shard-smart 1".into(), name: first.name.clone(), layers: Vec::new(), mask: None };
        let (mut gone, mut wanted) = (0, Vec::new());
        if mask {
            let Some(mut m) = first.mask.clone() else { return };
            gone += self.generalise(&mut m.effects, &mut wanted);
            file.mask = Some(m);
        } else {
            file.layers = layers;
            for l in &mut file.layers {
                fn whole_mesh(l: &mut Layer) {
                    l.excluded_parts.clear();
                    l.children.iter_mut().for_each(whole_mesh);
                }
                whole_mesh(l);
                each_stack(l, &mut |es| gone += self.generalise(es, &mut wanted));
            }
        }
        let missing = wanted.iter().filter(|r| !self.bitmaps.as_ref().is_some_and(|b| b.keep_resource(r))).count();
        let (folder, ext) = if mask { ("smart-masks", MASK_EXT) } else { ("smart-materials", MATERIAL_EXT) };
        let Some(dir) = self.shelf_folder(folder) else { return };
        let base = graph::file_name(&file.name);
        let path = (1..).map(|n| dir.join(if n == 1 { format!("{base}.{ext}") } else { format!("{base} {n}.{ext}") })).find(|p| !p.exists()).unwrap();
        let written = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|_| serde_json::to_vec(&file).map_err(|e| e.to_string())).and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string()));
        self.status = match written {
            Ok(()) => {
                self.rescan_libraries();
                let mut s = format!("Saved {} to the shelf", path.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default());
                if gone > 0 {
                    s += &format!("; {gone} painted effect(s) stayed out");
                }
                if missing > 0 {
                    s += &format!("; {missing} resource(s) not found");
                }
                s
            }
            Err(e) => format!("Could not save to the shelf: {e}"),
        };
    }

    /// Put one of our smart files on the active set: a material at `at` or above the selection, a mask on the
    /// selected layer.
    pub(super) fn insert_smart(&mut self, path: &std::path::Path, at: Option<(Vec<usize>, usize)>) {
        let file = std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice::<SmartFile>(&b).map_err(|e| e.to_string()));
        let file = match file {
            Ok(f) => f,
            Err(e) => {
                self.status = format!("{}: {e}", path.display());
                return;
            }
        };
        if let Some(m) = file.mask {
            self.put_mask(m, &file.name, at);
            return;
        }
        let a = self.active();
        let layers = file.layers.iter().map(shard_model::edit::clone_fresh).map(|mut l| {
            each_stack(&mut l, &mut |es| self.settle(es, a));
            l
        });
        let layers: Vec<Layer> = layers.collect();
        self.put_layers(layers, at);
        self.status = format!("Added {} to '{}'", file.name, self.stacks[a].name);
    }

    /// Give the layer dropped on (or selected) the mask `m`.
    pub(super) fn put_mask(&mut self, m: shard_model::Mask, name: &str, at: Option<(Vec<usize>, usize)>) {
        use shard_model::edit as ed;
        let a = self.active();
        let target = at.map(|(mut p, i)| {
            p.push(i);
            p
        });
        let target = target.or_else(|| self.stacks[a].selected.clone());
        let Some(p) = target.filter(|p| ed::layer_at(&self.stacks[a].layers, p).is_some()) else {
            self.status = "Select the layer that takes the mask".into();
            return;
        };
        let mut holder = ed::new_group("", Vec::new());
        holder.mask = Some(m);
        let mut m = ed::clone_fresh(&holder).mask.expect("just set");
        self.settle(&mut m.effects, a);
        (m.explicit, m.enabled) = (true, true);
        if let Some(l) = ed::layer_at_mut(&mut self.stacks[a].layers, &p) {
            l.mask = Some(m);
            self.status = format!("{name}: mask of '{}'", l.name);
        }
        self.stacks[a].selected = Some(p);
        self.mark_recompose();
        self.mask_reeval = true;
    }

    /// Insert layers together at `at` or above the selection; they become the selection.
    pub(super) fn put_layers(&mut self, layers: Vec<Layer>, at: Option<(Vec<usize>, usize)>) {
        use shard_model::edit as ed;
        let a = self.active();
        let st = &mut self.stacks[a];
        let (parent, index) = at.unwrap_or_else(|| match &st.selected {
            Some(p) if !p.is_empty() => (p[..p.len() - 1].to_vec(), p[p.len() - 1]),
            _ => (Vec::new(), 0),
        });
        let uids = ed::insert_all(&mut st.layers, &parent, index, layers);
        self.pick_layers(uids);
        self.mark_recompose();
        self.mask_reeval = true;
    }
}
