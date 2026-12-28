#[cfg(target_os = "windows")]
pub mod close_window;
pub mod commands;
#[cfg(target_os = "windows")]
pub mod elevation;
pub mod external_texture;
#[cfg(not(target_os = "android"))]
pub mod logging;
#[cfg(target_os = "windows")]
pub mod single_instance;
#[cfg(not(any(target_os = "android", target_os = "linux")))]
pub mod tray;

#[cfg(not(feature = "dist"))]
pub mod validation;
