// For every pixel-processor function: the low half of each 0x0541 word, its value index, the function's value count.
fn main() {
    let dir = std::env::args().nth(1).unwrap();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sbsasm") { continue; }
        let b = std::fs::read(&p).unwrap();
        let Ok(g) = shard_formats::sbam::Sbam::parse(&b) else { continue };
        for (k, n) in g.nodes.iter().enumerate() {
            if n.class & 0xfe != 0x28 { continue; }
            let lo = n.offset; let hi = n.offset + 4 * n.words.len();
            let starts: Vec<usize> = n.words.iter().skip(2).map(|o| 0x34 + *o as usize).filter(|a| *a > lo && *a < hi).collect();
            for s in starts {
                let ws = g.words_at(s);
                if ws.first().is_some_and(|w| w >> 16 == 0x0a42) { continue; }
                let ctx = shard_formats::sbam::Context::default();
                let params = shard_formats::sbam::Params::new();
                // count values by compiling with permissive params (errors are fine: report the 0x0541 words seen)
                let mut ids = Vec::new();
                for (i, w) in ws.iter().take(400).enumerate() {
                    if w >> 16 == 0x0541 { ids.push((i, w & 0xffff)); }
                    if w >> 16 == 0 && w & 0xffff < 0x100 && i > 0 { ids.push((i, 0xffff_0000 | (w & 0xffff))); break; }
                }
                let _ = (ctx, params);
                println!("{} n{k} words@{s:#x}: {:?}", p.file_stem().unwrap().to_string_lossy(), &ids[..ids.len().min(8)]);
            }
        }
    }
}
