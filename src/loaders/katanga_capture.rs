//! Copies the shared Katanga texture whenever the game signals a new frame.
//!
//! The copies run on a D3D11 device of our own: the Vulkan queue is shared with
//! the OpenXR runtime and must not be used from a second thread.

use std::{
    collections::VecDeque,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use thread_priority::{set_current_thread_priority, ThreadPriority};
use windows::{
    core::{w, ComInterface},
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Graphics::{
            Direct3D11::{
                ID3D11Device, ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_NONE,
                D3D11_RESOURCE_MISC_SHARED, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            },
            Dxgi::{IDXGIDevice, IDXGIResource},
        },
        System::Threading::{
            CreateEventW, OpenEventW, SetEvent, WaitForMultipleObjects, INFINITE,
            SYNCHRONIZATION_SYNCHRONIZE,
        },
    },
};

use crate::frame_pacer::{Decimator, FrameFeed, SlotLease, SlotPool};

/// Three waiting, one shown, one still read by the GPU, one being written.
const SLOT_COUNT: usize = 6;

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new_event() -> anyhow::Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, false, false, None) }?))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The game's per-frame signal, if it offers one.
pub struct FrameReadyEvent(OwnedHandle);

impl FrameReadyEvent {
    pub fn open() -> Option<Self> {
        unsafe {
            OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE,
                false,
                w!("Local\\KatangaFrameReady"),
            )
        }
        .ok()
        .map(|handle| Self(OwnedHandle(handle)))
    }
}

/// Destination textures, shareable with Vulkan.
pub struct CaptureRing {
    textures: Vec<ID3D11Texture2D>,
    pub handles: Vec<HANDLE>,
}

impl CaptureRing {
    pub fn new(device: &ID3D11Device, source: &ID3D11Texture2D) -> anyhow::Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        if desc.SampleDesc.Count != 1 {
            bail!("Multisampled sources cannot be captured");
        }
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32;
        desc.CPUAccessFlags = Default::default();
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED.0 as u32;

        let mut ring = Self {
            textures: Vec::with_capacity(SLOT_COUNT),
            handles: Vec::with_capacity(SLOT_COUNT),
        };
        for _ in 0..SLOT_COUNT {
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
            let texture = texture.context("No capture texture created")?;
            let resource: IDXGIResource = texture.cast()?;
            ring.handles.push(unsafe { resource.GetSharedHandle() }?);
            ring.textures.push(texture);
        }
        Ok(ring)
    }
}

/// The GPU side of a capture. Without it, frames are only counted.
pub struct CopyTarget {
    context: ID3D11DeviceContext4,
    source: ID3D11Texture2D,
    ring: CaptureRing,
    pool: SlotPool,
    fence: ID3D11Fence,
    fence_value: u64,
    fence_event: OwnedHandle,
    pending: VecDeque<(u64, Arc<SlotLease>)>,
}

impl CopyTarget {
    pub fn new(
        device: &ID3D11Device,
        source: ID3D11Texture2D,
        ring: CaptureRing,
    ) -> anyhow::Result<Self> {
        if let Err(err) = device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.SetGPUThreadPriority(7) })
        {
            log::warn!("Cannot raise GPU priority of the capture device: {}", err);
        }

        let mut fence: Option<ID3D11Fence> = None;
        unsafe {
            device
                .cast::<ID3D11Device5>()?
                .CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)
        }?;

        Ok(Self {
            context: unsafe { device.GetImmediateContext() }?.cast()?,
            source,
            pool: SlotPool::new(ring.textures.len()),
            ring,
            fence: fence.context("No capture fence created")?,
            fence_value: 0,
            fence_event: OwnedHandle::new_event()?,
            pending: VecDeque::new(),
        })
    }

    fn begin_copy(&mut self, feed: &FrameFeed) -> anyhow::Result<()> {
        let slot = loop {
            match self.pool.acquire() {
                Some(slot) => break slot,
                // Every slot is in use: give up the oldest waiting frame.
                None if feed.skip_oldest() => {}
                None => return Ok(()),
            }
        };
        self.fence_value += 1;
        unsafe {
            self.context
                .CopyResource(&self.ring.textures[slot.index()], &self.source);
            self.context.Signal(&self.fence, self.fence_value)?;
            self.context.Flush();
            self.fence
                .SetEventOnCompletion(self.fence_value, self.fence_event.0)?;
        }
        self.pending.push_back((self.fence_value, slot));
        Ok(())
    }

    fn publish_finished(&mut self, feed: &FrameFeed) -> anyhow::Result<()> {
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed == u64::MAX {
            bail!("The capture device was lost");
        }
        while self
            .pending
            .front()
            .map_or(false, |(value, _)| *value <= completed)
        {
            if let Some((_, slot)) = self.pending.pop_front() {
                feed.push(Some(slot));
            }
        }
        Ok(())
    }
}

/// Runs the capture thread for as long as it is alive.
pub struct KatangaCapture {
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
}

