//! WGSL shaders and `bytemuck`-verified uniform/instance buffer layouts for
//! Splinterm's instanced GPU pipelines.

use bytemuck::{Pod, Zeroable};

/// Uniform buffer payload supplying the viewport extent in physical pixels.
///
/// Padded to 16 bytes to satisfy WGSL uniform buffer alignment rules.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct ViewportUniform {
    /// `[viewport_width, viewport_height]` in physical pixels.
    pub viewport_size: [f32; 2],
    /// Explicit 16-byte WGSL uniform padding.
    pub pad: [f32; 2],
}

impl ViewportUniform {
    /// Constructs a viewport uniform from integer pixel dimensions.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "viewport dimensions fit comfortably in exact f32 integer range"
    )]
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            viewport_size: [width as f32, height as f32],
            pad: [0.0, 0.0],
        }
    }
}

/// Per-instance vertex attributes for premultiplied solid quads (backgrounds,
/// selection highlights, cursors, dividers).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct QuadInstance {
    /// `[x, y, width, height]` in physical viewport pixels.
    pub rect: [f32; 4],
    /// Premultiplied RGBA color in `0.0..=1.0`.
    pub color: [f32; 4],
}

impl QuadInstance {
    /// Vertex attribute layout matching [`QUAD_WGSL`].
    pub const ATTRIBS: [wgpu::VertexAttribute; 2] =
        wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4];

    /// Instance buffer descriptor for [`QuadInstance`].
    #[must_use]
    pub const fn vertex_buffer_layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// Per-instance vertex attributes shared by monochrome glyphs, color emoji
/// glyphs, terminal images, and hybrid CPU-painted chrome/overlay textures.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct TexturedInstance {
    /// `[x, y, width, height]` in physical viewport pixels.
    pub rect: [f32; 4],
    /// Normalized source UV rectangle `[u0, v0, u1, v1]`.
    pub uv_rect: [f32; 4],
    /// Premultiplied RGBA tint / opacity multiplier in `0.0..=1.0`.
    pub tint: [f32; 4],
}

impl TexturedInstance {
    /// Vertex attribute layout matching [`MONO_GLYPH_WGSL`] and [`RGBA_TEXTURE_WGSL`].
    pub const ATTRIBS: [wgpu::VertexAttribute; 3] =
        wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4];

    /// Instance buffer descriptor for [`TexturedInstance`].
    #[must_use]
    pub const fn vertex_buffer_layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// Per-instance vertex attributes for analytical terminal decorations
/// (underlines, double/dotted/dashed/curly undercurls, strikethrough, cursor).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct DecorationInstance {
    /// `[x, y, width, height]` in physical viewport pixels.
    pub rect: [f32; 4],
    /// Premultiplied RGBA color in `0.0..=1.0`.
    pub color: [f32; 4],
    /// `[kind_id, thickness_px, period_px, 0.0]`.
    pub params: [f32; 4],
}

impl DecorationInstance {
    /// Vertex attribute layout matching [`DECORATION_WGSL`].
    pub const ATTRIBS: [wgpu::VertexAttribute; 3] =
        wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4];

    /// Instance buffer descriptor for [`DecorationInstance`].
    #[must_use]
    pub const fn vertex_buffer_layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// Instanced WGSL shader for premultiplied solid quads.
pub const QUAD_WGSL: &str = r"
struct ViewportUniform {
    viewport_size: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0)
var<uniform> u_viewport: ViewportUniform;

struct QuadIn {
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
}

struct QuadOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) color: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: QuadIn) -> QuadOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[vid];
    let pixel_pos = inst.rect.xy + corner * inst.rect.zw;
    let ndc = vec2<f32>(
        (pixel_pos.x / u_viewport.viewport_size.x) * 2.0 - 1.0,
        1.0 - (pixel_pos.y / u_viewport.viewport_size.y) * 2.0,
    );
    var out: QuadOut;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.color = inst.color;
    return out;
}

@fragment
fn fs_main(in: QuadOut) -> @location(0) vec4<f32> {
    return in.color;
}
";

/// Instanced WGSL shader for monochrome glyphs sampled from an `R8Unorm` atlas.
pub const MONO_GLYPH_WGSL: &str = r"
struct ViewportUniform {
    viewport_size: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0)
var<uniform> u_viewport: ViewportUniform;

@group(1) @binding(0)
var t_atlas: texture_2d<f32>;

@group(1) @binding(1)
var s_atlas: sampler;

struct GlyphIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv_rect: vec4<f32>,
    @location(2) tint: vec4<f32>,
}

