//! Audited Wayland `wgpu::Surface` creation and surface format selection.
//!
//! This module contains the **only** `#[allow(unsafe_code)]` waiver and the
//! **only** `unsafe` block in the entire `splinterm-gpu` crate.

use std::ptr::NonNull;

use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::shell::{WaylandSurface, xdg::window::Window};
use wayland_client::{Connection, Proxy};

use crate::error::GpuError;

/// Fields drop in declaration order. An SCTK Window owns the actual surface
/// and sends its destroy request when its last strong reference goes away.
/// Keep that reference and the matching display until wgpu finishes teardown.
pub(crate) struct GpuSurface<S = wgpu::Surface<'static>, W = Window, C = Connection> {
    surface: S,
    _window: W,
    _connection: C,
}

impl GpuSurface {
    /// Borrows the surface without separating it from its owners.
    pub(crate) fn wgpu_surface(&self) -> &wgpu::Surface<'static> {
        &self.surface
    }
}

/// Creates a [`GpuSurface`] bound to the given Window and its display.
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
    window: Window,
) -> Result<GpuSurface, GpuError> {
    let wl_surface = window.wl_surface();
    let connection = Connection::from_backend(
        wl_surface
            .backend()
            .upgrade()
            .ok_or(GpuError::InvalidSurfaceHandle("Wayland display is gone"))?,
    );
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
    // 2. The display belongs to that exact surface. GpuSurface keeps the
    //    strong SCTK Window owner and Connection until after wgpu::Surface
    //    drops on normal closure, fallback and all initialization errors.
    //    A WlSurface proxy alone would allow SCTK to destroy its target.
    let surface = unsafe { instance.create_surface_unsafe(target) }?;

    Ok(GpuSurface {
        surface,
        _window: window,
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

#[cfg(test)]
mod tests {
    use super::GpuSurface;
    use std::{cell::RefCell, rc::Rc};

    struct Tracked<'a>(&'static str, &'a RefCell<Vec<&'static str>>);

    impl Drop for Tracked<'_> {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    #[test]
    fn gpu_surface_drops_before_window_and_display_on_close_error_and_fallback() {
        // Model the actual owner's strong references. Even relinquishing the
        // outer Window and display first cannot invalidate the wgpu handles.
        for drop_outer_first in [true, false] {
            let log = RefCell::new(Vec::new());
            let window = Rc::new(Tracked("window", &log));
            let display = Rc::new(Tracked("display", &log));
            let gpu = GpuSurface {
                surface: Tracked("gpu", &log),
                _window: window.clone(),
                _connection: display.clone(),
            };
            if drop_outer_first {
                drop(window);
                drop(display);
                assert!(log.borrow().is_empty());
                drop(gpu);
            } else {
                drop(gpu);
                assert_eq!(*log.borrow(), ["gpu"]);
                drop(window);
                drop(display);
            }
            assert_eq!(*log.borrow(), ["gpu", "window", "display"]);
        }
    }
}
