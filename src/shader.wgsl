struct CameraUniform {
    view_proj: mat4x4<f32>,
};
@group(0) @binding(0)
var<uniform> camera: CameraUniform;

struct WindowPush {
    model: mat4x4<f32>,
    color: vec4<f32>,
};
@group(1) @binding(0)
var<uniform> win: WindowPush;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) uv: vec2<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(model: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.uv = model.uv;
    out.clip_position = camera.view_proj * win.model * vec4<f32>(model.position, 1.0);
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // Draw a simple window border and top titlebar
    let border = 0.02;
    let titlebar = 0.92;
    if (in.uv.x < border || in.uv.x > 1.0 - border || in.uv.y < border || in.uv.y > 1.0 - border) {
        return vec4<f32>(0.9, 0.9, 0.95, 1.0); // Border
    }
    if (in.uv.y > titlebar) {
        return win.color * 1.3; // Titlebar
    }
    return win.color;
}