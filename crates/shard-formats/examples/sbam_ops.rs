fn main() {
    let a: Vec<String> = std::env::args().collect();
    let want: Vec<u32> = a[1].split(',').map(|x| u32::from_str_radix(x, 16).unwrap()).collect();
    for f in &a[2..] {
        let b = std::fs::read(f).unwrap();
        let Ok(g) = shard_formats::sbam::Sbam::parse(&b) else { continue };
        let mut shown = 0;
        for (k, n) in g.nodes.iter().enumerate() {
            for (i, w) in n.words.iter().enumerate() {
                let (hi, lo) = (w >> 16, w & 0xffff);
                if want.contains(&lo) && hi < 0x100 || want.contains(&hi) {
                    let s = i.saturating_sub(8);
                    let e = (i + 6).min(n.words.len());
                    let ws: Vec<String> = n.words[s..e].iter().enumerate().map(|(j, x)| {
                        let fl = f32::from_bits(*x);
                        if (x >> 23) & 0xff != 0 && (x >> 23) & 0xff != 255 && fl.abs() < 1e6 && fl.abs() > 1e-6 && (x >> 16) > 0x2000 { format!("{fl}") } else if s + j == i { format!("[{x:08x}]") } else { format!("{x:08x}") }
                    }).collect();
                    println!("{} n{k}: {}", std::path::Path::new(f).file_stem().unwrap().to_string_lossy(), ws.join(" "));
                    shown += 1;
                    break;
                }
            }
            if shown > 6 { break; }
        }
    }
}
