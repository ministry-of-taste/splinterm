//! Optional GPU rendering backend (`SurfaceBackend::{CpuShm, Gpu}`) with
//! deterministic CPU SHM fallback and hybrid CPU-painted chrome overlays.
//!
//! Preserves `#![forbid(unsafe_code)]` on `crates/splinterm` by delegating all
//! `wgpu` surface creation and swapchain submission to `crates/splinterm-gpu`.
//! Compiles cleanly both with default `gpu` feature and `--no-default-features`.

#[cfg(feature = "gpu")]
use crate::config::RENDERER_BACKEND_ENV;
use crate::config::{RendererBackend, resolve_renderer_backend};

#[cfg(feature = "gpu")]
use crate::{
    config::CursorStyle,
    geometry::{Rect, WindowGeometry},
    renderer::{CursorPresentation, GlyphBitmapKind, ResolvedGlyphDraw, SnapshotFrame},
};

#[cfg(feature = "gpu")]
use splinterm_gpu::{
    DecorationKind, DecorationSpec, GlyphDraw, GlyphFormat, GlyphKey as GpuGlyphKey, GlyphUpload,
    GpuError, GpuFramePlan, GpuPresenter, GpuPresenterConfig, ImageCacheKey, ImageDraw, ImageTier,
    ImageUpload, OverlayDraw, OverlayId, OverlayUpload, PaneRenderPlan, PixelFormat32, PixelRect,
    PremulColor, QuadSpec, ScissorRect,
};

use super::Window;

/// Whether a frame requires direct CPU SHM canvas pixels instead of GPU
/// presentation.
///
/// Status overlays (history strip, control-transfer notices, display-lost
/// notices, and live-upgrade handoff banners) paint directly into the hybrid
/// `gpu_overlay` layer so normal interactive sessions stay on GPU and never
/// mix `wl_shm` commits onto a `wl_surface` with an active Vulkan swapchain
/// (`wp_linux_drm_syncobj_surface_v1`).
///
/// Only deterministic captures, in-Window trusted consent dialogs, and
/// text-only fallback windows require CPU SHM; if a GPU swapchain is still
/// active when one of these is drawn, the caller must tear down
/// [`SurfaceBackend::Gpu`] permanently via [`SurfaceBackend::fallback_to_cpu`]
/// before attaching any `wl_shm` buffer.
#[cfg(feature = "gpu")]
#[must_use]
pub(super) const fn requires_cpu_shm_transition(
    has_capture: bool,
    trusted_consent_open: bool,
    text_row_only: bool,
) -> bool {
    has_capture || trusted_consent_open || text_row_only
}

/// Active surface presentation backend for one Wayland Window.
pub(super) enum SurfaceBackend {
    /// Deterministic CPU shared-memory (`wl_shm`) presentation.
    CpuShm,
    /// Optional hardware Vulkan/GLES GPU presentation via `crates/splinterm-gpu`.
    #[cfg(feature = "gpu")]
    Gpu(Box<GpuSurfaceBackend>),
}

impl SurfaceBackend {
    /// Whether this Window currently presents through the hardware GPU backend.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    #[must_use]
    pub(super) const fn is_gpu(&self) -> bool {
        match self {
            Self::CpuShm => false,
            #[cfg(feature = "gpu")]
            Self::Gpu(_) => true,
        }
    }

    /// Initializes the requested surface backend, falling back cleanly to
    /// [`Self::CpuShm`] on `NoHardwareAdapter` or any GPU initialization error
    /// without failing Window startup.
    #[cfg(feature = "gpu")]
    pub(super) fn initialize(
        configured: RendererBackend,
        short_lived_dialog: bool,
        has_capture: bool,
        window: &Window,
        width: u32,
        height: u32,
    ) -> Self {
        let env_override = std::env::var(RENDERER_BACKEND_ENV).ok();
        if !should_attempt_gpu(
            configured,
            env_override.as_deref(),
            short_lived_dialog,
            has_capture,
            true,
        ) {
            return Self::CpuShm;
        }
        match GpuSurfaceBackend::try_init(window.clone(), width.max(1), height.max(1)) {
            Ok(gpu) => Self::Gpu(Box::new(gpu)),
            Err(error) => {
                if !matches!(error, GpuError::NoHardwareAdapter)
                    || configured == RendererBackend::Gpu
                {
                    eprintln!("splinterm renderer: falling back to CPU SHM ({error})");
                }
                Self::CpuShm
            }
        }
    }

