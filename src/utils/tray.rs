use std::sync::{Arc, Mutex};

use tray_item::{IconSource, TrayItem};

use crate::{language::Language, loaders::StereoMode, utils::commands::ToggleSetting};

use super::commands::{AppCommands, AppState};

/// Labels have no command.
#[rustfmt::skip]
pub(crate) const MENU: &[(&str, Option<&AppCommands>)] = &[
    ("Settings", None),
    ("Swap Eyes", Some(&AppCommands::ToggleSettings(ToggleSetting::SwapEyes))),
    ("Flip X", Some(&AppCommands::ToggleSettings(ToggleSetting::FlipX))),
    ("Flip Y", Some(&AppCommands::ToggleSettings(ToggleSetting::FlipY))),
    ("Toggle Ambient Light", Some(&AppCommands::ToggleSettings(ToggleSetting::AmbientLight))),
    ("Desktop Settings", None),
    ("Mono", Some(&AppCommands::SetStereoMode(StereoMode::Mono))),
    ("Half-SBS", Some(&AppCommands::SetStereoMode(StereoMode::Sbs))),
    ("Full-SBS", Some(&AppCommands::SetStereoMode(StereoMode::FullSbs))),
    ("Half-TAB", Some(&AppCommands::SetStereoMode(StereoMode::Tab))),
    ("Full-TAB", Some(&AppCommands::SetStereoMode(StereoMode::FullTab))),
    ("Actions", None),
    ("Open Overlay (Ctrl+F9)", Some(&AppCommands::ToggleOverlay)),
    ("Reload Screen", Some(&AppCommands::Reload)),
    ("Recenter", Some(&AppCommands::Recenter(true))),
    ("Recenter w/ Pitch", Some(&AppCommands::Recenter(false))),
    ("Restart as Administrator", Some(&AppCommands::RestartAsAdmin)),
    ("Quit", Some(&AppCommands::Quit)),
];

fn can_restart_as_admin() -> bool {
    #[cfg(target_os = "windows")]
    return !super::elevation::is_elevated();
    #[cfg(not(target_os = "windows"))]
    false
}

#[cfg_attr(feature = "profiling", profiling::function)]
pub(crate) fn build_tray(
    tray_state: &Arc<Mutex<AppState>>,
    language: Language,
) -> anyhow::Result<TrayItem> {
    log::info!("Building system tray in {}", language.name());
    let mut tray = TrayItem::new("VR Screen Cap", IconSource::Resource("tray-icon"))?;
    fill(&mut tray, tray_state, language)?;
    Ok(tray)
}

fn fill(
    tray: &mut TrayItem,
    tray_state: &Arc<Mutex<AppState>>,
    language: Language,
) -> anyhow::Result<()> {
    for &(text, command) in MENU {
        let text = language.text(text);
        let Some(command) = command else {
            tray.add_label(text)?;
            continue;
        };
        if matches!(command, AppCommands::RestartAsAdmin) && !can_restart_as_admin() {
            continue;
        }
        let state = tray_state.clone();
        tray.add_menu_item(text, move || {
            if let Ok(mut state) = state.lock() {
                state.message = Some(command);
            }
        })?;
    }
    Ok(())
}

/// Entries cannot be renamed, so this replaces the whole tray icon.
#[cfg(target_os = "windows")]
pub(crate) fn translate_tray(
    tray: &mut Option<TrayItem>,
    tray_state: &Arc<Mutex<AppState>>,
    language: Language,
) {
    use windows::{
        core::w,
        Win32::{
            System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::UnregisterClassW,
        },
    };

    // Waits until its window is gone, but `tray-item` leaves the window class behind
    // and fails if there is one already.
    *tray = None;
    let unregistered = unsafe {
        GetModuleHandleW(None).and_then(|module| UnregisterClassW(w!("my_window"), module))
    };
    if let Err(err) = unregistered {
        log::warn!("The old tray icon is still in use: {err}");
    }
    match build_tray(tray_state, language) {
        Ok(new) => *tray = Some(new),
        Err(err) => log::error!("There is no tray icon until the next start: {err:#}"),
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    /// Shows an icon for a moment.
    /// `cargo test -- --ignored tray_icon`
    #[test]
    #[ignore]
    fn tray_icon_can_be_replaced() {
        let state = Arc::new(Mutex::new(AppState { message: None }));
        let mut tray = Some(build_tray(&state, Language::ENGLISH).unwrap());
        for language in Language::all().chain(Language::all()) {
            let start = std::time::Instant::now();
            translate_tray(&mut tray, &state, language);
            println!("{} after {:?}", language.name(), start.elapsed());
            assert!(tray.is_some());
        }
    }
}
