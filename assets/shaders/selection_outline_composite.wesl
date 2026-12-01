// Each pass contains the complete visible coverage of exactly one explicit
// logical group. Separate passes cannot lose equal-depth group contributions.
struct OutlineUniform {
    color: vec4<f32>,
    viewport: vec4<i32>,
    radius: f32,
}

@if(MASK_MULTISAMPLED)
@group(0) @binding(0) var mask: texture_multisampled_2d<f32>;
@if(!MASK_MULTISAMPLED)
@group(0) @binding(0) var mask: texture_2d<f32>;
@group(0) @binding(1) var<uniform> style: OutlineUniform;

fn covered(point: vec2<i32>, sample_index: u32) -> bool {
    let min_point = style.viewport.xy;
    let max_point = min_point + style.viewport.zw - vec2<i32>(1);
    let pixel = clamp(point, min_point, max_point);
@if(MASK_MULTISAMPLED)
    let value = textureLoad(mask, pixel, i32(sample_index)).r;
@if(!MASK_MULTISAMPLED)
    let value = textureLoad(mask, pixel, 0).r;
    return value > 0.5;
}

fn is_boundary(point: vec2<i32>, sample_index: u32) -> bool {
    if !covered(point, sample_index) { return false; }
    let radius = i32(ceil(style.radius));
    let diameter = 2 * radius + 1;
    for (var y = 0; y < diameter; y += 1) {
        for (var x = 0; x < diameter; x += 1) {
            let offset = vec2(x, y) - vec2(radius);
            let distance_squared = f32(offset.x * offset.x + offset.y * offset.y);
            if distance_squared == 0.0 || distance_squared > style.radius * style.radius { continue; }
            if !covered(point + offset, sample_index) {
                return true;
            }
        }
    }
    return false;
}

@fragment
fn fragment(
    @builtin(position) position: vec4<f32>,
@if(MASK_MULTISAMPLED)
    @builtin(sample_index) sample_index: u32,
) -> @location(0) vec4<f32> {
@if(!MASK_MULTISAMPLED)
    let sample_index = 0u;
    if !is_boundary(vec2<i32>(position.xy), sample_index) { discard; }
    return style.color;
}