    /// Under `--no-default-features`, always selects deterministic CPU SHM.
    #[cfg(not(feature = "gpu"))]
    pub(super) fn initialize(
        _configured: RendererBackend,
        _short_lived_dialog: bool,
        _has_capture: bool,
        _window: &Window,
        _width: u32,
        _height: u32,
    ) -> Self {
        Self::CpuShm
    }

    /// Transitions to [`Self::CpuShm`] immediately (e.g. after `SurfaceLost`
    /// or `OutOfMemory`), dropping the GPU presenter without closing the Window.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(super) fn fallback_to_cpu(&mut self, reason: &str) {
        if self.is_gpu() {
            eprintln!("splinterm renderer: mid-session fallback to CPU SHM ({reason})");
            *self = Self::CpuShm;
        }
    }
}

/// Pure backend-selection policy shared across startup and tests.
///
/// Short-lived consent/picker/status dialogs and deterministic PPM captures
/// ALWAYS stay on CPU SHM (zero GPU startup cost & zero-tolerance parity).
/// Invalid `SPLINTERM_RENDERER` overrides safely fall back to `configured`.
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
#[must_use]
pub(super) fn should_attempt_gpu(
    configured: RendererBackend,
    env_override: Option<&str>,
    short_lived_dialog: bool,
    has_capture: bool,
    gpu_feature_enabled: bool,
) -> bool {
    if !gpu_feature_enabled || short_lived_dialog || has_capture {
        return false;
    }
    let effective = resolve_renderer_backend(configured, env_override).unwrap_or(configured);
    matches!(effective, RendererBackend::Auto | RendererBackend::Gpu)
}

/// Outcome of submitting one frame to the GPU presenter.
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum GpuPresentOutcome {
    /// Frame presented on the Wayland surface.
    Presented,
    /// Transient swapchain condition (`SurfaceOutdated` / `SurfaceTimeout`);
    /// swapchain reconfigured and caller should schedule a redraw.
    RetryAfterReconfigure,
    /// Unrecoverable GPU error (`SurfaceLost`, `OutOfMemory`, etc.); caller
    /// must switch `SurfaceBackend` to `CpuShm` and immediately paint via SHM.
    FallbackToCpu(String),
}

/// Classifies a `GpuError` during frame presentation into transient retry vs
/// permanent mid-session CPU SHM fallback.
#[cfg(feature = "gpu")]
#[must_use]
pub(super) fn classify_gpu_present_error(error: &GpuError) -> GpuPresentOutcome {
    if error.is_transient_surface_error() {
        GpuPresentOutcome::RetryAfterReconfigure
    } else {
        // Both explicit `requires_cpu_fallback()` (`SurfaceLost`, `OutOfMemory`,
        // `NoHardwareAdapter`) and any other non-transient presentation failure
        // fall back cleanly to CPU SHM without dropping the Window or Splints.
        let _ = error.requires_cpu_fallback();
        GpuPresentOutcome::FallbackToCpu(error.to_string())
    }
}

/// One pane input passed to [`GpuSurfaceBackend::present_frame`].
#[cfg(feature = "gpu")]
pub(super) struct GpuPaneInput<'a> {
    pub(super) frame: &'a SnapshotFrame,
    pub(super) geometry: &'a WindowGeometry,
    pub(super) region: Rect,
    pub(super) cursor_visible: bool,
    pub(super) cursor_style: CursorStyle,
    pub(super) presentation: CursorPresentation,
    pub(super) selection: Option<((usize, usize), (usize, usize))>,
    pub(super) selection_block: bool,
    pub(super) selection_color: u32,
    pub(super) hovered_url: Option<((usize, usize), (usize, usize))>,
    pub(super) url_color: u32,
}

