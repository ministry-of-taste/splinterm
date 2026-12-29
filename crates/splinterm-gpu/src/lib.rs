//! Optional audited GPU rendering backend for Splinterm.
//!
//! Isolates `wgpu` and the single audited Wayland surface creation boundary
//! (`src/surface.rs`) so the `splinterm` library crate keeps
//! `#![forbid(unsafe_code)]`.
//!
//! ## Architecture
//! - **Strict unsafe isolation**: `[lints.rust] unsafe_code = "deny"` with a
//!   single audited `#[allow(unsafe_code)]` site creating a `wgpu::Surface` from
//!   `wayland-client` `Connection` + `WlSurface` handles while guaranteeing
//!   `wgpu::Surface` drops before `WlSurface` and `Connection`.
//! - **Hardware-only adapter selection**: probes `Vulkan | GL` and explicitly
//!   rejects software rasterizers (`DeviceType::Cpu`, `llvmpipe`, `lavapipe`,
//!   etc.) so `backend = auto` falls back cleanly to CPU SHM.
//! - **Self-contained render plan**: `GpuFramePlan` and `PaneRenderPlan` carry
//!   per-pane hardware scissor rectangles, premultiplied background quads,
//!   three Kitty-compatible image tiers, bounded shelf-packed `R8Unorm` and
//!   `Rgba8Unorm` glyph atlases, analytical WGSL decorations, and dirty-tracked
//!   hybrid CPU-painted chrome/overlay layers.

#![deny(unsafe_code)]

pub mod adapter;
pub mod atlas;
pub mod error;
pub mod image_cache;
pub mod plan;
pub mod presenter;
pub mod shader;
pub mod surface;

pub use adapter::{
    AdapterSummary, SUPPORTED_BACKENDS, hardware_adapter_rank, is_hardware_adapter,
    is_software_adapter, probe_hardware_adapter, select_best_hardware_index,
};
pub use atlas::{
    AtlasAllocation, AtlasConfig, AtlasError, AtlasInsertOutcome, DEFAULT_COLOR_ATLAS_MAX_BYTES,
    DEFAULT_MONO_ATLAS_MAX_BYTES, ShelfAtlas,
};
pub use error::GpuError;
pub use image_cache::{
    BoundedLruCache, CacheError, DEFAULT_IMAGE_CACHE_MAX_BYTES, DEFAULT_IMAGE_CACHE_MAX_ENTRIES,
    DEFAULT_OVERLAY_CACHE_MAX_BYTES, DEFAULT_OVERLAY_CACHE_MAX_ENTRIES, LruBudget,
};
pub use plan::{
    DecorationKind, DecorationSpec, GlyphDraw, GlyphFormat, GlyphKey, GlyphUpload, GpuFramePlan,
    ImageCacheKey, ImageDraw, ImageTier, ImageUpload, OverlayDraw, OverlayId, OverlayUpload,
    PaneRenderPlan, PixelFormat32, PixelRect, PremulColor, QuadSpec, ScissorRect, bgra_to_rgba,
};
pub use presenter::{AtlasSyncStatus, GpuOffscreenRenderer, GpuPresenter, GpuPresenterConfig};
pub use shader::{
    DECORATION_WGSL, DecorationInstance, MONO_GLYPH_WGSL, QUAD_WGSL, QuadInstance,
    RGBA_TEXTURE_WGSL, TexturedInstance, ViewportUniform,
};
pub use surface::{choose_alpha_mode, choose_present_mode, choose_surface_format};

#[cfg(test)]
mod tests;
