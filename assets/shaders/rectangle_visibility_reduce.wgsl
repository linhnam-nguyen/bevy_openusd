// Restricted single-sample opaque ID replay against actual opaque depth.
// Compare opposite occurrence orders for each pixel, then compare the
// presence of each ID with the independent occlusion-query boolean.
// WGPU guarantees zero/nonzero, NOT exact query sample counts.
struct ScanParams {
    rect: vec4<u32>,
    counts: vec4<u32>,
}
@group(0) @binding(0) var ids: texture_2d<u32>;
@group(0) @binding(1) var reverse_ids: texture_2d<u32>;
@group(0) @binding(2) var scene_depth: texture_depth_2d;
@group(0) @binding(3) var<storage, read> query_counts: array<vec2<u32>>;
@group(0) @binding(4) var<storage, read_write> pixel_counts: array<atomic<u32>>;
@group(0) @binding(5) var<storage, read_write> receipt: array<atomic<u32>>;
@group(0) @binding(6) var<uniform> params: ScanParams;

@compute @workgroup_size(8, 8)
fn scan_ids(@builtin(global_invocation_id) global: vec3<u32>) {
    if any(global.xy >= params.rect.zw) { return; }
    let point = params.rect.xy + global.xy;
    if any(point >= textureDimensions(ids)) || any(point >= textureDimensions(reverse_ids)) ||
       any(point >= textureDimensions(scene_depth)) {
        atomicOr(&receipt[0], 1u);
        return;
    }
    let id = textureLoad(ids, vec2<i32>(point), 0).x;
    let reversed = textureLoad(reverse_ids, vec2<i32>(point), 0).x;
    if id != reversed {
        atomicOr(&receipt[0], 2u);
        return;
    }
    // The qualified camera clears real reverse-Z depth to zero. A missing
    // replay ID at any occupied real pixel proves incomplete geometry; an ID
    // at clear depth is also ambiguous. Do not silently drop either case.
    let depth = textureLoad(scene_depth, vec2<i32>(point), 0);
    if !(depth >= 0.0 && depth <= 1.0) || ((depth == 0.0) != (id == 0u)) {
        atomicOr(&receipt[0], 64u);
        return;
    }
    if id == 0u { return; }
    if id > params.counts.x || id > arrayLength(&pixel_counts) {
        atomicOr(&receipt[0], 4u);
        return;
    }
    // The host bounds the texture to 8M pixels; no u32 count overflow.
    atomicAdd(&pixel_counts[id - 1u], 1u);
}

@compute @workgroup_size(64)
fn reduce_visible(@builtin(global_invocation_id) global: vec3<u32>) {
    let slot = global.x;
    if params.counts.x != arrayLength(&query_counts) ||
       params.counts.x != arrayLength(&pixel_counts) ||
       params.counts.y > params.counts.x {
        atomicOr(&receipt[0], 8u);
        return;
    }
    if slot >= params.counts.x { return; }
    let samples = query_counts[slot];
    let pixels = atomicLoad(&pixel_counts[slot]);
    if ((samples.x | samples.y) != 0u) != (pixels != 0u) {
        atomicOr(&receipt[0], 16u);
        return;
    }
    // The first slots belong to candidates. All other IDs are witness-only.
    if pixels == 0u || slot >= params.counts.y { return; }
    let id = slot + 1u;
    let word = 1u + id / 32u;
    if word >= arrayLength(&receipt) {
        atomicOr(&receipt[0], 32u);
        return;
    }
    atomicOr(&receipt[word], 1u << (id % 32u));
}
