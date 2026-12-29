//! `GpuPresenter` (Wayland swapchain) and `GpuOffscreenRenderer` (headless
//! offscreen readback) built over a shared instanced `wgpu` rendering engine.

use std::{borrow::Cow, ops::Range, sync::mpsc};

use smithay_client_toolkit::shell::xdg::window::Window;

use crate::{
    adapter::{AdapterSummary, block_on, create_instance, select_hardware_adapter},
    atlas::{AtlasConfig, AtlasError, AtlasInsertOutcome, ShelfAtlas},
    error::GpuError,
    image_cache::{BoundedLruCache, CacheError, LruBudget},
    plan::{
        GlyphDraw, GlyphFormat, GlyphKey, GlyphUpload, GpuFramePlan, ImageCacheKey, ImageDraw,
        ImageTier, ImageUpload, OverlayId, OverlayUpload, PixelFormat32, ScissorRect, bgra_to_rgba,
    },
    shader::{
        DECORATION_WGSL, DecorationInstance, MONO_GLYPH_WGSL, QUAD_WGSL, QuadInstance,
        RGBA_TEXTURE_WGSL, TexturedInstance, ViewportUniform,
    },
    surface::{
        GpuSurface, choose_alpha_mode, choose_present_mode, choose_surface_format,
        create_wayland_surface,
    },
};

/// Configuration for [`GpuPresenter`] and [`GpuOffscreenRenderer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpuPresenterConfig {
    /// Shelf-packing bounds for monochrome `R8Unorm` glyphs.
    pub mono_atlas: AtlasConfig,
    /// Shelf-packing bounds for color `Rgba8Unorm` emoji/glyphs.
    pub color_atlas: AtlasConfig,
    /// Hard memory and entry budget for cached terminal image textures.
    pub image_cache: LruBudget,
    /// Hard memory and entry budget for dirty-tracked chrome/overlay textures.
    pub overlay_cache: LruBudget,
}

impl Default for GpuPresenterConfig {
    fn default() -> Self {
        Self {
            mono_atlas: AtlasConfig::mono_r8_default(),
            color_atlas: AtlasConfig::color_rgba8_default(),
            image_cache: LruBudget::default_images(),
            overlay_cache: LruBudget::default_overlays(),
        }
    }
}

/// Outcome returned when ensuring a glyph in the mono or color atlas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasSyncStatus {
    /// `true` if the atlas grew or performed a full eviction reset before
    /// placing the glyph (callers should re-ensure any earlier glyphs needed
    /// for the current frame).
    pub reset_occurred: bool,
    /// Current monotonic atlas epoch after the operation.
    pub epoch: u64,
}

struct CachedTexture {
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    generation: u64,
}

struct GpuAtlas<K> {
    allocator: ShelfAtlas<K>,
    format: wgpu::TextureFormat,
    bytes_per_pixel: u32,
    label: &'static str,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct AtlasGpuContext<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    bind_group_layout: &'a wgpu::BindGroupLayout,
    sampler: &'a wgpu::Sampler,
}

impl<K: Eq + std::hash::Hash + Clone> GpuAtlas<K> {
    fn new(
        device: &wgpu::Device,
        bind_group_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        config: AtlasConfig,
        format: wgpu::TextureFormat,
        label: &'static str,
    ) -> Result<Self, GpuError> {
        let allocator = ShelfAtlas::new(config)
            .map_err(|err| atlas_err_to_gpu(label, config.bytes_per_pixel, err))?;
        let bytes_per_pixel = u32::try_from(config.bytes_per_pixel)
            .map_err(|_| GpuError::InvalidInput("atlas bytes_per_pixel exceeds u32"))?;
        let (texture, bind_group) = create_sampled_texture(
            device,
            bind_group_layout,
            sampler,
            allocator.width(),
            allocator.height(),
            format,
            label,
        );
        Ok(Self {
            allocator,
            format,
            bytes_per_pixel,
            label,
            texture,
            bind_group,
        })
    }

    fn recreate_texture(
        &mut self,
        device: &wgpu::Device,
        bind_group_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) {
        let (texture, bind_group) = create_sampled_texture(
            device,
            bind_group_layout,
            sampler,
            self.allocator.width(),
            self.allocator.height(),
            self.format,
            self.label,
        );
        self.texture = texture;
        self.bind_group = bind_group;
    }

    fn ensure(
        &mut self,
        ctx: &AtlasGpuContext<'_>,
        key: K,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<AtlasSyncStatus, GpuError> {
        let expected_len = checked_pixel_buffer_len(width, height, self.bytes_per_pixel as usize)?;
        if pixels.len() != expected_len {
            return Err(GpuError::InvalidInput(
                "glyph pixel buffer length does not match width * height * bpp",
            ));
        }
        let outcome = self
            .allocator
            .insert_or_get(key, width, height)
            .map_err(|err| atlas_err_to_gpu(self.label, self.bytes_per_pixel as usize, err))?;

        match outcome {
            AtlasInsertOutcome::Hit(_) => Ok(AtlasSyncStatus {
                reset_occurred: false,
                epoch: self.allocator.epoch(),
            }),
            AtlasInsertOutcome::Inserted {
                allocation,
                resized,
                evicted_all,
            } => {
                if resized || evicted_all {
                    self.recreate_texture(ctx.device, ctx.bind_group_layout, ctx.sampler);
                }
                ctx.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: allocation.x,
                            y: allocation.y,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width.saturating_mul(self.bytes_per_pixel)),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                Ok(AtlasSyncStatus {
                    reset_occurred: resized || evicted_all,
                    epoch: self.allocator.epoch(),
                })
            }
        }
    }

    fn reset(
        &mut self,
        device: &wgpu::Device,
        bind_group_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) {
        self.allocator.reset();
        self.recreate_texture(device, bind_group_layout, sampler);
    }
}

struct DynamicInstanceBuffer {
    buffer: wgpu::Buffer,
    capacity_bytes: u64,
    label: &'static str,
}

impl DynamicInstanceBuffer {
    fn new(device: &wgpu::Device, initial_bytes: u64, label: &'static str) -> Self {
        let capacity_bytes = initial_bytes.max(256);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: capacity_bytes,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            capacity_bytes,
            label,
        }
    }

    fn upload<T: bytemuck::Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        items: &[T],
    ) {
        if items.is_empty() {
            return;
        }
        let bytes: &[u8] = bytemuck::cast_slice(items);
        let needed = bytes.len() as u64;
        if needed > self.capacity_bytes {
            let new_capacity = needed
                .checked_next_power_of_two()
                .unwrap_or(needed)
                .max(self.capacity_bytes.saturating_mul(2));
            self.buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: new_capacity,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.capacity_bytes = new_capacity;
        }
        queue.write_buffer(&self.buffer, 0, bytes);
    }
}

