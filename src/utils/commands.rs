use std::sync::{Arc, Mutex};

use tray_item::TrayItem;

use crate::{config::ScreenSettings, language::Language, loaders::StereoMode};

use super::tray;

#[derive(Clone)]
pub(crate) enum AppCommands {
    Quit,
    Reload,
    Recenter(bool),
    ToggleSettings(ToggleSetting),
    SetStereoMode(StereoMode),
    ToggleOverlay,
    /// `changing` means that more of them follow, as while dragging a slider.
    ApplySettings {
        settings: ScreenSettings,
        changing: bool,
    },
    ResetSettings,
    /// Nothing means the one of the system.
    SetLanguage(Option<Language>),
    RestartAsAdmin,
}

#[derive(Clone)]
pub(crate) enum ToggleSetting {
    FlipX,
    FlipY,
    SwapEyes,
    AmbientLight,
}

pub(crate) struct AppContext {
    pub state: Arc<Mutex<AppState>>,
    #[cfg(not(target_os = "android"))]
    pub tray: Option<TrayItem>,
}

pub(crate) struct AppState {
    pub message: Option<&'static AppCommands>,
}

impl AppState {
    pub fn quit_requested(&self) -> bool {
        matches!(self.message, Some(AppCommands::Quit))
    }
}

pub(crate) struct RecenterRequest {
    pub delay: i64,
    pub horizon_locked: bool,
}

impl AppContext {
    pub fn new(language: Language) -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(AppState { message: None }));

        #[cfg(not(target_os = "android"))]
        let tray = tray::build_tray(&state, language)?;

        #[cfg(target_os = "windows")]
        if let Err(err) = super::close_window::open(&state) {
            log::warn!("Other programs cannot close VRScreenCap gracefully: {err:#}");
        }

        Ok(Self {
            state,
            #[cfg(not(target_os = "android"))]
            tray: Some(tray),
        })
    }
}
