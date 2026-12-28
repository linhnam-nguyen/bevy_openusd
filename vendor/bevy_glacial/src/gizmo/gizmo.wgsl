struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) color: vec4<f32>,
};


@vertex
fn vertex(vertex: VertexInput) -> VertexOutput {
    var position = vec4(vertex.position.x, -vertex.position.y, vertex.position.z, 1.0);
    var color = vertex.color;

    return VertexOutput(position, color);
}

struct FragmentInput {
    @location(0) color: vec4<f32>,
};

struct FragmentOutput {
    @location(0) color: vec4<f32>,
};

@fragment
fn fragment(in: FragmentInput) -> FragmentOutput {
    return FragmentOutput(in.color);
}

@fragment
fn fragment_occluded(in: FragmentInput) -> FragmentOutput {
    // Premultiplied RGBA: scale RGB and alpha together.
    return FragmentOutput(in.color * 0.35);
}