enum DrawOp {
    SetScissor(ScissorRect),
    QuadReplace(Range<u32>),
    QuadBlend(Range<u32>),
    MonoGlyphs(Range<u32>),
    ColorGlyphs(Range<u32>),
    Decorations(Range<u32>),
    Image {
        key: ImageCacheKey,
        range: Range<u32>,
    },
    Overlay {
        id: OverlayId,
        range: Range<u32>,
    },
}

struct FrameScratch {
    quads: Vec<QuadInstance>,
    mono_glyphs: Vec<TexturedInstance>,
    color_glyphs: Vec<TexturedInstance>,
    decorations: Vec<DecorationInstance>,
    images: Vec<TexturedInstance>,
    overlays: Vec<TexturedInstance>,
    ops: Vec<DrawOp>,
}

impl FrameScratch {
    fn new() -> Self {
        Self {
            quads: Vec::new(),
            mono_glyphs: Vec::new(),
            color_glyphs: Vec::new(),
            decorations: Vec::new(),
            images: Vec::new(),
            overlays: Vec::new(),
            ops: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.quads.clear();
        self.mono_glyphs.clear();
        self.color_glyphs.clear();
        self.decorations.clear();
        self.images.clear();
        self.overlays.clear();
        self.ops.clear();
    }
}

struct RenderPipelines {
    quad_replace: wgpu::RenderPipeline,
    quad_blend: wgpu::RenderPipeline,
    mono_glyph: wgpu::RenderPipeline,
    rgba_texture: wgpu::RenderPipeline,
    decoration: wgpu::RenderPipeline,
}

impl RenderPipelines {
    fn new(
        device: &wgpu::Device,
        viewport_bgl: &wgpu::BindGroupLayout,
        texture_bgl: &wgpu::BindGroupLayout,
        target_format: wgpu::TextureFormat,
    ) -> Self {
        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("splinterm-quad-layout"),
            bind_group_layouts: &[viewport_bgl],
            push_constant_ranges: &[],
        });
        let textured_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("splinterm-textured-layout"),
            bind_group_layouts: &[viewport_bgl, texture_bgl],
            push_constant_ranges: &[],
        });

        let quad_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("splinterm-quad-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(QUAD_WGSL)),
        });
        let mono_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("splinterm-mono-glyph-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(MONO_GLYPH_WGSL)),
        });
        let rgba_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("splinterm-rgba-texture-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(RGBA_TEXTURE_WGSL)),
        });
        let deco_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("splinterm-decoration-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(DECORATION_WGSL)),
        });

        Self {
            quad_replace: create_instanced_pipeline(
                device,
                &quad_layout,
                &quad_shader,
                QuadInstance::vertex_buffer_layout(),
                target_format,
                wgpu::BlendState::REPLACE,
                "splinterm-quad-replace-pipeline",
            ),
            quad_blend: create_instanced_pipeline(
                device,
                &quad_layout,
                &quad_shader,
                QuadInstance::vertex_buffer_layout(),
                target_format,
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                "splinterm-quad-blend-pipeline",
            ),
            mono_glyph: create_instanced_pipeline(
                device,
                &textured_layout,
                &mono_shader,
                TexturedInstance::vertex_buffer_layout(),
                target_format,
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                "splinterm-mono-glyph-pipeline",
            ),
            rgba_texture: create_instanced_pipeline(
                device,
                &textured_layout,
                &rgba_shader,
                TexturedInstance::vertex_buffer_layout(),
                target_format,
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                "splinterm-rgba-texture-pipeline",
            ),
            decoration: create_instanced_pipeline(
                device,
                &quad_layout,
                &deco_shader,
                DecorationInstance::vertex_buffer_layout(),
                target_format,
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                "splinterm-decoration-pipeline",
            ),
        }
    }
}

/// Internal rendering engine shared by [`GpuPresenter`] and [`GpuOffscreenRenderer`].
struct GpuRenderEngine {
    device: wgpu::Device,
    queue: wgpu::Queue,
    target_format: wgpu::TextureFormat,
    max_texture_dimension_2d: u32,
    adapter_summary: AdapterSummary,

    viewport_buffer: wgpu::Buffer,
    viewport_bind_group: wgpu::BindGroup,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,

    pipelines: RenderPipelines,

    quad_buf: DynamicInstanceBuffer,
    mono_buf: DynamicInstanceBuffer,
    color_buf: DynamicInstanceBuffer,
    deco_buf: DynamicInstanceBuffer,
    image_buf: DynamicInstanceBuffer,
    overlay_buf: DynamicInstanceBuffer,

    mono_atlas: GpuAtlas<GlyphKey>,
    color_atlas: GpuAtlas<GlyphKey>,
    image_cache: BoundedLruCache<ImageCacheKey, CachedTexture>,
    overlay_cache: BoundedLruCache<OverlayId, CachedTexture>,
    scratch: FrameScratch,
}

impl GpuRenderEngine {
    fn new(
        adapter: &wgpu::Adapter,
        adapter_summary: AdapterSummary,
        target_format: wgpu::TextureFormat,
        config: GpuPresenterConfig,
    ) -> Result<Self, GpuError> {
        let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("splinterm-gpu-device"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))?;

        let viewport_bind_group_layout = create_viewport_bgl(&device);
        let texture_bind_group_layout = create_texture_bgl(&device);