struct GlyphOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) tint: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: GlyphIn) -> GlyphOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[vid];
    let pixel_pos = inst.rect.xy + corner * inst.rect.zw;
    let ndc = vec2<f32>(
        (pixel_pos.x / u_viewport.viewport_size.x) * 2.0 - 1.0,
        1.0 - (pixel_pos.y / u_viewport.viewport_size.y) * 2.0,
    );
    var out: GlyphOut;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, corner);
    out.tint = inst.tint;
    return out;
}

@fragment
fn fs_main(in: GlyphOut) -> @location(0) vec4<f32> {
    let coverage = textureSample(t_atlas, s_atlas, in.uv).r;
    return in.tint * coverage;
}
";

/// Instanced WGSL shader for premultiplied `Rgba8Unorm` textures (color emoji
/// atlas, Kitty/Sixel terminal images, and dirty-tracked CPU chrome overlays).
pub const RGBA_TEXTURE_WGSL: &str = r"
struct ViewportUniform {
    viewport_size: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0)
var<uniform> u_viewport: ViewportUniform;

@group(1) @binding(0)
var t_color: texture_2d<f32>;

@group(1) @binding(1)
var s_color: sampler;

struct TexIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv_rect: vec4<f32>,
    @location(2) tint: vec4<f32>,
}

struct TexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) tint: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: TexIn) -> TexOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[vid];
    let pixel_pos = inst.rect.xy + corner * inst.rect.zw;
    let ndc = vec2<f32>(
        (pixel_pos.x / u_viewport.viewport_size.x) * 2.0 - 1.0,
        1.0 - (pixel_pos.y / u_viewport.viewport_size.y) * 2.0,
    );
    var out: TexOut;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, corner);
    out.tint = inst.tint;
    return out;
}

@fragment
fn fs_main(in: TexOut) -> @location(0) vec4<f32> {
    let sample_rgba = textureSample(t_color, s_color, in.uv);
    return sample_rgba * in.tint;
}
";

/// Instanced WGSL shader for analytical terminal decorations (solid rules,
/// double/dotted/dashed underlines, and anti-aliased curly undercurls).
pub const DECORATION_WGSL: &str = r"
struct ViewportUniform {
    viewport_size: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0)
var<uniform> u_viewport: ViewportUniform;

struct DecoIn {
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,
}

struct DecoOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) params: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: DecoIn) -> DecoOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[vid];
    let local_px = corner * inst.rect.zw;
    let pixel_pos = inst.rect.xy + local_px;
    let ndc = vec2<f32>(
        (pixel_pos.x / u_viewport.viewport_size.x) * 2.0 - 1.0,
        1.0 - (pixel_pos.y / u_viewport.viewport_size.y) * 2.0,
    );
    var out: DecoOut;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.local_px = local_px;
    out.size_px = inst.rect.zw;
    out.color = inst.color;
    out.params = inst.params;
    return out;
}

@fragment
fn fs_main(in: DecoOut) -> @location(0) vec4<f32> {
    let kind = u32(round(in.params.x));
    let thickness = max(in.params.y, 1.0);
    let period = max(in.params.z, 2.0);
    var coverage = 1.0;

    if (kind == 1u) {
        // Double underline: top bar and bottom bar of height `thickness`.
        let in_top = in.local_px.y <= thickness;
        let in_bottom = in.local_px.y >= max(in.size_px.y - thickness, 0.0);
        coverage = select(0.0, 1.0, in_top || in_bottom);
    } else if (kind == 2u) {
        // Dotted underline: repeating horizontal dots.
        let phase_x = in.local_px.x - floor(in.local_px.x / period) * period;
        let dot_w = max(1.0, period * 0.5);
        coverage = select(0.0, 1.0, phase_x < dot_w);
    } else if (kind == 3u) {
        // Dashed underline: repeating horizontal dashes.
        let phase_x = in.local_px.x - floor(in.local_px.x / period) * period;
        let dash_w = max(1.0, period * 0.6);
        coverage = select(0.0, 1.0, phase_x < dash_w);
    } else if (kind == 4u) {
        // Curly undercurl: anti-aliased sine wave centered vertically.
        let amp = max((in.size_px.y - thickness) * 0.5, 0.5);
        let angle = (in.local_px.x / period) * 6.28318530718;
        let center_y = in.size_px.y * 0.5 + amp * sin(angle);
        let dist = abs(in.local_px.y - center_y);
        let half_t = thickness * 0.5;
        coverage = clamp(half_t + 0.5 - dist, 0.0, 1.0);
    }

    return in.color * coverage;
}
";
