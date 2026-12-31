//! GPU-only Windows Vulkan <-> D3D11/DXGI DirectComposition presenter.
//!
//! Qualified in S01 (`native-compositor-probe --backend vulkan`):
//! - Matches Bevy's active Vulkan physical device to the same DXGI adapter by LUID.
//! - Creates a non-topmost `IDCompositionTarget` (`topmost = false`) on the host
//!   HWND so the transparent WebView2 HTML UI composites cleanly over the GPU visual.
//! - Allocates a `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` `BGRA8` VRAM texture and
//!   imports the shared allocation into Bevy's Vulkan `wgpu::Device` via
//!   `wgpu_hal::vulkan::Device::texture_from_d3d11_shared_handle`.
//! - Keeps a bounded shared-texture pool. Each slot is reused only after its
//!   exact Vulkan submission and subsequent D3D11 copy have completed.
//! - The path includes a GPU blit and D3D11 copy; it is not end-to-end zero-copy.
//!   External-memory ownership/layout contracts still require platform verification.

use super::{NativeError, NativeErrorKind};

use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use ash::vk;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HMODULE, HWND, LUID, RPC_E_CHANGED_MODE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_WAS_STILL_DRAWING,
    DXGI_PRESENT_DO_NOT_WAIT, DXGI_SCALING_STRETCH, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIDevice, IDXGIFactory4, IDXGIResource1,
    IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{IUnknown, Interface};

use crate::diagnostics::performance::native_profile::{NativeDiagnosticMode, NativeProfile};

use super::{
    NativeGpuContext, NativeGpuFrame, NativeGpuPresenter, NativePresentOutcome, NativeSurfaceRect,
    NativeViewportConfiguration,
};

struct ComApartmentGuard {
    uninitialize_on_drop: bool,
}

