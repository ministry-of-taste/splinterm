//! Unit and optional hardware offscreen tests for `splinterm-gpu`.

use std::{fs, path::Path};

use crate::{
    AdapterSummary, AtlasConfig, AtlasError, AtlasInsertOutcome, BoundedLruCache, CacheError,
    DECORATION_WGSL, DecorationInstance, DecorationKind, DecorationSpec, GlyphDraw, GlyphFormat,
    GlyphKey, GlyphUpload, GpuError, GpuFramePlan, GpuOffscreenRenderer, GpuPresenterConfig,
    ImageCacheKey, ImageDraw, ImageTier, ImageUpload, LruBudget, MONO_GLYPH_WGSL, OverlayDraw,
    OverlayId, OverlayUpload, PaneRenderPlan, PixelFormat32, PixelRect, PremulColor, QUAD_WGSL,
    QuadInstance, QuadSpec, RGBA_TEXTURE_WGSL, ScissorRect, ShelfAtlas, TexturedInstance,
    ViewportUniform, bgra_to_rgba, choose_alpha_mode, choose_present_mode, choose_surface_format,
    hardware_adapter_rank, is_hardware_adapter, is_software_adapter, select_best_hardware_index,
};

fn make_adapter(
    name: &str,
    driver: &str,
    driver_info: &str,
    device_type: wgpu::DeviceType,
    backend: wgpu::Backend,
) -> AdapterSummary {
    AdapterSummary {
        name: name.to_owned(),
        driver: driver.to_owned(),
        driver_info: driver_info.to_owned(),
        device_type,
        backend,
    }
}

#[test]
fn unsafe_boundary_is_restricted_to_single_surface_creation_site() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo_toml = fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap();
    assert!(
        cargo_toml.contains("unsafe_code = \"deny\""),
        "splinterm-gpu must keep unsafe_code = \"deny\" in Cargo.toml"
    );

    let src_dir = manifest_dir.join("src");
    let mut allow_sites = Vec::new();
    let mut unsafe_block_sites = Vec::new();
    for entry in fs::read_dir(&src_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        if file_name == "tests.rs" {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        for (line_idx, line) in source.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("allow(unsafe_code)") {
                allow_sites.push(format!("{file_name}:{}", line_idx + 1));
            }
            if trimmed.contains("unsafe {") {
                unsafe_block_sites.push(format!("{file_name}:{}", line_idx + 1));
            }
        }
    }

    assert_eq!(
        allow_sites.len(),
        1,
        "expected exactly one allow(unsafe_code) site, found: {allow_sites:?}"
    );
    assert!(
        allow_sites[0].starts_with("surface.rs:"),
        "sole allow(unsafe_code) must live in surface.rs, found: {allow_sites:?}"
    );
    assert_eq!(
        unsafe_block_sites.len(),
        1,
        "expected exactly one unsafe block, found: {unsafe_block_sites:?}"
    );
    assert!(
        unsafe_block_sites[0].starts_with("surface.rs:"),
        "sole unsafe block must live in surface.rs, found: {unsafe_block_sites:?}"
    );
}

#[test]
fn software_adapters_are_explicitly_rejected() {
    let cpu_device = make_adapter(
        "Generic Renderer",
        "mesa",
        "24.0",
        wgpu::DeviceType::Cpu,
        wgpu::Backend::Vulkan,
    );
    let llvmpipe_misreported = make_adapter(
        "llvmpipe (LLVM 18.1.8, 256 bits)",
        "Mesa",
        "OpenGL",
        wgpu::DeviceType::IntegratedGpu,
        wgpu::Backend::Gl,
    );
    let lavapipe_misreported = make_adapter(
        "Mesa Vulkan",
        "lavapipe",
        "Mesa 24.3",
        wgpu::DeviceType::Other,
        wgpu::Backend::Vulkan,
    );
    let swiftshader = make_adapter(
        "Google SwiftShader",
        "swiftshader",
        "",
        wgpu::DeviceType::VirtualGpu,
        wgpu::Backend::Vulkan,
    );
    let softpipe = make_adapter(
        "softpipe",
        "mesa",
        "",
        wgpu::DeviceType::Other,
        wgpu::Backend::Gl,
    );

    for software in [
        &cpu_device,
        &llvmpipe_misreported,
        &lavapipe_misreported,
        &swiftshader,
        &softpipe,
    ] {
        assert!(
            is_software_adapter(software),
            "expected software rejection for {software:?}"
        );
        assert!(!is_hardware_adapter(software));
        assert_eq!(hardware_adapter_rank(software), None);
    }

    let only_software = vec![
        (cpu_device, true),
        (llvmpipe_misreported, true),
        (lavapipe_misreported, true),
    ];
    assert_eq!(select_best_hardware_index(&only_software), None);
}

