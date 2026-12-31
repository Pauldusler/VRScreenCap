use std::sync::mpsc::{channel, Receiver};

use clap::{Parser, ValueEnum};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::loaders::StereoMode;

#[repr(C)]
#[derive(Debug, Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ScreenParamsUniform {
    x_curvature: f32,
    y_curvature: f32,
    eye_offset: f32,
    y_offset: f32,
    x_offset: f32,
    aspect_ratio: f32,
    screen_width: u32,
    ambient_width: u32,
    stereo_x: f32,
    stereo_y: f32,
    sharpness: f32,
}

/// How the eyes find their parts of the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenView {
    pub swap_eyes: bool,
    pub flip_x: bool,
    pub flip_y: bool,
}

/// What can be changed while running.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenSettings {
    pub distance: f32,
    pub scale: f32,
    pub x_curvature: f32,
    pub swap_eyes: bool,
    pub flip_x: bool,
    pub flip_y: bool,
    pub ambient: bool,
}

#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FrameSync {
    // Follow the game's frame signal and even out jitter with a small queue
    Buffered,
    // Sample the shared texture whenever the headset needs a frame
    Direct,
}

#[derive(Parser, Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct AppConfig {
    // Maximum depth at the center in meters, default: 0.4, usage: --x-curvature=0.4
    #[clap(short, long, value_parser, default_value_t = 0.4)]
    pub x_curvature: f32,
    // Maximum depth at the center in meters, default: 0.08, usage: --y-curvature=0.08
    #[clap(long, value_parser, default_value_t = 0.08)]
    pub y_curvature: f32,
    // default: true, usage: --swap-eyes=true (geo11 has them swapped, might be GPU dependent)
    #[clap(long, value_parser, default_value_t = true)]
    pub swap_eyes: bool,
    // default: false, usage: --flip-x=false
    #[clap(long, value_parser, default_value_t = false)]
    pub flip_x: bool,
    // default: false, usage: --flip-y=false
    #[clap(long, value_parser, default_value_t = false)]
    pub flip_y: bool,
    // Distance from user in meters, default: 20.0, usage: --distance=20.0
    #[clap(short, long, value_parser, default_value_t = 20.0)]
    pub distance: f32,
    // Screen scaling factor (screen width in meters), default: 40.0, usage: --scale=40.0
    #[clap(short, long, value_parser, default_value_t = 40.0)]
    pub scale: f32,
    // Wether ambient light should be used, default: false, usage: --ambient=false
    #[clap(short, long, value_parser, default_value_t = true)]
    pub ambient: bool,
    // Averages the screen where it is shown smaller than it is: calm text instead of shimmering, default: true, usage: --smooth=true
    #[clap(long, value_parser, default_value_t = true)]
    pub smooth: bool,
    // Hands the screen to the VR runtime as a layer of its own, which is sharper; needs smooth, default: true, usage: --layer=true
    #[clap(long, value_parser, default_value_t = true)]
    pub layer: bool,
    // Uses Meta's runtime directly if SteamVR is active but only passes the picture on to it, default: true, usage: --skip-steamvr=true (read at startup)
    #[clap(long, action = clap::ArgAction::Set, default_value_t = true)]
    pub skip_steamvr: bool,
    // Disables all input from controllers, usefull when using hand-tracking mode from Virtual Desktop: false, usage: --no-input=false
    #[clap(short, long, value_parser, default_value_t = false)]
    pub no_input: bool,
    // How frames are taken over from the game, default: buffered, usage: --frame-sync=direct (read at startup)
    #[clap(long, value_enum, default_value_t = FrameSync::Buffered)]
    pub frame_sync: FrameSync,
    // Milliseconds between the game's frame signal and the copy, default: 0, usage: --capture-delay-ms=2 (read at startup)
    #[clap(long, value_parser = clap::value_parser!(u8).range(0..=20), default_value_t = 0)]
    pub capture_delay_ms: u8,
    // Log frame pacing every 10 seconds, usage: --pacing-stats (read at startup)
    #[clap(long)]
    pub pacing_stats: bool,
    // Configuration file to watch for live changes, usage: --config-file=config.json
    #[clap(short, long, value_parser)]
    pub config_file: Option<String>,
    // Set by a restart: the process that has to end first
    #[clap(long, hide = true)]
    #[serde(skip)]
    pub wait_for_process: Option<u32>,
}