impl ComApartmentGuard {
    fn initialize() -> Result<Self, NativeError> {
        // SAFETY: called once on the dedicated NativeRenderer owner thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                uninitialize_on_drop: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in another apartment model; do not
            // balance with CoUninitialize.
            Ok(Self {
                uninitialize_on_drop: false,
            })
        } else {
            Err(NativeError::new(
                NativeErrorKind::Presentation,
                format!("CoInitializeEx failed: {hr:?}"),
            ))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.uninitialize_on_drop {
            // SAFETY: balances the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct OwnedWin32Handle(HANDLE);

impl Drop for OwnedWin32Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this is an owned shared-resource or frame-latency handle;
            // it is closed exactly once, after its users are finished.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

const SHARED_TARGET_COUNT: usize = 3;
const GPU_PROGRESS_TIMEOUT: Duration = Duration::from_secs(5);
const FLUSH_VULKAN_WAIT_TIMEOUT: Duration = Duration::from_millis(16);
const FLUSH_DXGI_LATENCY_TIMEOUT: Duration = Duration::from_millis(20);
const FLUSH_DXGI_RETRY_SLEEP: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameIdentity {
    configuration: u64,
    activation: u64,
    serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackbufferPresentAction {
    None,
    CopyReadySlot {
        index: usize,
        identity: FrameIdentity,
    },
    RetryPendingBackbuffer(FrameIdentity),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SwapchainPresentReport {
    outcome: NativePresentOutcome,
    busy_retries: u64,
    nonpresent_statuses: u64,
}

fn identity_is_eligible(
    identity: FrameIdentity,
    generation: u64,
    activation: u64,
    last_consumed: u64,
) -> bool {
    identity.configuration == generation
        && identity.activation == activation
        && identity.serial > last_consumed
}

/// Resolves whether presentation should copy a newer `Ready` shared slot to
/// the swapchain backbuffer or retry `Present` on an already-copied pending
/// backbuffer frame. Frees any stale or superseded `Ready` slots and clears
/// any stale `pending_backbuffer`.
fn select_presentation_action(
    ready_slots: &mut [Option<FrameIdentity>],
    pending_backbuffer: &mut Option<FrameIdentity>,
    generation: u64,
    activation: u64,
    last_consumed: u64,
) -> (BackbufferPresentAction, u64) {
    if pending_backbuffer.is_some_and(|pending| {
        !identity_is_eligible(pending, generation, activation, last_consumed)
    }) {
        *pending_backbuffer = None;
    }

    let mut newest: Option<(usize, FrameIdentity)> = None;
    for (index, slot) in ready_slots.iter_mut().enumerate() {
        let Some(identity) = *slot else {
            continue;
        };
        if !identity_is_eligible(identity, generation, activation, last_consumed) {
            *slot = None;
        } else if newest.is_none_or(|(_, best)| identity.serial > best.serial) {
            newest = Some((index, identity));
        }
    }

    let mut obsolete_exports = 0u64;
    if let Some((newest_index, newest_identity)) = newest {
        for (index, slot) in ready_slots.iter_mut().enumerate() {
            if index != newest_index && slot.is_some() {
                *slot = None;
                obsolete_exports += 1;
            }
        }
        if pending_backbuffer.is_none_or(|pending| newest_identity.serial > pending.serial) {
            return (
                BackbufferPresentAction::CopyReadySlot {
                    index: newest_index,
                    identity: newest_identity,
                },
                obsolete_exports,
            );
        }
        // The swapchain backbuffer already holds an equal or newer frame than
        // any ready slot; drop the older ready slot so it can be recycled.
        ready_slots[newest_index] = None;
        obsolete_exports += 1;
    }

    if let Some(pending) = *pending_backbuffer {
        return (
            BackbufferPresentAction::RetryPendingBackbuffer(pending),
            obsolete_exports,
        );
    }

    (BackbufferPresentAction::None, obsolete_exports)
}

trait SwapchainPresentDriver {
    fn present_once(&mut self) -> windows::core::HRESULT;
    fn flush_d3d(&mut self);
}

struct LiveSwapchainPresentDriver<'a> {
    swapchain: &'a IDXGISwapChain1,
    d3d11_context: &'a ID3D11DeviceContext,
    profile: &'a mut NativeProfile,
    sync_interval: u32,
}

impl SwapchainPresentDriver for LiveSwapchainPresentDriver<'_> {
    fn present_once(&mut self) -> windows::core::HRESULT {
        let present_started = self.profile.start();
        // SAFETY: backbuffer references released; any copy is independently tracked.
        let result = unsafe {
            self.swapchain
                .Present(self.sync_interval, DXGI_PRESENT_DO_NOT_WAIT)
        };
        self.profile.elapsed("dxgi_present_cpu", present_started);
        result
    }

    fn flush_d3d(&mut self) {
        let flush_started = self.profile.start();
        // SAFETY: a rejected Present may not flush the completion query.
        unsafe {
            self.d3d11_context.Flush();
        }
        self.profile.elapsed("d3d_flush_cpu", flush_started);
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_swapchain_present_with_retry<D: SwapchainPresentDriver>(
    identity: FrameIdentity,
    pending_backbuffer: &mut Option<FrameIdentity>,
    frame_permit: &mut bool,
    last_consumed: &mut u64,
    recovery_required: &mut bool,
    retry_deadline: Option<Instant>,
    driver: &mut D,
) -> Result<SwapchainPresentReport, NativeError> {
    let mut flushed_once = false;
    let mut busy_retries = 0u64;
    let mut nonpresent_statuses = 0u64;

    loop {
        let result = driver.present_once();
        if result.0 == 0 {
            *pending_backbuffer = None;
            *frame_permit = false;
            *last_consumed = identity.serial;
            return Ok(SwapchainPresentReport {
                outcome: NativePresentOutcome::Submitted,
                busy_retries,
                nonpresent_statuses,
            });
        }
        if !flushed_once {
            driver.flush_d3d();
            flushed_once = true;
        }
        if result == DXGI_ERROR_WAS_STILL_DRAWING {
            *pending_backbuffer = Some(identity);
            busy_retries += 1;
        } else if let Err(error) = result.ok() {
            *pending_backbuffer = None;
            *recovery_required = true;
            return Err(NativeError::caused_by(
                NativeErrorKind::Presentation,
                "IDXGISwapChain1::Present failed",
                error,
            ));
        } else {
            // DXGI positive status codes (e.g. occluded) are not confirmed
            // presentation submissions. Retain pending backbuffer for retry.
            *pending_backbuffer = Some(identity);
            nonpresent_statuses += 1;
        }

        let Some(deadline) = retry_deadline else {
            return Ok(SwapchainPresentReport {
                outcome: NativePresentOutcome::Deferred,
                busy_retries,
                nonpresent_statuses,
            });
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(SwapchainPresentReport {
                outcome: NativePresentOutcome::Deferred,
                busy_retries,
                nonpresent_statuses,
            });
        }
        std::thread::sleep(remaining.min(FLUSH_DXGI_RETRY_SLEEP));
    }
}

// wgpu 30's scope pop closes the scope immediately. Its returned future can
// be polled later; an unresolved or failed scope never authorizes D3D access.
type ValidationResult = Pin<Box<dyn Future<Output = Option<wgpu::Error>>>>;

enum SlotState {
    Free,
    VulkanPending {
        submission: wgpu::SubmissionIndex,
        identity: FrameIdentity,
        started: Instant,
        validation: Option<ValidationResult>,
        validation_failed: bool,
        gpu_completed: bool,
    },
    Ready(FrameIdentity),
    D3dPending(Instant),
}

struct SharedTarget {
    // Drop order is critical: Vulkan view & texture before NT handle & D3D11 texture.
    view: wgpu::TextureView,
    _texture: wgpu::Texture,
    _nt_handle: OwnedWin32Handle,
    d3d11_texture: ID3D11Texture2D,
    blitter: wgpu::util::TextureBlitter,
    width: u32,
    height: u32,
    query: ID3D11Query,
    state: SlotState,
}

/// Production GPU-only Vulkan <-> DXGI DirectComposition presenter.
struct PresenterResources {
    // Drop GPU resources before DirectComposition objects and COM guard.
    shared_targets: Vec<SharedTarget>,
    pending_backbuffer: Option<FrameIdentity>,
    frame_latency: Option<OwnedWin32Handle>,
    frame_permit: bool,
    swapchain: Option<IDXGISwapChain1>,
    d3d11_context: ID3D11DeviceContext,
    d3d11_device: ID3D11Device,
    factory: IDXGIFactory4,
    gpu_visual: IDCompositionVisual,
    _root_visual: IDCompositionVisual,
    _dcomp_target: IDCompositionTarget,
    dcomp_device: IDCompositionDevice,
    device: wgpu::Device,
    hwnd: isize,
    visible_rect: Option<NativeSurfaceRect>,
    recovery_required: bool,
    serial: u64,
    last_consumed: u64,
    diagnostic_mode: NativeDiagnosticMode,
    profile: NativeProfile,
    layout_uncertain: bool,
    _com: ComApartmentGuard,
    _reservation: PresenterReservation,
}

// A quarantined presenter may retain the HWND, COM apartment and imported
// resources. Never allocate a replacement while that reservation is retained.
static PRESENTER_RESERVED: AtomicBool = AtomicBool::new(false);

struct PresenterReservation;
impl PresenterReservation {
    fn acquire() -> Result<Self, NativeError> {
        PRESENTER_RESERVED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| {
                NativeError::new(
                    NativeErrorKind::RecoveryBlocked,
                    "A Windows Native presenter is active or quarantined",
                )
            })
    }
}
impl Drop for PresenterReservation {
    fn drop(&mut self) {
        PRESENTER_RESERVED.store(false, Ordering::Release);
    }
}

/// The resource bundle is released only after checked retirement. An exceptional
/// premature Drop quarantines the bundle for the remaining process lifetime;
/// it never guesses completion or allows another presenter to replace it.
pub struct WindowsVulkanDirectCompositionPresenter {
    resources: Option<Box<PresenterResources>>,
    retirement_proven: bool,
    work_started: bool,
}

impl WindowsVulkanDirectCompositionPresenter {
    pub fn create(hwnd: isize, gpu: &NativeGpuContext) -> Result<Self, NativeError> {
        Ok(Self {
            resources: Some(Box::new(PresenterResources::create(hwnd, gpu)?)),
            retirement_proven: false,
            work_started: false,
        })
    }

    fn resources(&self) -> &PresenterResources {
        self.resources
            .as_deref()
            .expect("presenter resources exist until Drop")
    }
    fn resources_mut(&mut self) -> &mut PresenterResources {
        self.resources
            .as_deref_mut()
            .expect("presenter resources exist until Drop")
    }
    fn require_active(&self) -> Result<(), NativeError> {
        if self.retirement_proven {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "Native presenter is retired",
            ));
        }
        Ok(())
    }
}

impl Drop for WindowsVulkanDirectCompositionPresenter {
    fn drop(&mut self) {
        let Some(resources) = self.resources.take() else {
            return;
        };
        if self.retirement_proven || !self.work_started {
            // No imported work was started, or try_shutdown has explicitly
            // completed all tracked work and checked visual detachment.
            drop(resources);
        } else {
            bevy::log::error!(
                "Native presenter dropped without retirement proof; resources quarantined until process termination"
            );
            // Exceptional containment only: keep every external allocation,
            // device, visual and COM guard together. The retained reservation
            // prevents repeated allocations or a competing HWND target.
            let _ = Box::leak(resources);
        }
    }
}

impl NativeGpuPresenter for WindowsVulkanDirectCompositionPresenter {
    fn preflight(
        &self,
        gpu: &NativeGpuContext,
        config: &NativeViewportConfiguration,
    ) -> Result<(), NativeError> {
        self.require_active()?;
        self.resources().preflight(gpu, config)
    }
    fn present(
        &mut self,
        gpu: &NativeGpuContext,
        frame: &NativeGpuFrame,
        config: &NativeViewportConfiguration,
    ) -> Result<NativePresentOutcome, NativeError> {
        self.require_active()?;
        self.work_started = true;
        let result = self.resources_mut().present(gpu, frame, config);
        result.map_err(|error| self.resources().classify_operation_failure(error))
    }
    fn flush_completed(
        &mut self,
        gpu: &NativeGpuContext,
        config: &NativeViewportConfiguration,
        activation: u64,
    ) -> Result<NativePresentOutcome, NativeError> {
        self.require_active()?;
        self.work_started = true;
        let result = self
            .resources_mut()
            .flush_completed(gpu, config, activation);
        result.map_err(|error| self.resources().classify_operation_failure(error))
    }
    fn hide(&mut self) -> Result<(), NativeError> {
        if self.retirement_proven {
            return Ok(());
        }
        let result = self.resources_mut().hide();
        result.map_err(|error| self.resources().classify_operation_failure(error))
    }
    fn try_shutdown(&mut self) -> Result<bool, NativeError> {
        if self.retirement_proven {
            return Ok(true);
        }
        let result = self.resources_mut().try_shutdown();
        let retired = result.map_err(|error| self.resources().classify_operation_failure(error))?;
        self.retirement_proven = retired;
        Ok(retired)
    }
    fn try_shutdown_terminal(&mut self) -> Result<bool, NativeError> {
        if self.retirement_proven {
            return Ok(true);
        }
        let result = self.resources_mut().try_shutdown_terminal();
        if matches!(&result, Ok(true)) {
            self.retirement_proven = true;
        }
        result
    }

    fn try_recover(&mut self, gpu: &NativeGpuContext) -> Result<bool, NativeError> {
        self.require_active()?;
        let result = self.resources_mut().try_recover(gpu);
        result.map_err(|error| self.resources().classify_operation_failure(error))
    }
}

impl PresenterResources {
    /// Creates a DirectComposition visual tree behind the host HWND's child
    /// WebView2 (`topmost = false`) and prepares a Vulkan-LUID-matched D3D11
    /// device for GPU-only shared-texture presentation.
    fn create(hwnd: isize, gpu: &NativeGpuContext) -> Result<Self, NativeError> {
        let reservation = PresenterReservation::acquire()?;
        if hwnd == 0 {
            return Err("Host HWND is null".into());
        }
        let diagnostic_mode = NativeDiagnosticMode::from_environment()?;
        let profile = NativeProfile::new("presenter", diagnostic_mode);
        let wgpu_device = gpu.device.wgpu_device().clone();
        if !wgpu_device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32)
        {
            return Err("Bevy Vulkan device does not expose VULKAN_EXTERNAL_MEMORY_WIN32".into());
        }

        let com = ComApartmentGuard::initialize()?;
        let luid = query_vulkan_adapter_luid(&gpu.adapter)?;

        // SAFETY: CreateDXGIFactory2 and EnumAdapterByLuid are called with a
        // valid LUID from the live Bevy Vulkan physical device.
        let (factory, dxgi_adapter) = unsafe {
            let factory: IDXGIFactory4 =
                CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "CreateDXGIFactory2 failed",
                        e,
                    )
                })?;
            let dxgi_adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(luid).map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "EnumAdapterByLuid failed", e)
            })?;
            (factory, dxgi_adapter)
        };

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut d3d11_device = None;
        let mut d3d11_context = None;
        // SAFETY: dxgi_adapter is live; D3D_DRIVER_TYPE_UNKNOWN is required with an explicit adapter.
        unsafe {
            D3D11CreateDevice(
                &dxgi_adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d11_device),
                None,
                Some(&mut d3d11_context),
            )
            .map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "D3D11CreateDevice failed", e)
            })?;
        }
        let d3d11_device = d3d11_device.ok_or("D3D11CreateDevice returned null device")?;
        let d3d11_context = d3d11_context.ok_or("D3D11CreateDevice returned null context")?;

        let raw_hwnd = HWND(hwnd as *mut c_void);
        // SAFETY: raw_hwnd is the live Tauri main window HWND. topmost = false
        // places the DirectComposition GPU visual strictly behind WebView2's
        // transparent child HWND so HTML chrome and overlays render on top.
        let (dcomp_device, dcomp_target, root_visual, gpu_visual) = unsafe {
            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(None::<&IDXGIDevice>)
                .map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "DCompositionCreateDevice failed",
                        e,
                    )
                })?;
            let dcomp_target = dcomp_device
                .CreateTargetForHwnd(raw_hwnd, false)
                .map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "CreateTargetForHwnd(topmost=false) failed",
                        e,
                    )
                })?;
            let root_visual = dcomp_device.CreateVisual().map_err(|e| {
                NativeError::caused_by(
                    NativeErrorKind::Presentation,
                    "CreateVisual(root) failed",
                    e,
                )
            })?;
            let gpu_visual = dcomp_device.CreateVisual().map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "CreateVisual(gpu) failed", e)
            })?;
            gpu_visual.SetOffsetX2(-32768.0).map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "SetOffsetX2(hide) failed", e)
            })?;
            gpu_visual.SetOffsetY2(-32768.0).map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "SetOffsetY2(hide) failed", e)
            })?;
            root_visual
                .AddVisual(&gpu_visual, false, None::<&IDCompositionVisual>)
                .map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "AddVisual(gpu) failed",
                        e,
                    )
                })?;
            dcomp_target.SetRoot(&root_visual).map_err(|e| {
                NativeError::caused_by(NativeErrorKind::Presentation, "SetRoot failed", e)
            })?;
            dcomp_device.Commit().map_err(|e| {
                NativeError::caused_by(
                    NativeErrorKind::Presentation,
                    "DComposition Commit failed",
                    e,
                )
            })?;
            (dcomp_device, dcomp_target, root_visual, gpu_visual)
        };

        Ok(Self {
            shared_targets: Vec::new(),
            pending_backbuffer: None,
            frame_latency: None,
            frame_permit: false,
            swapchain: None,
            d3d11_context,
            d3d11_device,
            factory,
            gpu_visual,
            _root_visual: root_visual,
            _dcomp_target: dcomp_target,
            dcomp_device,
            device: wgpu_device,
            hwnd,
            visible_rect: None,
            recovery_required: false,
            serial: 0,
            last_consumed: 0,
            diagnostic_mode,
            profile,
            layout_uncertain: false,
            _com: com,
            _reservation: reservation,
        })
    }

    /// Reconfiguration is deferred rather than blocking on active shared slots.
    fn ensure_sized(&mut self, width: u32, height: u32) -> Result<bool, NativeError> {
        if self.shared_targets.len() == SHARED_TARGET_COUNT
            && self
                .shared_targets
                .iter()
                .all(|t| t.width == width && t.height == height)
        {
            return Ok(true);
        }
        self.pending_backbuffer = None;
        for slot in &mut self.shared_targets {
            if matches!(&slot.state, SlotState::Ready(_)) {
                slot.state = SlotState::Free;
            }
        }
        if self
            .shared_targets
            .iter()
            .any(|slot| !matches!(&slot.state, SlotState::Free))
        {
            return Ok(false);
        }
        let recreate_started = self.profile.start();
        // Allocate all replacement shared resources before touching the swapchain.
        let mut candidates = Vec::with_capacity(SHARED_TARGET_COUNT);
        for _ in 0..SHARED_TARGET_COUNT {
            candidates.push(self.create_shared_target(width, height)?);
            self.profile.count("shared_target_allocations", 1);
        }
        self.hide()?;
        self.recovery_required = true;
        if let Some(swapchain) = self.swapchain.as_ref() {
            // SAFETY: no backbuffer references are held and D3D11 is idle.
            unsafe {
                swapchain
                    .ResizeBuffers(
                        2,
                        width,
                        height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    )
                    .map_err(|e| {
                        self.recovery_required = true;
                        NativeError::caused_by(
                            NativeErrorKind::Presentation,
                            "IDXGISwapChain1::ResizeBuffers failed",
                            e,
                        )
                    })?;
            }
        } else {
            let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };
            // SAFETY: factory, d3d11_device, and gpu_visual are live.
            let swapchain = unsafe {
                let swapchain = self
                    .factory
                    .CreateSwapChainForComposition(&self.d3d11_device, &swap_desc, None)
                    .map_err(|e| {
                        self.recovery_required = true;
                        NativeError::caused_by(
                            NativeErrorKind::Presentation,
                            "CreateSwapChainForComposition failed",
                            e,
                        )
                    })?;
                self.gpu_visual.SetContent(&swapchain).map_err(|e| {
                    self.recovery_required = true;
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "IDCompositionVisual::SetContent failed",
                        e,
                    )
                })?;
                swapchain
            };
            // SAFETY: the live swapchain was created with the waitable flag.
            // The returned event is caller-owned (CloseHandle on teardown).
            let latency_swapchain: IDXGISwapChain2 = swapchain.cast().map_err(|e| {
                NativeError::caused_by(
                    NativeErrorKind::Presentation,
                    "IDXGISwapChain2 unavailable",
                    e,
                )
            })?;
            let handle = unsafe {
                latency_swapchain.SetMaximumFrameLatency(2).map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "SetMaximumFrameLatency failed",
                        e,
                    )
                })?;
                latency_swapchain.GetFrameLatencyWaitableObject()
            };
            if handle.is_invalid() {
                return Err("DXGI frame latency handle unavailable".into());
            }
            self.frame_latency = Some(OwnedWin32Handle(handle));
            self.frame_permit = false;
            self.swapchain = Some(swapchain);
        }

        self.shared_targets = candidates;
        self.profile.count("surface_reconfigurations", 1);
        self.profile
            .elapsed("surface_recreate_cpu", recreate_started);
        self.recovery_required = false;
        Ok(true)
    }

    fn create_shared_target(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<SharedTarget, NativeError> {
        let query_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        // SAFETY: the descriptor requests a standard completion event on our live D3D11 device.
        unsafe { self.d3d11_device.CreateQuery(&query_desc, Some(&mut query)) }.map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::Presentation,
                "CreateQuery(D3D11_QUERY_EVENT) failed",
                e,
            )
        })?;
        let query = query.ok_or("CreateQuery returned no query")?;
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let mut d3d11_texture = None;
        // SAFETY: tex_desc requests a standard BGRA8 shared NT-handle texture.
        unsafe {
            self.d3d11_device
                .CreateTexture2D(&tex_desc, None, Some(&mut d3d11_texture))
                .map_err(|e| {
                    self.recovery_required = true;
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "CreateTexture2D(SHARED_NTHANDLE) failed",
                        e,
                    )
                })?;
        }
        let d3d11_texture = d3d11_texture.ok_or("CreateTexture2D returned null shared texture")?;
        let dxgi_resource: IDXGIResource1 = d3d11_texture.cast().map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::Presentation,
                "query IDXGIResource1 failed",
                e,
            )
        })?;
        // SAFETY: d3d11_texture has D3D11_RESOURCE_MISC_SHARED_NTHANDLE.
        let raw_handle = unsafe {
            dxgi_resource
                .CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    None,
                )
                .map_err(|e| {
                    self.recovery_required = true;
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "CreateSharedHandle failed",
                        e,
                    )
                })?
        };
        if raw_handle.is_invalid() {
            self.recovery_required = true;
            return Err("CreateSharedHandle returned invalid handle".into());
        }
        let nt_handle = OwnedWin32Handle(raw_handle);

        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let hal_desc = wgpu_hal::TextureDescriptor {
            label: Some("Native Vulkan/DXGI shared composition texture"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::wgt::TextureUses::COLOR_TARGET
                | wgpu::wgt::TextureUses::COPY_DST
                | wgpu::wgt::TextureUses::COPY_SRC,
            memory_flags: wgpu_hal::MemoryFlags::empty(),
            view_formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        // SAFETY: device is Vulkan with VULKAN_EXTERNAL_MEMORY_WIN32, nt_handle
        // is a valid D3D11 shared texture handle on the same LUID-matched GPU,
        // and SharedTarget drop order frees Vulkan texture before CloseHandle.
        let hal_texture = unsafe {
            let vk_device = self
                .device
                .as_hal::<wgpu_hal::api::Vulkan>()
                .ok_or("Bevy render device is not Vulkan")?;
            vk_device
                .texture_from_d3d11_shared_handle(nt_handle.0, &hal_desc)
                .map_err(|err| {
                    self.recovery_required = true;
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "texture_from_d3d11_shared_handle failed",
                        err,
                    )
                })?
        };
        let wgpu_desc = wgpu::TextureDescriptor {
            label: Some("Native Vulkan/DXGI shared composition texture"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[wgpu::TextureFormat::Bgra8UnormSrgb],
        };
        // SAFETY: hal_texture matches wgpu_desc with initial layout UNDEFINED.
        let texture = unsafe {
            self.device
                .create_texture_from_hal::<wgpu_hal::api::Vulkan>(
                    hal_texture,
                    &wgpu_desc,
                    wgpu::wgt::TextureUses::UNINITIALIZED,
                )
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("Native Vulkan/DXGI shared sRGB render view"),
            format: Some(wgpu::TextureFormat::Bgra8UnormSrgb),
            ..Default::default()
        });
        let blitter =
            wgpu::util::TextureBlitter::new(&self.device, wgpu::TextureFormat::Bgra8UnormSrgb);
        if let Some(error) = bevy::tasks::block_on(scope.pop()) {
            self.recovery_required = true;
            return Err(NativeError::caused_by(
                NativeErrorKind::Presentation,
                "Native Vulkan/DXGI resize validation failed",
                error,
            ));
        }

        Ok(SharedTarget {
            view,
            _texture: texture,
            _nt_handle: nt_handle,
            d3d11_texture,
            blitter,
            width,
            height,
            query,
            state: SlotState::Free,
        })
    }

    /// Advance each exact submission and validation scope at most once per
    /// owner step. A ready slot has completed both, not just one of them.
    fn advance_slots(&mut self) -> Result<(), NativeError> {
        let mut validation_failure = None;
        for slot in &mut self.shared_targets {
            match &mut slot.state {
                SlotState::VulkanPending {
                    submission,
                    identity,
                    started,
                    validation,
                    validation_failed,
                    gpu_completed,
                } => {
                    if !*gpu_completed {
                        let timer = self.profile.start();
                        let result = self.device.poll(wgpu::PollType::Wait {
                            submission_index: Some(submission.clone()),
                            timeout: Some(Duration::ZERO),
                        });
                        self.profile.elapsed("vulkan_poll_cpu", timer);
                        self.profile.count("vulkan_polls", 1);
                        match result {
                            Ok(_) => {
                                *gpu_completed = true;
                                self.profile
                                    .duration("vulkan_completion_observed", started.elapsed());
                                self.profile.count("vulkan_submission_completions", 1);
                            }
                            Err(wgpu::PollError::Timeout)
                                if started.elapsed() < GPU_PROGRESS_TIMEOUT => {}
                            Err(error) => {
                                return Err(NativeError::caused_by(
                                    NativeErrorKind::Presentation,
                                    "Native Vulkan submission incomplete",
                                    error,
                                ));
                            }
                        }
                    }
                    if let Some(future) = validation.as_mut() {
                        let timer = self.profile.start();
                        let mut cx = Context::from_waker(Waker::noop());
                        let result = future.as_mut().poll(&mut cx);
                        self.profile.elapsed("validation_poll_cpu", timer);
                        match result {
                            Poll::Ready(error) => {
                                *validation = None;
                                if let Some(error) = error {
                                    *validation_failed = true;
                                    validation_failure = Some(NativeError::caused_by(
                                        NativeErrorKind::Presentation,
                                        "Native Vulkan/DXGI blit validation failed",
                                        error,
                                    ));
                                }
                            }
                            Poll::Pending if started.elapsed() < GPU_PROGRESS_TIMEOUT => {}
                            Poll::Pending => {
                                return Err("Native validation scope completion timed out".into());
                            }
                        }
                    }
                    if *gpu_completed && validation.is_none() {
                        slot.state = if *validation_failed {
                            SlotState::Free
                        } else {
                            self.profile.count("validated_exports", 1);
                            SlotState::Ready(*identity)
                        };
                    }
                }
                SlotState::D3dPending(started) => {
                    let mut finished: u32 = 0;
                    let timer = self.profile.start();
                    // SAFETY: this slot's query was ended after its D3D11 copy;
                    // GetData writes one BOOL into the supplied storage.
                    let result = unsafe {
                        self.d3d11_context.GetData(
                            &slot.query,
                            Some((&mut finished as *mut u32).cast::<c_void>()),
                            std::mem::size_of::<u32>() as u32,
                            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                        )
                    };
                    self.profile.elapsed("d3d_query_poll_cpu", timer);
                    self.profile.count("d3d_query_polls", 1);
                    match result {
                        Ok(()) if finished != 0 => {
                            self.profile
                                .duration("d3d_completion_observed", started.elapsed());
                            self.profile.count("completed_d3d_copies", 1);
                            slot.state = SlotState::Free;
                        }
                        Ok(()) if started.elapsed() < GPU_PROGRESS_TIMEOUT => {}
                        Ok(()) => return Err("Native D3D11 copy completion timed out".into()),
                        Err(error) => {
                            return Err(NativeError::caused_by(
                                NativeErrorKind::Presentation,
                                "D3D11 GetData failed",
                                error,
                            ));
                        }
                    }
                }
                SlotState::Free | SlotState::Ready(_) => {}
            }
        }
        if let Some(error) = validation_failure {
            self.recovery_required = true;
            return Err(error);
        }
        Ok(())
    }

    /// A frame-latency permit gates DXGI work, not the Bevy owner. A zero
    /// timeout is essential: a compositor stall must not stop ECS updates.
    fn presentation_permitted(&mut self) -> Result<bool, NativeError> {
        self.presentation_permitted_with_timeout_ms(0)
    }

    /// Bounded frame-latency wait used strictly by pre-update flush so an
    /// already-rendered frame can present within at most one VSync interval
    /// without blocking indefinitely.
    fn presentation_permitted_bounded(&mut self, timeout: Duration) -> Result<bool, NativeError> {
        let max_ms = FLUSH_DXGI_LATENCY_TIMEOUT.as_millis() as u32;
        let timeout_ms = u32::try_from(timeout.as_millis())
            .unwrap_or(max_ms)
            .min(max_ms);
        self.presentation_permitted_with_timeout_ms(timeout_ms)
    }

    fn presentation_permitted_with_timeout_ms(
        &mut self,
        timeout_ms: u32,
    ) -> Result<bool, NativeError> {
        if self.frame_permit {
            return Ok(true);
        }
        let handle = self
            .frame_latency
            .as_ref()
            .ok_or("DXGI frame latency handle missing")?;
        let timer = self.profile.start();
        // SAFETY: owned live DXGI event handle; steady-state calls pass 0 ms
        // and pre-update flush passes a bounded timeout <= 20 ms.
        let result = unsafe { WaitForSingleObject(handle.0, timeout_ms) };
        self.profile.elapsed("dxgi_latency_poll_cpu", timer);
        if result == WAIT_OBJECT_0 {
            self.frame_permit = true;
            Ok(true)
        } else if result == WAIT_TIMEOUT {
            self.profile.count("dxgi_latency_not_ready", 1);
            Ok(false)
        } else {
            self.recovery_required = true;
            Err(NativeError::new(
                NativeErrorKind::Presentation,
                format!("DXGI frame latency wait failed: {result:?}"),
            ))
        }
    }

    fn choose_presentation_action(
        &mut self,
        generation: u64,
        activation: u64,
    ) -> BackbufferPresentAction {
        let mut ready_slots: Vec<Option<FrameIdentity>> = self
            .shared_targets
            .iter()
            .map(|slot| match slot.state {
                SlotState::Ready(identity) => Some(identity),
                _ => None,
            })
            .collect();
        let (action, obsolete_exports) = select_presentation_action(
            &mut ready_slots,
            &mut self.pending_backbuffer,
            generation,
            activation,
            self.last_consumed,
        );
        for (slot, retained) in self.shared_targets.iter_mut().zip(ready_slots) {
            if matches!(&slot.state, SlotState::Ready(_)) && retained.is_none() {
                slot.state = SlotState::Free;
            }
        }
        if obsolete_exports > 0 {
            self.profile.count("obsolete_exports", obsolete_exports);
        }
        action
    }

    fn present_backbuffer_identity(
        &mut self,
        identity: FrameIdentity,
        rect: NativeSurfaceRect,
        vsync: bool,
        retry_deadline: Option<Instant>,
    ) -> Result<NativePresentOutcome, NativeError> {
        let swapchain = self
            .swapchain
            .as_ref()
            .ok_or("DXGI composition swapchain unavailable")?;
        let mut driver = LiveSwapchainPresentDriver {
            swapchain,
            d3d11_context: &self.d3d11_context,
            profile: &mut self.profile,
            sync_interval: if vsync { 1 } else { 0 },
        };
        let report = execute_swapchain_present_with_retry(
            identity,
            &mut self.pending_backbuffer,
            &mut self.frame_permit,
            &mut self.last_consumed,
            &mut self.recovery_required,
            retry_deadline,
            &mut driver,
        )?;

        if report.busy_retries > 0 {
            self.profile.count("dxgi_busy", report.busy_retries);
        }
        if report.nonpresent_statuses > 0 {
            self.profile
                .count("dxgi_nonpresent_status", report.nonpresent_statuses);
        }
        if report.outcome != NativePresentOutcome::Submitted {
            return Ok(report.outcome);
        }

        self.profile.count("dxgi_present_submissions", 1);
        if self.visible_rect != Some(rect) || self.layout_uncertain {
            self.layout_uncertain = true;
            // SAFETY: gpu_visual and dcomp_device are live on this owner thread.
            let layout = unsafe {
                self.gpu_visual
                    .SetOffsetX2(rect.left as f32)
                    .and_then(|_| self.gpu_visual.SetOffsetY2(rect.top as f32))
                    .and_then(|_| self.dcomp_device.Commit())
            };
            layout.map_err(|error| {
                self.recovery_required = true;
                NativeError::caused_by(
                    NativeErrorKind::Presentation,
                    "Native composition layout failed",
                    error,
                )
            })?;
            self.visible_rect = Some(rect);
            self.layout_uncertain = false;
        }
        Ok(NativePresentOutcome::Submitted)
    }

    fn present_selected_action(
        &mut self,
        action: BackbufferPresentAction,
        config: &NativeViewportConfiguration,
        retry_deadline: Option<Instant>,
    ) -> Result<NativePresentOutcome, NativeError> {
        let rect = config.surface.ok_or("Native surface hidden")?;
        match action {
            BackbufferPresentAction::None => Ok(NativePresentOutcome::Deferred),
            BackbufferPresentAction::RetryPendingBackbuffer(identity) => {
                if self.diagnostic_mode != NativeDiagnosticMode::Full {
                    self.pending_backbuffer = None;
                    return Ok(NativePresentOutcome::Deferred);
                }
                self.present_backbuffer_identity(identity, rect, config.vsync, retry_deadline)
            }
            BackbufferPresentAction::CopyReadySlot { index, identity } => {
                self.pending_backbuffer = None;
                let swapchain = self
                    .swapchain
                    .as_ref()
                    .ok_or("DXGI composition swapchain unavailable")?;
                let slot = &mut self.shared_targets[index];
                // SAFETY: the exact Vulkan blit for this slot completed. Retain the
                // shared allocation and query until D3D11 reports completion.
                let copy_started = self.profile.start();
                unsafe {
                    let back_buffer: ID3D11Texture2D = swapchain.GetBuffer(0).map_err(|e| {
                        self.recovery_required = true;
                        NativeError::caused_by(
                            NativeErrorKind::Presentation,
                            "IDXGISwapChain1::GetBuffer(0) failed",
                            e,
                        )
                    })?;
                    self.d3d11_context
                        .CopyResource(&back_buffer, &slot.d3d11_texture);
                    self.d3d11_context.End(&slot.query);
                    // Track the copy before Present, including busy and failure paths.
                    slot.state = SlotState::D3dPending(Instant::now());
                    drop(back_buffer);
                }
                self.profile.elapsed("d3d_copy_submit_cpu", copy_started);
                self.profile.count("d3d_copy_submissions", 1);
                if self.diagnostic_mode == NativeDiagnosticMode::CopyOnly {
                    let flush_started = self.profile.start();
                    // SAFETY: owner-thread context; there is no Present to flush this work.
                    unsafe {
                        self.d3d11_context.Flush();
                    }
                    self.profile.elapsed("d3d_flush_cpu", flush_started);
                    self.last_consumed = identity.serial;
                    return Ok(NativePresentOutcome::Deferred);
                }
                self.present_backbuffer_identity(identity, rect, config.vsync, retry_deadline)
            }
        }
    }
}