#[test]
fn hardware_adapter_ranking_prefers_vulkan_hardware_and_surface_support() {
    let lavapipe = make_adapter(
        "llvmpipe",
        "lavapipe",
        "",
        wgpu::DeviceType::Cpu,
        wgpu::Backend::Vulkan,
    );
    let gl_igpu = make_adapter(
        "Intel Iris Xe",
        "Mesa",
        "OpenGL ES 3.2",
        wgpu::DeviceType::IntegratedGpu,
        wgpu::Backend::Gl,
    );
    let vk_dgpu_unsupported = make_adapter(
        "AMD Radeon RX",
        "radv",
        "Mesa",
        wgpu::DeviceType::DiscreteGpu,
        wgpu::Backend::Vulkan,
    );
    let vk_igpu = make_adapter(
        "AMD Radeon Graphics",
        "radv",
        "Mesa",
        wgpu::DeviceType::IntegratedGpu,
        wgpu::Backend::Vulkan,
    );
    let vk_virtual = make_adapter(
        "VirtIO-GPU Venus",
        "venus",
        "Mesa",
        wgpu::DeviceType::VirtualGpu,
        wgpu::Backend::Vulkan,
    );

    assert!(is_hardware_adapter(&gl_igpu));
    assert!(is_hardware_adapter(&vk_igpu));
    assert!(is_hardware_adapter(&vk_virtual));
    assert!(hardware_adapter_rank(&vk_igpu) > hardware_adapter_rank(&gl_igpu));
    assert!(hardware_adapter_rank(&vk_igpu) > hardware_adapter_rank(&vk_virtual));

    let candidates = vec![
        (lavapipe, true),
        (gl_igpu, true),
        (vk_dgpu_unsupported, false),
        (vk_virtual, true),
        (vk_igpu, true),
    ];
    assert_eq!(select_best_hardware_index(&candidates), Some(4));

    // When the best Vulkan adapter does not support the surface, fall back to supported hardware.
    let fallback_candidates = vec![
        (candidates[2].0.clone(), false),
        (candidates[1].0.clone(), true),
    ];
    assert_eq!(select_best_hardware_index(&fallback_candidates), Some(1));
}

#[test]
fn surface_format_alpha_mode_and_error_classification() {
    assert_eq!(
        choose_surface_format(&[
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ])
        .unwrap(),
        wgpu::TextureFormat::Bgra8Unorm
    );
    assert_eq!(
        choose_surface_format(&[wgpu::TextureFormat::Rgba8UnormSrgb]).unwrap(),
        wgpu::TextureFormat::Rgba8UnormSrgb
    );
    assert!(matches!(
        choose_surface_format(&[wgpu::TextureFormat::Depth24Plus]),
        Err(GpuError::UnsupportedSurfaceFormat)
    ));

    assert_eq!(
        choose_alpha_mode(&[
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::PreMultiplied,
        ]),
        wgpu::CompositeAlphaMode::PreMultiplied
    );
    assert_eq!(
        choose_present_mode(&[wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo]),
        wgpu::PresentMode::Fifo
    );

    assert!(GpuError::NoHardwareAdapter.requires_cpu_fallback());
    assert!(GpuError::from_surface_error(&wgpu::SurfaceError::Lost).requires_cpu_fallback());
    assert!(GpuError::from_surface_error(&wgpu::SurfaceError::OutOfMemory).requires_cpu_fallback());
    let outdated = GpuError::from_surface_error(&wgpu::SurfaceError::Outdated);
    assert!(!outdated.requires_cpu_fallback());
    assert!(outdated.is_transient_surface_error());
    let timeout = GpuError::from_surface_error(&wgpu::SurfaceError::Timeout);
    assert!(!timeout.requires_cpu_fallback());
    assert!(timeout.is_transient_surface_error());
}

