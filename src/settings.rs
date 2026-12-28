//! Remembers what the user has changed while running.

use std::{
    path::{Path, PathBuf},
    sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender},
    thread::JoinHandle,
    time::Duration,
};

use anyhow::Context;
use clap::{parser::ValueSource, ArgMatches, CommandFactory};
use serde::{Deserialize, Serialize};

use crate::{
    config::{AppConfig, ScreenSettings},
    language::Language,
    loaders::StereoMode,
};

const VERSION: u32 = 1;
/// Dragging a slider changes the settings many times. VRScreenCap may also be killed
/// at any moment, so this must not take long.
const SAVE_DELAY: Duration = Duration::from_secs(1);

/// Only what the user has changed. Everything else follows the defaults, even if
/// a later version has different ones.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SavedScreen {
    #[serde(skip_serializing_if = "Option::is_none")]
    distance: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scale: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    x_curvature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    swap_eyes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flip_x: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flip_y: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ambient: Option<bool>,
    /// Only for the desktop, games bring their own.
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_stereo_mode: Option<StereoMode>,
}

impl SavedScreen {
    fn change(&mut self, before: ScreenSettings, after: ScreenSettings) {
        fn update<T: PartialEq>(saved: &mut Option<T>, before: T, after: T) {
            if before != after {
                *saved = Some(after);
            }
        }
        update(&mut self.distance, before.distance, after.distance);
        update(&mut self.scale, before.scale, after.scale);
        update(&mut self.x_curvature, before.x_curvature, after.x_curvature);
        update(&mut self.swap_eyes, before.swap_eyes, after.swap_eyes);
        update(&mut self.flip_x, before.flip_x, after.flip_x);
        update(&mut self.flip_y, before.flip_y, after.flip_y);
        update(&mut self.ambient, before.ambient, after.ambient);
    }

