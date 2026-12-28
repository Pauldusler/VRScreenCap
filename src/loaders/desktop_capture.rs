//! Captures a monitor, including the mouse cursor, into a shareable BGRA8 texture.
//!
//! HDR desktops arrive as RGBA16F and are converted to SDR here: GDI can only
//! draw the cursor on BGRA8, and the rest of the application expects SDR.

use std::{
    collections::VecDeque,
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context};
use windows::{
    core::{s, ComInterface, PCSTR, PCWSTR},
    Win32::{
        Devices::Display::{
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO,
            DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
        },
        Foundation::{BOOL, E_ACCESSDENIED, HANDLE},
        Graphics::{
            Direct3D::{
                Fxc::D3DCompile, ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            },
            Direct3D11::{
                D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
                ID3D11PixelShader, ID3D11Query, ID3D11Texture2D, ID3D11VertexShader,
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BUFFER_DESC,
                D3D11_CREATE_DEVICE_FLAG, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
                D3D11_RESOURCE_MISC_FLAG, D3D11_RESOURCE_MISC_GDI_COMPATIBLE, D3D11_SDK_VERSION,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory2, IDXGIAdapter1, IDXGIFactory6, IDXGIOutput6,
                IDXGIOutputDuplication, IDXGIResource, IDXGISurface1, DXGI_ERROR_ACCESS_DENIED,
                DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC1,
            },
            Gdi::{
                DeleteObject, EnumDisplaySettingsW, DEVMODEW, DMDO_270, DMDO_90,
                ENUM_CURRENT_SETTINGS,
            },
        },
        System::StationsAndDesktops::{
            CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_READ_CONTROL,
            DF_ALLOWOTHERACCOUNTHOOK,
        },
        UI::WindowsAndMessaging::{
            DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HCURSOR,
            ICONINFO,
        },
    },
};

use crate::frame_pacer::{FrameFeed, PacingMode, SlotLease, SlotPool};

/// How long to wait for the very first desktop frame.
const FIRST_FRAME_TIMEOUT_MS: u32 = 100;
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the render loop may wait for the GPU to finish a picture.
const FINISH_TIMEOUT: Duration = Duration::from_millis(1);
/// One shown, one still read by the GPU, one waiting, one being written.
const SLOT_COUNT: usize = 4;
/// Pause between attempts to get a lost duplication back.
const RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// The user can move the brightness slider at any time, without any signal to us.
const WHITE_LEVEL_INTERVAL: Duration = Duration::from_secs(1);
/// 200 nits, for when Windows does not tell.
const DEFAULT_SDR_WHITE: f32 = 2.5;

pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput6,
    duplication: Option<IDXGIOutputDuplication>,
    last_attempt: Instant,
    /// No picture taken from the current duplication yet.
    fresh: bool,
    picture: Option<Picture>,
    generation: u64,
    converter: Option<HdrConverter>,
    cursor: Option<Cursor>,
}

/// The desktop as BGRA8. Slots are never written while they are shown or waiting
/// to be shown.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub feed: Arc<FrameFeed>,
    /// The desktop without the cursor.
    clean: ID3D11Texture2D,
    /// The desktop with the cursor, shared with Vulkan.
    slots: Vec<ID3D11Texture2D>,
    pool: SlotPool,
    /// Slots the GPU is still drawing into.
    pending: VecDeque<(ID3D11Query, Arc<SlotLease>)>,
    /// The newest slot does not show the current desktop yet.
    changed: bool,
    drawn_cursor: Option<Option<VisibleCursor>>,
    published: bool,
}

impl Picture {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> anyhow::Result<Self> {
        Ok(Self {
            width,
            height,
            feed: Arc::new(FrameFeed::new(PacingMode::Latest, false)),
            clean: create_target(device, width, height, Default::default())?,
            slots: (0..SLOT_COUNT)
                .map(|_| create_target(device, width, height, D3D11_RESOURCE_MISC_GDI_COMPATIBLE))
                .collect::<anyhow::Result<_>>()?,
            pool: SlotPool::new(SLOT_COUNT),
            pending: VecDeque::new(),
            changed: true,
            drawn_cursor: None,
            published: false,
        })
    }

    pub fn slot_handles(&self) -> anyhow::Result<Vec<HANDLE>> {
        self.slots
            .iter()
            .map(|slot| {
                let resource: IDXGIResource = slot.cast()?;
                Ok(unsafe { resource.GetSharedHandle() }?)
            })
            .collect()
    }