fn assert_allocations_non_overlapping_with_padding(rects: &[crate::AtlasAllocation], padding: u32) {
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let a = rects[i];
            let b = rects[j];
            let separated_x = a.x + a.width + padding <= b.x || b.x + b.width + padding <= a.x;
            let separated_y = a.y + a.height + padding <= b.y || b.y + b.height + padding <= a.y;
            assert!(
                separated_x || separated_y,
                "allocations {a:?} and {b:?} violate padding={padding}/non-overlap"
            );
        }
    }
}

#[test]
fn shelf_atlas_packs_without_overlap_grows_and_evicts_cleanly_at_hard_cap() {
    let config = AtlasConfig {
        initial_width: 32,
        initial_height: 32,
        max_width: 64,
        max_height: 64,
        padding: 1,
        bytes_per_pixel: 1,
        max_bytes: 64 * 64,
    };
    let mut atlas = ShelfAtlas::<GlyphKey>::new(config).unwrap();
    assert_eq!((atlas.width(), atlas.height(), atlas.epoch()), (32, 32, 0));

    let key = |glyph_id: u32, scale_key: u32, generation: u64| GlyphKey {
        face_id: 1,
        glyph_id,
        scale_key,
        raster_size_bits: 16_f32.to_bits(),
        generation,
    };

    let mut rects = Vec::new();
    for id in 0..4 {
        let AtlasInsertOutcome::Inserted {
            allocation,
            resized,
            evicted_all,
        } = atlas.insert_or_get(key(id, 16, 1), 15, 15).unwrap()
        else {
            panic!("unexpected cache hit");
        };
        assert!(!resized && !evicted_all);
        rects.push(allocation);
    }
    assert_allocations_non_overlapping_with_padding(&rects, 1);

    assert_eq!(
        atlas.insert_or_get(key(0, 16, 1), 15, 15).unwrap(),
        AtlasInsertOutcome::Hit(rects[0])
    );

    // Different generation/scale triggers growth within hard cap.
    let AtlasInsertOutcome::Inserted {
        allocation,
        resized,
        evicted_all,
    } = atlas.insert_or_get(key(0, 24, 2), 15, 15).unwrap()
    else {
        panic!("expected growth insertion");
    };
    assert!(resized && evicted_all && (allocation.x, allocation.y) == (0, 0));
    assert!(atlas.backing_bytes() <= config.max_bytes);
    assert_eq!((atlas.epoch(), atlas.len()), (1, 1));

    // Fill until hard cap forces a clean full eviction reset.
    let mut saw_cap_eviction = false;
    for id in 10..200 {
        let outcome = atlas.insert_or_get(key(id, 16, 2), 30, 30).unwrap();
        assert!(atlas.backing_bytes() <= config.max_bytes);
        assert!(atlas.width() <= config.max_width && atlas.height() <= config.max_height);
        if let AtlasInsertOutcome::Inserted {
            resized: false,
            evicted_all: true,
            allocation,
        } = outcome
        {
            saw_cap_eviction = true;
            assert_eq!((allocation.x, allocation.y, atlas.len()), (0, 0, 1));
            break;
        }
    }
    assert!(saw_cap_eviction, "atlas must cleanly reset at hard cap");

    assert_eq!(
        atlas.insert_or_get(key(999, 16, 2), 0, 10),
        Err(AtlasError::ZeroSizedEntry)
    );
    assert!(matches!(
        atlas.insert_or_get(key(999, 16, 2), 65, 10),
        Err(AtlasError::EntryTooLarge { .. })
    ));

    let uv = rects[0].uv_rect(atlas.width(), atlas.height());
    assert!(uv[0] >= 0.0 && uv[1] >= 0.0 && uv[2] <= 1.0 && uv[3] <= 1.0);
    assert!(uv[0] < uv[2] && uv[1] < uv[3]);
}

