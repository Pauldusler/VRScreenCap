use std::{sync::Arc, time::Duration};

use anyhow::{anyhow, bail, Context};
use ash::vk::{self, ImageCreateInfo};
use wgpu::{Device, Instance, TextureFormat};
use wgpu_hal::{api::Vulkan, MemoryFlags, TextureDescriptor, TextureUses};
use windows::{
    core::s,
    core::w,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11Texture2D, D3D11_CREATE_DEVICE_FLAG,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
            },
            Direct3D12::{D3D12CreateDevice, ID3D12Device, ID3D12Resource},
        },
        System::Memory::{
            MapViewOfFile, OpenFileMappingA, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
            MEMORYMAPPEDVIEW_HANDLE,
        },
    },
};

use crate::{
    config::FrameSync,
    conversions::{map_texture_format, unmap_texture_format, vulkan_image_to_texture},
    engine::texture::{Texture2D, Unbound},
    frame_pacer::{FrameFeed, PacingMode},
};

use super::{
    katanga_capture::{CaptureRing, CopyTarget, FrameReadyEvent, KatangaCapture},
    CaptureSource, Loader, TextureSource,
};

pub struct KatangaLoaderContext {
    katanga_file_handle: HANDLE,
    katanga_file_mapping: MEMORYMAPPEDVIEW_HANDLE,
    current_address: usize,
    frame_sync: FrameSync,
    capture_delay: Duration,
    pacing_stats: bool,
    d3d11_device: Option<ID3D11Device>,
    capture: Option<KatangaCapture>,
}

impl KatangaLoaderContext {
    pub fn new(frame_sync: FrameSync, capture_delay: Duration, pacing_stats: bool) -> Self {
        Self {
            katanga_file_handle: HANDLE::default(),
            katanga_file_mapping: MEMORYMAPPEDVIEW_HANDLE::default(),
            current_address: 0,
            frame_sync,
            capture_delay,
            pacing_stats,
            d3d11_device: None,
            capture: None,
        }
    }

    /// Reads the handle the game currently publishes, 0 while it has none.
    fn read_address(&self) -> usize {
        unsafe { (self.katanga_file_mapping.0 as *const usize).read_volatile() }
    }

    fn map_file(&mut self) -> anyhow::Result<()> {
        if self.katanga_file_handle.is_invalid() {
            self.katanga_file_handle = unsafe {
                OpenFileMappingA(FILE_MAP_ALL_ACCESS.0, false, s!("Local\\KatangaMappedFile"))?
            };
            log::info!("Handle: {:?}", self.katanga_file_handle);
        }
        if self.katanga_file_mapping.is_invalid() {
            self.katanga_file_mapping = unsafe {
                MapViewOfFile(
                    self.katanga_file_handle,
                    FILE_MAP_ALL_ACCESS,
                    0,
                    0,
                    std::mem::size_of::<usize>(),
                )?
            };
        }
        Ok(())
    }

