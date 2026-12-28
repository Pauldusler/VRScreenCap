@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32(vertex_index / 2u) * 2.0, f32(vertex_index & 1u) * 2.0);
    return vec4<f32>(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
}

@group(0) @binding(0)
var t_source: texture_2d<f32>;

// The source is multiplied with alpha as gamma values. The VR runtime blends linear
// ones, so they have to be multiplied after the conversion instead.
fn load(position: vec2<i32>) -> vec4<f32> {
    let source = textureLoad(t_source, position, 0);
    if source.a <= 0.0 {
        return vec4<f32>(0.0);
    }
    let color = min(source.rgb / source.a, vec3<f32>(1.0));
    let linear_color = select(
        pow((color + 0.055) / 1.055, vec3<f32>(2.4)),
        color / 12.92,
        color <= vec3<f32>(0.04045)
    );
    return vec4<f32>(linear_color * source.a, source.a);
}

// Mean of the source pixels that a target pixel covers, `size` in each direction.
fn average(position: vec4<f32>, size: i32) -> vec4<f32> {
    let first = vec2<i32>(position.xy) * size;
    var sum = vec4<f32>(0.0);
    for (var y = 0; y < size; y++) {
        for (var x = 0; x < size; x++) {
            sum += load(first + vec2<i32>(x, y));
        }
    }
    return sum / f32(size * size);
}

@fragment
fn full_fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return average(position, 1);
}

@fragment
fn half_fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return average(position, 2);
}

@fragment
fn quarter_fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return average(position, 4);
}