#[test]
fn shelf_atlas_rejects_invalid_configurations() {
    assert!(matches!(
        ShelfAtlas::<u32>::new(AtlasConfig {
            initial_width: 0,
            ..AtlasConfig::mono_r8_default()
        }),
        Err(AtlasError::InvalidConfig(_))
    ));
    assert!(matches!(
        ShelfAtlas::<u32>::new(AtlasConfig {
            initial_width: 2048,
            max_width: 1024,
            ..AtlasConfig::mono_r8_default()
        }),
        Err(AtlasError::InvalidConfig(_))
    ));
    assert!(matches!(
        ShelfAtlas::<u32>::new(AtlasConfig {
            max_bytes: 100,
            ..AtlasConfig::mono_r8_default()
        }),
        Err(AtlasError::InvalidConfig(_))
    ));
}

#[test]
fn bounded_lru_image_cache_enforces_byte_and_entry_caps() {
    let budget = LruBudget {
        max_bytes: 100,
        max_entries: 3,
    };
    let mut cache = BoundedLruCache::<ImageCacheKey, &'static str>::new(budget).unwrap();

    let k1 = ImageCacheKey {
        image_id: 1,
        generation: 1,
        width: 1,
        height: 1,
        format: PixelFormat32::PremulBgra8,
    };
    let k2 = ImageCacheKey {
        image_id: 2,
        generation: 1,
        width: 1,
        height: 1,
        format: PixelFormat32::PremulBgra8,
    };
    let k3 = ImageCacheKey {
        image_id: 3,
        generation: 1,
        width: 1,
        height: 1,
        format: PixelFormat32::PremulBgra8,
    };
    let k4 = ImageCacheKey {
        image_id: 4,
        generation: 1,
        width: 1,
        height: 1,
        format: PixelFormat32::PremulBgra8,
    };

    assert!(cache.insert(k1, "img1", 40).unwrap().is_empty());
    assert!(cache.insert(k2, "img2", 40).unwrap().is_empty());
    assert_eq!(cache.total_bytes(), 80);

    // Touch k1 so k2 becomes the least-recently used entry.
    assert_eq!(cache.get(&k1), Some(&"img1"));
    // Peeking k2 must NOT refresh its recency.
    assert_eq!(cache.peek(&k2), Some(&"img2"));

    // Inserting 40-byte k3 exceeds 100-byte cap -> must evict k2 (not k1!).
    let evicted = cache.insert(k3, "img3", 40).unwrap();
    assert_eq!(evicted, vec![(k2, "img2")]);
    assert_eq!(cache.total_bytes(), 80);
    assert!(cache.contains_key(&k1));
    assert!(!cache.contains_key(&k2));
    assert!(cache.contains_key(&k3));
    assert_eq!(cache.eviction_count(), 1);

    // Entry count cap: insert 10-byte k2 (len=3, bytes=90), then 5-byte k4 -> evicts oldest (k1).
    assert!(cache.insert(k2, "img2b", 10).unwrap().is_empty());
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.total_bytes(), 90);

    let evicted_by_count = cache.insert(k4, "img4", 5).unwrap();
    assert_eq!(evicted_by_count, vec![(k1, "img1")]);
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.total_bytes(), 55);

    // Oversized entry exceeding entire budget is rejected without mutating cache.
    assert_eq!(
        cache.insert(k1, "huge", 101),
        Err(CacheError::EntryExceedsBudget {
            requested_bytes: 101,
            max_bytes: 100,
        })
    );
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.total_bytes(), 55);

    // Replacing existing key adjusts bytes accurately.
    assert!(cache.insert(k4, "img4-larger", 20).unwrap().is_empty());
    assert_eq!(cache.total_bytes(), 70);

    // Retain removes matching entries cleanly.
    let removed = cache.retain(|k, _| k.image_id != 3);
    assert_eq!(removed, vec![(k3, "img3")]);
    assert_eq!(cache.total_bytes(), 30);

    cache.clear();
    assert!(cache.is_empty());
    assert_eq!(cache.total_bytes(), 0);
}