/// Hardware GPU presenter state + dirty-tracked hybrid CPU overlay layer.
#[cfg(feature = "gpu")]
pub(super) struct GpuSurfaceBackend {
    presenter: GpuPresenter,
    overlay_generation: u64,
    last_overlay_fingerprint: Option<(u32, u32, u64)>,
    last_scale_120: u32,
    last_font_generation: u64,
}

#[cfg(feature = "gpu")]
impl GpuSurfaceBackend {
    pub(super) fn try_init(window: Window, width: u32, height: u32) -> Result<Self, GpuError> {
        let presenter =
            GpuPresenter::new_wayland(window, width, height, GpuPresenterConfig::default())?;
        Ok(Self {
            presenter,
            overlay_generation: 0,
            last_overlay_fingerprint: None,
            last_scale_120: 0,
            last_font_generation: 0,
        })
    }

    /// Adapts pane [`SnapshotFrame`] render plans and an optional dirty-tracked
    /// CPU-painted BGRA8 chrome/overlay buffer into a [`GpuFramePlan`] and
    /// presents it via [`GpuPresenter`].
    #[allow(
        clippy::too_many_arguments,
        reason = "frame presentation takes viewport, clear color, panes, and optional hybrid overlay"
    )]
    pub(super) fn present_frame(
        &mut self,
        viewport_width: u32,
        viewport_height: u32,
        scale_120: u32,
        clear_color_rgba: [u8; 4],
        panes: &[GpuPaneInput<'_>],
        overlay_bgra: Option<&[u8]>,
    ) -> GpuPresentOutcome {
        if viewport_width == 0 || viewport_height == 0 {
            return GpuPresentOutcome::RetryAfterReconfigure;
        }
        if let Some(first) = panes.first() {
            let font_gen = first.frame.font_generation_id();
            if self.last_scale_120 != scale_120 || self.last_font_generation != font_gen {
                self.presenter.reset_glyph_atlases();
                self.last_scale_120 = scale_120;
                self.last_font_generation = font_gen;
            }
        }

        let mut plan = GpuFramePlan {
            viewport_width,
            viewport_height,
            clear_color: PremulColor::from_premultiplied_rgba(clear_color_rgba),
            panes: Vec::with_capacity(panes.len()),
            dividers: Vec::new(),
            overlays: Vec::new(),
        };

        // A later allocation can evict earlier draws, even in another pane.
        if let Err(error) = upload_complete_frame(|clean| {
            if clean {
                self.presenter.reset_glyph_atlases();
            }
            plan.panes.clear();
            let mut reset = false;
            for pane in panes {
                let (pane_plan, did_reset) = adapt_pane_render_plan(&mut self.presenter, pane)?;
                reset |= did_reset;
                plan.panes.push(pane_plan);
            }
            Ok((reset, self.presenter.glyph_atlas_bytes()))
        }) {
            return classify_gpu_present_error(&error);
        }

        if let Some(pixels) = overlay_bgra {
            let fingerprint = (viewport_width, viewport_height, fnv1a_hash(pixels));
            if self.last_overlay_fingerprint != Some(fingerprint) {
                self.overlay_generation = self.overlay_generation.saturating_add(1);
                if let Err(error) = self.presenter.sync_overlay(OverlayUpload {
                    id: OverlayId(1),
                    generation: self.overlay_generation,
                    width: viewport_width,
                    height: viewport_height,
                    format: PixelFormat32::PremulBgra8,
                    pixels,
                }) {
                    return classify_gpu_present_error(&error);
                }
                self.last_overlay_fingerprint = Some(fingerprint);
            }
            plan.overlays.push(OverlayDraw {
                id: OverlayId(1),
                dest: PixelRect::new(0, 0, viewport_width, viewport_height),
                opacity: 1.0,
            });
        } else if self.last_overlay_fingerprint.take().is_some() {
            self.presenter.remove_overlay(OverlayId(1));
        }

        match self.presenter.present(&plan) {
            Ok(()) => GpuPresentOutcome::Presented,
            Err(error) => {
                let outcome = classify_gpu_present_error(&error);
                if outcome == GpuPresentOutcome::RetryAfterReconfigure {
                    self.presenter.reconfigure();
                }
                outcome
            }
        }
    }
}

