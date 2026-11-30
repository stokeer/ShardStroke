fn main() {
    let a: Vec<String> = std::env::args().collect();
    let class = u8::from_str_radix(&a[1], 16).unwrap();
    let max: usize = a[2].parse().unwrap();
    let mut shapes = std::collections::BTreeMap::new();
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(&a[3]).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "sbsasm")).collect();
    for f in &files {
        let b = std::fs::read(f).unwrap();
        let Ok(g) = shard_formats::sbam::Sbam::parse(&b) else { continue };
        for (k, n) in g.nodes.iter().enumerate() {
            if n.class != class { continue; }
            let key = (n.words[0] & 0xff00_0000, n.words.get(1).copied().unwrap_or(0), n.words.len());
            let e = shapes.entry(key).or_insert((0, String::new()));
            e.0 += 1;
            if e.1.is_empty() {
                let ws: Vec<String> = n.words.iter().map(|x| {
                    let fl = f32::from_bits(*x);
                    if (x >> 23) & 0xff != 0 && (x >> 23) & 0xff != 255 && fl.abs() < 1e6 && fl.abs() > 1e-6 && (x >> 16) > 0x2000 { format!("{fl}") } else { format!("{x:08x}") }
                }).collect();
                e.1 = format!("{} n{k}: {}", std::path::Path::new(f).file_stem().unwrap().to_string_lossy(), ws.join(" "));
            }
        }
    }
    let mut v: Vec<_> = shapes.into_iter().collect();
    v.sort_by_key(|(_, (c, _))| std::cmp::Reverse(*c));
    for ((hi, w1, len), (c, ex)) in v.into_iter().take(max) {
        println!("{c:6} x  top {hi:08x} w1 {w1:#x} len {len}: {}", &ex[..ex.len().min(400)]);
    }
}