#[test]
fn wgsl_shaders_parse_and_validate_with_naga_and_bytemuck_layouts_match() {
    // 1. Verify exact bytemuck Pod/Zeroable sizes, alignment, and attribute strides.
    assert_eq!(std::mem::size_of::<ViewportUniform>(), 16);
    assert_eq!(std::mem::align_of::<ViewportUniform>(), 4);
    assert_eq!(std::mem::size_of::<QuadInstance>(), 32);
    assert_eq!(QuadInstance::vertex_buffer_layout().array_stride, 32);
    assert_eq!(std::mem::size_of::<TexturedInstance>(), 48);
    assert_eq!(TexturedInstance::vertex_buffer_layout().array_stride, 48);
    assert_eq!(std::mem::size_of::<DecorationInstance>(), 48);
    assert_eq!(DecorationInstance::vertex_buffer_layout().array_stride, 48);

    let uniform = ViewportUniform::new(1920, 1080);
    assert_eq!(bytemuck::bytes_of(&uniform).len(), 16);
    let quad = QuadInstance {
        rect: [10.0, 20.0, 100.0, 40.0],
        color: [0.5, 0.25, 0.125, 0.5],
    };
    assert_eq!(bytemuck::bytes_of(&quad).len(), 32);
    let tex = TexturedInstance {
        rect: [0.0, 0.0, 16.0, 32.0],
        uv_rect: [0.0, 0.0, 0.5, 0.5],
        tint: [1.0, 1.0, 1.0, 1.0],
    };
    assert_eq!(bytemuck::bytes_of(&tex).len(), 48);
    let deco = DecorationInstance {
        rect: [0.0, 28.0, 80.0, 4.0],
        color: [1.0, 0.0, 0.0, 1.0],
        params: [DecorationKind::CurlyUnderline.to_shader_id(), 1.5, 8.0, 0.0],
    };
    assert_eq!(bytemuck::bytes_of(&deco).len(), 48);

    // 2. Parse and validate every WGSL shader with naga on CPU (no GPU needed).
    let mut validator = wgpu::naga::valid::Validator::new(
        wgpu::naga::valid::ValidationFlags::all(),
        wgpu::naga::valid::Capabilities::default(),
    );
    for (name, source) in [
        ("QUAD_WGSL", QUAD_WGSL),
        ("MONO_GLYPH_WGSL", MONO_GLYPH_WGSL),
        ("RGBA_TEXTURE_WGSL", RGBA_TEXTURE_WGSL),
        ("DECORATION_WGSL", DECORATION_WGSL),
    ] {
        let module = wgpu::naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|err| panic!("failed to parse {name}: {}", err.emit_to_string(source)));
        validator
            .validate(&module)
            .unwrap_or_else(|err| panic!("failed to validate {name}: {err}"));

        let entry_names: Vec<&str> = module
            .entry_points
            .iter()
            .map(|ep| ep.name.as_str())
            .collect();
        assert!(
            entry_names.contains(&"vs_main") && entry_names.contains(&"fs_main"),
            "{name} must expose vs_main and fs_main, found {entry_names:?}"
        );
    }
}

#[test]
fn plan_color_scissor_and_bgra_helpers_are_exact() {
    // Premultiplication matches (c * a + 127) / 255.
    let half_red = PremulColor::from_rgb_alpha([200, 100, 50], 128);
    assert_eq!(half_red.bytes(), [100, 50, 25, 128]);
    assert_eq!(
        PremulColor::from_straight_rgba([255, 128, 64, 0]),
        PremulColor::TRANSPARENT
    );

    // Scissor clamping rejects out-of-bounds and trims partial overflow.
    assert_eq!(
        ScissorRect::new(50, 50, 100, 100).clamp_to_viewport(80, 70),
        Some(ScissorRect::new(50, 50, 30, 20))
    );
    assert_eq!(
        ScissorRect::new(80, 0, 10, 10).clamp_to_viewport(80, 70),
        None
    );
    assert_eq!(
        ScissorRect::new(10, 10, 0, 10).clamp_to_viewport(80, 70),
        None
    );

    // BGRA8 -> RGBA8 swizzle.
    assert_eq!(
        bgra_to_rgba(&[10, 20, 30, 255, 1, 2, 3, 128]),
        vec![30, 20, 10, 255, 3, 2, 1, 128]
    );
}

