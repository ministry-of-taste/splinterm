//! Self-contained render-plan input structs consumed by [`crate::GpuPresenter`].
//!
//! All types in this module are independent of `splinterm`'s internal modules
//! so `crates/splinterm-gpu` remains a leaf crate with zero circular
//! dependencies.

/// Integer pixel rectangle with top-left origin in physical viewport pixels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PixelRect {
    /// Left coordinate in physical pixels (may be negative when clipped).
    pub x: i32,
    /// Top coordinate in physical pixels (may be negative when clipped).
    pub y: i32,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

impl PixelRect {
    /// Constructs a new pixel rectangle.
    #[must_use]
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns `true` when the rectangle has zero area.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Converts to `[x, y, width, height]` as `f32` for GPU instance buffers.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "terminal pixel coordinates are bounded well within exact f32 integer range"
    )]
    pub const fn to_f32_array(self) -> [f32; 4] {
        [
            self.x as f32,
            self.y as f32,
            self.width as f32,
            self.height as f32,
        ]
    }
}

/// Non-negative hardware scissor rectangle in physical viewport pixels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScissorRect {
    /// Left scissor coordinate in physical pixels.
    pub x: u32,
    /// Top scissor coordinate in physical pixels.
    pub y: u32,
    /// Scissor width in physical pixels.
    pub width: u32,
    /// Scissor height in physical pixels.
    pub height: u32,
}

impl ScissorRect {
    /// Constructs a new scissor rectangle.
    #[must_use]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Constructs a scissor covering the entire viewport.
    #[must_use]
    pub const fn full_viewport(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Clamps the scissor rectangle to `[0..viewport_width) x [0..viewport_height)`.
    ///
    /// Returns `None` if the clamped region has zero area.
    #[must_use]
    pub fn clamp_to_viewport(self, viewport_width: u32, viewport_height: u32) -> Option<Self> {
        if self.x >= viewport_width || self.y >= viewport_height {
            return None;
        }
        let max_width = viewport_width - self.x;
        let max_height = viewport_height - self.y;
        let width = self.width.min(max_width);
        let height = self.height.min(max_height);
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            x: self.x,
            y: self.y,
            width,
            height,
        })
    }
}

/// Premultiplied 8-bit RGBA color `[r_premul, g_premul, b_premul, a]`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PremulColor(pub [u8; 4]);

impl PremulColor {
    /// Fully transparent premultiplied color (`[0, 0, 0, 0]`).
    pub const TRANSPARENT: Self = Self([0, 0, 0, 0]);
    /// Opaque white (`[255, 255, 255, 255]`).
    pub const WHITE: Self = Self([255, 255, 255, 255]);
    /// Opaque black (`[0, 0, 0, 255]`).
    pub const BLACK: Self = Self([0, 0, 0, 255]);

    /// Constructs a color from already-premultiplied `[r, g, b, a]` bytes.
    #[must_use]
    pub const fn from_premultiplied_rgba(rgba: [u8; 4]) -> Self {
        Self(rgba)
    }

    /// Premultiplies straight `[r, g, b, a]` bytes using `(c * a + 127) / 255`,
    /// matching Splinterm's deterministic CPU rasterizer.
    #[must_use]
    pub const fn from_straight_rgba(rgba: [u8; 4]) -> Self {
        Self::from_rgb_alpha([rgba[0], rgba[1], rgba[2]], rgba[3])
    }

    /// Premultiplies an RGB triple by `alpha`.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "(u8::MAX as u16 * u8::MAX as u16 + 127) / 255 == 255 fits in u8"
    )]
    pub const fn from_rgb_alpha(rgb: [u8; 3], alpha: u8) -> Self {
        let a = alpha as u16;
        let r = ((rgb[0] as u16 * a + 127) / 255) as u8;
        let g = ((rgb[1] as u16 * a + 127) / 255) as u8;
        let b = ((rgb[2] as u16 * a + 127) / 255) as u8;
        Self([r, g, b, alpha])
    }

    /// Constructs an opaque color from `[r, g, b]`.
    #[must_use]
    pub const fn opaque_rgb(rgb: [u8; 3]) -> Self {
        Self([rgb[0], rgb[1], rgb[2], u8::MAX])
    }

    /// Returns the raw premultiplied RGBA bytes.
    #[must_use]
    pub const fn bytes(self) -> [u8; 4] {
        self.0
    }

    /// Converts to normalized `[f32; 4]` in `0.0..=1.0`.
    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            f32::from(self.0[0]) / 255.0,
            f32::from(self.0[1]) / 255.0,
            f32::from(self.0[2]) / 255.0,
            f32::from(self.0[3]) / 255.0,
        ]
    }

    /// Converts to a [`wgpu::Color`] for render pass clear operations.
    #[must_use]
    pub fn to_wgpu_color(self) -> wgpu::Color {
        wgpu::Color {
            r: f64::from(self.0[0]) / 255.0,
            g: f64::from(self.0[1]) / 255.0,
            b: f64::from(self.0[2]) / 255.0,
            a: f64::from(self.0[3]) / 255.0,
        }
    }
}

