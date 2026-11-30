fn main() {
    let a: Vec<String> = std::env::args().collect();
    let b = std::fs::read(&a[1]).unwrap();
    let g = shard_formats::sbam::Sbam::parse(&b).unwrap();
    for k in a[2..].iter().map(|x| if x == "last" { g.nodes.len() - 1 } else { x.parse::<usize>().unwrap() }) {
        let n = &g.nodes[k];
        println!("node {k} @{:#x} class {:#04x}:", n.offset, n.class);
        for (i, w) in n.words.iter().enumerate() {
            let f = f32::from_bits(*w);
            let fs = if (w >> 23) & 0xff != 0 && (w >> 23) & 0xff != 255 && f.abs() < 1e6 && f.abs() > 1e-6 { format!("{f}") } else { String::new() };
            println!("  {i:3} {:#06x} {w:08x} {fs}", n.offset + 4 * i);
        }
    }
}