#[test]
fn texture_dimension_and_atlas_clamping_enforce_device_limits() {
    use crate::presenter::{
        atlas_err_to_gpu, clamp_atlas_config_to_max_dim, validate_texture_upload_bounds,
        validate_viewport_dimensions,
    };

    // Downlevel GLES GPU with max_texture_dimension_2d = 2048 clamps 4096 mono atlas max bounds.
    let clamped =
        clamp_atlas_config_to_max_dim("mono", AtlasConfig::mono_r8_default(), 2048).unwrap();
    assert_eq!(
        (clamped.initial_width, clamped.initial_height),
        (1024, 1024)
    );
    assert_eq!((clamped.max_width, clamped.max_height), (2048, 2048));

    // Atlas whose initial size exceeds device max_texture_dimension_2d is rejected cleanly.
    assert!(matches!(
        clamp_atlas_config_to_max_dim("mono", AtlasConfig::mono_r8_default(), 512),
        Err(GpuError::ResourceLimitExceeded {
            resource: "mono",
            ..
        })
    ));

    // A skinny 16384x1 (64 KiB) image well under the 64 MiB byte cap must still be rejected
    // when it exceeds max_texture_dimension_2d (e.g. 8192).
    assert!(matches!(
        validate_texture_upload_bounds(
            "image_cache",
            16_384,
            1,
            4,
            8_192,
            crate::DEFAULT_IMAGE_CACHE_MAX_BYTES,
        ),
        Err(GpuError::ResourceLimitExceeded {
            resource: "image_cache",
            requested_bytes: 65_536,
            ..
        })
    ));
    assert_eq!(
        validate_texture_upload_bounds("image_cache", 256, 128, 4, 8_192, 64 * 1024 * 1024)
            .unwrap(),
        256 * 128 * 4
    );

    // Viewport validation rejects zero or out-of-range dimensions before surface.configure.
    assert!(matches!(
        validate_viewport_dimensions(0, 100, 8192),
        Err(GpuError::InvalidViewport {
            width: 0,
            height: 100
        })
    ));
    assert!(matches!(
        validate_viewport_dimensions(8193, 100, 8192),
        Err(GpuError::InvalidViewport {
            width: 8193,
            height: 100
        })
    ));
    assert!(validate_viewport_dimensions(1920, 1080, 8192).is_ok());

    // ColorRgba8 atlas error accurately multiplies by bytes_per_pixel (4).
    assert!(matches!(
        atlas_err_to_gpu(
            "color",
            4,
            AtlasError::EntryTooLarge {
                width: 64,
                height: 32,
                max_width: 32,
                max_height: 32,
                max_bytes: 4096,
            },
        ),
        GpuError::ResourceLimitExceeded {
            resource: "color",
            requested_bytes: 8192,
            limit_bytes: 4096,
        }
    ));
}

fn populate_offscreen_fixtures(
    renderer: &mut GpuOffscreenRenderer,
) -> (GlyphKey, GlyphKey, ImageCacheKey, OverlayId) {
    let mono_key = GlyphKey {
        face_id: 0,
        glyph_id: 65,
        scale_key: 16,
        raster_size_bits: 16_f32.to_bits(),
        generation: 1,
    };
    let mono_status = renderer
        .ensure_glyph(GlyphUpload {
            key: mono_key,
            width: 4,
            height: 4,
            format: GlyphFormat::MonoR8,
            pixels: &[255_u8; 16],
        })
        .unwrap();
    assert!(!mono_status.reset_occurred);

    let color_key = GlyphKey {
        face_id: 1,
        glyph_id: 1,
        scale_key: 16,
        raster_size_bits: 16_f32.to_bits(),
        generation: 1,
    };
    let emoji_pixels: Vec<u8> = [0_u8, 200, 100, 255].repeat(16);
    renderer
        .ensure_glyph(GlyphUpload {
            key: color_key,
            width: 4,
            height: 4,
            format: GlyphFormat::ColorRgba8,
            pixels: &emoji_pixels,
        })
        .unwrap();

    let img_key = ImageCacheKey {
        image_id: 7,
        generation: 1,
        width: 4,
        height: 4,
        format: PixelFormat32::PremulBgra8,
    };
    let bgra_blue: Vec<u8> = [255_u8, 0, 0, 255].repeat(16);
    let img_upload = ImageUpload {
        key: img_key,
        pixels: &bgra_blue,
    };
    assert!(renderer.ensure_image(img_upload).unwrap());
    assert!(!renderer.ensure_image(img_upload).unwrap());

    let overlay_id = OverlayId(1);
    let bgra_green: Vec<u8> = [0_u8, 255, 0, 255].repeat(64);
    let overlay_upload = OverlayUpload {
        id: overlay_id,
        generation: 1,
        width: 8,
        height: 8,
        format: PixelFormat32::PremulBgra8,
        pixels: &bgra_green,
    };
    assert!(renderer.sync_overlay(overlay_upload).unwrap());
    assert!(!renderer.sync_overlay(overlay_upload).unwrap());

    (mono_key, color_key, img_key, overlay_id)
}

