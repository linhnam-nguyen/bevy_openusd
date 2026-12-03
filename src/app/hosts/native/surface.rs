//! Same-device GPU blit into a surface supplied by the qualified platform host.
//! No unsafe platform handle creation, hidden backend substitution or CPU pixels.

use super::{NativeError, NativeErrorKind};

use super::{NativeGpuContext, NativeGpuFrame, NativeGpuPresenter, NativePresentOutcome, NativeSurfaceRect, NativeViewportConfiguration};

pub struct NativeSurfacePresenter {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    config: Option<wgpu::SurfaceConfiguration>,
    blitter: Option<wgpu::util::TextureBlitter>,
    visible_rect: Option<NativeSurfaceRect>,
    recovery_required: bool,
    // The host checks real HWND/client bounds and positions/hides its visual.
    layout: Box<dyn FnMut(Option<NativeSurfaceRect>) -> Result<(), NativeError>>,
}

impl NativeSurfacePresenter {
    /// A trusted platform factory creates the actual surface using `gpu.instance`.
    /// The caller must qualify the adapter and compositor (including Vulkan
    /// interoperability if requested) before making the native mode available.
    pub fn new(surface: wgpu::Surface<'static>, gpu: &NativeGpuContext,
               layout: impl FnMut(Option<NativeSurfaceRect>) -> Result<(), NativeError> + 'static)
               -> Result<Self, NativeError> {
        if surface.get_capabilities(&gpu.adapter).formats.is_empty() {
            return Err("Native surface is incompatible with the actual Bevy adapter".into());
        }
        let mut presenter = Self { surface, device: gpu.device.wgpu_device().clone(),
            config: None, blitter: None, visible_rect: None, recovery_required: false, layout: Box::new(layout) };
        (presenter.layout)(None)?;
        Ok(presenter)
    }

    fn candidate_configuration(&self, gpu: &NativeGpuContext, rect: NativeSurfaceRect, vsync: bool) -> Result<wgpu::SurfaceConfiguration, NativeError> {
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if rect.width == 0 || rect.height == 0 || rect.width > limit || rect.height > limit {
            return Err("Native surface extent exceeds device limits".into());
        }
        let caps = self.surface.get_capabilities(&gpu.adapter);
        let mode = if vsync { wgpu::PresentMode::Fifo } else { wgpu::PresentMode::Immediate };
        if !caps.present_modes.contains(&mode) { return Err("Requested native VSync mode is unsupported".into()); }
        let mut candidate = self.surface.get_default_config(&gpu.adapter, rect.width, rect.height)
            .ok_or("No compatible native swapchain configuration")?;
        candidate.format = [wgpu::TextureFormat::Bgra8UnormSrgb, wgpu::TextureFormat::Rgba8UnormSrgb]
            .into_iter().find(|f| caps.formats.contains(f)).ok_or("No qualified sRGB native surface format")?;
        candidate.usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if !caps.usages.contains(candidate.usage) { return Err("Native surface cannot be used as a render attachment".into()); }
        candidate.present_mode = mode;
        candidate.view_formats.clear();
        if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
            candidate.alpha_mode = wgpu::CompositeAlphaMode::Opaque;
        }
        Ok(candidate)
    }

    fn configure(&mut self, gpu: &NativeGpuContext, rect: NativeSurfaceRect, vsync: bool) -> Result<(), NativeError> {
        let mode = if vsync { wgpu::PresentMode::Fifo } else { wgpu::PresentMode::Immediate };
        if self.config.as_ref().is_some_and(|c| c.width == rect.width && c.height == rect.height
            && c.present_mode == mode) {
            return Ok(());
        }
        let candidate = self.candidate_configuration(gpu, rect, vsync)?;
        // Prepare the independent GPU pipeline first. A failed candidate must
        // not discard the old blitter or mutate the current surface.
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let blitter = wgpu::util::TextureBlitter::new(&self.device, candidate.format);
        if let Some(error) = bevy::tasks::block_on(scope.pop()) {
            return Err(NativeError::caused_by(NativeErrorKind::Presentation, "Native candidate blitter failed", error));
        }
        self.hide()?;
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        self.surface.configure(&self.device, &candidate);
        if let Some(error) = bevy::tasks::block_on(scope.pop()) {
            // Surface::configure is a destructive platform transition. Do not
            // assume a previous swapchain is still valid after failure. The
            // control retains the last successful configuration for recovery.
            self.config = None;
            self.blitter = None;
            self.recovery_required = true;
            return Err(NativeError::caused_by(NativeErrorKind::Presentation, "Native surface reconfiguration failed; recreate qualified surface", error));
        }
        self.config = Some(candidate);
        self.blitter = Some(blitter);
        Ok(())
    }

}

