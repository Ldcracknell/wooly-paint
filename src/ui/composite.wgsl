// One array slice per layer, bottom first. Keep the same 8-bit rounding at
// every step as document::composite (including rounding opacity before use).
struct Params {
    origin: vec2u,
    extent: vec2u,
    opacity: array<vec4u, 64>,
}

@group(0) @binding(0) var layers: texture_2d_array<u32>;
@group(0) @binding(1) var canvas: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: Params;

fn div255(v: vec4u) -> vec4u {
    let t = v + vec4u(128u);
    return (t + (t >> vec4u(8u))) >> vec4u(8u);
}

@compute @workgroup_size(8, 8)
fn composite(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.extent) {
        return;
    }
    let xy = params.origin + id.xy;
    var dst = vec4u(0u);
    for (var i = 0u; i < textureNumLayers(layers); i++) {
        let op = params.opacity[i / 4u][i % 4u];
        if op == 0u {
            continue;
        }
        let src = div255(textureLoad(layers, xy, i, 0) * op);
        if src.a != 0u {
            dst = min(src + div255(dst * (255u - src.a)), vec4u(255u));
        }
    }
    textureStore(canvas, xy, vec4f(dst) / 255.0);
}
