use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wgpu::{CommandEncoder, Device, Instance, Queue};

use crate::{
    engine::texture::{Bound, Texture2D, Unbound},
    frame_pacer::FrameFeed,
};

pub mod blank_loader;

#[cfg(target_os = "windows")]
mod katanga_capture;
#[cfg(target_os = "windows")]
pub mod katanga_loader;

#[cfg(target_os = "windows")]
mod desktop_capture;
#[cfg(target_os = "windows")]
pub mod desktop_duplication_loader;

#[cfg(target_os = "unix")]
pub mod captrs_loader;

pub struct TextureSource {
    pub texture: Texture2D<Unbound>,
    pub width: u32,
    pub height: u32,
    pub stereo_mode: Option<StereoMode>,
    pub capture: Option<CaptureSource>,
}

/// Frames captured on the game's signal, to be shown instead of `texture`.
pub struct CaptureSource {
    pub feed: Arc<FrameFeed>,
    /// Indexed by the slots `feed` hands out.
    pub slots: Vec<Texture2D<Unbound>>,
}

#[allow(unused)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StereoMode {
    Mono,
    Sbs,
    Tab,
    FullSbs,
    FullTab,
}

impl StereoMode {
    pub fn aspect_ratio_multiplier(&self) -> f32 {
        match self {
            StereoMode::Mono => 1.0,
            StereoMode::Sbs => 1.0,
            StereoMode::Tab => 1.0,
            StereoMode::FullSbs => 0.5,
            StereoMode::FullTab => 2.0,
        }
    }
}

pub trait Loader {
    fn load(
        &mut self,
        instance: &Instance,
        device: &Device,
        queue: &Queue,
    ) -> anyhow::Result<TextureSource>;
    fn update(
        &mut self,
        instance: &Instance,
        device: &Device,
        queue: &Queue,
        texture: &Texture2D<Bound>,
    ) -> anyhow::Result<()>;
    fn encode_pre_pass(
        &self,
        encoder: &mut CommandEncoder,
        texture: &Texture2D<Bound>,
    ) -> anyhow::Result<()>;
    fn is_invalid(&self) -> bool;
}
