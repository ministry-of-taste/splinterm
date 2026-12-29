//! Audited Wayland `wgpu::Surface` creation and surface format selection.
//!
//! This module contains the **only** `#[allow(unsafe_code)]` waiver and the
//! **only** `unsafe` block in the entire `splinterm-gpu` crate.

use std::ptr::NonNull;

use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wayland_client::{Connection, Proxy, protocol::wl_surface::WlSurface};

use crate::error::GpuError;

/// Owns a `wgpu::Surface<'static>` alongside the Wayland [`Connection`] and
/// [`WlSurface`] handles from which it was constructed.
///
/// Rust guarantees that struct fields drop in declaration order (RFC 1857).
/// Declaring `surface` before `_wl_surface` and `_connection` guarantees that
/// `wgpu::Surface` is always destroyed while the underlying Wayland surface
/// and display pointers remain live.
pub(crate) struct GpuSurface {
    surface: wgpu::Surface<'static>,
    _wl_surface: WlSurface,
    _connection: Connection,
}

impl GpuSurface {
    /// Borrows the underlying `wgpu::Surface` without allowing callers to
    /// separate its lifetime from `_wl_surface` and `_connection`.
    pub(crate) fn wgpu_surface(&self) -> &wgpu::Surface<'static> {
        &self.surface
    }
}

/// Creates a [`GpuSurface`] bound to `connection` and `wl_surface`.
///
/// This is the sole audited `unsafe` boundary in `splinterm-gpu`.
///
/// # Errors
/// Returns [`GpuError::InvalidSurfaceHandle`] if either Wayland pointer is
/// null (for example, a destroyed proxy), or [`GpuError::SurfaceCreation`] if
/// `wgpu` rejects the raw handles.
#[allow(unsafe_code)]
pub(crate) fn create_wayland_surface(
    instance: &wgpu::Instance,
    connection: Connection,
    wl_surface: WlSurface,
) -> Result<GpuSurface, GpuError> {
    let display_ptr = NonNull::new(connection.backend().display_ptr().cast())
        .ok_or(GpuError::InvalidSurfaceHandle("wl_display pointer is null"))?;
    let surface_ptr = NonNull::new(wl_surface.id().as_ptr().cast())
        .ok_or(GpuError::InvalidSurfaceHandle("wl_surface pointer is null"))?;

    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display_ptr)),
        raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(surface_ptr)),
    };

    // SAFETY:
    // 1. `display_ptr` and `surface_ptr` were extracted from live `wayland-client`
    //    `Connection` (`wl_display*`) and `WlSurface` (`wl_proxy*`) handles and
    //    verified non-null.
    // 2. Ownership of both `wl_surface` and `connection` is moved into `GpuSurface`
    //    after `surface` in field declaration order, and `GpuSurface` never moves
    //    `surface` out. By Rust's guaranteed declaration-order drop rule (RFC 1857),
    //    `surface` always drops before `_wl_surface` and `_connection`, satisfying
    //    `wgpu::SurfaceTargetUnsafe::RawHandle`'s lifetime contract.
    let surface = unsafe { instance.create_surface_unsafe(target) }?;

    Ok(GpuSurface {
        surface,
        _wl_surface: wl_surface,
        _connection: connection,
    })
}

/// Chooses the preferred surface format for deterministic byte-space alpha
/// blending parity with Splinterm's CPU SHM renderer.
///
/// Prefers non-sRGB `Bgra8Unorm` / `Rgba8Unorm` because Splinterm's CPU SHM
/// oracle composites directly in sRGB byte space without hardware gamma
/// decode/encode.
///
/// # Errors
/// Returns [`GpuError::UnsupportedSurfaceFormat`] if none of the standard
/// 8-bit color formats are supported by the surface.
pub fn choose_surface_format(
    formats: &[wgpu::TextureFormat],
) -> Result<wgpu::TextureFormat, GpuError> {
    const PREFERRED: &[wgpu::TextureFormat] = &[
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ];
    PREFERRED
        .iter()
        .copied()
        .find(|preferred| formats.contains(preferred))
        .ok_or(GpuError::UnsupportedSurfaceFormat)
}

/// Chooses the preferred composite alpha mode, prioritizing
/// [`wgpu::CompositeAlphaMode::PreMultiplied`] to preserve window transparency
/// and compositor background blur (`ext-background-effect-v1`).
#[must_use]
pub fn choose_alpha_mode(modes: &[wgpu::CompositeAlphaMode]) -> wgpu::CompositeAlphaMode {
    const PREFERRED: &[wgpu::CompositeAlphaMode] = &[
        wgpu::CompositeAlphaMode::PreMultiplied,
        wgpu::CompositeAlphaMode::Auto,
        wgpu::CompositeAlphaMode::Inherit,
        wgpu::CompositeAlphaMode::Opaque,
    ];
    PREFERRED
        .iter()
        .copied()
        .find(|preferred| modes.contains(preferred))
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

/// Chooses the preferred swapchain present mode, defaulting to vsynced `Fifo`.
#[must_use]
pub fn choose_present_mode(modes: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    if modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else if modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        modes.first().copied().unwrap_or(wgpu::PresentMode::Fifo)
    }
}
