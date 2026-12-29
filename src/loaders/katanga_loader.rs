use std::{sync::Arc, time::Duration};

use anyhow::{bail, Context};
use ash::vk;
use wgpu::{Device, Instance, Queue};
use windows::{
    core::{s, w, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
            },
            Direct3D12::{D3D12CreateDevice, ID3D12Device, ID3D12Resource},
        },
        System::Memory::{
            MapViewOfFile, OpenFileMappingA, UnmapViewOfFile, FILE_MAP_READ,
            MEMORY_MAPPED_VIEW_ADDRESS,
        },
    },
};

use crate::{
    config::FrameSync,
    engine::{
        formats::InternalColorFormat,
        texture::{Bound, Texture2D},
    },
    frame_pacer::{FrameFeed, PacingMode},
    loaders::StereoMode,
    utils::external_texture::{ExternalApi, ExternalTextureInfo},
};

use super::{
    katanga_capture::{CaptureRing, CopyTarget, FrameSignal, KatangaCapture},
    CaptureSource, Loader, TextureSource,
};

pub struct KatangaLoaderContext {
    katanga_file_handle: Option<HANDLE>,
    katanga_file_mapping: Option<MEMORY_MAPPED_VIEW_ADDRESS>,
    current_address: usize,
    d3d11: Option<D3D11Context>,
    d3d12: Option<D3D12Context>,
    frame_sync: FrameSync,
    capture_delay: Duration,
    pacing_stats: bool,
    capture: Option<KatangaCapture>,
}

impl KatangaLoaderContext {
    fn unmap(&mut self) {
        if let Some(file_mapping) = self.katanga_file_mapping.take() {
            if let Err(err) = unsafe { UnmapViewOfFile(file_mapping) } {
                log::error!("Failed to unmap file view: {:?}", err);
            }
        }

        if let Some(katanga_handle) = self.katanga_file_handle.take() {
            if !katanga_handle.is_invalid() {
                if let Err(err) = unsafe { CloseHandle(katanga_handle) } {
                    log::error!("Failed to close file mapping: {:?}", err);
                }
            }
        }
    }

    fn map_katanga_file(&mut self) -> anyhow::Result<()> {
        if self.katanga_file_handle.is_some()
            && !self.katanga_file_handle.as_ref().unwrap().is_invalid()
            && self.katanga_file_mapping.is_some()
        {
            return Ok(());
        }

        self.unmap();

        self.katanga_file_handle = match unsafe {
            OpenFileMappingA(FILE_MAP_READ.0, false, s!("Local\\KatangaMappedFile"))
        } {
            Ok(handle) => Some(handle),
            Err(_) => {
                self.unmap();
                bail!("Cannot open file mapping!")
            }
        };
        log::trace!("Handle: {:?}", self.katanga_file_handle);

        self.katanga_file_mapping = Some(unsafe {
            MapViewOfFile(
                self.katanga_file_handle.unwrap(),
                FILE_MAP_READ,
                0,
                0,
                std::mem::size_of::<usize>(),
            )
        });

        if self.katanga_file_mapping.unwrap().Value.is_null() {
            self.unmap();
            bail!("Cannot map file view!");
        }

        Ok(())
    }
}

impl KatangaLoaderContext {
    pub fn new(frame_sync: FrameSync, capture_delay: Duration, pacing_stats: bool) -> Self {
        Self {
            d3d11: D3D11Context::new().ok(),
            d3d12: D3D12Context::new().ok(),
            katanga_file_handle: None,
            katanga_file_mapping: None,
            current_address: 0,
            frame_sync,
            capture_delay,
            pacing_stats,
            capture: None,
        }
    }