    /// Hands finished slots to the renderer. Returns whether none is left.
    fn publish_finished(&mut self, context: &ID3D11DeviceContext) -> anyhow::Result<bool> {
        while let Some((query, _)) = self.pending.front() {
            let mut done = BOOL(0);
            unsafe {
                context.GetData(
                    query,
                    Some(std::ptr::addr_of_mut!(done).cast()),
                    size_of::<BOOL>() as u32,
                    0,
                )
            }?;
            if !done.as_bool() {
                return Ok(false);
            }
            if let Some((_, slot)) = self.pending.pop_front() {
                self.feed.push(Some(slot));
                self.published = true;
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct VisibleCursor {
    handle: HCURSOR,
    x: i32,
    y: i32,
}

struct Cursor {
    handle: HCURSOR,
    hotspot: (i32, i32),
}

impl DesktopCapture {
    pub fn new(screen_index: u32) -> anyhow::Result<Self> {
        let factory: IDXGIFactory6 = unsafe { CreateDXGIFactory2(0) }?;
        let adapter: IDXGIAdapter1 =
            unsafe { factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) }
                .context("Failed to get adapter")?;
        let output = unsafe { adapter.EnumOutputs(screen_index) }
            .context("Failed to get display")?
            .cast()?;

        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_1]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }?;

        let mut capture = Self {
            device: device.context("No D3D11 device created")?,
            context: context.context("No D3D11 context created")?,
            output,
            duplication: None,
            last_attempt: Instant::now(),
            fresh: true,
            picture: None,
            generation: 0,
            converter: None,
            cursor: None,
        };
        capture
            .duplicate()
            .context("Failed to access desktop duplication api")?;
        Ok(capture)
    }

    /// Size of the monitor in its native orientation, like the captured frames.
    pub fn display_size(&self) -> anyhow::Result<(u32, u32)> {
        let desc = self.output_desc()?;
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let found = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(desc.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
        };
        if !found.as_bool() {
            bail!("Failed to get the current display mode");
        }
        let orientation = unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation };
        Ok(if orientation == DMDO_90 || orientation == DMDO_270 {
            (mode.dmPelsHeight, mode.dmPelsWidth)
        } else {
            (mode.dmPelsWidth, mode.dmPelsHeight)
        })
    }

    /// Publishes the newest picture, if there is a new one. While
    /// Windows withholds the desktop (mode switch, secure desktop) the last one stays.
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn update(&mut self) -> anyhow::Result<()> {
        if self.duplication.is_none() && self.last_attempt.elapsed() >= RETRY_INTERVAL {
            match self.duplicate() {
                Ok(()) => log::info!("Desktop duplication is back"),
                Err(err) => {
                    log::debug!("Desktop duplication is still unavailable: {err}");
                    switch_thread_desktop();
                }
            }
        }
        if let Some(duplication) = self.duplication.clone() {
            self.take_frame(&duplication)?;
        }
        if self.duplication.is_none() {
            unsafe { self.device.GetDeviceRemovedReason() }.context("Capture device lost")?;
        }

        let cursor = visible_cursor();
        let Some(picture) = self.picture.as_mut() else {
            return Ok(());
        };
        picture.publish_finished(&self.context)?;
        if picture.drawn_cursor != Some(cursor) {
            picture.changed = true;
        }
        if picture.changed {
            // Without a free slot the headset is behind, the next call tries again.
            if let Some(slot) = picture.pool.acquire() {
                let target = picture.slots[slot.index()].clone();
                unsafe { self.context.CopyResource(&target, &picture.clean) };
                picture.changed = false;
                picture.drawn_cursor = Some(cursor);
                if let Err(err) = self.draw_cursor(&target, cursor) {
                    // Cursors can vanish at any time, that must not cost us the picture.
                    log::debug!("Cannot draw the cursor: {err}");
                }
                self.finish(slot)?;
            }
        }
        Ok(())
    }

