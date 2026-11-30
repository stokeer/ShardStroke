struct P {
    w: u32,
    h: u32,
    n: u32,
    r: u32,
    mode: u32,
    count: u32,
    amount: f32,
    pad: u32,
}

@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> src: array<f32>;
@group(0) @binding(2) var<storage, read_write> dst: array<f32>;
@group(0) @binding(3) var<storage, read> k: array<f32>;
@group(0) @binding(4) var<storage, read> orig: array<f32>;

const ROW: u32 = 4194240u;

// signed `%` of negative values is not portable across the backends: lift into the positive range first
fn wrap(v: i32, m: u32) -> u32 {
    var t = v;
    let mi = i32(m);
    while t < 0 {
        t += mi;
    }
    return u32(t) % m;
}

fn at(x: u32, y: u32, c: u32) -> u32 {
    return (y * p.w + x) * p.n + c;
}

@compute @workgroup_size(64)
fn kernel_rows(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.w * p.h * p.n { return; }
    let c = i % p.n;
    let t = i / p.n;
    let x = t % p.w;
    let y = t / p.w;
    var acc = 0.0;
    for (var j = 0u; j < 2u * p.r + 1u; j++) {
        acc += k[j] * src[at(wrap(i32(x) + i32(j) - i32(p.r), p.w), y, c)];
    }
    dst[i] = acc;
}

@compute @workgroup_size(64)
fn kernel_cols(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.w * p.h * p.n { return; }
    let c = i % p.n;
    let t = i / p.n;
    let x = t % p.w;
    let y = t / p.w;
    var acc = 0.0;
    for (var j = 0u; j < 2u * p.r + 1u; j++) {
        acc += k[j] * src[at(x, wrap(i32(y) + i32(j) - i32(p.r), p.h), c)];
    }
    dst[i] = acc;
}

@compute @workgroup_size(64)
fn box_rows(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.h * p.n { return; }
    let c = i % p.n;
    let y = i / p.n;
    let r = i32(p.r);
    let inv = 1.0 / f32(2u * p.r + 1u);
    var acc = 0.0;
    for (var d = -r; d <= r; d++) {
        acc += src[at(wrap(d, p.w), y, c)];
    }
    for (var x = 0u; x < p.w; x++) {
        dst[at(x, y, c)] = acc * inv;
        acc += src[at(wrap(i32(x) + r + 1, p.w), y, c)] - src[at(wrap(i32(x) - r, p.w), y, c)];
    }
}

@compute @workgroup_size(64)
fn box_cols(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.w * p.n { return; }
    let c = i % p.n;
    let x = i / p.n;
    let r = i32(p.r);
    let inv = 1.0 / f32(2u * p.r + 1u);
    var acc = 0.0;
    for (var d = -r; d <= r; d++) {
        acc += src[at(x, wrap(d, p.h), c)];
    }
    for (var y = 0u; y < p.h; y++) {
        dst[at(x, y, c)] = acc * inv;
        acc += src[at(x, wrap(i32(y) + r + 1, p.h), c)] - src[at(x, wrap(i32(y) - r, p.h), c)];
    }
}

@compute @workgroup_size(64)
fn directional(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.w * p.h * p.n { return; }
    let c = i % p.n;
    let t = i / p.n;
    let x = t % p.w;
    let y = t / p.w;
    var o = 0.0;
    for (var j = 0u; j < p.count; j++) {
        let b = j * 6u;
        let x0 = (x + bitcast<u32>(k[b])) % p.w;
        let x1 = (x0 + 1u) % p.w;
        let y0 = (y + bitcast<u32>(k[b + 1u])) % p.h;
        let y1 = (y0 + 1u) % p.h;
        o += k[b + 2u] * src[at(x0, y0, c)] + k[b + 3u] * src[at(x1, y0, c)] + k[b + 4u] * src[at(x0, y1, c)] + k[b + 5u] * src[at(x1, y1, c)];
    }
    dst[i] = o;
}

@compute @workgroup_size(64)
fn post(@builtin(global_invocation_id) g: vec3<u32>) {
    let i = g.x + g.y * ROW;
    if i >= p.w * p.h * p.n { return; }
    let b = src[i];
    let x = orig[i];
    if p.mode == 1u {
        dst[i] = clamp(x + p.amount * (x - b), 0.0, 1.0);
    } else {
        dst[i] = clamp(x - b + 0.5, 0.0, 1.0);
    }
}