    fn open_d3d11_texture(
        &mut self,
        handle: HANDLE,
    ) -> anyhow::Result<(ID3D11Device, ID3D11Texture2D)> {
        if handle.is_invalid() {
            bail!("No texture published yet");
        }
        // Kept between loads: creating a device takes several headset frames.
        let device = match self.d3d11_device.take() {
            Some(device) => device,
            None => create_d3d11_device()?,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { device.OpenSharedResource(handle, &mut texture) }?;
        let texture = texture.context("Failed to open shared DX11 texture")?;
        self.d3d11_device = Some(device.clone());
        Ok((device, texture))
    }

    /// Starts following the game's frame signal, if there is one.
    fn start_capture(
        &mut self,
        d3d11_device: &ID3D11Device,
        source: ID3D11Texture2D,
        tex_info: &ExternalTextureInfo,
        device: &Device,
    ) -> anyhow::Result<Option<CaptureSource>> {
        if self.frame_sync == FrameSync::Direct && !self.pacing_stats {
            return Ok(None);
        }
        let Some(frame_ready) = FrameReadyEvent::open() else {
            log::info!("The game offers no frame signal, showing the shared texture directly");
            return Ok(None);
        };

        let (mode, target, slots) = match self.frame_sync {
            FrameSync::Direct => (PacingMode::Latest, None, vec![]),
            FrameSync::Buffered => {
                let ring = CaptureRing::new(d3d11_device, &source)?;
                let slots = ring
                    .handles
                    .iter()
                    .map(|handle| {
                        let slot_info = ExternalTextureInfo {
                            actual_handle: handle.0 as usize,
                            ..*tex_info
                        };
                        import_texture(device, &slot_info, "Katanga Capture Slot")
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let target = CopyTarget::new(d3d11_device, source, ring)?;
                (PacingMode::Buffered, Some(target), slots)
            }
        };
        let feed = Arc::new(FrameFeed::new(mode, self.pacing_stats));
        self.capture = Some(KatangaCapture::start(
            frame_ready,
            target,
            feed.clone(),
            self.capture_delay,
        )?);
        log::info!("Following the game's frame signal, mode {:?}", mode);
        Ok(Some(CaptureSource { feed, slots }))
    }
}

impl Loader for KatangaLoaderContext {
    fn load(&mut self, _instance: &Instance, device: &Device) -> anyhow::Result<TextureSource> {
        self.capture = None;
        self.map_file()?;

        let address = self.read_address();
        self.current_address = address;
        log::info!("{:#01x}", address);

        let (tex_info, d3d11) = match self.open_d3d11_texture(HANDLE(address as isize)) {
            Ok((d3d11_device, texture)) => (
                get_d3d11_texture_info(&texture, address),
                Some((d3d11_device, texture)),
            ),
            Err(err) => {
                log::warn!("Not a D3D11Texture {}", err);
                let tex_info = get_d3d12_texture_info().map_err(|err| {
                    log::warn!("Not a D3D12Texture {}", err);
                    err
                })?;
                (tex_info, None)
            }
        };

        if tex_info.actual_handle != address {
            log::info!("Actual Handle: {:#01x}", tex_info.actual_handle);
        }
        log::info!("Mapped DXGI format to {:?}", tex_info.format);

        let texture = import_texture(device, &tex_info, "KatangaStream")?;
        let capture = d3d11.and_then(|(d3d11_device, source)| {
            self.start_capture(&d3d11_device, source, &tex_info, device)
                .unwrap_or_else(|err| {
                    log::error!(
                        "Cannot capture, showing the shared texture directly: {}",
                        err
                    );
                    None
                })
        });

        Ok(TextureSource {
            texture,
            width: tex_info.width,
            height: tex_info.height,
            stereo_mode: crate::loaders::StereoMode::FullSbs,
            capture,
        })
    }

    fn is_invalid(&self) -> bool {
        self.current_address != self.read_address()
    }
}

/// Frees an imported image together with its memory.
struct ImportedImage {
    device: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
}

impl Drop for ImportedImage {
    fn drop(&mut self) {
        // Null handles are ignored by both calls.
        unsafe {
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// Makes a texture shared by D3D available to wgpu.
fn import_texture(
    device: &Device,
    tex_info: &ExternalTextureInfo,
    label: &str,
) -> anyhow::Result<Texture2D<Unbound>> {
    let vk_format = map_texture_format(tex_info.format);
    let handle_type = match tex_info.external_api {
        ExternalApi::D3D11 => vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE_KMT_KHR,
        ExternalApi::D3D12 => vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE_KHR,
    };

    let imported: Option<anyhow::Result<ImportedImage>> = unsafe {
        device.as_hal::<Vulkan, _, _>(|device| {
            device.map(|device| {
                let raw_device = device.raw_device();
                let mut imported = ImportedImage {
                    device: raw_device.clone(),
                    image: vk::Image::null(),
                    memory: vk::DeviceMemory::null(),
                };

                let mut import_memory_info = vk::ImportMemoryWin32HandleInfoKHR::builder()
                    .handle_type(handle_type)
                    .handle(tex_info.actual_handle as vk::HANDLE);

                let allocate_info = vk::MemoryAllocateInfo::builder()
                    .push_next(&mut import_memory_info)
                    .memory_type_index(0);

                imported.memory = raw_device.allocate_memory(&allocate_info, None)?;

                let mut ext_create_info =
                    vk::ExternalMemoryImageCreateInfo::builder().handle_types(handle_type);

                let image_create_info = ImageCreateInfo::builder()
                    .push_next(&mut ext_create_info)
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk_format)
                    .extent(vk::Extent3D {
                        width: tex_info.width,
                        height: tex_info.height,
                        depth: tex_info.array_size,
                    })
                    .mip_levels(tex_info.mip_levels)
                    .array_layers(tex_info.array_size)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
                    .sharing_mode(vk::SharingMode::CONCURRENT);

                imported.image = raw_device.create_image(&image_create_info, None)?;
                raw_device.bind_image_memory(imported.image, imported.memory, 0)?;

                Ok(imported)
            })
        })
    };
    let imported = imported
        .ok_or_else(|| anyhow!("Not running on Vulkan"))?
        .context("Cannot open shared texture")?;

    let size = wgpu::Extent3d {
        width: tex_info.width,
        height: tex_info.height,
        depth_or_array_layers: tex_info.array_size,
    };
    let texture = vulkan_image_to_texture(
        device,
        imported.image,
        wgpu::TextureDescriptor {
            label: label.into(),
            size,
            mip_level_count: tex_info.mip_levels,
            sample_count: tex_info.sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: tex_info.format,
            view_formats: &[],
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        },
        TextureDescriptor {
            label: label.into(),
            size,
            mip_level_count: tex_info.mip_levels,
            sample_count: tex_info.sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: tex_info.format,
            view_formats: vec![],
            usage: TextureUses::RESOURCE | TextureUses::COPY_SRC,
            memory_flags: MemoryFlags::empty(),
        },
        Some(Box::new(imported)),
    );
    Ok(Texture2D::<Unbound>::from_wgpu(device, texture))
}

impl Drop for KatangaLoaderContext {
    fn drop(&mut self) {
        log::info!("Dropping KatangaLoaderContext");

        if !self.katanga_file_mapping.is_invalid()
            && unsafe { bool::from(UnmapViewOfFile(self.katanga_file_mapping)) }
        {
            log::info!("Unmapped file!");
        }

        if !self.katanga_file_handle.is_invalid()
            && unsafe { bool::from(CloseHandle(self.katanga_file_handle)) }
        {
            log::info!("Closed handle!");
        }
    }
}

struct ExternalTextureInfo {
    external_api: ExternalApi,
    width: u32,
    height: u32,
    array_size: u32,
    sample_count: u32,
    mip_levels: u32,
    format: TextureFormat,
    actual_handle: usize,
}

#[derive(Clone, Copy)]
enum ExternalApi {
    D3D11,
    D3D12,
}

fn create_d3d11_device() -> anyhow::Result<ID3D11Device> {
    let mut device = None;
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
            None,
        )?
    };
    device.context("DX11 device not initialized")
}

fn get_d3d11_texture_info(texture: &ID3D11Texture2D, handle: usize) -> ExternalTextureInfo {
    let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut texture_desc) };

    log::info!(
        "Got texture from DX11 with format {:?}",
        texture_desc.Format
    );

    ExternalTextureInfo {
        external_api: ExternalApi::D3D11,
        width: texture_desc.Width,
        height: texture_desc.Height,
        array_size: texture_desc.ArraySize,
        sample_count: texture_desc.SampleDesc.Count,
        mip_levels: texture_desc.MipLevels,
        format: unmap_texture_format(texture_desc.Format),
        actual_handle: handle,
    }
}

fn get_d3d12_texture_info() -> anyhow::Result<ExternalTextureInfo> {
    let mut d3d12_device: Option<ID3D12Device> = None;
    unsafe {
        D3D12CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0,
            &mut d3d12_device,
        )
    }?;

    let d3d12_device = d3d12_device
        .as_ref()
        .context("DX12 device not initialized")?;

    let named_handle = unsafe {
        d3d12_device.OpenSharedHandleByName(w!("DX12VRStream"), 0x10000000) //GENERIC_ALL
    }?;

    let mut d3d12_texture: Option<ID3D12Resource> = None;
    unsafe { d3d12_device.OpenSharedHandle(named_handle, &mut d3d12_texture) }?;
    let d3d12_texture = d3d12_texture.context("Failed to open shared DX12 texture")?;

    let tex_info = unsafe { d3d12_texture.GetDesc() };

    log::info!("Got texture from DX12 with format {:?}", tex_info.Format);

    Ok(ExternalTextureInfo {
        external_api: ExternalApi::D3D12,
        width: tex_info.Width as u32,
        height: tex_info.Height,
        array_size: tex_info.DepthOrArraySize as u32,
        sample_count: tex_info.SampleDesc.Count,
        mip_levels: tex_info.MipLevels as u32,
        format: unmap_texture_format(tex_info.Format),
        actual_handle: named_handle.0 as usize,
    })
}