impl AppConfig {
    pub fn settings(&self) -> ScreenSettings {
        ScreenSettings {
            distance: self.distance,
            scale: self.scale,
            x_curvature: self.x_curvature,
            swap_eyes: self.swap_eyes,
            flip_x: self.flip_x,
            flip_y: self.flip_y,
            ambient: self.ambient,
        }
    }

    /// Mirroring a screen that carries both eyes next to each other in that direction
    /// also exchanges them, which is made up for here.
    pub fn change_settings(&mut self, new: ScreenSettings, stereo_mode: StereoMode) {
        let flips = match stereo_mode {
            StereoMode::Mono => false,
            StereoMode::Sbs | StereoMode::FullSbs => new.flip_x != self.flip_x,
            StereoMode::Tab | StereoMode::FullTab => new.flip_y != self.flip_y,
        };
        self.set_settings(ScreenSettings {
            swap_eyes: new.swap_eyes != flips,
            ..new
        });
    }

    /// Takes them over as they are.
    pub fn set_settings(&mut self, new: ScreenSettings) {
        let ScreenSettings {
            distance,
            scale,
            x_curvature,
            swap_eyes,
            flip_x,
            flip_y,
            ambient,
        } = new;
        self.distance = distance;
        self.scale = scale;
        self.x_curvature = x_curvature;
        self.swap_eyes = swap_eyes;
        self.flip_x = flip_x;
        self.flip_y = flip_y;
        self.ambient = ambient;
    }

    pub fn view(&self) -> ScreenView {
        ScreenView {
            swap_eyes: self.swap_eyes,
            flip_x: self.flip_x,
            flip_y: self.flip_y,
        }
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn uniform(
        &self,
        aspect_ratio: f32,
        screen_width: u32,
        ambient_width: u32,
        stereo_mode: &StereoMode,
        sharpness: f32,
    ) -> ScreenParamsUniform {
        ScreenParamsUniform {
            x_curvature: self.x_curvature,
            y_curvature: self.y_curvature,
            eye_offset: match self.swap_eyes {
                true => 1.0,
                _ => 0.0,
            },
            y_offset: match self.flip_y {
                true => 1.0,
                _ => 0.0,
            },
            x_offset: match self.flip_x {
                true => 1.0,
                _ => 0.0,
            },
            aspect_ratio,
            screen_width,
            ambient_width,
            stereo_x: match stereo_mode {
                StereoMode::Sbs | StereoMode::FullSbs => 1.0,
                _ => 0.0,
            },
            stereo_y: match stereo_mode {
                StereoMode::Tab | StereoMode::FullTab => 1.0,
                _ => 0.0,
            },
            sharpness,
        }
    }
}

impl Default for AppConfig {
    #[cfg_attr(feature = "profiling", profiling::function)]
    fn default() -> Self {
        Self {
            x_curvature: 0.4,
            y_curvature: 0.08,
            swap_eyes: true,
            flip_x: false,
            flip_y: false,
            distance: 20.0,
            scale: 40.0,
            config_file: None,
            wait_for_process: None,
            no_input: false,
            frame_sync: FrameSync::Buffered,
            capture_delay_ms: 0,
            pacing_stats: false,
            ambient: true,
            smooth: true,
            layer: true,
            skip_steamvr: true,
        }
    }
}

//Blur Settings

#[repr(C)]
#[derive(Debug, Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct TemporalBlurParamsUniform {
    jitter: [f32; 2],
    scale: [f32; 2],
    resolution: [f32; 2],
    history_decay: f32,
    _padding: f32,
}