    /// Like `update`, but returns only once there is a picture to show.
    pub fn wait_for_picture(&mut self) -> anyhow::Result<&Picture> {
        let start = Instant::now();
        loop {
            self.update()?;
            if self.picture.as_ref().is_some_and(|p| p.published) {
                return self.picture.as_ref().context("No desktop frame yet");
            }
            if start.elapsed() > FIRST_PICTURE_TIMEOUT {
                bail!("The first desktop picture takes too long");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Changes whenever the slots of the picture have been replaced.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Submits the drawing into a slot and publishes it as soon as it is done.
    fn finish(&mut self, slot: Arc<SlotLease>) -> anyhow::Result<()> {
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        unsafe { self.device.CreateQuery(&desc, Some(&mut query)) }?;
        let query = query.context("No query created")?;
        unsafe {
            self.context.End(&query);
            self.context.Flush();
        }
        let picture = self.picture.as_mut().context("No desktop frame yet")?;
        picture.pending.push_back((query, slot));

        // Usually done within a fraction of this, which saves a headset frame of latency.
        let start = Instant::now();
        while !picture.publish_finished(&self.context)? && start.elapsed() < FINISH_TIMEOUT {
            std::thread::yield_now();
        }
        Ok(())
    }

    fn duplicate(&mut self) -> windows::core::Result<()> {
        self.last_attempt = Instant::now();
        // No R10G10B10A2: it does not tell SDR and HDR10 content apart.
        let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
        self.duplication =
            Some(unsafe { self.output.DuplicateOutput1(&self.device, 0, &formats) }?);
        self.fresh = true;
        Ok(())
    }

    fn take_frame(&mut self, duplication: &IDXGIOutputDuplication) -> anyhow::Result<()> {
        let timeout = if self.picture.is_none() {
            FIRST_FRAME_TIMEOUT_MS
        } else {
            0
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let result = unsafe { duplication.AcquireNextFrame(timeout, &mut info, &mut resource) };
        match result.map_err(|err| (err.code(), err)) {
            Ok(()) => {}
            Err((DXGI_ERROR_WAIT_TIMEOUT, _)) => return Ok(()),
            Err((
                DXGI_ERROR_ACCESS_LOST
                | DXGI_ERROR_ACCESS_DENIED
                | DXGI_ERROR_INVALID_CALL
                | E_ACCESSDENIED,
                err,
            )) => {
                log::warn!("Desktop duplication lost, maybe a display mode switch: {err}");
                self.duplication = None;
                return Ok(());
            }
            Err((_, err)) => {
                self.duplication = None;
                return Err(err).context("Failed to acquire a desktop frame");
            }
        }

        // Without a present only the cursor has moved. The first frame of every
        // duplication is like that too, but black; the real one follows shortly.
        let stored = if info.LastPresentTime != 0 {
            resource
                .context("Empty desktop frame")
                .and_then(|resource| Ok(resource.cast()?))
                .and_then(|frame| self.store(&frame))
                .map(|()| self.fresh = false)
        } else {
            Ok(())
        };
        // At once: Windows only prepares the next one afterwards. Released right before
        // asking for it, every other headset frame got nothing new.
        if let Err(err) = unsafe { duplication.ReleaseFrame() } {
            log::debug!("Cannot release the desktop frame: {err}");
        }
        stored
    }

    fn store(&mut self, frame: &ID3D11Texture2D) -> anyhow::Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.GetDesc(&mut desc) };

        let (width, height) = (desc.Width, desc.Height);
        let picture = match &mut self.picture {
            Some(picture) if (picture.width, picture.height) == (width, height) => picture,
            picture => {
                self.generation += 1;
                picture.insert(Picture::new(&self.device, width, height)?)
            }
        };
        picture.changed = true;

        match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => unsafe {
                self.context.CopyResource(&picture.clean, frame)
            },
            DXGI_FORMAT_R16G16B16A16_FLOAT => {
                if self.fresh {
                    log::info!("The desktop is in HDR, converting it to SDR");
                }
                let converter = match &mut self.converter {
                    Some(converter) => converter,
                    converter => converter.insert(HdrConverter::new(&self.device)?),
                };
                if self.fresh || converter.white_age.elapsed() >= WHITE_LEVEL_INTERVAL {
                    let mut output = DXGI_OUTPUT_DESC1::default();
                    unsafe { self.output.GetDesc1(&mut output) }?;
                    converter.set_white(sdr_white(&output.DeviceName));
                }
                converter.convert(&self.device, &self.context, frame, &picture.clean)?;
            }
            format => bail!("Unexpected desktop format {format:?}"),
        }
        Ok(())
    }

    fn draw_cursor(
        &mut self,
        target: &ID3D11Texture2D,
        cursor: Option<VisibleCursor>,
    ) -> anyhow::Result<()> {
        let Some(VisibleCursor { handle, x, y }) = cursor else {
            return Ok(());
        };
        let (hotspot_x, hotspot_y) = match &self.cursor {
            Some(cursor) if cursor.handle == handle => cursor.hotspot,
            _ => {
                let hotspot = cursor_hotspot(handle)?;
                self.cursor = Some(Cursor { handle, hotspot });
                hotspot
            }
        };
        let origin = self.output_desc()?.DesktopCoordinates;

        let surface: IDXGISurface1 = target.cast()?;
        unsafe {
            let hdc = surface.GetDC(false)?;
            let drawn = DrawIconEx(
                hdc,
                x - origin.left - hotspot_x,
                y - origin.top - hotspot_y,
                handle,
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
            surface.ReleaseDC(None)?;
            drawn?;
        }
        Ok(())
    }

    fn output_desc(&self) -> windows::core::Result<DXGI_OUTPUT_DESC1> {
        let mut desc = DXGI_OUTPUT_DESC1::default();
        unsafe { self.output.GetDesc1(&mut desc) }?;
        Ok(desc)
    }
}

/// Draws RGBA16F desktops into BGRA8 textures.
struct HdrConverter {
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    params: ID3D11Buffer,
    white: f32,
    white_age: Instant,
}

impl HdrConverter {
    fn new(device: &ID3D11Device) -> anyhow::Result<Self> {
        let vertex_code = compile(s!("vs_main"), s!("vs_5_0"))?;
        let pixel_code = compile(s!("ps_main"), s!("ps_5_0"))?;
        let (mut vertex_shader, mut pixel_shader, mut params) = (None, None, None);
        unsafe {
            device.CreateVertexShader(blob_bytes(&vertex_code), None, Some(&mut vertex_shader))?;
            device.CreatePixelShader(blob_bytes(&pixel_code), None, Some(&mut pixel_shader))?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut params),
            )?;
        }
        Ok(Self {
            vertex_shader: vertex_shader.context("No vertex shader created")?,
            pixel_shader: pixel_shader.context("No pixel shader created")?,
            params: params.context("No constant buffer created")?,
            white: DEFAULT_SDR_WHITE,
            white_age: Instant::now(),
        })
    }

