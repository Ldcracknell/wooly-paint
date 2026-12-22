// One array slice per layer, bottom first. The host compacts visible layers
// (rounded opacity != 0) into `packed`, four entries per vec4u: each entry is
// `layer_index | (opacity << 8)`. Keep the same 8-bit rounding at every step as
// document::composite (including rounding opacity before use).
//
// Trusted-shader invariants (see `Compositor::new`): `params.info.x <= 256`,
// every packed layer index is below `textureNumLayers(layers)`, loops have
// finite bounds, and there is no integer division or modulo (shifts/masks only).
struct Params {
    origin: vec2u,
    extent: vec2u,
    info: vec2u,
    _pad: vec2u,
    packed: array<vec4u, 64>,
}

@group(0) @binding(0) var layers: texture_2d_array<u32>;
@group(0) @binding(1) var canvas: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: Params;

fn div255(v: vec4u) -> vec4u {
    let t = v + vec4u(128u);
    return (t + (t >> vec4u(8u))) >> vec4u(8u);
}

fn blend_layer(dst: vec4u, xy: vec2u, entry: u32) -> vec4u {
    let layer_index = entry & 255u;
    let op = entry >> 8u;
    let texel = textureLoad(layers, xy, layer_index, 0);
    if texel.a == 0u {
        return dst;
    }
    var src = texel;
    if op != 255u {
        src = div255(texel * op);
        if src.a == 0u {
            return dst;
        }
    }
    if src.a == 255u {
        return src;
    }
    return src + div255(dst * (255u - src.a));
}

@compute @workgroup_size(8, 8)
fn composite(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.extent) {
        return;
    }
    let xy = params.origin + id.xy;
    let count = params.info.x;
    var dst = vec4u(0u);
    let full_groups = count >> 2u;
    for (var g = 0u; g < full_groups; g++) {
        let e = params.packed[g];
        dst = blend_layer(dst, xy, e.x);
        dst = blend_layer(dst, xy, e.y);
        dst = blend_layer(dst, xy, e.z);
        dst = blend_layer(dst, xy, e.w);
    }
    let rem = count & 3u;
    if rem != 0u {
        let e = params.packed[full_groups];
        dst = blend_layer(dst, xy, e.x);
        if rem >= 2u {
            dst = blend_layer(dst, xy, e.y);
        }
        if rem >= 3u {
            dst = blend_layer(dst, xy, e.z);
        }
    }
    textureStore(canvas, xy, vec4f(dst) * (1.0 / 255.0));
}