impl NativeGpuPresenter for NativeSurfacePresenter {
    fn try_shutdown(&mut self) -> Result<bool, NativeError> {
        self.hide()?;
        match self.device.poll(wgpu::PollType::Wait {
            submission_index: None, timeout: Some(std::time::Duration::ZERO),
        }) {
            Ok(_) => Ok(true),
            Err(wgpu::PollError::Timeout) => Ok(false),
            Err(error) => Err(NativeError::caused_by(NativeErrorKind::Retirement, "Native surface retirement failed", error)),
        }
    }

    fn preflight(&self, gpu: &NativeGpuContext, config: &NativeViewportConfiguration) -> Result<(), NativeError> {
        if self.recovery_required {
            return Err(NativeError::new(NativeErrorKind::RecoveryBlocked, "Native surface recovery requires a qualified platform surface recreation"));
        }
        if gpu.device.wgpu_device() != &self.device {
            return Err(NativeError::new(NativeErrorKind::TerminalDeviceLoss, "Native GPU device changed; restart owner"));
        }
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if config.metrics.requested_width > limit || config.metrics.requested_height > limit {
            return Err("Native render target exceeds device limits".into());
        }
        if let Some(rect) = config.surface {
            self.candidate_configuration(gpu, rect, config.vsync)?;
        }
        Ok(())
    }

    fn present(&mut self, gpu: &NativeGpuContext, frame: &NativeGpuFrame,
               config: &NativeViewportConfiguration) -> Result<NativePresentOutcome, NativeError> {
        if self.recovery_required {
            return Err(NativeError::new(NativeErrorKind::RecoveryBlocked, "Native surface recovery requires a qualified platform surface recreation"));
        }
        let rect = config.surface.ok_or("Native surface hidden")?;
        if gpu.device.wgpu_device() != &self.device { return Err(NativeError::new(NativeErrorKind::TerminalDeviceLoss, "Native GPU device changed; restart owner")); }
        let size = frame.texture.size();
        if frame.target_generation != config.metrics.generation
            || size.width != config.metrics.requested_width || size.height != config.metrics.requested_height
            || size.depth_or_array_layers != 1 || frame.texture.sample_count() != 1
            || frame.texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb
            || !frame.texture.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING) {
            return Err("Native source image does not match applied render generation/format".into());
        }
        self.configure(gpu, rect, config.vsync)?;
        let frame_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.config = None;
                self.blitter = None;
                self.hide()?;
                return Err("Native surface outdated; reconfigure on next frame".into());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return Ok(NativePresentOutcome::Deferred),
            wgpu::CurrentSurfaceTexture::Lost => {
                self.recovery_required = true;
                self.config = None;
                self.blitter = None;
                return Err(NativeError::new(NativeErrorKind::RecoveryBlocked, "Native surface lost; recreate qualified platform surface"));
            },
            wgpu::CurrentSurfaceTexture::Validation => {
                self.recovery_required = true;
                return Err("Native surface acquisition validation failed; recreate qualified surface".into());
            }
        };
        let blitter = self.blitter.as_ref().ok_or("Native blitter unavailable")?;
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let source = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let target = frame_texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("Native viewport GPU blit") });
        blitter.copy(&self.device, &mut encoder, &source, &target);
        gpu.queue.submit([encoder.finish()]);
        drop(target);
        gpu.queue.present(frame_texture);
        if let Some(error) = bevy::tasks::block_on(scope.pop()) {
            self.recovery_required = true;
            return Err(NativeError::caused_by(NativeErrorKind::Presentation, "Native GPU presentation failed; recreate qualified surface", error));
        }
        if self.visible_rect != Some(rect) {
            (self.layout)(Some(rect))?;
            self.visible_rect = Some(rect);
        }
        Ok(NativePresentOutcome::Submitted)
    }

    fn hide(&mut self) -> Result<(), NativeError> {
        if self.visible_rect.is_some() {
            (self.layout)(None)?;
            self.visible_rect = None;
        }
        Ok(())
    }
}