    fn set_white(&mut self, white: Option<f32>) {
        self.white_age = Instant::now();
        let white = white.unwrap_or(self.white);
        if white != self.white {
            log::info!("SDR white is at {:.0} nits", white * 80.0);
            self.white = white;
        }
    }

    fn convert(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        target: &ID3D11Texture2D,
    ) -> anyhow::Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let (mut source_view, mut target_view) = (None, None);
        let params = [self.white, 0.0, 0.0, 0.0];
        unsafe {
            target.GetDesc(&mut desc);
            device.CreateShaderResourceView(source, None, Some(&mut source_view))?;
            device.CreateRenderTargetView(target, None, Some(&mut target_view))?;

            context.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[target_view]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: desc.Width as f32,
                Height: desc.Height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(&self.pixel_shader, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.PSSetShaderResources(0, Some(&[source_view]));
            context.Draw(3, 0);
            // Do not hold on to the desktop frame.
            context.ClearState();
        }
        Ok(())
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> anyhow::Result<ID3DBlob> {
    let source = include_str!("hdr_to_sdr.hlsl");
    let (mut code, mut errors) = (None, None);
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("hdr_to_sdr.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    }
    .map_err(|err| {
        let details = errors
            .as_ref()
            .map(|blob| String::from_utf8_lossy(blob_bytes(blob)).into_owned())
            .unwrap_or_default();
        anyhow!("Cannot compile the HDR shader: {err} {details}")
    })?;
    code.context("No shader code created")
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
}

fn create_target(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    misc: D3D11_RESOURCE_MISC_FLAG,
) -> anyhow::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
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
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc.0 as u32,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("Failed to create a desktop texture")?;
    texture.context("No desktop texture created")
}

fn visible_cursor() -> Option<VisibleCursor> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    (info.flags == CURSOR_SHOWING).then_some(VisibleCursor {
        handle: info.hCursor,
        x: info.ptScreenPos.x,
        y: info.ptScreenPos.y,
    })
}

fn cursor_hotspot(cursor: HCURSOR) -> anyhow::Result<(i32, i32)> {
    let mut info = ICONINFO::default();
    unsafe {
        GetIconInfo(cursor, &mut info)?;
        for bitmap in [info.hbmMask, info.hbmColor] {
            if !bitmap.is_invalid() {
                DeleteObject(bitmap);
            }
        }
    }
    Ok((info.xHotspot as i32, info.yHotspot as i32))
}

/// Follows the user to the lock screen and back, as far as Windows permits.
fn switch_thread_desktop() {
    unsafe {
        let desktop = OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, true, DESKTOP_READ_CONTROL);
        if let Ok(desktop) = desktop {
            if SetThreadDesktop(desktop).is_err() {
                let _ = CloseDesktop(desktop);
            }
        }
    }
}

