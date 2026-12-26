use std::sync::Arc;

use wgpu::{Device, Instance};

use crate::{
    engine::texture::{Texture2D, Unbound},
    frame_pacer::FrameFeed,
};

#[cfg(target_os = "windows")]
mod katanga_capture;
#[cfg(target_os = "windows")]
pub mod katanga_loader;

pub struct TextureSource {
    pub texture: Texture2D<Unbound>,
    pub width: u32,
    pub height: u32,
    pub stereo_mode: StereoMode,
    pub capture: Option<CaptureSource>,
}

/// Frames captured on the game's signal, to be shown instead of `texture`.
pub struct CaptureSource {
    pub feed: Arc<FrameFeed>,
    /// Indexed by the slots `feed` hands out.
    pub slots: Vec<Texture2D<Unbound>>,
}

#[allow(unused)]
pub enum StereoMode {
    Mono,
    Sbs,
    Tab,
    FullSbs,
    FullTab,
}

pub trait Loader {
    fn load(&mut self, instance: &Instance, device: &Device) -> anyhow::Result<TextureSource>;

    fn is_invalid(&self) -> bool;
}
