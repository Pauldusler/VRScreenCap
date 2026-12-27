struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) tex_coords: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var out: VertexOutput;
    let corner = vec2<f32>(f32(vertex_index / 2u) * 2.0, f32(vertex_index & 1u) * 2.0);
    out.clip_position = vec4<f32>(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
    out.tex_coords = corner;
    return out;
}

@group(0) @binding(0)
var t_source: texture_2d<f32>;
@group(0) @binding(1)
var s_source: sampler;

// The screen arrives as gamma values, the target takes linear ones.
@fragment
fn copy_fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let color = max(textureLoad(t_source, vec2<i32>(in.clip_position.xy), 0).rgb, vec3<f32>(0.0));
    let linear_color = select(
        pow((color + 0.055) / 1.055, vec3<f32>(2.4)),
        color / 12.92,
        color <= vec3<f32>(0.04045)
    );
    return vec4<f32>(linear_color, 1.0);
}

// The center of a target pixel lies between four source pixels.
@fragment
fn halve_fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(textureSampleLevel(t_source, s_source, in.tex_coords, 0.0).rgb, 1.0);
}