/// Retry an invalidated plan once from empty shelves at the current size.
/// Each further retry requires actual growth of the bounded atlas textures.
/// The presenter also checks residency while compiling the final draw calls.
#[cfg(feature = "gpu")]
fn upload_complete_frame(
    mut upload: impl FnMut(bool) -> Result<(bool, usize), GpuError>,
) -> Result<(), GpuError> {
    let mut previous = None;
    loop {
        let (reset, capacity) = upload(previous.is_some())?;
        if !reset {
            return Ok(());
        }
        if previous.is_some_and(|bytes| capacity <= bytes) {
            return Err(GpuError::IncompleteFrame("glyph atlas capacity"));
        }
        previous = Some(capacity);
    }
}

#[cfg(feature = "gpu")]
fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in bytes.chunks(64) {
        for &byte in chunk {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[cfg(feature = "gpu")]
fn premul_from_rgb_opaque(color: u32) -> PremulColor {
    let [_, r, g, b] = color.to_be_bytes();
    PremulColor::opaque_rgb([r, g, b])
}

#[cfg(feature = "gpu")]
fn image_cache_key(
    digest: &[u8; 32],
    width: u32,
    height: u32,
    format: PixelFormat32,
) -> ImageCacheKey {
    let image_id = u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    let generation = u64::from_le_bytes([
        digest[8], digest[9], digest[10], digest[11], digest[12], digest[13], digest[14],
        digest[15],
    ]);
    ImageCacheKey {
        image_id,
        generation,
        width,
        height,
        format,
    }
}

#[cfg(feature = "gpu")]
const fn glyph_key(
    face_id: u32,
    glyph_id: u32,
    scale_key: u32,
    generation: u64,
    raster_size: f32,
) -> GpuGlyphKey {
    GpuGlyphKey {
        face_id,
        glyph_id,
        scale_key,
        generation,
        raster_size_bits: raster_size.to_bits(),
    }
}

#[cfg(feature = "gpu")]
#[allow(clippy::too_many_lines)]
fn adapt_pane_render_plan(
    presenter: &mut GpuPresenter,
    pane: &GpuPaneInput<'_>,
) -> Result<(PaneRenderPlan, bool), GpuError> {
    let render_plan = pane.frame.render_plan(
        pane.geometry,
        pane.region,
        None,
        pane.cursor_visible,
        pane.cursor_style,
        pane.presentation,
    );
    let mut atlas_reset = false;
    let mut out = PaneRenderPlan {
        scissor: ScissorRect::new(
            pane.region.x,
            pane.region.y,
            pane.region.width,
            pane.region.height,
        ),
        ..PaneRenderPlan::default()
    };

    out.base_background_quads.push(QuadSpec {
        rect: PixelRect::new(
            i32::try_from(pane.region.x).unwrap_or(i32::MAX),
            i32::try_from(pane.region.y).unwrap_or(i32::MAX),
            pane.region.width,
            pane.region.height,
        ),
        color: PremulColor::from_premultiplied_rgba(render_plan.canvas_background),
    });

    for span in &render_plan.background_spans {
        if let Some(cell) = pane.geometry.cell_rect(span.start_column, span.row) {
            out.cell_background_quads.push(QuadSpec {
                rect: PixelRect::new(
                    i32::try_from(cell.x).unwrap_or(i32::MAX),
                    i32::try_from(cell.y).unwrap_or(i32::MAX),
                    cell.width.saturating_mul(span.columns),
                    cell.height,
                ),
                color: PremulColor::opaque_rgb(span.color),
            });
        }
    }

    let mut push_images =
        |draws: &[crate::renderer::ResolvedImageDraw], tier: ImageTier| -> Result<(), GpuError> {
            for draw in draws {
                let image = pane
                    .frame
                    .images()
                    .get(draw.image_index)
                    .ok_or(GpuError::IncompleteFrame("image source"))?;
                let key = image_cache_key(
                    &image.metadata().digest,
                    draw.source_width,
                    draw.source_height,
                    PixelFormat32::PremulBgra8,
                );
                if !presenter.has_image(key) {
                    presenter.ensure_image(ImageUpload {
                        key,
                        pixels: image.source_bytes(),
                    })?;
                }
                let sw = f32::from(u16::try_from(draw.source_width.max(1)).unwrap_or(u16::MAX));
                let sh = f32::from(u16::try_from(draw.source_height.max(1)).unwrap_or(u16::MAX));
                let u0 = f32::from(u16::try_from(draw.source_crop.x).unwrap_or(u16::MAX)) / sw;
                let v0 = f32::from(u16::try_from(draw.source_crop.y).unwrap_or(u16::MAX)) / sh;
                let u1 = f32::from(
                    u16::try_from(draw.source_crop.x.saturating_add(draw.source_crop.width))
                        .unwrap_or(u16::MAX),
                ) / sw;
                let v1 = f32::from(
                    u16::try_from(draw.source_crop.y.saturating_add(draw.source_crop.height))
                        .unwrap_or(u16::MAX),
                ) / sh;
                out.images.push(ImageDraw {
                    key,
                    dest: PixelRect::new(
                        draw.destination.0,
                        draw.destination.1,
                        draw.destination.2,
                        draw.destination.3,
                    ),
                    uv_rect: [u0, v0, u1.min(1.0), v1.min(1.0)],
                    tier,
                    opacity: 1.0,
                });
            }
            Ok(())
        };

    push_images(&render_plan.images_tier0, ImageTier::BehindCells)?;
    push_images(
        &render_plan.images_tier1,
        ImageTier::BetweenBackgroundAndText,
    )?;
    push_images(&render_plan.images_tier2, ImageTier::AboveText)?;

    let scale_key = u32::from(render_plan.scale_120);
    let generation = render_plan.font_generation_id;
    for glyph_draw in &render_plan.glyphs {
        match *glyph_draw {
            ResolvedGlyphDraw::OpaqueBlock { rect, color } => {
                out.cell_background_quads.push(QuadSpec {
                    rect: PixelRect::new(rect.0, rect.1, rect.2, rect.3),
                    color: PremulColor::from_straight_rgba(color),
                });
            }
            ResolvedGlyphDraw::Bitmap {
                key,
                x,
                y,
                width,
                height,
                kind,
                foreground,
                ..
            } => {
                if width == 0 || height == 0 {
                    continue;
                }
                let cached = pane
                    .frame
                    .cached_glyph(key)
                    .ok_or(GpuError::IncompleteFrame("glyph bitmap"))?;
                let gpu_key = glyph_key(
                    u32::try_from(key.face()).unwrap_or(u32::MAX),
                    u32::from(key.glyph()),
                    scale_key,
                    generation,
                    pane.frame.font_size(),
                );
                match kind {
                    GlyphBitmapKind::Mask => {
                        if !presenter.has_mono_glyph(gpu_key) {
                            let status = presenter.ensure_glyph(GlyphUpload {
                                key: gpu_key,
                                width,
                                height,
                                format: GlyphFormat::MonoR8,
                                pixels: cached.data(),
                            })?;
                            atlas_reset |= status.reset_occurred;
                        }
                        out.mono_glyphs.push(GlyphDraw {
                            key: gpu_key,
                            rect: PixelRect::new(x, y, width, height),
                            tint: PremulColor::opaque_rgb(foreground),
                        });
                    }
                    GlyphBitmapKind::Color => {
                        if !presenter.has_color_glyph(gpu_key) {
                            let status = presenter.ensure_glyph(GlyphUpload {
                                key: gpu_key,
                                width,
                                height,
                                format: GlyphFormat::ColorRgba8,
                                pixels: cached.data(),
                            })?;
                            atlas_reset |= status.reset_occurred;
                        }
                        out.color_glyphs.push(GlyphDraw {
                            key: gpu_key,
                            rect: PixelRect::new(x, y, width, height),
                            tint: PremulColor::WHITE,
                        });
                    }
                    GlyphBitmapKind::SubpixelMask => {
                        // Collapse subpixel coverage to luminance alpha for R8 atlas.
                        if !presenter.has_mono_glyph(gpu_key) {
                            let mono: Vec<u8> = cached
                                .data()
                                .chunks_exact(4)
                                .map(|px| {
                                    u8::try_from(
                                        (u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2]))
                                            / 3,
                                    )
                                    .unwrap_or(u8::MAX)
                                })
                                .collect();
                            let status = presenter.ensure_glyph(GlyphUpload {
                                key: gpu_key,
                                width,
                                height,
                                format: GlyphFormat::MonoR8,
                                pixels: &mono,
                            })?;
                            atlas_reset |= status.reset_occurred;
                        }
                        out.mono_glyphs.push(GlyphDraw {
                            key: gpu_key,
                            rect: PixelRect::new(x, y, width, height),
                            tint: PremulColor::opaque_rgb(foreground),
                        });
                    }
                }
            }
        }
    }

    for deco in &render_plan.decorations {
        for rect in &deco.rects {
            out.decorations.push(DecorationSpec {
                rect: PixelRect::new(rect.rect.0, rect.rect.1, rect.rect.2, rect.rect.3),
                color: PremulColor::from_straight_rgba(rect.color),
                kind: DecorationKind::Solid,
                thickness_px: f32::from(u16::try_from(rect.rect.3.max(1)).unwrap_or(u16::MAX)),
                period_px: 4.0,
            });
        }
        if let Some(curly) = deco.curly {
            let thickness = f32::from(u16::try_from(curly.thickness.max(1)).unwrap_or(u16::MAX));
            let wave_h = curly.thickness.saturating_mul(3).max(3);
            out.decorations.push(DecorationSpec {
                rect: PixelRect::new(curly.x, curly.y, curly.width, wave_h),
                color: PremulColor::from_straight_rgba(curly.color),
                kind: DecorationKind::CurlyUnderline,
                thickness_px: thickness,
                period_px: (thickness * 6.0).max(6.0),
            });
        }
    }

    if let Some((start, end)) = pane.selection {
        let sel_rgb = premul_from_rgb_opaque(pane.selection_color).bytes();
        let sel_color = PremulColor::from_rgb_alpha([sel_rgb[0], sel_rgb[1], sel_rgb[2]], 112);
        let max_row = pane.frame.rows().saturating_sub(1) as usize;
        let max_col = pane.frame.columns().saturating_sub(1) as usize;
        for row in start.0..=end.0.min(max_row) {
            let (first, last) = if pane.selection_block {
                (start.1.min(end.1), start.1.max(end.1).min(max_col))
            } else {
                let first = if row == start.0 { start.1 } else { 0 };
                let last = if row == end.0 { end.1 } else { max_col }.min(max_col);
                (first, last)
            };
            if let (Some(left_cell), Some(right_cell)) = (
                pane.geometry.cell_rect(
                    u32::try_from(first).unwrap_or(0),
                    u32::try_from(row).unwrap_or(0),
                ),
                pane.geometry.cell_rect(
                    u32::try_from(last).unwrap_or(0),
                    u32::try_from(row).unwrap_or(0),
                ),
            ) {
                let w = right_cell
                    .x
                    .saturating_sub(left_cell.x)
                    .saturating_add(right_cell.width);
                out.foreground_quads.push(QuadSpec {
                    rect: PixelRect::new(
                        i32::try_from(left_cell.x).unwrap_or(i32::MAX),
                        i32::try_from(left_cell.y).unwrap_or(i32::MAX),
                        w,
                        left_cell.height,
                    ),
                    color: sel_color,
                });
            }
        }
    }

    if let Some((start, end)) = pane.hovered_url
        && start.0 == end.0
        && let (Some(left_cell), Some(right_cell)) = (
            pane.geometry.cell_rect(
                u32::try_from(start.1).unwrap_or(0),
                u32::try_from(start.0).unwrap_or(0),
            ),
            pane.geometry.cell_rect(
                u32::try_from(end.1).unwrap_or(0),
                u32::try_from(end.0).unwrap_or(0),
            ),
        )
    {
        let w = right_cell
            .x
            .saturating_sub(left_cell.x)
            .saturating_add(right_cell.width);
        out.foreground_quads.push(QuadSpec {
            rect: PixelRect::new(
                i32::try_from(left_cell.x).unwrap_or(i32::MAX),
                i32::try_from(
                    left_cell
                        .y
                        .saturating_add(left_cell.height.saturating_sub(2)),
                )
                .unwrap_or(i32::MAX),
                w,
                2,
            ),
            color: premul_from_rgb_opaque(pane.url_color),
        });
    }

    if let Some(cursor) = render_plan.cursor {
        let color = PremulColor::from_straight_rgba(cursor.color);
        for rect in cursor.rects.into_iter().flatten() {
            out.foreground_quads.push(QuadSpec {
                rect: PixelRect::new(rect.0, rect.1, rect.2, rect.3),
                color,
            });
        }
    }

    Ok((out, atlas_reset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_backend_selection_respects_config_env_dialogs_and_feature_flag() {
        assert!(should_attempt_gpu(
            RendererBackend::Auto,
            None,
            false,
            false,
            true
        ));
        assert!(should_attempt_gpu(
            RendererBackend::Gpu,
            None,
            false,
            false,
            true
        ));
        assert!(!should_attempt_gpu(
            RendererBackend::Cpu,
            None,
            false,
            false,
            true
        ));
        // Env override takes precedence over configured backend.
        assert!(!should_attempt_gpu(
            RendererBackend::Gpu,
            Some("cpu"),
            false,
            false,
            true
        ));
        assert!(should_attempt_gpu(
            RendererBackend::Cpu,
            Some("gpu"),
            false,
            false,
            true
        ));
        // Short-lived consent/picker dialogs & captures stay on CPU SHM.
        assert!(!should_attempt_gpu(
            RendererBackend::Gpu,
            Some("gpu"),
            true,
            false,
            true
        ));
        assert!(!should_attempt_gpu(
            RendererBackend::Gpu,
            Some("gpu"),
            false,
            true,
            true
        ));
        // --no-default-features disables GPU selection cleanly.
        assert!(!should_attempt_gpu(
            RendererBackend::Gpu,
            Some("gpu"),
            false,
            false,
            false
        ));
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_present_error_classification_triggers_cpu_fallback_or_reconfigure() {
        assert_eq!(
            classify_gpu_present_error(&GpuError::SurfaceOutdated),
            GpuPresentOutcome::RetryAfterReconfigure
        );
        assert_eq!(
            classify_gpu_present_error(&GpuError::SurfaceTimeout),
            GpuPresentOutcome::RetryAfterReconfigure
        );
        assert!(matches!(
            classify_gpu_present_error(&GpuError::SurfaceLost),
            GpuPresentOutcome::FallbackToCpu(_)
        ));
        assert!(matches!(
            classify_gpu_present_error(&GpuError::OutOfMemory),
            GpuPresentOutcome::FallbackToCpu(_)
        ));
        assert!(matches!(
            classify_gpu_present_error(&GpuError::NoHardwareAdapter),
            GpuPresentOutcome::FallbackToCpu(_)
        ));
    }

    #[test]
    fn surface_backend_fallback_to_cpu_is_idempotent() {
        let mut backend = SurfaceBackend::CpuShm;
        assert!(!backend.is_gpu());
        backend.fallback_to_cpu("surface lost");
        assert!(!backend.is_gpu());
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_keys_separate_fixed_scale_zoom_and_equal_bytes_with_different_shapes() {
        let at_size = |size| glyph_key(0, 65, 120, 1, size);
        assert_ne!(at_size(16.0), at_size(16.5));
        assert_eq!(at_size(16.0), at_size(16.0));
        let digest = [0x3b; 32];
        let keys = [
            image_cache_key(&digest, 1, 2, PixelFormat32::PremulBgra8),
            image_cache_key(&digest, 2, 1, PixelFormat32::PremulBgra8),
            image_cache_key(&digest, 1, 2, PixelFormat32::PremulRgba8),
        ];
        let mut cache = std::collections::HashMap::new();
        for (index, key) in keys.into_iter().enumerate() {
            assert!(cache.insert(key, index).is_none());
        }
        assert_eq!(cache[&keys[0]], 0);
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_upload_repeats_for_growth_and_stops_when_the_frame_cannot_fit() {
        use splinterm_gpu::{AtlasConfig, AtlasInsertOutcome, ShelfAtlas};
        let exercise = |config: AtlasConfig, count: usize| {
            let mut atlas = ShelfAtlas::new(config).unwrap();
            let mut passes = 0;
            let result = upload_complete_frame(|clean| {
                passes += 1;
                if clean {
                    atlas.reset();
                }
                let mut reset = false;
                for id in 0..count {
                    reset |= matches!(
                        atlas.insert_or_get(id, 32, 32).unwrap(),
                        AtlasInsertOutcome::Inserted {
                            evicted_all: true,
                            ..
                        }
                    );
                }
                Ok((reset, atlas.backing_bytes()))
            });
            let resident = (0..count).filter(|id| atlas.get(id).is_some()).count();
            (result, passes, resident)
        };
        let (result, passes, resident) = exercise(AtlasConfig::color_rgba8_default(), 500);
        result.unwrap();
        assert!(passes >= 3);
        assert_eq!(resident, 500);
        let small = AtlasConfig {
            initial_width: 64,
            initial_height: 64,
            max_width: 64,
            max_height: 64,
            max_bytes: 64 * 64 * 4,
            ..AtlasConfig::color_rgba8_default()
        };
        let (result, passes, resident) = exercise(small, 5);
        assert_eq!(passes, 2);
        assert!(resident < 5);
        assert!(matches!(
            classify_gpu_present_error(&result.unwrap_err()),
            GpuPresentOutcome::FallbackToCpu(_)
        ));
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_image_cache_key_distinguishes_panes_and_retransmissions_by_digest() {
        let image_cache_key_from_digest =
            |digest| image_cache_key(digest, 1, 1, PixelFormat32::PremulBgra8);

        let first_digest = [0x11_u8; 32];
        let second_digest = [0x22_u8; 32];
        let retransmitted_digest = {
            let mut d = first_digest;
            d[15] = 0x99;
            d
        };

        let first_key = image_cache_key_from_digest(&first_digest);
        let second_key = image_cache_key_from_digest(&second_digest);
        let retransmitted_key = image_cache_key_from_digest(&retransmitted_digest);

        assert_ne!(first_key, second_key);
        assert_ne!(first_key, retransmitted_key);
        assert_eq!(first_key, image_cache_key_from_digest(&first_digest));
    }
}