        let viewport_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("splinterm-viewport-uniform"),
            size: std::mem::size_of::<ViewportUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let viewport_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("splinterm-viewport-bg"),
            layout: &viewport_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: viewport_buffer.as_entire_binding(),
            }],
        });

        let nearest_sampler = create_sampler(
            &device,
            wgpu::FilterMode::Nearest,
            "splinterm-nearest-sampler",
        );
        let linear_sampler = create_sampler(
            &device,
            wgpu::FilterMode::Linear,
            "splinterm-linear-sampler",
        );
        let pipelines = RenderPipelines::new(
            &device,
            &viewport_bind_group_layout,
            &texture_bind_group_layout,
            target_format,
        );

        let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;
        let mono_config = clamp_atlas_config_to_max_dim(
            "splinterm-mono-glyph-atlas",
            config.mono_atlas,
            max_texture_dimension_2d,
        )?;
        let color_config = clamp_atlas_config_to_max_dim(
            "splinterm-color-glyph-atlas",
            config.color_atlas,
            max_texture_dimension_2d,
        )?;

        let mono_atlas = GpuAtlas::new(
            &device,
            &texture_bind_group_layout,
            &nearest_sampler,
            mono_config,
            wgpu::TextureFormat::R8Unorm,
            "splinterm-mono-glyph-atlas",
        )?;
        let color_atlas = GpuAtlas::new(
            &device,
            &texture_bind_group_layout,
            &nearest_sampler,
            color_config,
            wgpu::TextureFormat::Rgba8Unorm,
            "splinterm-color-glyph-atlas",
        )?;
        let image_cache = BoundedLruCache::new(config.image_cache)
            .map_err(|err| cache_err_to_gpu("image_cache", err))?;
        let overlay_cache = BoundedLruCache::new(config.overlay_cache)
            .map_err(|err| cache_err_to_gpu("overlay_cache", err))?;

        Ok(Self {
            quad_buf: DynamicInstanceBuffer::new(&device, 16 * 1024, "splinterm-quad-instances"),
            mono_buf: DynamicInstanceBuffer::new(&device, 32 * 1024, "splinterm-mono-instances"),
            color_buf: DynamicInstanceBuffer::new(&device, 8 * 1024, "splinterm-color-instances"),
            deco_buf: DynamicInstanceBuffer::new(&device, 8 * 1024, "splinterm-deco-instances"),
            image_buf: DynamicInstanceBuffer::new(&device, 4 * 1024, "splinterm-image-instances"),
            overlay_buf: DynamicInstanceBuffer::new(
                &device,
                4 * 1024,
                "splinterm-overlay-instances",
            ),
            device,
            queue,
            target_format,
            max_texture_dimension_2d,
            adapter_summary,
            viewport_buffer,
            viewport_bind_group,
            texture_bind_group_layout,
            nearest_sampler,
            linear_sampler,
            pipelines,
            mono_atlas,
            color_atlas,
            image_cache,
            overlay_cache,
            scratch: FrameScratch::new(),
        })
    }

    fn ensure_glyph(&mut self, upload: GlyphUpload<'_>) -> Result<AtlasSyncStatus, GpuError> {
        let ctx = AtlasGpuContext {
            device: &self.device,
            queue: &self.queue,
            bind_group_layout: &self.texture_bind_group_layout,
            sampler: &self.nearest_sampler,
        };
        match upload.format {
            GlyphFormat::MonoR8 => {
                self.mono_atlas
                    .ensure(&ctx, upload.key, upload.width, upload.height, upload.pixels)
            }
            GlyphFormat::ColorRgba8 => self.color_atlas.ensure(
                &ctx,
                upload.key,
                upload.width,
                upload.height,
                upload.pixels,
            ),
        }
    }

    fn reset_glyph_atlases(&mut self) {
        self.mono_atlas.reset(
            &self.device,
            &self.texture_bind_group_layout,
            &self.nearest_sampler,
        );
        self.color_atlas.reset(
            &self.device,
            &self.texture_bind_group_layout,
            &self.nearest_sampler,
        );
    }

    fn ensure_image(&mut self, upload: ImageUpload<'_>) -> Result<bool, GpuError> {
        let expected_bytes = validate_texture_upload_bounds(
            "image_cache",
            upload.key.width,
            upload.key.height,
            4,
            self.max_texture_dimension_2d,
            self.image_cache.max_bytes(),
        )?;
        if upload.pixels.len() != expected_bytes {
            return Err(GpuError::InvalidInput(
                "image pixel buffer length does not match width * height * 4",
            ));
        }
        if self.image_cache.get(&upload.key).is_some() {
            return Ok(false);
        }

        let rgba_cow = match upload.key.format {
            PixelFormat32::PremulRgba8 => Cow::Borrowed(upload.pixels),
            PixelFormat32::PremulBgra8 => Cow::Owned(bgra_to_rgba(upload.pixels)),
        };

        let (texture, bind_group) = create_sampled_texture(
            &self.device,
            &self.texture_bind_group_layout,
            &self.linear_sampler,
            upload.key.width,
            upload.key.height,
            wgpu::TextureFormat::Rgba8Unorm,
            "splinterm-terminal-image",
        );
        upload_rgba_texture(
            &self.queue,
            &texture,
            upload.key.width,
            upload.key.height,
            &rgba_cow,
        );

        let _evicted = self
            .image_cache
            .insert(
                upload.key,
                CachedTexture {
                    _texture: texture,
                    bind_group,
                    width: upload.key.width,
                    height: upload.key.height,
                    generation: upload.key.generation,
                },
                expected_bytes,
            )
            .map_err(|err| cache_err_to_gpu("image_cache", err))?;
        Ok(true)
    }

    fn sync_overlay(&mut self, upload: OverlayUpload<'_>) -> Result<bool, GpuError> {
        let expected_bytes = validate_texture_upload_bounds(
            "overlay_cache",
            upload.width,
            upload.height,
            4,
            self.max_texture_dimension_2d,
            self.overlay_cache.max_bytes(),
        )?;
        if upload.pixels.len() != expected_bytes {
            return Err(GpuError::InvalidInput(
                "overlay pixel buffer length does not match width * height * 4",
            ));
        }

        if let Some(existing) = self.overlay_cache.get(&upload.id)
            && existing.generation == upload.generation
            && existing.width == upload.width
            && existing.height == upload.height
        {
            return Ok(false);
        }

        let rgba_cow = match upload.format {
            PixelFormat32::PremulRgba8 => Cow::Borrowed(upload.pixels),
            PixelFormat32::PremulBgra8 => Cow::Owned(bgra_to_rgba(upload.pixels)),
        };

        let (texture, bind_group) = create_sampled_texture(
            &self.device,
            &self.texture_bind_group_layout,
            &self.nearest_sampler,
            upload.width,
            upload.height,
            wgpu::TextureFormat::Rgba8Unorm,
            "splinterm-chrome-overlay",
        );
        upload_rgba_texture(
            &self.queue,
            &texture,
            upload.width,
            upload.height,
            &rgba_cow,
        );

        let _evicted = self
            .overlay_cache
            .insert(
                upload.id,
                CachedTexture {
                    _texture: texture,
                    bind_group,
                    width: upload.width,
                    height: upload.height,
                    generation: upload.generation,
                },
                expected_bytes,
            )
            .map_err(|err| cache_err_to_gpu("overlay_cache", err))?;
        Ok(true)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single linear frame compiler preserves exact layered draw order without state drift"
    )]
    fn encode_frame(
        &mut self,
        target_view: &wgpu::TextureView,
        plan: &GpuFramePlan,
    ) -> Result<wgpu::CommandBuffer, GpuError> {
        validate_viewport_dimensions(
            plan.viewport_width,
            plan.viewport_height,
            self.max_texture_dimension_2d,
        )?;

        let uniform = ViewportUniform::new(plan.viewport_width, plan.viewport_height);
        self.queue
            .write_buffer(&self.viewport_buffer, 0, bytemuck::bytes_of(&uniform));

        self.scratch.clear();

        // Touch all referenced images and overlays in LRU caches before building
        // immutable render-pass bindings.
        for pane in &plan.panes {
            let Some(scissor) = pane
                .scissor
                .clamp_to_viewport(plan.viewport_width, plan.viewport_height)
            else {
                continue;
            };
            self.scratch.ops.push(DrawOp::SetScissor(scissor));

            // 1. Base pane background quads (REPLACE -> exact premultiplied alpha).
            push_quads(
                &mut self.scratch.quads,
                &mut self.scratch.ops,
                &pane.base_background_quads,
                true,
            );

            // 2. Terminal images Tier 0 (behind non-default cell backgrounds).
            push_images_for_tier(
                &mut self.image_cache,
                &mut self.scratch.images,
                &mut self.scratch.ops,
                &pane.images,
                ImageTier::BehindCells,
            )?;

            // 3. Non-default cell background quads (REPLACE).
            push_quads(
                &mut self.scratch.quads,
                &mut self.scratch.ops,
                &pane.cell_background_quads,
                true,
            );

            // 4. Terminal images Tier 1 (between cell backgrounds and text).
            push_images_for_tier(
                &mut self.image_cache,
                &mut self.scratch.images,
                &mut self.scratch.ops,
                &pane.images,
                ImageTier::BetweenBackgroundAndText,
            )?;

            // 5. Monochrome glyphs (R8Unorm atlas).
            push_glyphs(
                &self.mono_atlas.allocator,
                &mut self.scratch.mono_glyphs,
                &mut self.scratch.ops,
                &pane.mono_glyphs,
                true,
            )?;

            // 6. Color emoji / RGBA glyphs (Rgba8Unorm atlas).
            push_glyphs(
                &self.color_atlas.allocator,
                &mut self.scratch.color_glyphs,
                &mut self.scratch.ops,
                &pane.color_glyphs,
                false,
            )?;

            // 7. Analytical decorations (underlines, undercurls, strikethrough).
            if !pane.decorations.is_empty() {
                let start = vec_len_u32(&self.scratch.decorations);
                for deco in &pane.decorations {
                    if deco.rect.is_empty() {
                        continue;
                    }
                    self.scratch.decorations.push(DecorationInstance {
                        rect: deco.rect.to_f32_array(),
                        color: deco.color.to_f32_array(),
                        params: [
                            deco.kind.to_shader_id(),
                            deco.thickness_px.max(1.0),
                            deco.period_px.max(2.0),
                            0.0,
                        ],
                    });
                }
                let end = vec_len_u32(&self.scratch.decorations);
                if end > start {
                    self.scratch.ops.push(DrawOp::Decorations(start..end));
                }
            }

            // 8. Terminal images Tier 2 (above text).
            push_images_for_tier(
                &mut self.image_cache,
                &mut self.scratch.images,
                &mut self.scratch.ops,
                &pane.images,
                ImageTier::AboveText,
            )?;

            // 9. Foreground quads (selection highlight, cursor).
            push_quads(
                &mut self.scratch.quads,
                &mut self.scratch.ops,
                &pane.foreground_quads,
                false,
            );

            // 10. Post-cursor repainted glyphs (e.g. inverted foreground over block cursor).
            push_glyphs(
                &self.mono_atlas.allocator,
                &mut self.scratch.mono_glyphs,
                &mut self.scratch.ops,
                &pane.post_cursor_mono_glyphs,
                true,
            )?;
            push_glyphs(
                &self.color_atlas.allocator,
                &mut self.scratch.color_glyphs,
                &mut self.scratch.ops,
                &pane.post_cursor_color_glyphs,
                false,
            )?;
        }

        // Window-level dividers and hybrid CPU-painted chrome overlays use full-viewport scissor.
        if !plan.dividers.is_empty() || !plan.overlays.is_empty() {
            self.scratch
                .ops
                .push(DrawOp::SetScissor(ScissorRect::full_viewport(
                    plan.viewport_width,
                    plan.viewport_height,
                )));
            push_quads(
                &mut self.scratch.quads,
                &mut self.scratch.ops,
                &plan.dividers,
                false,
            );
            for overlay in &plan.overlays {
                if overlay.dest.is_empty() || overlay.opacity <= 0.0 {
                    continue;
                }
                if self.overlay_cache.get(&overlay.id).is_none() {
                    return Err(GpuError::IncompleteFrame("overlay"));
                }
                let start = vec_len_u32(&self.scratch.overlays);
                let alpha = overlay.opacity.clamp(0.0, 1.0);
                self.scratch.overlays.push(TexturedInstance {
                    rect: overlay.dest.to_f32_array(),
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    tint: [alpha, alpha, alpha, alpha],
                });
                let end = vec_len_u32(&self.scratch.overlays);
                self.scratch.ops.push(DrawOp::Overlay {
                    id: overlay.id,
                    range: start..end,
                });
            }
        }

        // Upload all instance buffers once before beginning the render pass.
        self.quad_buf
            .upload(&self.device, &self.queue, &self.scratch.quads);
        self.mono_buf
            .upload(&self.device, &self.queue, &self.scratch.mono_glyphs);
        self.color_buf
            .upload(&self.device, &self.queue, &self.scratch.color_glyphs);
        self.deco_buf
            .upload(&self.device, &self.queue, &self.scratch.decorations);
        self.image_buf
            .upload(&self.device, &self.queue, &self.scratch.images);
        self.overlay_buf
            .upload(&self.device, &self.queue, &self.scratch.overlays);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("splinterm-frame-encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("splinterm-frame-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(plan.clear_color.to_wgpu_color()),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            pass.set_bind_group(0, &self.viewport_bind_group, &[]);

            for op in &self.scratch.ops {
                match op {
                    DrawOp::SetScissor(scissor) => {
                        pass.set_scissor_rect(scissor.x, scissor.y, scissor.width, scissor.height);
                    }
                    DrawOp::QuadReplace(range) => {
                        pass.set_pipeline(&self.pipelines.quad_replace);
                        pass.set_vertex_buffer(0, self.quad_buf.buffer.slice(..));
                        pass.draw(0..6, range.clone());
                    }
                    DrawOp::QuadBlend(range) => {
                        pass.set_pipeline(&self.pipelines.quad_blend);
                        pass.set_vertex_buffer(0, self.quad_buf.buffer.slice(..));
                        pass.draw(0..6, range.clone());
                    }
                    DrawOp::MonoGlyphs(range) => {
                        pass.set_pipeline(&self.pipelines.mono_glyph);
                        pass.set_bind_group(1, &self.mono_atlas.bind_group, &[]);
                        pass.set_vertex_buffer(0, self.mono_buf.buffer.slice(..));
                        pass.draw(0..6, range.clone());
                    }
                    DrawOp::ColorGlyphs(range) => {
                        pass.set_pipeline(&self.pipelines.rgba_texture);
                        pass.set_bind_group(1, &self.color_atlas.bind_group, &[]);
                        pass.set_vertex_buffer(0, self.color_buf.buffer.slice(..));
                        pass.draw(0..6, range.clone());
                    }
                    DrawOp::Decorations(range) => {
                        pass.set_pipeline(&self.pipelines.decoration);
                        pass.set_vertex_buffer(0, self.deco_buf.buffer.slice(..));
                        pass.draw(0..6, range.clone());
                    }
                    DrawOp::Image { key, range } => {
                        if let Some(entry) = self.image_cache.peek(key) {
                            pass.set_pipeline(&self.pipelines.rgba_texture);
                            pass.set_bind_group(1, &entry.bind_group, &[]);
                            pass.set_vertex_buffer(0, self.image_buf.buffer.slice(..));
                            pass.draw(0..6, range.clone());
                        }
                    }
                    DrawOp::Overlay { id, range } => {
                        if let Some(entry) = self.overlay_cache.peek(id) {
                            pass.set_pipeline(&self.pipelines.rgba_texture);
                            pass.set_bind_group(1, &entry.bind_group, &[]);
                            pass.set_vertex_buffer(0, self.overlay_buf.buffer.slice(..));
                            pass.draw(0..6, range.clone());
                        }
                    }
                }
            }
        }

        Ok(encoder.finish())
    }
}

