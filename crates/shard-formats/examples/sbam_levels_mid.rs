fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut rows = Vec::new();
    for e in std::fs::read_dir(&a[1]).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sbsasm") { continue; }
        let b = std::fs::read(&p).unwrap();
        let Ok(g) = shard_formats::sbam::Sbam::parse(&b) else { continue };
        for (k, n) in g.nodes.iter().enumerate() {
            if n.class & 0xfe != 0x1e { continue; }
            let flags = n.words.get(1).copied().unwrap_or(0);
            let mid = (flags >> 4) & 3;
            if mid != 0 {
                rows.push((g.nodes.len(), format!("{} ({} nodes) n{k}: flags {flags:#x} mid kind {mid}", p.file_stem().unwrap().to_string_lossy(), g.nodes.len())));
            }
        }
    }
    rows.sort();
    for (_, r) in rows.iter().take(15) { println!("{r}"); }
}