    /// `given` tells which arguments the user has set: those come first.
    fn apply(&self, current: ScreenSettings, given: impl Fn(&str) -> bool) -> ScreenSettings {
        fn pick<T: Copy>(saved: Option<T>, current: T, given: bool) -> T {
            saved.filter(|_| !given).unwrap_or(current)
        }
        // The file may have been edited by hand.
        let length = |saved: Option<f32>| saved.filter(|length| (0.1..=1000.0).contains(length));
        let curvature = self
            .x_curvature
            .filter(|curve| (-1.0..=1.0).contains(curve));
        ScreenSettings {
            distance: pick(length(self.distance), current.distance, given("distance")),
            scale: pick(length(self.scale), current.scale, given("scale")),
            x_curvature: pick(curvature, current.x_curvature, given("x_curvature")),
            swap_eyes: pick(self.swap_eyes, current.swap_eyes, given("swap_eyes")),
            flip_x: pick(self.flip_x, current.flip_x, given("flip_x")),
            flip_y: pick(self.flip_y, current.flip_y, given("flip_y")),
            ambient: pick(self.ambient, current.ambient, given("ambient")),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    version: u32,
    /// Its code, or nothing for the one of the system.
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    screen: SavedScreen,
    /// From later versions, kept as it is.
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

/// The settings file. Writes on a thread of its own, the rest when dropped.
pub struct Settings {
    saved: Saved,
    /// A configuration file given by the user is the only source then.
    ignores_screen: bool,
    writer: Option<(Sender<Saved>, JoinHandle<()>)>,
}

impl Settings {
    /// `ignore_screen` neither uses nor changes the settings of the screen.
    pub fn load(ignore_screen: bool) -> Self {
        let path = std::env::var_os("LOCALAPPDATA")
            .map(|folder| Path::new(&folder).join("VRScreenCap").join("settings.json"));
        Self::load_from(path, ignore_screen)
    }

    fn load_from(path: Option<PathBuf>, ignores_screen: bool) -> Self {
        let saved = path.as_deref().map(read).unwrap_or_default();
        let writer = path.and_then(|path| {
            let (sender, receiver) = channel();
            std::thread::Builder::new()
                .name("settings".into())
                .spawn(move || write_changes(&path, &receiver))
                .map_err(|err| log::error!("Settings will not be saved: {err}"))
                .ok()
                .map(|thread| (sender, thread))
        });
        Self {
            saved,
            ignores_screen,
            writer,
        }
    }

    /// The saved settings, except for what the user has given as an argument.
    pub fn apply(&self, config: &mut AppConfig) {
        self.apply_with(config, &AppConfig::command().get_matches());
    }

    fn apply_with(&self, config: &mut AppConfig, arguments: &ArgMatches) {
        if !self.ignores_screen {
            let given = |id: &str| arguments.value_source(id) == Some(ValueSource::CommandLine);
            config.set_settings(self.saved.screen.apply(config.settings(), given));
        }
    }

    pub fn desktop_stereo_mode(&self) -> StereoMode {
        let saved = self.saved.screen.desktop_stereo_mode;
        saved
            .filter(|_| !self.ignores_screen)
            .unwrap_or(StereoMode::Mono)
    }

    /// What the user has chosen, if this version knows it.
    pub fn language(&self) -> Option<Language> {
        self.saved.language.as_deref().and_then(Language::of_locale)
    }

    pub fn change_language(&mut self, language: Option<Language>) {
        self.update(|saved| saved.language = language.map(|language| language.code().to_owned()));
    }

    pub fn change_screen(&mut self, before: ScreenSettings, after: ScreenSettings) {
        self.update_screen(|screen| screen.change(before, after));
    }

    pub fn change_desktop_stereo_mode(&mut self, mode: StereoMode) {
        self.update_screen(|screen| screen.desktop_stereo_mode = Some(mode));
    }

    pub fn reset_screen(&mut self) {
        self.update_screen(|screen| *screen = SavedScreen::default());
    }

    fn update_screen(&mut self, change: impl FnOnce(&mut SavedScreen)) {
        if !self.ignores_screen {
            self.update(|saved| change(&mut saved.screen));
        }
    }

    fn update(&mut self, change: impl FnOnce(&mut Saved)) {
        let before = self.saved.clone();
        change(&mut self.saved);
        if self.saved != before {
            if let Some((sender, _)) = &self.writer {
                let _ = sender.send(self.saved.clone());
            }
        }
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        if let Some((sender, thread)) = self.writer.take() {
            drop(sender);
            let _ = thread.join();
        }
    }
}

fn read(path: &Path) -> Saved {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Cannot read {}: {err}", path.display());
            }
            return Saved::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(saved) => {
            log::info!("Using the settings in {}", path.display());
            saved
        }
        Err(err) => {
            let backup = path.with_extension("broken.json");
            log::warn!(
                "Cannot use {}, starting with the defaults and keeping it as {}: {err}",
                path.display(),
                backup.display()
            );
            let _ = std::fs::rename(path, backup);
            Saved::default()
        }
    }
}

fn write_changes(path: &Path, changes: &Receiver<Saved>) {
    while let Ok(mut saved) = changes.recv() {
        let ended = loop {
            match changes.recv_timeout(SAVE_DELAY) {
                Ok(newer) => saved = newer,
                Err(err) => break err == RecvTimeoutError::Disconnected,
            }
        };
        if let Err(err) = write(path, saved) {
            log::error!("Cannot save the settings: {err:#}");
        }
        if ended {
            return;
        }
    }
}

/// Whoever reads the file never sees half of it.
fn write(path: &Path, mut saved: Saved) -> anyhow::Result<()> {
    saved.version = saved.version.max(VERSION);
    let folder = path.parent().context("No folder")?;
    std::fs::create_dir_all(folder)?;
    let new = path.with_extension("new.json");
    std::fs::write(&new, serde_json::to_string_pretty(&saved)?)?;
    std::fs::rename(&new, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for each test.
    fn file(test: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("vrscreencap-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder.join("settings.json")
    }

    fn arguments(given: &[&str]) -> (AppConfig, ArgMatches) {
        use clap::Parser;
        let given: Vec<_> = ["vr-screen-cap"].iter().chain(given).collect();
        (
            AppConfig::try_parse_from(&given).unwrap(),
            AppConfig::command().try_get_matches_from(&given).unwrap(),
        )
    }

    #[test]
    fn arguments_come_before_saved_settings_before_defaults() {
        let path = file("order");
        let mut settings = Settings::load_from(Some(path.clone()), false);
        let before = AppConfig::default().settings();
        let after = ScreenSettings {
            distance: 7.5,
            scale: 25.0,
            ..before
        };
        settings.change_screen(before, after);
        settings.change_desktop_stereo_mode(StereoMode::FullSbs);
        // Does not wait for the delay.
        drop(settings);

        let settings = Settings::load_from(Some(path.clone()), false);
        assert_eq!(settings.desktop_stereo_mode(), StereoMode::FullSbs);
        // Given, even though it equals the default.
        let (mut config, matches) = arguments(&["--distance=20"]);
        settings.apply_with(&mut config, &matches);
        assert_eq!((config.distance, config.scale), (20.0, 25.0));
        assert_eq!(config.x_curvature, before.x_curvature);
        // What the user did not touch is not in the file.
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("curvature"));
        drop(settings);

        let mut settings = Settings::load_from(Some(path.clone()), false);
        settings.reset_screen();
        drop(settings);
        let settings = Settings::load_from(Some(path), false);
        let (mut config, matches) = arguments(&[]);
        settings.apply_with(&mut config, &matches);
        assert_eq!(config.settings(), before);
    }

    #[test]
    fn changes_are_saved_while_running() {
        let path = file("running");
        let mut settings = Settings::load_from(Some(path.clone()), false);
        settings.change_desktop_stereo_mode(StereoMode::Sbs);
        std::thread::sleep(SAVE_DELAY + Duration::from_millis(500));
        assert_eq!(
            read(&path).screen.desktop_stereo_mode,
            Some(StereoMode::Sbs)
        );
    }

    #[test]
    fn configuration_file_is_the_only_source() {
        let path = file("config");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = r#"{"screen":{"distance":5.0},"games":{"a":1}}"#;
        std::fs::write(&path, text).unwrap();
        let mut settings = Settings::load_from(Some(path.clone()), true);
        let (mut config, matches) = arguments(&[]);
        settings.apply_with(&mut config, &matches);
        assert_eq!(config.distance, 20.0);
        settings.reset_screen();
        drop(settings);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        let mut settings = Settings::load_from(Some(path.clone()), false);
        settings.reset_screen();
        drop(settings);
        let saved = read(&path);
        assert_eq!(saved.screen, SavedScreen::default());
        assert!(
            saved.other.contains_key("games"),
            "lost by an older version"
        );
    }

    #[test]
    fn language_is_remembered() {
        let path = file("language");
        let german = Language::of_locale("de");
        // It is not a setting of the screen.
        for ignore_screen in [false, true] {
            let mut settings = Settings::load_from(Some(path.clone()), ignore_screen);
            assert_eq!(settings.language(), None);
            settings.change_language(german);
            settings.reset_screen();
            drop(settings);
            let mut settings = Settings::load_from(Some(path.clone()), ignore_screen);
            assert_eq!(settings.language(), german);
            settings.change_language(None);
        }
        assert!(!std::fs::read_to_string(&path).unwrap().contains("language"));

        // From a later version.
        std::fs::write(&path, r#"{"language":"tlh","screen":{"distance":5.0}}"#).unwrap();
        let settings = Settings::load_from(Some(path), false);
        assert_eq!(settings.language(), None);
        assert_eq!(settings.saved.screen.distance, Some(5.0));
        assert_eq!(settings.saved.language.as_deref(), Some("tlh"));
    }

    #[test]
    fn broken_files_do_not_stop_the_start() {
        let path = file("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(read(&path), Saved::default());
        assert!(path.with_extension("broken.json").exists());

        std::fs::write(&path, r#"{"screen":{"distance":-3.0,"scale":30.0}}"#).unwrap();
        let settings = Settings::load_from(Some(path), false);
        let (mut config, matches) = arguments(&[]);
        settings.apply_with(&mut config, &matches);
        assert_eq!((config.distance, config.scale), (20.0, 30.0));
    }
}