impl PresenterResources {
    /// A failed operation is not by itself proof of terminal loss. Check the
    /// owning D3D11 device immediately, without another Bevy update or GPU copy.
    /// Preserve the original operation error in the public error chain.
    fn classify_operation_failure(&self, error: NativeError) -> NativeError {
        if error.kind() == NativeErrorKind::TerminalDeviceLoss {
            return error;
        }
        // SAFETY: this is the live D3D11 device on its designated owner thread.
        match unsafe { self.d3d11_device.GetDeviceRemovedReason() } {
            Ok(()) => error,
            Err(removal) => NativeError::caused_by(
                NativeErrorKind::TerminalDeviceLoss,
                format!("D3D11 device removed ({removal}); shared resources retained"),
                error,
            ),
        }
    }

    fn preflight(
        &self,
        gpu: &NativeGpuContext,
        config: &NativeViewportConfiguration,
    ) -> Result<(), NativeError> {
        // SAFETY: this is the live owner-thread device. Device loss is not
        // treated as proof that any shared allocation has retired.
        unsafe { self.d3d11_device.GetDeviceRemovedReason() }.map_err(|error| {
            NativeError::caused_by(
                NativeErrorKind::TerminalDeviceLoss,
                "D3D11 device removed; owner recovery required; shared resources retained",
                error,
            )
        })?;
        if self.recovery_required {
            return Err(NativeError::new(
                NativeErrorKind::Presentation,
                "Native Vulkan/DXGI surface recovery requires host surface recreation",
            ));
        }
        if gpu.device.wgpu_device() != &self.device {
            return Err(NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                "Native GPU device changed; restart owner",
            ));
        }
        let limit = gpu.device.limits().max_texture_dimension_2d.min(8192);
        if config.metrics.requested_width == 0
            || config.metrics.requested_height == 0
            || config.metrics.requested_width > limit
            || config.metrics.requested_height > limit
        {
            return Err("Native render target exceeds device limits".into());
        }
        if let Some(rect) = config.surface {
            if rect.width == 0 || rect.height == 0 || rect.width > limit || rect.height > limit {
                return Err("Native surface extent exceeds device limits".into());
            }
        }
        Ok(())
    }

    fn present(
        &mut self,
        gpu: &NativeGpuContext,
        frame: &NativeGpuFrame,
        config: &NativeViewportConfiguration,
    ) -> Result<NativePresentOutcome, NativeError> {
        // SAFETY: this is the live owner-thread device. Device loss is not
        // treated as proof that any shared allocation has retired.
        unsafe { self.d3d11_device.GetDeviceRemovedReason() }.map_err(|error| {
            NativeError::caused_by(
                NativeErrorKind::TerminalDeviceLoss,
                "D3D11 device removed; owner recovery required; shared resources retained",
                error,
            )
        })?;
        if self.recovery_required {
            return Err(NativeError::new(
                NativeErrorKind::Presentation,
                "Native Vulkan/DXGI surface recovery requires host surface recreation",
            ));
        }
        self.profile.report_if_due();
        self.profile.count("presenter_calls", 1);
        let rect = config.surface.ok_or("Native surface hidden")?;
        if gpu.device.wgpu_device() != &self.device {
            return Err(NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                "Native GPU device changed; restart owner",
            ));
        }
        let size = frame.texture.size();
        if frame.target_generation != config.metrics.generation
            || size.width != config.metrics.requested_width
            || size.height != config.metrics.requested_height
            || size.depth_or_array_layers != 1
            || frame.texture.sample_count() != 1
            || frame.texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb
            || !frame
                .texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return Err(
                "Native source image does not match applied render generation/format".into(),
            );
        }

        if let Err(error) = self.advance_slots() {
            self.recovery_required = true;
            return Err(error);
        }
        if !self.ensure_sized(rect.width, rect.height)? {
            return Ok(NativePresentOutcome::Deferred);
        }

        // Only submit a completed frame from the current configuration and
        // activation, or retry an already-copied pending backbuffer frame if
        // no newer Ready slot supersedes it.
        let mut action =
            self.choose_presentation_action(config.metrics.generation, frame.activation_generation);
        if self.diagnostic_mode == NativeDiagnosticMode::ExportOnly {
            match action {
                BackbufferPresentAction::CopyReadySlot { index, identity } => {
                    self.shared_targets[index].state = SlotState::Free;
                    self.last_consumed = identity.serial;
                    self.pending_backbuffer = None;
                }
                BackbufferPresentAction::RetryPendingBackbuffer(_) => {
                    self.pending_backbuffer = None;
                }
                BackbufferPresentAction::None => {}
            }
            action = BackbufferPresentAction::None;
        }

        // Submit the current camera image before presentation, on Bevy's exact
        // queue. The bounded pool avoids waiting on D3D11 or Vulkan per frame.
        if let Some(slot) = self
            .shared_targets
            .iter_mut()
            .find(|t| matches!(&t.state, SlotState::Free))
        {
            self.serial = self
                .serial
                .checked_add(1)
                .ok_or("Native presentation serial exhausted")?;
            let identity = FrameIdentity {
                configuration: config.metrics.generation,
                activation: frame.activation_generation,
                serial: self.serial,
            };
            let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let encode_started = self.profile.start();
            let source = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("Native Vulkan camera to shared DXGI texture blit"),
                });
            slot.blitter
                .copy(&self.device, &mut encoder, &source, &slot.view);
            let commands = encoder.finish();
            self.profile.elapsed("export_encode_cpu", encode_started);
            let submit_started = self.profile.start();
            let submission = gpu.queue.submit([commands]);
            self.profile.elapsed("vulkan_submit_cpu", submit_started);
            self.profile.count("export_submissions", 1);
            // Track before any fallible operation. Even a failed validation
            // result must not turn a possibly issued submission into a free slot.
            // Pop now to keep the scope thread-local and balanced; resolve it
            // on a later owner step. The slot is not eligible until validated.
            let pop_started = self.profile.start();
            let validation = Box::pin(scope.pop());
            self.profile.elapsed("validation_pop_cpu", pop_started);
            slot.state = SlotState::VulkanPending {
                submission,
                identity,
                started: Instant::now(),
                validation: Some(validation),
                validation_failed: false,
                gpu_completed: false,
            };
        } else {
            self.profile.count("export_pool_saturated", 1);
        }

        if action == BackbufferPresentAction::None {
            return Ok(NativePresentOutcome::Deferred);
        }
        if self.diagnostic_mode != NativeDiagnosticMode::CopyOnly
            && !self.presentation_permitted()?
        {
            return Ok(NativePresentOutcome::Deferred);
        }
        self.present_selected_action(action, config, None)
    }

    fn flush_completed(
        &mut self,
        gpu: &NativeGpuContext,
        config: &NativeViewportConfiguration,
        activation: u64,
    ) -> Result<NativePresentOutcome, NativeError> {
        // SAFETY: this is the live owner-thread device. Device loss is not
        // treated as proof that any shared allocation has retired.
        unsafe { self.d3d11_device.GetDeviceRemovedReason() }.map_err(|error| {
            NativeError::caused_by(
                NativeErrorKind::TerminalDeviceLoss,
                "D3D11 device removed; owner recovery required; shared resources retained",
                error,
            )
        })?;
        if self.recovery_required {
            return Err(NativeError::new(
                NativeErrorKind::Presentation,
                "Native Vulkan/DXGI surface recovery requires host surface recreation",
            ));
        }
        let Some(rect) = config.surface else {
            return Ok(NativePresentOutcome::Deferred);
        };
        if gpu.device.wgpu_device() != &self.device {
            return Err(NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                "Native GPU device changed; restart owner",
            ));
        }
        if let Err(error) = self.advance_slots() {
            self.recovery_required = true;
            return Err(error);
        }
        if !self.ensure_sized(rect.width, rect.height)? {
            return Ok(NativePresentOutcome::Deferred);
        }

        let mut action = self.choose_presentation_action(config.metrics.generation, activation);
        if matches!(
            action,
            BackbufferPresentAction::None | BackbufferPresentAction::RetryPendingBackbuffer(_)
        ) {
            let min_serial = match action {
                BackbufferPresentAction::RetryPendingBackbuffer(identity) => {
                    identity.serial.max(self.last_consumed)
                }
                _ => self.last_consumed,
            };
            let pending_submission = self
                .shared_targets
                .iter()
                .filter_map(|slot| match &slot.state {
                    SlotState::VulkanPending {
                        submission,
                        identity,
                        gpu_completed,
                        ..
                    } if !gpu_completed
                        && identity.configuration == config.metrics.generation
                        && identity.activation == activation
                        && identity.serial > min_serial =>
                    {
                        Some((identity.serial, submission.clone()))
                    }
                    _ => None,
                })
                .max_by_key(|(serial, _)| *serial)
                .map(|(_, submission)| submission);

            if let Some(submission) = pending_submission {
                match self.device.poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(FLUSH_VULKAN_WAIT_TIMEOUT),
                }) {
                    Ok(_) | Err(wgpu::PollError::Timeout) => {}
                    Err(error) => {
                        self.recovery_required = true;
                        return Err(NativeError::caused_by(
                            NativeErrorKind::Presentation,
                            "Native Vulkan flush poll failed",
                            error,
                        ));
                    }
                }
                if let Err(error) = self.advance_slots() {
                    self.recovery_required = true;
                    return Err(error);
                }
                action = self.choose_presentation_action(config.metrics.generation, activation);
            }
        }

        if action == BackbufferPresentAction::None
            || self.diagnostic_mode != NativeDiagnosticMode::Full
        {
            return Ok(NativePresentOutcome::Deferred);
        }
        let deadline = Instant::now() + FLUSH_DXGI_LATENCY_TIMEOUT;
        if !self
            .presentation_permitted_bounded(deadline.saturating_duration_since(Instant::now()))?
        {
            return Ok(NativePresentOutcome::Deferred);
        }
        self.present_selected_action(action, config, Some(deadline))
    }

    fn try_shutdown(&mut self) -> Result<bool, NativeError> {
        self.hide()?;
        self.advance_slots()?;
        for slot in &mut self.shared_targets {
            if matches!(&slot.state, SlotState::Ready(_)) {
                slot.state = SlotState::Free;
            }
        }
        if self
            .shared_targets
            .iter()
            .any(|slot| !matches!(&slot.state, SlotState::Free))
        {
            return Ok(false);
        }
        // SAFETY: all shared-slot GPU work has completed; detach visual on owner thread.
        unsafe {
            self.gpu_visual
                .SetContent(None::<&IUnknown>)
                .and_then(|_| self.dcomp_device.Commit())
        }
        .map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::Retirement,
                "Native composition detach failed",
                e,
            )
        })?;
        self.shared_targets.clear();
        self.pending_backbuffer = None;
        self.frame_latency = None;
        self.frame_permit = false;
        self.swapchain = None;
        Ok(true)
    }

    /// Terminal loss does not qualify retirement of cross-API imported memory.
    /// Keep the complete resource bundle and reservation until the pinned
    /// Vulkan/wgpu, D3D11 and DirectComposition release contract is established.
    fn try_shutdown_terminal(&mut self) -> Result<bool, NativeError> {
        Err(NativeError::new(
            NativeErrorKind::RecoveryBlocked,
            "Terminal external-resource retirement is unqualified; owner and GPU resources retained",
        ))
    }

    fn try_recover(&mut self, gpu: &NativeGpuContext) -> Result<bool, NativeError> {
        if !self.recovery_required {
            return Ok(false);
        }
        if gpu.device.wgpu_device() != &self.device {
            return Err(NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                "Bevy Vulkan device changed; full owner restart required",
            ));
        }
        // SAFETY: this is the live D3D11 device created on the owning thread.
        // A removed device does not, by itself, prove retirement of an imported
        // external allocation or permit replacement of the existing HWND target.
        unsafe { self.d3d11_device.GetDeviceRemovedReason() }.map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::TerminalDeviceLoss,
                "D3D11 device removed; owner recovery required; shared resources retained",
                e,
            )
        })?;
        self.hide()?;
        self.advance_slots()?;
        for slot in &mut self.shared_targets {
            if matches!(&slot.state, SlotState::Ready(_)) {
                slot.state = SlotState::Free;
            }
        }
        if self
            .shared_targets
            .iter()
            .any(|slot| !matches!(&slot.state, SlotState::Free))
        {
            return Ok(false);
        }
        self.layout_uncertain = true;
        // SAFETY: all tracked export/copy work completed, visual and device are
        // owned by this thread, and the original HWND target remains owned.
        // Do not release the swapchain or clear uncertainty if either call fails.
        unsafe {
            self.gpu_visual
                .SetContent(None::<&IUnknown>)
                .and_then(|_| self.dcomp_device.Commit())
        }
        .map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::Presentation,
                "Native recovery composition detach failed",
                e,
            )
        })?;
        self.shared_targets.clear();
        self.pending_backbuffer = None;
        self.frame_latency = None;
        self.frame_permit = false;
        self.swapchain = None;
        self.visible_rect = None;
        self.layout_uncertain = false;
        // The next normal preflight/present rebuilds the surface on the same
        // qualified device and target. Removed-device replacement is fail-closed.
        self.recovery_required = false;
        self.profile.count("surface_recoveries", 1);
        Ok(true)
    }

    fn hide(&mut self) -> Result<(), NativeError> {
        self.pending_backbuffer = None;
        if self.visible_rect.is_some() || self.layout_uncertain {
            self.layout_uncertain = true;
            // SAFETY: move gpu_visual offscreen and commit so no stale frame lingers.
            unsafe {
                self.gpu_visual.SetOffsetX2(-32768.0).map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "SetOffsetX2(hide) failed",
                        e,
                    )
                })?;
                self.gpu_visual.SetOffsetY2(-32768.0).map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "SetOffsetY2(hide) failed",
                        e,
                    )
                })?;
                self.dcomp_device.Commit().map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::Presentation,
                        "DComposition Commit(hide) failed",
                        e,
                    )
                })?;
            }
            self.visible_rect = None;
            self.layout_uncertain = false;
        }
        Ok(())
    }
}

fn query_vulkan_adapter_luid(adapter: &wgpu::Adapter) -> Result<LUID, NativeError> {
    // SAFETY: adapter is the live Bevy Vulkan adapter.
    let vk_adapter = unsafe { adapter.as_hal::<wgpu_hal::api::Vulkan>() }
        .ok_or("Bevy render adapter is not Vulkan")?;
    let mut id_props = vk::PhysicalDeviceIDProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
    // SAFETY: Vulkan 1.1+ get_physical_device_properties2 writes into props2.
    unsafe {
        vk_adapter
            .shared_instance()
            .raw_instance()
            .get_physical_device_properties2(vk_adapter.raw_physical_device(), &mut props2);
    }
    if id_props.device_luid_valid != vk::TRUE {
        return Err("Vulkan physical device does not report a valid Windows LUID".into());
    }
    let low = u32::from_le_bytes(
        id_props.device_luid[0..4]
            .try_into()
            .expect("4-byte LUID low part"),
    );
    let high = i32::from_le_bytes(
        id_props.device_luid[4..8]
            .try_into()
            .expect("4-byte LUID high part"),
    );
    Ok(LUID {
        LowPart: low,
        HighPart: high,
    })
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_vulkan_presentation_tests.rs"]
mod tests;
