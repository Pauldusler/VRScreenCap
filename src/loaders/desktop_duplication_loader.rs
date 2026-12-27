use anyhow::Context;
use wgpu::Queue;
use windows::Win32::{
    Foundation::HANDLE,
    System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
    UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
};

use crate::{
    engine::{
        formats::InternalColorFormat,
        texture::{Bound, Texture2D},
    },
    utils::external_texture::{ExternalApi, ExternalTextureInfo},
};

use super::{desktop_capture::DesktopCapture, Loader};

pub struct DesktopDuplicationLoader {
    screen_index: usize,
    capture: DesktopCapture,
    current_handle: Option<HANDLE>,
    resolution: Option<(u32, u32)>,
    invalid: bool,
}

impl Loader for DesktopDuplicationLoader {
    #[cfg_attr(feature = "profiling", profiling::function)]
    fn load(
        &mut self,
        _instance: &wgpu::Instance,
        device: &wgpu::Device,
        _queue: &Queue,
    ) -> anyhow::Result<super::TextureSource> {
        let resolution = self.capture.display_size()?;
        let (width, height) = resolution;

        let frame = self
            .capture
            .acquire()
            .with_context(|| format!("Cannot capture screen {}", self.screen_index))?;
        self.current_handle = Some(frame.handle);

        let texture = ExternalTextureInfo {
            external_api: ExternalApi::D3D11,
            width: frame.width,
            height: frame.height,
            array_size: 1u32,
            sample_count: 1u32,
            mip_levels: 1u32,
            format: InternalColorFormat::Bgra8Unorm,
            actual_handle: frame.handle.0 as usize,
        }
        .map_as_wgpu_texture(
            format!("DD Screen Capture Texture #{}", self.screen_index).as_str(),
            device,
            None,
        )
        .context("Cannot map desktop duplication output to WGPU texture")?;

        self.resolution = Some(resolution);
        self.invalid = false;
        Ok(super::TextureSource {
            texture,
            width,
            height,
            stereo_mode: None,
            capture: None,
        })
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn update(
        &mut self,
        _instance: &wgpu::Instance,
        _device: &wgpu::Device,
        _queue: &Queue,
        _texture: &Texture2D<Bound>,
    ) -> anyhow::Result<()> {
        let frame = self.capture.acquire()?;
        if self.current_handle != Some(frame.handle) {
            self.invalid = true;
        }
        Ok(())
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn is_invalid(&self) -> bool {
        self.invalid
            || self.resolution.is_none()
            || self.capture.display_size().ok() != self.resolution
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn encode_pre_pass(
        &self,
        _encoder: &mut wgpu::CommandEncoder,
        _texture: &Texture2D<Bound>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

impl DesktopDuplicationLoader {
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn new(screen_index: usize) -> anyhow::Result<Self> {
        set_process_dpi_awareness();
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }?;

        Ok(Self {
            screen_index,
            capture: DesktopCapture::new(screen_index as u32)?,
            current_handle: None,
            resolution: None,
            invalid: false,
        })
    }
}

/// Desktop duplication refuses to deliver HDR frames without it.
pub(super) fn set_process_dpi_awareness() {
    if let Err(err) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        log::error!("Failed to set process DPI awareness: {}", err);
    }
}