#[test]
fn optional_hardware_gpu_offscreen_pipeline_roundtrip() {
    let mut renderer = match GpuOffscreenRenderer::new(64, 64, GpuPresenterConfig::default()) {
        Ok(renderer) => renderer,
        Err(GpuError::NoHardwareAdapter) => return,
        Err(other) => panic!("unexpected GPU init error: {other}"),
    };
    assert!(is_hardware_adapter(renderer.adapter_summary()));

    let (mono_key, color_key, img_key, overlay_id) = populate_offscreen_fixtures(&mut renderer);
    let pane = PaneRenderPlan {
        scissor: ScissorRect::new(0, 0, 32, 32),
        base_background_quads: vec![QuadSpec {
            rect: PixelRect::new(0, 0, 64, 32),
            color: PremulColor::from_rgb_alpha([200, 100, 50], 128),
        }],
        images: vec![ImageDraw {
            key: img_key,
            dest: PixelRect::new(20, 4, 4, 4),
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            tier: ImageTier::BetweenBackgroundAndText,
            opacity: 1.0,
        }],
        mono_glyphs: vec![GlyphDraw {
            key: mono_key,
            rect: PixelRect::new(4, 4, 4, 4),
            tint: PremulColor::opaque_rgb([255, 0, 0]),
        }],
        color_glyphs: vec![GlyphDraw {
            key: color_key,
            rect: PixelRect::new(12, 4, 4, 4),
            tint: PremulColor::WHITE,
        }],
        decorations: vec![DecorationSpec {
            rect: PixelRect::new(4, 20, 16, 4),
            color: PremulColor::opaque_rgb([255, 255, 0]),
            kind: DecorationKind::Solid,
            thickness_px: 2.0,
            period_px: 8.0,
        }],
        ..Default::default()
    };
    let plan = GpuFramePlan {
        viewport_width: 64,
        viewport_height: 64,
        clear_color: PremulColor::TRANSPARENT,
        panes: vec![pane],
        dividers: vec![QuadSpec {
            rect: PixelRect::new(32, 0, 2, 64),
            color: PremulColor::WHITE,
        }],
        overlays: vec![OverlayDraw {
            id: overlay_id,
            dest: PixelRect::new(48, 48, 8, 8),
            opacity: 1.0,
        }],
    };

    let pixels = renderer.render_and_readback_rgba(&plan).unwrap();
    assert_eq!(pixels.len(), 64 * 64 * 4);
    let pixel_at = |x: usize, y: usize| -> [u8; 4] {
        let idx = (y * 64 + x) * 4;
        [
            pixels[idx],
            pixels[idx + 1],
            pixels[idx + 2],
            pixels[idx + 3],
        ]
    };
    let assert_near = |actual: [u8; 4], expected: [u8; 4], label: &str| {
        for ch in 0..4 {
            assert!(
                actual[ch].abs_diff(expected[ch]) <= 1,
                "{label}: ch {ch} actual={actual:?} expected={expected:?}"
            );
        }
    };

    assert_near(pixel_at(1, 1), [100, 50, 25, 128], "pane premul bg");
    assert_near(pixel_at(40, 10), [0, 0, 0, 0], "hardware scissor clip");
    assert_near(pixel_at(5, 5), [255, 0, 0, 255], "mono glyph");
    assert_near(pixel_at(13, 5), [0, 200, 100, 255], "color glyph");
    assert_near(pixel_at(21, 5), [0, 0, 255, 255], "terminal image");
    assert_near(pixel_at(6, 21), [255, 255, 0, 255], "decoration");
    assert_near(pixel_at(32, 10), [255, 255, 255, 255], "divider");
    assert_near(pixel_at(50, 50), [0, 255, 0, 255], "chrome overlay");
}
