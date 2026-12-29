//! Hardware adapter probing, software rasterizer rejection, and minimal sync
//! future polling for `wgpu` device creation.

use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use crate::error::GpuError;

/// Backends probed by the optional GPU renderer (`Vulkan` and `GLES`).
pub const SUPPORTED_BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN.union(wgpu::Backends::GL);

/// Known software rasterizer tokens rejected regardless of reported [`wgpu::DeviceType`].
const SOFTWARE_ADAPTER_MARKERS: &[&str] = &[
    "llvmpipe",
    "lavapipe",
    "swiftshader",
    "softpipe",
    "swrast",
    "microsoft basic render",
    "d3d12 warp",
    "software rasterizer",
];

/// Owned summary of a selected `wgpu` adapter for diagnostics and telemetry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterSummary {
    /// Human-readable adapter name reported by the driver.
    pub name: String,
    /// Driver name reported by `wgpu`.
    pub driver: String,
    /// Additional driver version / details.
    pub driver_info: String,
    /// Hardware classification reported by the driver.
    pub device_type: wgpu::DeviceType,
    /// Graphics API backend (`Vulkan` or `Gl`).
    pub backend: wgpu::Backend,
}

impl From<wgpu::AdapterInfo> for AdapterSummary {
    fn from(info: wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name,
            driver: info.driver,
            driver_info: info.driver_info,
            device_type: info.device_type,
            backend: info.backend,
        }
    }
}

/// Returns `true` if the adapter metadata identifies a software rasterizer.
///
/// Explicitly rejects [`wgpu::DeviceType::Cpu`] as well as known software
/// drivers (`llvmpipe`, `lavapipe`, `swiftshader`, `softpipe`, `swrast`, etc.)
/// even if a driver misreports its `DeviceType`.
#[must_use]
pub fn is_software_adapter(summary: &AdapterSummary) -> bool {
    if summary.device_type == wgpu::DeviceType::Cpu {
        return true;
    }
    let name = summary.name.to_ascii_lowercase();
    let driver = summary.driver.to_ascii_lowercase();
    let driver_info = summary.driver_info.to_ascii_lowercase();
    SOFTWARE_ADAPTER_MARKERS.iter().any(|marker| {
        name.contains(marker) || driver.contains(marker) || driver_info.contains(marker)
    })
}

/// Returns `true` if the adapter is an acceptable hardware GPU on Vulkan or GLES.
#[must_use]
pub fn is_hardware_adapter(summary: &AdapterSummary) -> bool {
    matches!(summary.backend, wgpu::Backend::Vulkan | wgpu::Backend::Gl)
        && !is_software_adapter(summary)
}

/// Computes a selection preference score for an adapter, returning `None` if it
/// must be rejected (software rasterizer or unsupported backend).
///
/// Preference order:
/// 1. Vulkan over GLES.
/// 2. Integrated GPU slightly over Discrete GPU (avoids waking a dGPU on hybrid
///    laptops for a terminal emulator), both over Virtual/Other hardware GPUs.
#[must_use]
pub fn hardware_adapter_rank(summary: &AdapterSummary) -> Option<u32> {
    if !is_hardware_adapter(summary) {
        return None;
    }
    let backend_score = match summary.backend {
        wgpu::Backend::Vulkan => 100,
        wgpu::Backend::Gl => 50,
        _ => return None,
    };
    let device_score = match summary.device_type {
        wgpu::DeviceType::IntegratedGpu => 40,
        wgpu::DeviceType::DiscreteGpu => 35,
        wgpu::DeviceType::VirtualGpu => 20,
        wgpu::DeviceType::Other => 10,
        wgpu::DeviceType::Cpu => return None,
    };
    Some(backend_score + device_score)
}

/// Selects the highest-ranked surface-compatible hardware adapter from a slice
/// of `(summary, surface_supported)` candidates.
#[must_use]
pub fn select_best_hardware_index(candidates: &[(AdapterSummary, bool)]) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter_map(|(index, (summary, supported))| {
            if !supported {
                return None;
            }
            hardware_adapter_rank(summary).map(|rank| (index, rank))
        })
        .max_by_key(|&(_, rank)| rank)
        .map(|(index, _)| index)
}

/// Creates a `wgpu::Instance` configured for Splinterm's supported backends.
#[must_use]
pub(crate) fn create_instance() -> wgpu::Instance {
    wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: SUPPORTED_BACKENDS,
        ..Default::default()
    })
}

/// Enumerates Vulkan/GLES adapters on `instance` and returns the highest-ranked
/// hardware adapter compatible with `surface` (when provided).
///
/// # Errors
/// Returns [`GpuError::NoHardwareAdapter`] if only software adapters exist or
/// no hardware adapter supports the supplied surface.
pub(crate) fn select_hardware_adapter(
    instance: &wgpu::Instance,
    surface: Option<&wgpu::Surface<'_>>,
) -> Result<(wgpu::Adapter, AdapterSummary), GpuError> {
    let mut adapters = instance.enumerate_adapters(SUPPORTED_BACKENDS);
    let candidates: Vec<(AdapterSummary, bool)> = adapters
        .iter()
        .map(|adapter| {
            let summary = AdapterSummary::from(adapter.get_info());
            let supported = surface.is_none_or(|surface| adapter.is_surface_supported(surface));
            (summary, supported)
        })
        .collect();

    let best_index = select_best_hardware_index(&candidates).ok_or(GpuError::NoHardwareAdapter)?;
    let summary = candidates[best_index].0.clone();
    let adapter = adapters.swap_remove(best_index);
    Ok((adapter, summary))
}

/// Probes whether a hardware Vulkan/GLES GPU adapter is available on this host
/// without creating a Wayland surface.
///
/// # Errors
/// Returns [`GpuError::NoHardwareAdapter`] when no hardware GPU is found (or
/// only software adapters such as `llvmpipe`/`lavapipe` exist).
pub fn probe_hardware_adapter() -> Result<AdapterSummary, GpuError> {
    let instance = create_instance();
    let (_adapter, summary) = select_hardware_adapter(&instance, None)?;
    Ok(summary)
}

struct ThreadWaker {
    thread: Thread,
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.thread.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.thread.unpark();
    }
}

/// Polls a `wgpu` initialization future synchronously without pulling in an
/// async runtime dependency.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker {
        thread: thread::current(),
    }));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}