    /// Starts following the game's frame signal, if there is one.
    fn start_capture(
        &mut self,
        source: ID3D11Texture2D,
        tex_info: &ExternalTextureInfo,
        view_format: Option<InternalColorFormat>,
        device: &Device,
    ) -> anyhow::Result<Option<CaptureSource>> {
        if self.frame_sync == FrameSync::Direct && !self.pacing_stats {
            return Ok(None);
        }
        let Some(signal) = FrameSignal::open(self.pacing_stats) else {
            log::info!("The game offers no frame signal, showing the shared texture directly");
            return Ok(None);
        };

        let waits_for_gpu = signal.waits_for_gpu;
        let (mode, target, slots) = match self.frame_sync {
            FrameSync::Direct => (PacingMode::Latest, None, vec![]),
            FrameSync::Buffered => {
                let d3d11_device = &self.d3d11.as_ref().context("No D3D11 device found")?.device;
                // The time the GPU takes fluctuates more than the submissions of the game.
                let limit = if waits_for_gpu { 4 } else { 3 };
                let ring = CaptureRing::new(d3d11_device, &source, limit)?;
                let slots = ring
                    .handles
                    .iter()
                    .map(|handle| {
                        ExternalTextureInfo {
                            actual_handle: handle.0 as usize,
                            ..*tex_info
                        }
                        .map_as_wgpu_texture(
                            "Katanga Capture Slot",
                            device,
                            view_format,
                        )
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let target = CopyTarget::new(d3d11_device, source, ring)?;
                (PacingMode::Buffered { limit }, Some(target), slots)
            }
        };
        let feed = Arc::new(FrameFeed::new(mode, self.pacing_stats));
        self.capture = Some(KatangaCapture::start(
            signal,
            target,
            feed.clone(),
            self.capture_delay,
        )?);
        log::info!(
            "Following the game's frame signal, mode {:?}, frames are {}",
            mode,
            if waits_for_gpu { "drawn" } else { "submitted" }
        );
        Ok(Some(CaptureSource { feed, slots }))
    }
}

struct D3D11Context {
    device: ID3D11Device,
    _device_context: ID3D11DeviceContext,
}

impl D3D11Context {
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn new() -> anyhow::Result<Self> {
        let mut device = None;
        let mut device_context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )?
        };

        Ok(Self {
            device: device.context("Failed to create D3D11 device")?,
            _device_context: device_context.context("Failed to create D3D11 device context")?,
        })
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn open_texture(
        &self,
        handle: HANDLE,
    ) -> anyhow::Result<(ExternalTextureInfo, ID3D11Texture2D)> {
        let mut d3d11_texture: Option<ID3D11Texture2D> = None;
        unsafe { self.device.OpenSharedResource(handle, &mut d3d11_texture) }?;
        let d3d11_texture = d3d11_texture.context("Failed to open shared DX11 texture")?;
        let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { d3d11_texture.GetDesc(&mut texture_desc) };

        let format: InternalColorFormat = texture_desc.Format.try_into()?;
        log::info!("Got texture from DX11 with format {:?}", format);

        let tex_info = ExternalTextureInfo {
            external_api: ExternalApi::D3D11,
            width: texture_desc.Width,
            height: texture_desc.Height,
            array_size: texture_desc.ArraySize,
            sample_count: texture_desc.SampleDesc.Count,
            mip_levels: texture_desc.MipLevels,
            format,
            actual_handle: handle.0 as usize,
        };
        Ok((tex_info, d3d11_texture))
    }
}

struct D3D12Context {
    device: ID3D12Device,
}

impl D3D12Context {
    pub fn new() -> anyhow::Result<Self> {
        let mut d3d12_device: Option<ID3D12Device> = None;
        unsafe {
            D3D12CreateDevice(
                None,
                windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0,
                &mut d3d12_device,
            )
        }?;

        let d3d12_device = d3d12_device.context("DX12 device not initialized")?;

        Ok(Self {
            device: d3d12_device,
        })
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn get_d3d12_named_texture_info(
        &self,
        texture_name: PCWSTR,
    ) -> anyhow::Result<ExternalTextureInfo> {
        let named_handle = unsafe {
            self.device.OpenSharedHandleByName(texture_name, 0x10000000) //GENERIC_ALL
        }?;

        let mut d3d12_texture: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .OpenSharedHandle(named_handle, &mut d3d12_texture)
        }?;
        let d3d12_texture = d3d12_texture.context("Failed to open shared DX12 texture")?;

        let tex_info = unsafe { d3d12_texture.GetDesc() };

        let format: InternalColorFormat = tex_info.Format.try_into()?;
        log::info!("Got texture from DX12 with format {:?}", format);

        Ok(ExternalTextureInfo {
            external_api: ExternalApi::D3D12,
            width: tex_info.Width as u32,
            height: tex_info.Height,
            array_size: tex_info.DepthOrArraySize as u32,
            sample_count: tex_info.SampleDesc.Count,
            mip_levels: tex_info.MipLevels as u32,
            format,
            actual_handle: named_handle.0 as usize,
        })
    }
}

impl Loader for KatangaLoaderContext {
    #[cfg_attr(feature = "profiling", profiling::function)]
    fn load(
        &mut self,
        _instance: &Instance,
        device: &Device,
        _queue: &Queue,
    ) -> anyhow::Result<TextureSource> {
        self.capture = None;
        self.map_katanga_file()?;

        let address = unsafe { *(self.katanga_file_mapping.as_ref().unwrap().Value as *mut usize) };
        self.current_address = address;
        let tex_handle = self.current_address as vk::HANDLE;
        log::info!("{:#01x}", tex_handle as usize);

        let (tex_info, d3d11_texture) = self
            .d3d11
            .as_ref()
            .map(|d3d11| d3d11.open_texture(HANDLE(tex_handle as isize)))
            .unwrap_or(Err(anyhow::anyhow!("No D3D11 device found")))
            .map(|(tex_info, texture)| (tex_info, Some(texture)))
            .or_else(|_| {
                self.d3d12
                    .as_ref()
                    .map(|d3d12| d3d12.get_d3d12_named_texture_info(w!("DX12VRStream")))
                    .unwrap_or(Err(anyhow::anyhow!("No D3D12 device found")))
                    .map(|tex_info| (tex_info, None))
            })?;

        if tex_info.actual_handle != self.current_address {
            log::info!("Actual Handle: {:?}", self.katanga_file_handle);
        }

        let screen_format = tex_info.format;
        let screen_norm_format = screen_format.to_norm();
        let view_formats = if screen_norm_format != screen_format {
            Some(screen_norm_format)
        } else {
            None
        };

        let internal_texture =
            tex_info.map_as_wgpu_texture("KatangaStream", device, view_formats)?;

        let capture = d3d11_texture.and_then(|source| {
            self.start_capture(source, &tex_info, view_formats, device)
                .unwrap_or_else(|err| {
                    log::error!(
                        "Cannot capture, showing the shared texture directly: {}",
                        err
                    );
                    None
                })
        });

        Ok(TextureSource {
            texture: internal_texture,
            width: tex_info.width,
            height: tex_info.height,
            stereo_mode: Some(StereoMode::FullSbs),
            capture,
        })
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    fn is_invalid(&self) -> bool {
        if self.katanga_file_mapping.is_none()
            || self.katanga_file_handle.is_none()
            || self.katanga_file_handle.as_ref().unwrap().is_invalid()
            || self.katanga_file_mapping.as_ref().unwrap().Value.is_null()
        {
            return true;
        }

        let address = unsafe { *(self.katanga_file_mapping.as_ref().unwrap().Value as *mut usize) };
        self.current_address != address
    }

    // No update needed for Katanga
    #[cfg_attr(feature = "profiling", profiling::function)]
    fn update(
        &mut self,
        _instance: &Instance,
        _device: &Device,
        _queue: &Queue,
        _texture: &Texture2D<Bound>,
    ) -> anyhow::Result<()> {
        self.unmap();
        self.map_katanga_file()?;
        Ok(())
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

impl Drop for KatangaLoaderContext {
    #[cfg_attr(feature = "profiling", profiling::function)]
    fn drop(&mut self) {
        log::info!("Dropping KatangaLoaderContext");
        self.unmap();
    }
}
