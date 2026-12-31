// Vertex shader
struct CameraUniform {
    view_proj: mat4x4<f32>,
};

struct ModelUniform {
    model_matrix: mat4x4<f32>,
};

struct ScreenParams {
    x_curvature: f32,
    y_curvature: f32,
    eye_offset: f32,
    y_offset: f32,
    x_offset: f32,
    aspect_ratio: f32,
    screen_width: u32,
    ambient_width: u32,
    stereo_x: f32, // 0.0 = disabled, 1.0 = enabled
    stereo_y: f32, // 0.0 = disabled, 1.0 = enabled
    sharpness: f32, // 0.0 = none
};

@group(1) @binding(0)
var<uniform> camera: array<CameraUniform, 2>;
@group(1) @binding(1)
var<uniform> screen_params: ScreenParams;
//Could be a push constant but we only have one entity
@group(1) @binding(2)
var<uniform> model_uniform: ModelUniform;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) tex_coords: vec2<f32>
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) tex_coords: vec2<f32>,
};

@vertex
fn vs_main(
    model: VertexInput,
    @builtin(view_index) view_index: i32
) -> VertexOutput {
    var out: VertexOutput;
    out.tex_coords = model.tex_coords;
    let x_diff = (model.tex_coords.x - 0.5) * 2.0;
    let y_diff = (model.tex_coords.y - 0.5) * 2.0;
    let z_x_curvature = (1.0 - x_diff * x_diff) * screen_params.x_curvature;
    let z_y_curvature = (1.0 - y_diff * y_diff) * screen_params.y_curvature;
    out.clip_position = camera[view_index].view_proj * model_uniform.model_matrix * vec4<f32>(model.position.xy, model.position.z - z_x_curvature - z_y_curvature, 1.0);
    return out;
}

@group(0) @binding(0)
var t_diffuse: texture_2d<f32>;
@group(0) @binding(1)
var s_diffuse: sampler;

fn uv_to_stereo_uv(view_index: i32, uv: vec2<f32>) -> vec2<f32> {
    let x_divider = 2.0 - (1.0 - screen_params.stereo_x);
    let y_divider = 2.0 - (1.0 - screen_params.stereo_y); 
    let x_offset = (abs(f32(view_index) - screen_params.eye_offset) / 2.0) * screen_params.stereo_x;
    let y_offset = (abs(f32(view_index) - screen_params.eye_offset) / 2.0) * screen_params.stereo_y;
    return vec2<f32>((abs(uv.x - screen_params.x_offset) / x_divider) + x_offset, (abs(uv.y - screen_params.y_offset) / y_divider) + y_offset);
}

@fragment
fn fs_main(in: VertexOutput, @builtin(view_index) view_index: i32) -> @location(0) vec4<f32> {
    return textureSample(t_diffuse, s_diffuse, uv_to_stereo_uv(view_index, in.tex_coords));
}

// Each of the four samples covers a bit more than its quarter of the pixel:
// 1.0 would be sharpest without gaps, less is calmer. As a power of two: -0.75.
const SMOOTH_FOOTPRINT: f32 = 0.5946;

fn linear_to_gamma(color: vec3<f32>) -> vec3<f32> {
    return select(
        1.055 * pow(color, vec3<f32>(1.0 / 2.4)) - 0.055,
        color * 12.92,
        color <= vec3<f32>(0.0031308)
    );
}

// Lanczos with two lobes, as in mipmap.wgsl.
fn lanczos(distance: vec2<f32>) -> vec2<f32> {
    let square = min(distance * distance, vec2<f32>(4.0));
    let a = 0.4 * square - 1.0;
    let b = 0.25 * square - 1.0;
    return (1.5625 * a * a - 0.5625) * b * b;
}

// Averages a pixel of the eye image without blurring more than necessary. Starts with
// the level that is less than twice as fine. `first` and `last` are the eye's part.
fn sample_sharp(uv: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>, first: vec2<f32>, last: vec2<f32>) -> vec3<f32> {
    let size = vec2<f32>(textureDimensions(t_diffuse));
    let footprint = max(sqrt(dx * dx + dy * dy) * size, vec2<f32>(1.0));
    let finest = floor(log2(min(footprint.x, footprint.y)));
    let level = min(finest, f32(textureNumLevels(t_diffuse)) - 1.0);
    let level_size = vec2<f32>(textureDimensions(t_diffuse, i32(level)));
    let factor = footprint / exp2(level);
    let center = uv * level_size;
    let low = first * level_size + 0.5;
    let high = last * level_size - 0.5;

    // Two neighbors are read at once, averaged by the sampler.
    let start = floor(center - 0.5) - 2.5;
    var weights: array<vec2<f32>, 4>;
    var places: array<vec2<f32>, 4>;
    for (var pair = 0; pair < 4; pair++) {
        let texel = start + f32(pair) * 2.0;
        let weight = lanczos((texel - center) / factor);
        let next_weight = lanczos((texel + 1.0 - center) / factor);
        let both = weight + next_weight;
        let share = select(next_weight / both, vec2<f32>(0.0), abs(both) < vec2<f32>(0.00001));
        weights[pair] = both;
        let place = texel + clamp(share, vec2<f32>(0.0), vec2<f32>(1.0));
        places[pair] = clamp(place, low, high) / level_size;
    }
    var sum = vec4<f32>(0.0);
    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            let place = vec2<f32>(places[x].x, places[y].y);
            let color = textureSampleLevel(t_diffuse, s_diffuse, place, level).rgb;
            sum += vec4<f32>(color, 1.0) * weights[x].x * weights[y].y;
        }
    }
    return sum.rgb / sum.a;
}

