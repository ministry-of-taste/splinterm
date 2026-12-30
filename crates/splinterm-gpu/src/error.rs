//! Typed error definitions for the optional GPU rendering backend.

use thiserror::Error;

/// Errors returned by [`crate::GpuPresenter`] and [`crate::GpuOffscreenRenderer`].
///
/// Callers in `splinterm`'s Wayland frontend inspect [`Self::requires_cpu_fallback`]
/// to decide whether to fall back cleanly to the deterministic CPU SHM backend at
/// startup or mid-session without dropping the Window or its Splints.
#[derive(Debug, Error)]
pub enum GpuError {
    /// The Wayland display or surface pointer was null or invalid.
    #[error("invalid Wayland surface or display handle: {0}")]
    InvalidSurfaceHandle(&'static str),

    /// `wgpu` could not construct a surface for the Wayland window.
    #[error("failed to create wgpu surface: {0}")]
    SurfaceCreation(#[from] wgpu::CreateSurfaceError),

    /// No non-software Vulkan or GLES adapter supported the target.
    #[error("no hardware GPU adapter available (software adapters are rejected)")]
    NoHardwareAdapter,

    /// Device creation failed on the chosen hardware adapter.
    #[error("failed to request GPU device: {0}")]
    DeviceRequest(#[from] wgpu::RequestDeviceError),

    /// The surface did not advertise a supported 8-bit color format.
    #[error("surface does not advertise a supported 8-bit color format")]
    UnsupportedSurfaceFormat,

    /// A zero-width or zero-height viewport was supplied.
    #[error("invalid viewport dimensions {width}x{height}")]
    InvalidViewport {
        /// Requested viewport width in physical pixels.
        width: u32,
        /// Requested viewport height in physical pixels.
        height: u32,
    },

    /// Caller-supplied dimensions or pixel buffers violated a precondition.
    #[error("invalid GPU input: {0}")]
    InvalidInput(&'static str),

    /// An atlas or cache entry exceeded the configured hard memory or extent cap.
    #[error(
        "GPU resource limit exceeded for {resource}: requested {requested_bytes} bytes (limit {limit_bytes} bytes)"
    )]
    ResourceLimitExceeded {
        /// Name of the bounded GPU resource.
        resource: &'static str,
        /// Requested allocation size in bytes.
        requested_bytes: usize,
        /// Hard maximum permitted in bytes.
        limit_bytes: usize,
    },

    /// A draw would refer to a missing glyph, image or overlay.
    #[error("GPU frame missing {0}")]
    IncompleteFrame(&'static str),

    /// The swapchain surface was lost and must be abandoned or recreated.
    #[error("GPU surface was lost")]
    SurfaceLost,

    /// The GPU driver reported out of memory.
    #[error("GPU reported out of memory")]
    OutOfMemory,

    /// Acquiring the next surface texture timed out.
    #[error("GPU surface acquisition timed out")]
    SurfaceTimeout,

    /// The surface configuration is outdated (for example after a resize).
    #[error("GPU surface configuration is outdated")]
    SurfaceOutdated,

    /// Any other unrecoverable surface acquisition error.
    #[error("GPU surface acquisition failed: {0}")]
    SurfaceOther(&'static str),

    /// Offscreen readback mapping failed.
    #[error("GPU readback buffer mapping failed: {0}")]
    ReadbackFailed(&'static str),
}

impl GpuError {
    /// Converts a [`wgpu::SurfaceError`] reference into a typed [`GpuError`].
    #[must_use]
    pub const fn from_surface_error(error: &wgpu::SurfaceError) -> Self {
        match error {
            wgpu::SurfaceError::Lost => Self::SurfaceLost,
            wgpu::SurfaceError::OutOfMemory => Self::OutOfMemory,
            wgpu::SurfaceError::Timeout => Self::SurfaceTimeout,
            wgpu::SurfaceError::Outdated => Self::SurfaceOutdated,
            wgpu::SurfaceError::Other => Self::SurfaceOther("generic wgpu surface error"),
        }
    }

    /// Returns `true` when the error indicates the GPU path should fall back to
    /// the CPU SHM renderer rather than retrying the same GPU surface.
    #[must_use]
    pub const fn requires_cpu_fallback(&self) -> bool {
        matches!(
            self,
            Self::InvalidSurfaceHandle(_)
                | Self::SurfaceCreation(_)
                | Self::NoHardwareAdapter
                | Self::DeviceRequest(_)
                | Self::UnsupportedSurfaceFormat
                | Self::IncompleteFrame(_)
                | Self::SurfaceLost
                | Self::OutOfMemory
                | Self::SurfaceOther(_)
        )
    }

    /// Returns `true` when the error is a transient swapchain condition that a
    /// caller may recover from by reconfiguring the surface or skipping a frame.
    #[must_use]
    pub const fn is_transient_surface_error(&self) -> bool {
        matches!(self, Self::SurfaceTimeout | Self::SurfaceOutdated)
    }
}
