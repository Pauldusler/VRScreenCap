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
    // The size of an eye image's pixel in target pixels, and how much to sharpen.
    pixel: f32,
    sharpness: f32,
};

@group(1) @binding(0)
var<uniform> resize: ResizeParams;

// Lanczos with two lobes: averages without blurring more than necessary.
fn lanczos(distance: f32) -> f32 {
    let x = abs(distance) * 3.14159265;
    if x < 0.001 {
        return 1.0;
    }
    if x >= 6.2831853 {
        return 0.0;
    }
    return 2.0 * sin(x) * sin(x / 2.0) / (x * x);
}

// Shrinks the rectangle to the target, by a factor of up to about two.
fn resized(position: vec2<f32>) -> vec3<f32> {
    let source_size = vec2<f32>(textureDimensions(t_source));
    let corner_a = resize.origin * source_size;
    let corner_b = (resize.origin + resize.scale) * source_size;
    let first = vec2<i32>(round(min(corner_a, corner_b)));
    let last = max(vec2<i32>(round(max(corner_a, corner_b))) - 1, first);
    let center = (resize.origin + resize.scale * position / resize.target_size) * source_size;
    let factor = max(abs(resize.scale) * source_size / resize.target_size, vec2<f32>(1.0));

    if all(factor < vec2<f32>(1.001)) {
        let texel = clamp(vec2<i32>(floor(center)), first, last);
        return textureLoad(t_source, texel, 0).rgb;
    }

    let low = vec2<i32>(ceil(center - 2.0 * factor - 0.5));
    let high = vec2<i32>(floor(center + 2.0 * factor - 0.5));
    var sum = vec4<f32>(0.0);
    for (var y = low.y; y <= high.y; y++) {
        let weight_y = lanczos((f32(y) + 0.5 - center.y) / factor.y);
        for (var x = low.x; x <= high.x; x++) {
            let weight = weight_y * lanczos((f32(x) + 0.5 - center.x) / factor.x);
            // Stays inside the rectangle: the other eye may be next to it.
            let texel = clamp(vec2<i32>(x, y), first, last);
            sum += vec4<f32>(textureLoad(t_source, texel, 0).rgb, 1.0) * weight;
        }
    }
    return sum.rgb / sum.a;
}

fn sample_nearby(position: vec2<f32>) -> vec3<f32> {
    // Stays inside the rectangle: the other eye may be next to it.
    let border = 0.5 / vec2<f32>(textureDimensions(t_source));
    let corner = resize.origin + resize.scale;
    let uv = clamp(
        resize.origin + resize.scale * position / resize.target_size,
        min(resize.origin, corner) + border,
        max(resize.origin, corner) - border
    );
    return textureSampleLevel(t_source, s_source, uv, 0.0).rgb;
}

@fragment
fn resize_fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let position = in.clip_position.xy;
    var color = resized(position);
    if resize.sharpness > 0.0 {
        // Emphasizes what differs from the surrounding pixels of the eye image.
        let x = vec2<f32>(resize.pixel, 0.0);
        let y = vec2<f32>(0.0, resize.pixel);
        let around = sample_nearby(position - x) + sample_nearby(position + x)
            + sample_nearby(position - y) + sample_nearby(position + y);
        color += (color - around / 4.0) * resize.sharpness;
    }
    return vec4<f32>(clamp(color, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