// For screens prepared by the ScreenFilter: linear light with mipmaps.
@fragment
fn smooth_fs_main(in: VertexOutput, @builtin(view_index) view_index: i32) -> @location(0) vec4<f32> {
    let uv = uv_to_stereo_uv(view_index, in.tex_coords);
    let dx = dpdx(uv);
    let dy = dpdy(uv);

    // Keep the other eye's half of the image out of the averages at the seam.
    let size = vec2<f32>(textureDimensions(t_diffuse));
    let texels = max(max(length(dx * size), length(dy * size)) * SMOOTH_FOOTPRINT, 1.0);
    let border = 0.5 * exp2(ceil(log2(texels))) / size;
    let stereo = vec2<f32>(screen_params.stereo_x, screen_params.stereo_y);
    let first = stereo * abs(f32(view_index) - screen_params.eye_offset) / 2.0;
    let last = first + 1.0 / (1.0 + stereo);
    let low = first + border;
    let high = max(last - border, low);

    var color: vec3<f32>;
    if screen_params.sharpness > 0.0 {
        // Emphasizes what differs from the surrounding pixels.
        let around = textureSampleGrad(t_diffuse, s_diffuse, clamp(uv - dx, low, high), dx, dy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv + dx, low, high), dx, dy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv - dy, low, high), dx, dy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv + dy, low, high), dx, dy).rgb;
        color = sample_sharp(uv, dx, dy, first, last);
        color += (color - around / 4.0) * screen_params.sharpness;
        color = clamp(color, vec3<f32>(0.0), vec3<f32>(1.0));
    } else {
        let gx = dx * SMOOTH_FOOTPRINT;
        let gy = dy * SMOOTH_FOOTPRINT;
        color = textureSampleGrad(t_diffuse, s_diffuse, clamp(uv - 0.125 * dx - 0.375 * dy, low, high), gx, gy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv + 0.375 * dx - 0.125 * dy, low, high), gx, gy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv - 0.375 * dx + 0.125 * dy, low, high), gx, gy).rgb
            + textureSampleGrad(t_diffuse, s_diffuse, clamp(uv + 0.125 * dx + 0.375 * dy, low, high), gx, gy).rgb;
        color /= 4.0;
    }
    return vec4<f32>(linear_to_gamma(color), 1.0);
}

@vertex
fn mv_vs_main(
    model: VertexInput,
    @builtin(view_index) view_index: i32
) -> VertexOutput {
    var out: VertexOutput;
    out.tex_coords = model.tex_coords;
    out.clip_position = camera[view_index].view_proj * model_uniform.model_matrix * vec4<f32>(model.position.xyz, 1.0);
    return out;
}

fn weighted9_sample(vstep: f32, hstep: f32,
        w_ul: f32, w_u: f32,  w_ur: f32,
        w_l: f32,  w_c: f32,  w_r: f32,
        w_dl: f32, w_d: f32, w_dr: f32,
        t_texture: texture_2d<f32>, s_texture: sampler, uv: vec2<f32>) -> vec4<f32> {
    let center_color = textureSample(t_texture, s_texture, uv);
    let center_up_color = textureSample(t_texture, s_texture, uv + vec2<f32>(0.0, vstep));
    let center_down_color = textureSample(t_texture, s_texture, uv - vec2<f32>(0.0, vstep));
    let center_left_color = textureSample(t_texture, s_texture, uv + vec2<f32>(hstep, 0.0));
    let center_right_color = textureSample(t_texture, s_texture, uv - vec2<f32>(hstep, 0.0));
    let center_up_left_color = textureSample(t_texture, s_texture, uv + vec2<f32>(hstep, vstep));
    let center_up_right_color = textureSample(t_texture, s_texture, uv + vec2<f32>(-hstep, vstep));
    let center_down_right_color = textureSample(t_texture, s_texture, uv - vec2<f32>(hstep, vstep));
    let center_down_left_color = textureSample(t_texture, s_texture, uv - vec2<f32>(-hstep, vstep));
    return center_color * w_c
      + center_up_color * w_u
      + center_down_color * w_d
      + center_left_color * w_l
      + center_right_color * w_r
      + center_up_left_color * w_ul
      + center_up_right_color * w_ur
      + center_down_right_color * w_dr
      + center_down_left_color * w_dl;
}

@fragment
fn vignette_fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let clamped_text_coords = clamp(in.tex_coords, vec2<f32>(0.0), vec2<f32>(1.0)) - vec2<f32>(0.5);
    let dist = length(clamped_text_coords);
    let vig = 1.0 - smoothstep(0.35, 0.5, dist);
    let hstep = 1.0 / f32(screen_params.ambient_width);
    let vstep = 1.0 / (f32(screen_params.ambient_width) * screen_params.aspect_ratio);
    return vec4<f32>(weighted9_sample(hstep, vstep, 
        0.0625, 0.125, 0.0625,
        0.125,  0.25,  0.125,
        0.0625, 0.125, 0.0625,
        //0.1111111111111111, 0.1111111111111111, 0.1111111111111111,
        //0.1111111111111111, 0.1111111111111111, 0.1111111111111111,
        //0.1111111111111111, 0.1111111111111111, 0.1111111111111111,
        t_diffuse, s_diffuse, uv_to_stereo_uv(0, in.tex_coords)).rgb * vig, 1.0);
                            // ^ forced mono to left eye
}