pub struct TemporalBlurParams {
    pub jitter: [f32; 2],
    pub scale: [f32; 2],
    pub resolution: [f32; 2],
    pub history_decay: f32,
}

impl TemporalBlurParams {
    pub fn uniform(&self) -> TemporalBlurParamsUniform {
        TemporalBlurParamsUniform {
            jitter: self.jitter,
            scale: self.scale,
            resolution: self.resolution,
            history_decay: self.history_decay,
            _padding: 0.0,
        }
    }
}

//Notifications

pub struct ConfigContext {
    pub config_notifier: Option<Receiver<Result<notify::Event, notify::Error>>>,
    pub config_watcher: Option<RecommendedWatcher>,
    pub config_file: Option<String>,
    pub last_config: Option<AppConfig>,
}

impl ConfigContext {
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn try_setup() -> anyhow::Result<Option<ConfigContext>> {
        let config = AppConfig::parse();
        if let Some(config_file_path) = config.config_file {
            log::info!("Using config file: {}", config_file_path);
            let params = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(
                config_file_path.clone(),
            )?))?;
            let (tx, rx) = channel();
            let mut watcher = notify::RecommendedWatcher::new(tx, notify::Config::default())?;
            watcher.watch(
                std::path::Path::new(&config_file_path),
                RecursiveMode::NonRecursive,
            )?;
            return Ok(Some(ConfigContext {
                config_notifier: Some(rx),
                config_watcher: Some(watcher),
                config_file: Some(config_file_path),
                last_config: Some(params),
            }));
        }
        Ok(None)
    }

    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn update_config(&mut self) -> anyhow::Result<()> {
        if let Some(config_file_path) = self.config_file.clone() {
            let params = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(
                config_file_path,
            )?))?;
            self.last_config = Some(params);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flipping_keeps_the_eyes_apart() {
        let mut config = AppConfig::default();
        let flip = |config: &AppConfig| ScreenSettings {
            flip_x: !config.flip_x,
            distance: 7.0,
            ..config.settings()
        };
        config.change_settings(flip(&config), StereoMode::FullSbs);
        assert!(config.flip_x && !config.swap_eyes && config.distance == 7.0);
        config.change_settings(flip(&config), StereoMode::FullSbs);
        assert!(!config.flip_x && config.swap_eyes);
        config.change_settings(flip(&config), StereoMode::FullTab);
        assert!(config.flip_x && config.swap_eyes);
        config.set_settings(AppConfig::default().settings());
        assert_eq!(config.settings(), AppConfig::default().settings());
    }

    #[test]
    fn steamvr_is_skipped_unless_asked_otherwise() {
        let parse = |arguments: &[&str]| AppConfig::try_parse_from(arguments).unwrap();
        assert!(parse(&["vr-screen-cap"]).skip_steamvr);
        assert!(!parse(&["vr-screen-cap", "--skip-steamvr=false"]).skip_steamvr);
        let file = |text| serde_json::from_str::<AppConfig>(text).unwrap();
        assert!(file("{}").skip_steamvr);
        assert!(!file(r#"{"skip_steamvr":false}"#).skip_steamvr);
    }

    #[test]
    fn frame_sync_options_match_between_arguments_and_file() {
        let defaults = AppConfig::try_parse_from(["vr-screen-cap"]).unwrap();
        assert_eq!(defaults.frame_sync, FrameSync::Buffered);
        assert_eq!(defaults.capture_delay_ms, 0);
        assert!(!defaults.pacing_stats);

        let arguments = AppConfig::try_parse_from([
            "vr-screen-cap",
            "--frame-sync=direct",
            "--capture-delay-ms=4",
            "--pacing-stats",
        ])
        .unwrap();
        let file: AppConfig = serde_json::from_str(
            r#"{"frame_sync":"direct","capture_delay_ms":4,"pacing_stats":true}"#,
        )
        .unwrap();
        for config in [arguments, file] {
            assert_eq!(config.frame_sync, FrameSync::Direct);
            assert_eq!(config.capture_delay_ms, 4);
            assert!(config.pacing_stats);
        }
    }
}