/// Solid premultiplied rectangle quad (backgrounds, selection, cursor, dividers).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuadSpec {
    /// Destination rectangle in physical pixels.
    pub rect: PixelRect,
    /// Premultiplied RGBA fill color.
    pub color: PremulColor,
}

/// Style of a terminal decoration rendered by the analytical decoration shader.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum DecorationKind {
    /// Solid rectangle (straight underline, strikethrough, cursor bar/block, divider).
    Solid = 0,
    /// Two parallel horizontal rules at the top and bottom of `rect`.
    DoubleUnderline = 1,
    /// Horizontally repeated dots across `rect`.
    DottedUnderline = 2,
    /// Horizontally repeated dashes across `rect`.
    DashedUnderline = 3,
    /// Smooth anti-aliased sine-wave undercurl across `rect`.
    CurlyUnderline = 4,
}

impl DecorationKind {
    /// Encodes the decoration style for the WGSL instance parameter vector.
    #[must_use]
    pub const fn to_shader_id(self) -> f32 {
        match self {
            Self::Solid => 0.0,
            Self::DoubleUnderline => 1.0,
            Self::DottedUnderline => 2.0,
            Self::DashedUnderline => 3.0,
            Self::CurlyUnderline => 4.0,
        }
    }
}

/// Terminal decoration instance (underline, undercurl, strikethrough, cursor, divider).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecorationSpec {
    /// Bounding rectangle in physical pixels.
    pub rect: PixelRect,
    /// Premultiplied RGBA color.
    pub color: PremulColor,
    /// Analytical pattern rendered inside `rect`.
    pub kind: DecorationKind,
    /// Stroke thickness in physical pixels (minimum 1.0).
    pub thickness_px: f32,
    /// Repeat wavelength/period in physical pixels for dotted, dashed, and curly styles.
    pub period_px: f32,
}

/// Format of a rasterized glyph bitmap uploaded to the GPU glyph atlases.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum GlyphFormat {
    /// Single-channel 8-bit coverage mask (`R8Unorm`, 1 byte per pixel).
    MonoR8,
    /// Premultiplied 8-bit RGBA color glyph / emoji (`Rgba8Unorm`, 4 bytes per pixel).
    ColorRgba8,
}

/// Cache key for a rasterized glyph in the GPU atlas, keyed by face, glyph ID,
/// output scale, effective raster size and font-configuration generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct GlyphKey {
    /// Face index or identifier from the shaping/font cache.
    pub face_id: u32,
    /// Glyph ID (or synthetic codepoint ID for box-drawing glyphs).
    pub glyph_id: u32,
    /// Quantized output scale.
    pub scale_key: u32,
    /// Exact effective raster pixel size, stored via `f32::to_bits`.
    pub raster_size_bits: u32,
    /// Font configuration or atlas invalidation generation.
    pub generation: u64,
}

/// Borrowed rasterized glyph bitmap to upload into the mono or color atlas.
#[derive(Clone, Copy, Debug)]
pub struct GlyphUpload<'a> {
    /// Atlas cache key.
    pub key: GlyphKey,
    /// Glyph bitmap width in pixels.
    pub width: u32,
    /// Glyph bitmap height in pixels.
    pub height: u32,
    /// Pixel format (`MonoR8` or `ColorRgba8`).
    pub format: GlyphFormat,
    /// Tightly packed row-major pixel data.
    pub pixels: &'a [u8],
}

/// Instanced draw call referencing a cached glyph in the mono or color atlas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlyphDraw {
    /// Key previously ensured via [`crate::GpuPresenter::ensure_mono_glyph`] or
    /// [`crate::GpuPresenter::ensure_color_glyph`].
    pub key: GlyphKey,
    /// Destination pixel rectangle.
    pub rect: PixelRect,
    /// Premultiplied tint color (foreground color for mono masks, typically
    /// [`PremulColor::WHITE`] for color emoji).
    pub tint: PremulColor,
}

/// Cache key for a terminal image texture in the bounded LRU image cache.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ImageCacheKey {
    /// Stable image content identifier (e.g. `ImageContentId`).
    pub image_id: u64,
    /// Content revision / generation counter.
    pub generation: u64,
    /// Width in pixels of the unscaled texture.
    pub width: u32,
    /// Height in pixels of the unscaled texture.
    pub height: u32,
    /// Pixel byte order before upload.
    pub format: PixelFormat32,
}

/// Pixel byte order of a premultiplied 32-bit image or overlay buffer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PixelFormat32 {
    /// Premultiplied `[R, G, B, A]` byte order.
    PremulRgba8,
    /// Premultiplied `[B, G, R, A]` byte order (matches Wayland ARGB8888 / CPU SHM canvas).
    PremulBgra8,
}

/// Borrowed terminal image pixels to upload into the bounded LRU texture cache.
#[derive(Clone, Copy, Debug)]
pub struct ImageUpload<'a> {
    /// Content, dimensions and format of the source texture.
    pub key: ImageCacheKey,
    /// Tightly packed row-major pixel buffer (`width * height * 4` bytes).
    pub pixels: &'a [u8],
}

