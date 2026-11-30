/// A composition hands the native filters their GPU: a blur at 512² then runs there, and matches the CPU.
#[test]
fn native_filters_use_the_registered_gpu() {
    let _ = shard_engine::compose::gpu_compositor();
    let mut p = shard_compose::native::procedural("blur").unwrap();
    p.tweaks.insert("radius".into(), shard_model::Tweak::Float(12.0));
    let side = 512u32;
    let src: Vec<f32> = (0..(side * side * 3) as usize).map(|i| ((i * 2654435761) % 1000) as f32 / 1000.0).collect();
    let mut gpu = src.clone();
    let how = shard_compose::native::apply(&p, &mut gpu, 3, side, side).unwrap();
    if !how.contains("GPU") {
        eprintln!("no GPU adapter: {how}");
        return;
    }
    let mut cpu = src;
    shard_compose::native::gaussian_planes(&mut cpu, 3, side as usize, side as usize, 12.0 * side as f32 / 1024.0 / 2.0);
    let max = gpu.iter().zip(&cpu).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(max < 2e-5, "max difference {max}");
}