impl KatangaCapture {
    pub fn start(
        frame_ready: FrameReadyEvent,
        mut target: Option<CopyTarget>,
        feed: Arc<FrameFeed>,
        delay: Duration,
    ) -> anyhow::Result<Self> {
        let stop = Arc::new(OwnedHandle::new_event()?);
        let worker_stop = stop.clone();
        let worker = std::thread::Builder::new()
            .name("katanga-capture".into())
            .spawn(move || {
                if set_current_thread_priority(ThreadPriority::Max).is_err() {
                    log::warn!("Failed to raise the capture thread priority");
                }
                if let Err(err) = capture(&frame_ready, target.as_mut(), &feed, delay, &worker_stop)
                {
                    log::error!(
                        "Capture stopped, showing the shared texture directly: {}",
                        err
                    );
                    feed.clear();
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for KatangaCapture {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.0) };
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                log::error!("The capture thread panicked");
            }
        }
    }
}

fn capture(
    frame_ready: &FrameReadyEvent,
    mut target: Option<&mut CopyTarget>,
    feed: &FrameFeed,
    delay: Duration,
    stop: &OwnedHandle,
) -> anyhow::Result<()> {
    const STOP: u32 = WAIT_OBJECT_0.0;
    const FRAME: u32 = STOP + 1;
    const COPIED: u32 = STOP + 2;

    let mut events = vec![stop.0, frame_ready.0 .0];
    events.extend(target.as_ref().map(|target| target.fence_event.0));
    let mut decimator = Decimator::default();

    loop {
        match unsafe { WaitForMultipleObjects(&events, false, INFINITE) }.0 {
            STOP => return Ok(()),
            FRAME => {
                let now = Instant::now();
                feed.mark_source(now);
                if !decimator.accept(now, feed.headset_period()) {
                    continue;
                }
                match target.as_mut() {
                    Some(target) => {
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        target.begin_copy(feed)?;
                    }
                    None => feed.push(None),
                }
            }
            COPIED => {
                if let Some(target) = target.as_mut() {
                    target.publish_finished(feed)?;
                }
            }
            _ => return Err(windows::core::Error::from_win32()).context("Waiting for frames"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_pacer::PacingMode;
    use windows::Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_HARDWARE,
        Direct3D11::{
            D3D11CreateDevice, ID3D11RenderTargetView, D3D11_CPU_ACCESS_READ,
            D3D11_CREATE_DEVICE_FLAG, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
            D3D11_USAGE_STAGING,
        },
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    };

    fn device() -> Option<ID3D11Device> {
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
            )
        }
        .ok()?;
        device
    }

    /// Plays the game on a second device: every signalled frame has to reach the
    /// render loop with its own content, across the shared handles.
    #[test]
    fn signalled_frames_arrive_with_their_content() {
        let (Some(game), Some(viewer)) = (device(), device()) else {
            eprintln!("no D3D11 hardware device, skipping");
            return;
        };
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 64,
                Height: 32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
                ..Default::default()
            };
            let mut published = None;
            game.CreateTexture2D(&desc, None, Some(&mut published))
                .unwrap();
            let published = published.unwrap();
            let mut view: Option<ID3D11RenderTargetView> = None;
            game.CreateRenderTargetView(&published, None, Some(&mut view))
                .unwrap();
            let view = view.unwrap();
            let game_context = game.GetImmediateContext().unwrap();
            let handle = published
                .cast::<IDXGIResource>()
                .unwrap()
                .GetSharedHandle()
                .unwrap();

            let mut source: Option<ID3D11Texture2D> = None;
            viewer.OpenSharedResource(handle, &mut source).unwrap();
            let source = source.unwrap();
            let ring = CaptureRing::new(&viewer, &source).unwrap();
            let slot_handles = ring.handles.clone();
            let target = CopyTarget::new(&viewer, source, ring).unwrap();

            let signal = CreateEventW(None, false, false, None).unwrap();
            let feed = Arc::new(FrameFeed::new(PacingMode::Buffered, false));
            let capture = KatangaCapture::start(
                FrameReadyEvent(OwnedHandle(signal)),
                Some(target),
                feed.clone(),
                Duration::ZERO,
            )
            .unwrap();

            // Read the slots back on the game's device; the viewer's context
            // belongs to the capture thread.
            let mut staging = None;
            game.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: Default::default(),
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: Default::default(),
                    ..desc
                },
                None,
                Some(&mut staging),
            )
            .unwrap();
            let staging = staging.unwrap();
            let read_back = |handle: HANDLE| {
                let mut slot: Option<ID3D11Texture2D> = None;
                game.OpenSharedResource(handle, &mut slot).unwrap();
                game_context.CopyResource(&staging, &slot.unwrap());
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                game_context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                let blue = *(mapped.pData as *const u8);
                game_context.Unmap(&staging, 0);
                blue
            };

            // More frames than slots, so slots have to be recycled.
            for value in 1..=40u8 {
                let color = [0.0, 0.0, f32::from(value) / 255.0, 1.0];
                game_context.ClearRenderTargetView(&view, &color);
                game_context.Flush();
                // Let the draw finish: the signal itself only means "submitted".
                std::thread::sleep(Duration::from_millis(5));
                SetEvent(signal).unwrap();
                std::thread::sleep(Duration::from_millis(10));
                let slot = feed
                    .tick(i64::from(value) * 13_888_889, 13_888_889)
                    .expect("frame captured");
                assert_eq!(read_back(slot_handles[slot.index()]), value);
            }
            drop(capture);
        }
    }
}