/// Kitty-compatible terminal image composition tier relative to backgrounds and text.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum ImageTier {
    /// Drawn above the pane base background and behind non-default cell backgrounds
    /// (`z < -1_073_741_824`).
    BehindCells = 0,
    /// Drawn above non-default cell backgrounds and behind glyphs (`-1_073_741_824 <= z < 0`).
    BetweenBackgroundAndText = 1,
    /// Drawn above glyphs and decorations (`z >= 0`).
    AboveText = 2,
}

/// Instanced draw call referencing an image cached by [`ImageCacheKey`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageDraw {
    /// Key of the cached image texture.
    pub key: ImageCacheKey,
    /// Destination pixel rectangle inside the viewport.
    pub dest: PixelRect,
    /// Normalized source UV crop `[u0, v0, u1, v1]`.
    pub uv_rect: [f32; 4],
    /// Composition tier relative to cell backgrounds and text.
    pub tier: ImageTier,
    /// Opacity multiplier in `0.0..=1.0`.
    pub opacity: f32,
}

/// Identifier for a hybrid CPU-painted chrome or overlay layer (tab strip,
/// status bar, command palette, Lair Explorer, search bar, hint badges, banner).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OverlayId(pub u64);

/// Dirty-tracked CPU-painted chrome/overlay texture upload.
#[derive(Clone, Copy, Debug)]
pub struct OverlayUpload<'a> {
    /// Logical overlay slot identifier.
    pub id: OverlayId,
    /// Monotonic revision; unchanged `(generation, width, height)` skips GPU upload.
    pub generation: u64,
    /// Texture width in physical pixels.
    pub width: u32,
    /// Texture height in physical pixels.
    pub height: u32,
    /// Premultiplied pixel byte order (`PremulBgra8` from CPU SHM painters or `PremulRgba8`).
    pub format: PixelFormat32,
    /// Tightly packed row-major pixel data (`width * height * 4` bytes).
    pub pixels: &'a [u8],
}

/// Composites a previously synced overlay texture at `dest`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayDraw {
    /// Overlay slot identifier.
    pub id: OverlayId,
    /// Destination pixel rectangle in physical pixels.
    pub dest: PixelRect,
    /// Opacity multiplier in `0.0..=1.0`.
    pub opacity: f32,
}

/// Render plan for one terminal pane, hardware-clipped to [`Self::scissor`].
#[derive(Clone, Debug, Default)]
pub struct PaneRenderPlan {
    /// Hardware scissor rectangle (`set_scissor_rect`) for this pane.
    pub scissor: ScissorRect,
    /// Base pane background quads painted with `REPLACE` to set exact premultiplied alpha.
    pub base_background_quads: Vec<QuadSpec>,
    /// Non-default cell background quads painted with `REPLACE` above `BehindCells` images.
    pub cell_background_quads: Vec<QuadSpec>,
    /// Terminal image draws across all three z-tiers.
    pub images: Vec<ImageDraw>,
    /// Monochrome glyph draws sampled from the bounded `R8Unorm` shelf atlas.
    pub mono_glyphs: Vec<GlyphDraw>,
    /// Color emoji / RGBA glyph draws sampled from the bounded `Rgba8Unorm` shelf atlas.
    pub color_glyphs: Vec<GlyphDraw>,
    /// Analytical underline, undercurl, and strikethrough decorations.
    pub decorations: Vec<DecorationSpec>,
    /// Translucent or opaque foreground quads (selection highlight, cursor) blended over text.
    pub foreground_quads: Vec<QuadSpec>,
    /// Optional monochrome glyphs repainted above a block cursor (e.g. inverted cursor cell).
    pub post_cursor_mono_glyphs: Vec<GlyphDraw>,
    /// Optional color glyphs repainted above a block cursor.
    pub post_cursor_color_glyphs: Vec<GlyphDraw>,
}

/// Complete frame render plan submitted to [`crate::GpuPresenter::present`].
#[derive(Clone, Debug, Default)]
pub struct GpuFramePlan {
    /// Surface width in physical pixels.
    pub viewport_width: u32,
    /// Surface height in physical pixels.
    pub viewport_height: u32,
    /// Premultiplied clear color for the frame render target.
    pub clear_color: PremulColor,
    /// Per-pane terminal render plans, each clipped by its hardware scissor rect.
    pub panes: Vec<PaneRenderPlan>,
    /// Window-level pane dividers and borders drawn with full-viewport scissor.
    pub dividers: Vec<QuadSpec>,
    /// Hybrid CPU-painted chrome and overlay layers composited on top in order.
    pub overlays: Vec<OverlayDraw>,
}

/// Converts a tightly packed premultiplied BGRA8 buffer into premultiplied RGBA8.
#[must_use]
pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for chunk in bgra.chunks_exact(4) {
        rgba.extend_from_slice(&[chunk[2], chunk[1], chunk[0], chunk[3]]);
    }
    rgba
}