/// Wayland GPU presenter managing an audited [`GpuSurface`], swapchain
/// configuration, bounded glyph/image/overlay caches, and instanced WGSL passes.
pub struct GpuPresenter {
    // Drop order: `engine` (device/queue/pipelines) drops before `surface`, and
    // inside `GpuSurface`, `wgpu::Surface` drops before the SCTK Window and display.
    engine: GpuRenderEngine,
    surface_config: wgpu::SurfaceConfiguration,
    surface: GpuSurface,
}

impl GpuPresenter {
    /// Creates a new hardware-accelerated Wayland GPU presenter.
    ///
    /// Probes Vulkan and GLES adapters, explicitly rejecting software adapters
    /// (`DeviceType::Cpu`, `llvmpipe`, `lavapipe`, etc.) so `backend = auto`
    /// falls back cleanly to CPU SHM.
    ///
    /// # Errors
    /// Returns a typed [`GpuError`] (for example [`GpuError::NoHardwareAdapter`],
    /// [`GpuError::InvalidSurfaceHandle`], or [`GpuError::SurfaceCreation`]) if
    /// hardware GPU initialization cannot proceed.
    pub fn new_wayland(
        window: Window,
        width: u32,
        height: u32,
        config: GpuPresenterConfig,
    ) -> Result<Self, GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidViewport { width, height });
        }

        let instance = create_instance();
        let surface = create_wayland_surface(&instance, window)?;
        let (adapter, summary) = select_hardware_adapter(&instance, Some(surface.wgpu_surface()))?;
        let capabilities = surface.wgpu_surface().get_capabilities(&adapter);
        let format = choose_surface_format(&capabilities.formats)?;
        let alpha_mode = choose_alpha_mode(&capabilities.alpha_modes);
        let present_mode = choose_present_mode(&capabilities.present_modes);

        let engine = GpuRenderEngine::new(&adapter, summary, format, config)?;
        validate_viewport_dimensions(width, height, engine.max_texture_dimension_2d)?;
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface
            .wgpu_surface()
            .configure(&engine.device, &surface_config);

        Ok(Self {
            engine,
            surface_config,
            surface,
        })
    }

    /// Returns metadata describing the selected hardware GPU adapter.
    #[must_use]
    pub fn adapter_summary(&self) -> &AdapterSummary {
        &self.engine.adapter_summary
    }

    /// Returns the active swapchain texture format.
    #[must_use]
    pub const fn surface_format(&self) -> wgpu::TextureFormat {
        self.engine.target_format
    }

    /// Returns the active Wayland composite alpha mode.
    #[must_use]
    pub const fn alpha_mode(&self) -> wgpu::CompositeAlphaMode {
        self.surface_config.alpha_mode
    }

    /// Returns current configured viewport dimensions `(width, height)`.
    #[must_use]
    pub const fn viewport_size(&self) -> (u32, u32) {
        (self.surface_config.width, self.surface_config.height)
    }

    /// Returns the active device's maximum 2D texture dimension in pixels.
    #[must_use]
    pub const fn max_texture_dimension_2d(&self) -> u32 {
        self.engine.max_texture_dimension_2d
    }

    /// Reconfigures the Wayland swapchain for new physical pixel dimensions.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidViewport`] if `width` or `height` is zero or
    /// exceeds the device's `max_texture_dimension_2d`.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        validate_viewport_dimensions(width, height, self.engine.max_texture_dimension_2d)?;
        if self.surface_config.width == width && self.surface_config.height == height {
            return Ok(());
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface
            .wgpu_surface()
            .configure(&self.engine.device, &self.surface_config);
        Ok(())
    }

    /// Reapplies the current swapchain configuration (useful after [`GpuError::SurfaceOutdated`]).
    pub fn reconfigure(&mut self) {
        self.surface
            .wgpu_surface()
            .configure(&self.engine.device, &self.surface_config);
    }

    /// Returns `true` if `key` is currently cached in the monochrome glyph atlas.
    #[must_use]
    pub fn has_mono_glyph(&self, key: GlyphKey) -> bool {
        self.engine.mono_atlas.allocator.get(&key).is_some()
    }

    /// Returns `true` if `key` is currently cached in the color glyph atlas.
    #[must_use]
    pub fn has_color_glyph(&self, key: GlyphKey) -> bool {
        self.engine.color_atlas.allocator.get(&key).is_some()
    }

    /// Combined size of the two bounded atlas textures. Growth permits
    /// another pass over a frame if the previous pass invalidated entries.
    #[must_use]
    pub fn glyph_atlas_bytes(&self) -> usize {
        self.engine
            .mono_atlas
            .allocator
            .backing_bytes()
            .saturating_add(self.engine.color_atlas.allocator.backing_bytes())
    }

    /// Current epoch of the monochrome glyph atlas.
    #[must_use]
    pub const fn mono_atlas_epoch(&self) -> u64 {
        self.engine.mono_atlas.allocator.epoch()
    }

    /// Current epoch of the color glyph atlas.
    #[must_use]
    pub const fn color_atlas_epoch(&self) -> u64 {
        self.engine.color_atlas.allocator.epoch()
    }

    /// Ensures a monochrome or color glyph bitmap is present in its bounded
    /// shelf-packed GPU atlas.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] on mismatched pixel buffer size or
    /// [`GpuError::ResourceLimitExceeded`] if the glyph exceeds the hard atlas cap.
    pub fn ensure_glyph(&mut self, upload: GlyphUpload<'_>) -> Result<AtlasSyncStatus, GpuError> {
        self.engine.ensure_glyph(upload)
    }

    /// Cleanly resets both glyph atlases (for example after a font or scale change).
    pub fn reset_glyph_atlases(&mut self) {
        self.engine.reset_glyph_atlases();
    }

    /// Returns `true` if `key` is currently resident in the bounded image LRU cache.
    #[must_use]
    pub fn has_image(&self, key: ImageCacheKey) -> bool {
        self.engine.image_cache.contains_key(&key)
    }

    /// Ensures a terminal image texture is uploaded into the bounded LRU cache.
    ///
    /// Returns `Ok(true)` if the image was uploaded, or `Ok(false)` on cache hit.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] on mismatched dimensions/pixels or
    /// [`GpuError::ResourceLimitExceeded`] if the single image exceeds the hard cap.
    pub fn ensure_image(&mut self, upload: ImageUpload<'_>) -> Result<bool, GpuError> {
        self.engine.ensure_image(upload)
    }

    /// Removes all cached image generations matching `image_id`.
    pub fn evict_image_id(&mut self, image_id: u64) {
        let _ = self
            .engine
            .image_cache
            .retain(|key, _| key.image_id != image_id);
    }

    /// Drops all cached terminal image textures.
    pub fn clear_images(&mut self) {
        self.engine.image_cache.clear();
    }

    /// Uploads a dirty-tracked CPU-painted chrome/overlay texture only when its
    /// `(generation, width, height)` changed.
    ///
    /// Returns `Ok(true)` if uploaded, or `Ok(false)` if unchanged.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] or [`GpuError::ResourceLimitExceeded`].
    pub fn sync_overlay(&mut self, upload: OverlayUpload<'_>) -> Result<bool, GpuError> {
        self.engine.sync_overlay(upload)
    }

    /// Removes a previously synced overlay texture.
    pub fn remove_overlay(&mut self, id: OverlayId) {
        let _ = self.engine.overlay_cache.remove(&id);
    }

    /// Renders and presents one [`GpuFramePlan`] to the Wayland surface.
    ///
    /// # Errors
    /// Returns typed [`GpuError::SurfaceLost`], [`GpuError::OutOfMemory`],
    /// [`GpuError::SurfaceOutdated`], or [`GpuError::SurfaceTimeout`] on
    /// swapchain acquisition errors so callers can reconfigure or fall back to
    /// CPU SHM cleanly.
    pub fn present(&mut self, plan: &GpuFramePlan) -> Result<(), GpuError> {
        if plan.viewport_width != self.surface_config.width
            || plan.viewport_height != self.surface_config.height
        {
            self.resize(plan.viewport_width, plan.viewport_height)?;
        }

        let frame = self
            .surface
            .wgpu_surface()
            .get_current_texture()
            .map_err(|err| GpuError::from_surface_error(&err))?;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let command_buffer = self.engine.encode_frame(&view, plan)?;
        self.engine.queue.submit(std::iter::once(command_buffer));
        frame.present();
        Ok(())
    }
}

