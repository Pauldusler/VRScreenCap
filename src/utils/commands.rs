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
    /// Tells again how to open the overlay.
    ShowHint,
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

#[derive(Default)]
pub(crate) struct AppState {
    pub message: Option<&'static AppCommands>,
    /// The only instance, not one that may still have to end.
    pub running: bool,
    /// The main loop has ended or is about to.
    pub quitting: bool,
    /// Of the headset, in millihertz. 0 until the first frame.
    pub refresh_rate: u32,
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
    pub fn new(state: Arc<Mutex<AppState>>, language: Language) -> anyhow::Result<Self> {
        #[cfg(not(target_os = "android"))]
        let tray = tray::build_tray(&state, language)?;

        Ok(Self {
            state,
            #[cfg(not(target_os = "android"))]
            tray: Some(tray),
        })
    }
}
