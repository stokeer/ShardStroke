fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut c: std::collections::BTreeMap<(u8, u32, u32), (usize, String)> = Default::default();
    for e in std::fs::read_dir(&a[1]).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sbsasm") { continue; }
        let Ok(g) = shard_formats::sbam::Sbam::parse(&std::fs::read(&p).unwrap()) else { continue };
        for (i, n) in g.nodes.iter().enumerate() {
            let t = n.words[0];
            let k = (n.class, (t >> 12) & 0xf, (t >> 8) & 0xf);
            let ent = c.entry(k).or_insert((0, String::new()));
            ent.0 += 1;
            if ent.1.is_empty() { ent.1 = format!("{} n{i} {:08x} w1 {:x}", p.file_stem().unwrap().to_string_lossy(), t, n.words.get(1).copied().unwrap_or(0)); }
        }
    }
    for (k, v) in c { if k.1 != 8 || k.2 != 8 { println!("{:02x} {:x}{:x}: {} e.g. {}", k.0, k.1, k.2, v.0, v.1); } }
}