/// Offscreen hardware GPU renderer with RGBA8 readback for deterministic parity
/// tests and headless verification when a hardware GPU adapter is available.
pub struct GpuOffscreenRenderer {
    engine: GpuRenderEngine,
    target_texture: wgpu::Texture,
    target_view: wgpu::TextureView,
    width: u32,
    height: u32,
}

impl GpuOffscreenRenderer {
    /// Creates an offscreen `Rgba8Unorm` renderer on a hardware Vulkan/GLES adapter.
    ///
    /// Explicitly rejects software adapters (`DeviceType::Cpu`, `llvmpipe`,
    /// `lavapipe`, etc.), returning [`GpuError::NoHardwareAdapter`] when no
    /// hardware GPU exists.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidViewport`], [`GpuError::NoHardwareAdapter`],
    /// or [`GpuError::DeviceRequest`].
    pub fn new(width: u32, height: u32, config: GpuPresenterConfig) -> Result<Self, GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidViewport { width, height });
        }
        let instance = create_instance();
        let (adapter, summary) = select_hardware_adapter(&instance, None)?;
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let engine = GpuRenderEngine::new(&adapter, summary, format, config)?;
        validate_viewport_dimensions(width, height, engine.max_texture_dimension_2d)?;
        let (target_texture, target_view) = create_offscreen_target(&engine.device, width, height);
        Ok(Self {
            engine,
            target_texture,
            target_view,
            width,
            height,
        })
    }

    /// Returns metadata describing the selected hardware GPU adapter.
    #[must_use]
    pub fn adapter_summary(&self) -> &AdapterSummary {
        &self.engine.adapter_summary
    }

    /// Ensures a monochrome or color glyph bitmap in the GPU atlas.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] or [`GpuError::ResourceLimitExceeded`].
    pub fn ensure_glyph(&mut self, upload: GlyphUpload<'_>) -> Result<AtlasSyncStatus, GpuError> {
        self.engine.ensure_glyph(upload)
    }

    /// Ensures a terminal image texture in the bounded LRU cache.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] or [`GpuError::ResourceLimitExceeded`].
    pub fn ensure_image(&mut self, upload: ImageUpload<'_>) -> Result<bool, GpuError> {
        self.engine.ensure_image(upload)
    }

    /// Uploads a dirty-tracked overlay texture when changed.
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidInput`] or [`GpuError::ResourceLimitExceeded`].
    pub fn sync_overlay(&mut self, upload: OverlayUpload<'_>) -> Result<bool, GpuError> {
        self.engine.sync_overlay(upload)
    }

    /// Returns the active device's maximum 2D texture dimension in pixels.
    #[must_use]
    pub const fn max_texture_dimension_2d(&self) -> u32 {
        self.engine.max_texture_dimension_2d
    }

    /// Renders `plan` into the offscreen `Rgba8Unorm` target and reads back a
    /// tightly packed premultiplied RGBA8 byte buffer (`width * height * 4`).
    ///
    /// # Errors
    /// Returns [`GpuError::InvalidViewport`] or [`GpuError::ReadbackFailed`].
    pub fn render_and_readback_rgba(&mut self, plan: &GpuFramePlan) -> Result<Vec<u8>, GpuError> {
        validate_viewport_dimensions(
            plan.viewport_width,
            plan.viewport_height,
            self.engine.max_texture_dimension_2d,
        )?;
        if plan.viewport_width != self.width || plan.viewport_height != self.height {
            let (texture, view) = create_offscreen_target(
                &self.engine.device,
                plan.viewport_width,
                plan.viewport_height,
            );
            self.target_texture = texture;
            self.target_view = view;
            self.width = plan.viewport_width;
            self.height = plan.viewport_height;
        }

        let draw_cmd = self.engine.encode_frame(&self.target_view, plan)?;
        let unpadded_bytes_per_row = self.width.saturating_mul(4);
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align).saturating_mul(align);
        let readback_size = u64::from(padded_bytes_per_row).saturating_mul(u64::from(self.height));

        let readback_buffer = self.engine.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("splinterm-offscreen-readback"),
            size: readback_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut copy_encoder =
            self.engine
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("splinterm-offscreen-copy"),
                });
        copy_encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );

        self.engine.queue.submit([draw_cmd, copy_encoder.finish()]);

        let slice = readback_buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        let _ = self.engine.device.poll(wgpu::PollType::Wait);
        rx.recv()
            .map_err(|_| GpuError::ReadbackFailed("readback callback dropped"))?
            .map_err(|_| GpuError::ReadbackFailed("buffer map_async failed"))?;

        let mapped = slice.get_mapped_range();
        let row_bytes = usize::try_from(unpadded_bytes_per_row)
            .map_err(|_| GpuError::ReadbackFailed("row byte count exceeds usize"))?;
        let stride = usize::try_from(padded_bytes_per_row)
            .map_err(|_| GpuError::ReadbackFailed("padded stride exceeds usize"))?;
        let rows = usize::try_from(self.height)
            .map_err(|_| GpuError::ReadbackFailed("height exceeds usize"))?;

        let mut output = Vec::with_capacity(row_bytes.saturating_mul(rows));
        for row in 0..rows {
            let start = row * stride;
            output.extend_from_slice(&mapped[start..start + row_bytes]);
        }
        drop(mapped);
        readback_buffer.unmap();
        Ok(output)
    }
}

fn create_viewport_bgl(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("splinterm-viewport-bgl"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(
                    std::mem::size_of::<ViewportUniform>() as u64
                ),
            },
            count: None,
        }],
    })
}

fn create_texture_bgl(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("splinterm-texture-bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    })
}

fn create_sampler(
    device: &wgpu::Device,
    filter: wgpu::FilterMode,
    label: &'static str,
) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some(label),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: filter,
        min_filter: filter,
        mipmap_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    })
}

fn create_offscreen_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("splinterm-offscreen-target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

fn create_sampled_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    label: &'static str,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (texture, bind_group)
}

fn upload_rgba_texture(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    rgba: &[u8],
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width.saturating_mul(4)),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn create_instanced_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    instance_layout: wgpu::VertexBufferLayout<'static>,
    target_format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
    label: &'static str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[instance_layout],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

fn push_quads(
    instances: &mut Vec<QuadInstance>,
    ops: &mut Vec<DrawOp>,
    quads: &[crate::plan::QuadSpec],
    replace: bool,
) {
    if quads.is_empty() {
        return;
    }
    let start = vec_len_u32(instances);
    for quad in quads {
        if quad.rect.is_empty() {
            continue;
        }
        instances.push(QuadInstance {
            rect: quad.rect.to_f32_array(),
            color: quad.color.to_f32_array(),
        });
    }
    let end = vec_len_u32(instances);
    if end > start {
        if replace {
            ops.push(DrawOp::QuadReplace(start..end));
        } else {
            ops.push(DrawOp::QuadBlend(start..end));
        }
    }
}

fn push_glyphs(
    atlas: &ShelfAtlas<GlyphKey>,
    instances: &mut Vec<TexturedInstance>,
    ops: &mut Vec<DrawOp>,
    glyphs: &[GlyphDraw],
    mono: bool,
) -> Result<(), GpuError> {
    if glyphs.is_empty() {
        return Ok(());
    }
    let start = vec_len_u32(instances);
    for glyph in glyphs {
        if glyph.rect.is_empty() {
            continue;
        }
        let uv_rect = atlas
            .uv_rect(&glyph.key)
            .ok_or(GpuError::IncompleteFrame("glyph"))?;
        instances.push(TexturedInstance {
            rect: glyph.rect.to_f32_array(),
            uv_rect,
            tint: glyph.tint.to_f32_array(),
        });
    }
    let end = vec_len_u32(instances);
    if end > start {
        if mono {
            ops.push(DrawOp::MonoGlyphs(start..end));
        } else {
            ops.push(DrawOp::ColorGlyphs(start..end));
        }
    }
    Ok(())
}

fn push_images_for_tier(
    cache: &mut BoundedLruCache<ImageCacheKey, CachedTexture>,
    instances: &mut Vec<TexturedInstance>,
    ops: &mut Vec<DrawOp>,
    images: &[ImageDraw],
    tier: ImageTier,
) -> Result<(), GpuError> {
    for image in images {
        if image.tier != tier || image.dest.is_empty() || image.opacity <= 0.0 {
            continue;
        }
        if cache.get(&image.key).is_none() {
            return Err(GpuError::IncompleteFrame("image"));
        }
        let start = vec_len_u32(instances);
        let alpha = image.opacity.clamp(0.0, 1.0);
        instances.push(TexturedInstance {
            rect: image.dest.to_f32_array(),
            uv_rect: image.uv_rect,
            tint: [alpha, alpha, alpha, alpha],
        });
        let end = vec_len_u32(instances);
        ops.push(DrawOp::Image {
            key: image.key,
            range: start..end,
        });
    }
    Ok(())
}

/// Clamps an [`AtlasConfig`]'s growth bounds to the GPU device's
/// `max_texture_dimension_2d`, rejecting configurations whose initial dimensions
/// already exceed the hardware limit.
///
/// # Errors
/// Returns [`GpuError::InvalidInput`] on invalid atlas config or
/// [`GpuError::ResourceLimitExceeded`] if `initial_width > max_dim` or
/// `initial_height > max_dim`.
pub(crate) fn clamp_atlas_config_to_max_dim(
    resource: &'static str,
    mut config: AtlasConfig,
    max_dim: u32,
) -> Result<AtlasConfig, GpuError> {
    config
        .validate()
        .map_err(|err| atlas_err_to_gpu(resource, config.bytes_per_pixel, err))?;
    if max_dim == 0 || config.initial_width > max_dim || config.initial_height > max_dim {
        let requested_bytes = checked_pixel_buffer_len(
            config.initial_width,
            config.initial_height,
            config.bytes_per_pixel,
        )?;
        let max_dim_bytes = usize::try_from(max_dim)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(max_dim).unwrap_or(usize::MAX))
            .saturating_mul(config.bytes_per_pixel);
        return Err(GpuError::ResourceLimitExceeded {
            resource,
            requested_bytes,
            limit_bytes: config.max_bytes.min(max_dim_bytes),
        });
    }
    config.max_width = config.max_width.min(max_dim);
    config.max_height = config.max_height.min(max_dim);
    Ok(config)
}

/// Validates that a 2D texture upload satisfies non-zero extents, the device's
/// `max_texture_dimension_2d`, and the cache's hard byte cap, returning the
/// expected tightly packed byte length.
///
/// # Errors
/// Returns [`GpuError::InvalidInput`] for zero dimensions or byte overflow, or
/// [`GpuError::ResourceLimitExceeded`] if dimensions exceed `max_dim` or byte
/// footprint exceeds `max_bytes`.
pub(crate) fn validate_texture_upload_bounds(
    resource: &'static str,
    width: u32,
    height: u32,
    bytes_per_pixel: usize,
    max_dim: u32,
    max_bytes: usize,
) -> Result<usize, GpuError> {
    if width == 0 || height == 0 {
        return Err(GpuError::InvalidInput(
            "texture dimensions must be non-zero",
        ));
    }
    let expected_bytes = checked_pixel_buffer_len(width, height, bytes_per_pixel)?;
    if width > max_dim || height > max_dim || expected_bytes > max_bytes {
        return Err(GpuError::ResourceLimitExceeded {
            resource,
            requested_bytes: expected_bytes,
            limit_bytes: max_bytes,
        });
    }
    Ok(expected_bytes)
}

/// Validates that viewport dimensions are non-zero and fit within the device's
/// `max_texture_dimension_2d`.
///
/// # Errors
/// Returns [`GpuError::InvalidViewport`] when either axis is zero or exceeds `max_dim`.
pub(crate) fn validate_viewport_dimensions(
    width: u32,
    height: u32,
    max_dim: u32,
) -> Result<(), GpuError> {
    if width == 0 || height == 0 || width > max_dim || height > max_dim {
        return Err(GpuError::InvalidViewport { width, height });
    }
    Ok(())
}

fn checked_pixel_buffer_len(
    width: u32,
    height: u32,
    bytes_per_pixel: usize,
) -> Result<usize, GpuError> {
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok()?.checked_mul(w))
        .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
        .ok_or(GpuError::InvalidInput("pixel buffer byte size overflows"))
}

fn vec_len_u32<T>(items: &[T]) -> u32 {
    u32::try_from(items.len()).unwrap_or(u32::MAX)
}

pub(crate) fn atlas_err_to_gpu(
    resource: &'static str,
    bytes_per_pixel: usize,
    error: AtlasError,
) -> GpuError {
    match error {
        AtlasError::InvalidConfig(msg) => GpuError::InvalidInput(msg),
        AtlasError::ZeroSizedEntry => GpuError::InvalidInput("glyph dimensions must be non-zero"),
        AtlasError::EntryTooLarge {
            width,
            height,
            max_bytes,
            ..
        } => GpuError::ResourceLimitExceeded {
            resource,
            requested_bytes: usize::try_from(width)
                .unwrap_or(usize::MAX)
                .saturating_mul(usize::try_from(height).unwrap_or(usize::MAX))
                .saturating_mul(bytes_per_pixel),
            limit_bytes: max_bytes,
        },
    }
}

fn cache_err_to_gpu(resource: &'static str, error: CacheError) -> GpuError {
    match error {
        CacheError::ZeroBudget => GpuError::InvalidInput("cache budget must be non-zero"),
        CacheError::EntryExceedsBudget {
            requested_bytes,
            max_bytes,
        } => GpuError::ResourceLimitExceeded {
            resource,
            requested_bytes,
            limit_bytes: max_bytes,
        },
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::plan::{PixelFormat32, PixelRect, PremulColor};

    #[test]
    fn missing_textures_reject_the_compiled_frame_before_submission() {
        let glyph = GlyphDraw {
            key: GlyphKey {
                face_id: 0,
                glyph_id: 42,
                scale_key: 120,
                raster_size_bits: 16_f32.to_bits(),
                generation: 1,
            },
            rect: PixelRect::new(0, 0, 8, 8),
            tint: PremulColor::opaque_rgb([255; 3]),
        };
        let mut atlas = ShelfAtlas::new(AtlasConfig::mono_r8_default()).unwrap();
        let mut ops = Vec::new();
        let mut instances = Vec::new();
        assert!(matches!(
            push_glyphs(&atlas, &mut instances, &mut ops, &[glyph], true),
            Err(GpuError::IncompleteFrame("glyph"))
        ));
        atlas.insert_or_get(glyph.key, 8, 8).unwrap();
        push_glyphs(&atlas, &mut instances, &mut ops, &[glyph], true).unwrap();
        assert_eq!(instances.len(), 1);
        let mut cache = BoundedLruCache::new(LruBudget::default_images()).unwrap();
        let image = ImageDraw {
            key: ImageCacheKey {
                image_id: 1,
                generation: 1,
                width: 2,
                height: 1,
                format: PixelFormat32::PremulBgra8,
            },
            tier: ImageTier::AboveText,
            opacity: 1.0,
            dest: PixelRect::new(0, 0, 2, 1),
            uv_rect: [0., 0., 1., 1.],
        };
        assert!(matches!(
            push_images_for_tier(&mut cache, &mut instances, &mut ops, &[image], image.tier),
            Err(GpuError::IncompleteFrame("image"))
        ));
    }
}