/// Brightness of SDR white on the given monitor, in scRGB units (1.0 = 80 nits).
fn sdr_white(device_name: &[u16; 32]) -> Option<f32> {
    let (mut path_count, mut mode_count) = (0, 0);
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
        .ok()?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .ok()?;
    paths.truncate(path_count as usize);

    paths.iter().find_map(|path| {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
        white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
        white.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
        white.header.adapterId = path.targetInfo.adapterId;
        white.header.id = path.targetInfo.id;

        // The header is the first field of both, Windows fills in the rest.
        let found = unsafe {
            DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(source).cast()) == 0
                && source.viewGdiDeviceName == *device_name
                && DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(white).cast()) == 0
        };
        (found && white.SDRWhiteLevel > 0).then_some(white.SDRWhiteLevel as f32 / 1000.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_WARP,
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_MAP_READ, D3D11_SUBRESOURCE_DATA, D3D11_USAGE_STAGING,
        },
    };

    /// Tightly packed pixels of a 4 byte format.
    fn read_pixels(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
    ) -> Vec<[u8; 4]> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let pixels = (0..desc.Height as usize)
                .flat_map(|y| {
                    let row = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                    std::slice::from_raw_parts(row.cast::<[u8; 4]>(), desc.Width as usize)
                })
                .copied()
                .collect();
            context.Unmap(&staging, 0);
            pixels
        }
    }

    #[test]
    fn hdr_conversion_restores_sdr_colors() {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_1]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .unwrap();
        let (device, context) = (device.unwrap(), context.unwrap());

        // Half floats: -1, 0, 0.55, 2.55 and 8. With white at 2.55 (204 nits)
        // 0.55 is how Windows composes the SDR grey 128.
        let (negative, black, grey, white, bright) =
            (0xbc00u16, 0u16, 0x3866u16, 0x411au16, 0x4800u16);
        let pixels = [
            [black, black, black, 0],
            [grey, grey, grey, 0],
            [white, white, white, 0],
            [bright, bright, bright, 0],
            [white, grey, negative, 0],
        ];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: pixels.len() as u32,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: std::mem::size_of_val(&pixels) as u32,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
        let target = create_target(&device, desc.Width, 1, Default::default()).unwrap();

        let mut converter = HdrConverter::new(&device).unwrap();
        converter.set_white(Some(2.55));
        converter
            .convert(&device, &context, &source.unwrap(), &target)
            .unwrap();

        assert_eq!(
            read_pixels(&device, &context, &target),
            [
                [0, 0, 0, 255],
                [128, 128, 128, 255],
                [255, 255, 255, 255],
                [255, 255, 255, 255],
                [0, 128, 255, 255], // BGRA
            ]
        );
    }

    /// Needs an unlocked desktop that is not entirely black. Run it with
    /// Windows HDR switched on and off:
    /// `cargo test -- --ignored --nocapture desktop`
    #[test]
    #[ignore]
    fn desktop_is_captured_and_not_black() {
        super::super::desktop_duplication_loader::set_process_dpi_awareness();
        for screen in 0.. {
            let mut capture = match DesktopCapture::new(screen) {
                Ok(capture) => capture,
                Err(err) if screen > 0 => {
                    println!("screen {screen}: {err:#}");
                    break;
                }
                Err(err) => panic!("{err:#}"),
            };
            let (width, height, feed) = {
                let picture = capture.wait_for_picture().unwrap();
                (picture.width, picture.height, picture.feed.clone())
            };
            assert_eq!((width, height), capture.display_size().unwrap());

            // Hold frames like the renderer does: shown and still read by the GPU.
            let mut held = VecDeque::new();
            let generation = capture.generation();
            let start = Instant::now();
            for tick in 0..50 {
                capture.update().unwrap();
                held.push_back(feed.tick(tick, 1).expect("no picture"));
                if held.len() > 2 {
                    held.pop_front();
                }
            }
            let per_call = start.elapsed() / 50;
            assert_eq!(capture.generation(), generation, "the slots were replaced");
            let start = Instant::now();
            let white = sdr_white(&capture.output_desc().unwrap().DeviceName);
            let query = start.elapsed();

            let shown = capture.picture.as_ref().unwrap().slots[held[0].index()].clone();
            let pixels = read_pixels(&capture.device, &capture.context, &shown);
            let lit = pixels
                .iter()
                .filter(|pixel| pixel[..3].iter().any(|&channel| channel > 8))
                .count();
            println!(
                "screen {screen}: BGRA8 {width}x{height}, HDR {}, SDR white {white:?} (query {query:?}), \
                 {lit} lit pixels, {per_call:?} per call",
                capture.converter.is_some(),
            );
            assert!(screen > 0 || lit > 0, "the captured desktop is black");
        }
    }

    /// A small window that changes a little with every picture of the monitor.
    fn animate(stop: Arc<std::sync::atomic::AtomicBool>) -> std::thread::JoinHandle<u32> {
        use windows::{
            core::w,
            Win32::{
                Foundation::{COLORREF, RECT},
                Graphics::{
                    Dwm::DwmFlush,
                    Gdi::{CreateSolidBrush, FillRect, GetDC, ReleaseDC},
                },
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
                    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
                },
            },
        };
        std::thread::spawn(move || unsafe {
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("STATIC"),
                None,
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                120,
                120,
                None,
                None,
                None,
                None,
            );
            let area = RECT {
                left: 0,
                top: 0,
                right: 120,
                bottom: 120,
            };
            let mut count = 0;
            let mut message = MSG::default();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                let context = GetDC(window);
                let brush = CreateSolidBrush(COLORREF(0x202020 + 0x010101 * (count % 8)));
                FillRect(context, &area, brush);
                DeleteObject(brush);
                ReleaseDC(window, context);
                let _ = DwmFlush();
                count += 1;
            }
            let _ = DestroyWindow(window);
            count
        })
    }

    /// How many of the headset's pictures show something new, on a desktop that
    /// changes all the time.
    /// `cargo test --release -- --ignored --nocapture new_pictures`
    #[test]
    #[ignore]
    fn rate_of_new_pictures() {
        super::super::desktop_duplication_loader::set_process_dpi_awareness();
        const TIME: Duration = Duration::from_secs(3);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let animation = animate(stop.clone());
        let start = Instant::now();
        for rate in [72.0, 90.0, 120.0] {
            let mut capture = DesktopCapture::new(0).unwrap();
            capture.wait_for_picture().unwrap();
            let feed = capture.picture.as_ref().unwrap().feed.clone();
            let (mut new, mut in_a_row, mut longest) = (0, 0, 0);
            let (mut shown, mut before) = (VecDeque::new(), usize::MAX);
            let mut times = vec![];
            let begin = Instant::now();
            let count = (TIME.as_secs_f64() * rate) as u32;
            for tick in 0..count {
                let due = begin + Duration::from_secs_f64(f64::from(tick) / rate);
                while Instant::now() < due {
                    std::thread::yield_now();
                }
                let call = Instant::now();
                capture.update().unwrap();
                times.push(call.elapsed());
                let slot = feed.tick(tick.into(), 1).unwrap();
                if slot.index() == before {
                    in_a_row += 1;
                } else {
                    new += 1;
                    in_a_row = 0;
                }
                longest = longest.max(in_a_row);
                before = slot.index();
                shown.push_back(slot);
                if shown.len() > 2 {
                    shown.pop_front();
                }
            }
            times.sort();
            println!(
                "{rate} Hz: {:.1} new per second, at most {longest} repeats, call median {:?}, 99 % {:?}",
                f64::from(new) / TIME.as_secs_f64(),
                times[times.len() / 2],
                times[times.len() * 99 / 100],
            );
            assert!(f64::from(new) > 0.95 * f64::from(count), "{new} of {count}");
        }
        let elapsed = start.elapsed().as_secs_f64();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        println!(
            "the window changed {:.1} times per second",
            f64::from(animation.join().unwrap()) / elapsed
        );
    }
}
