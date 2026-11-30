fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut rows = Vec::new();
    for e in std::fs::read_dir(&a[1]).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sbsasm") { continue; }
        let b = std::fs::read(&p).unwrap();
        let Ok(g) = shard_formats::sbam::Sbam::parse(&b) else { continue };
        let classes: Vec<String> = g.nodes.iter().map(|n| format!("{:02x}", n.class)).collect();
        if classes.iter().any(|c| c == &a[2]) && g.nodes.len() < a.get(3).and_then(|x| x.parse().ok()).unwrap_or(12) {
            rows.push((b.len(), format!("{} ({} B): {}", p.file_stem().unwrap().to_string_lossy(), b.len(), classes.join(" "))));
        }
    }
    rows.sort();
    for (_, r) in rows.iter().take(15) { println!("{r}"); }
}
