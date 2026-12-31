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

struct ResizeParams {
    // Source rectangle in texture coordinates; a negative scale mirrors it.
    origin: vec2<f32>,
    scale: vec2<f32>,
    target_size: vec2<f32>,
    padding: vec2<f32>,
};

@group(1) @binding(0)
var<uniform> resize: ResizeParams;

// Lanczos with two lobes: averages without blurring more than necessary. This
// approximation from AMD's FSR 1 needs no sine.
fn lanczos(distance: vec2<f32>) -> vec2<f32> {
    let square = min(distance * distance, vec2<f32>(4.0));
    let a = 0.4 * square - 1.0;
    let b = 0.25 * square - 1.0;
    return (1.5625 * a * a - 0.5625) * b * b;
}

// Shrinks the rectangle to the target, by a factor of up to about two.
@fragment
fn resize_fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let position = in.clip_position.xy;
    let source_size = vec2<f32>(textureDimensions(t_source));
    let corner_a = resize.origin * source_size;
    let corner_b = (resize.origin + resize.scale) * source_size;
    let first = round(min(corner_a, corner_b));
    let last = max(round(max(corner_a, corner_b)) - 1.0, first);
    let center = (resize.origin + resize.scale * position / resize.target_size) * source_size;
    let factor = max(abs(resize.scale) * source_size / resize.target_size, vec2<f32>(1.0));

    if all(factor < vec2<f32>(1.001)) {
        let texel = vec2<i32>(clamp(floor(center), first, last));
        return vec4<f32>(textureLoad(t_source, texel, 0).rgb, 1.0);
    }

    // Two neighbors are read at once, averaged by the sampler: 9 or 16 reads instead of
    // 36 or 64. That is only inexact where their weights have different signs.
    let pairs = select(4, 3, max(factor.x, factor.y) <= 1.5);
    let start = floor(center - 0.5) - f32(pairs - 1) + 0.5;
    var weights: array<vec2<f32>, 4>;
    var places: array<vec2<f32>, 4>;
    for (var pair = 0; pair < pairs; pair++) {
        let texel = start + f32(pair) * 2.0;
        let weight = lanczos((texel - center) / factor);
        let next_weight = lanczos((texel + 1.0 - center) / factor);
        let both = weight + next_weight;
        let share = select(next_weight / both, vec2<f32>(0.0), abs(both) < vec2<f32>(0.00001));
        weights[pair] = both;
        // Stays inside the rectangle: the other eye may be next to it.
        let place = texel + clamp(share, vec2<f32>(0.0), vec2<f32>(1.0));
        places[pair] = clamp(place, first + 0.5, last + 0.5) / source_size;
    }
    var sum = vec4<f32>(0.0);
    for (var y = 0; y < pairs; y++) {
        for (var x = 0; x < pairs; x++) {
            let place = vec2<f32>(places[x].x, places[y].y);
            let color = textureSampleLevel(t_source, s_source, place, 0.0).rgb;
            sum += vec4<f32>(color, 1.0) * weights[x].x * weights[y].y;
        }
    }
    return vec4<f32>(clamp(sum.rgb / sum.a, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
