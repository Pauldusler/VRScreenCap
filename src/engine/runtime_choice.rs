//! Goes around SteamVR if the headset has a runtime of its own.
//!
//! With a Meta headset, SteamVR hands its pictures to Meta's runtime, which shows them.
//! The step in between takes computing time and video memory from the game, and
//! resampling the picture once more blurs it.

use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_READ, RRF_RT_REG_SZ,
    },
};

use crate::utils::elevation::is_elevated;

/// Makes the OpenXR loader use this manifest instead of the active one.
const RUNTIME_VARIABLE: &str = "XR_RUNTIME_JSON";
const MAX_PATH_LENGTH: usize = 1024;

/// The manifest of Meta's runtime if SteamVR is the active one.
pub fn meta_behind_steamvr() -> Option<String> {
    if std::env::var_os(RUNTIME_VARIABLE).is_some() {
        return None;
    }
    let manifest = choose(&active_runtime()?, available_runtimes())?;
    if is_elevated() {
        log::info!("Using SteamVR: OpenXR gives administrators no other choice");
        return None;
    }
    std::path::Path::new(&manifest).exists().then_some(manifest)
}

/// For all instances that are created from now on. `None` is the active runtime.
pub fn use_runtime(manifest: Option<&str>) {
    match manifest {
        Some(manifest) => std::env::set_var(RUNTIME_VARIABLE, manifest),
        None => std::env::remove_var(RUNTIME_VARIABLE),
    }
}

fn choose(active: &str, available: Vec<String>) -> Option<String> {
    let is_file = |manifest: &str, name: &str| {
        let file = manifest.rsplit(['\\', '/']).next();
        file.is_some_and(|file| file.eq_ignore_ascii_case(name))
    };
    if !is_file(active, "steamxr_win64.json") {
        return None;
    }
    let mut available = available.into_iter();
    available.find(|manifest| is_file(manifest, "oculus_openxr_64.json"))
}

fn active_runtime() -> Option<String> {
    let mut path = [0u16; MAX_PATH_LENGTH];
    let mut size = std::mem::size_of_val(&path) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Khronos\OpenXR\1"),
            w!("ActiveRuntime"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()?;
    unsafe { PCWSTR(path.as_ptr()).to_string() }.ok()
}

/// The names of the values are the manifests.
fn available_runtimes() -> Vec<String> {
    let mut key = HKEY::default();
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Khronos\OpenXR\1\AvailableRuntimes"),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if opened.is_err() {
        return vec![];
    }
    let mut runtimes = vec![];
    for index in 0.. {
        let mut name = [0u16; MAX_PATH_LENGTH];
        let mut length = name.len() as u32;
        let (mut disabled, mut size) = (0u32, std::mem::size_of::<u32>() as u32);
        let read = unsafe {
            RegEnumValueW(
                key,
                index,
                PWSTR(name.as_mut_ptr()),
                &mut length,
                None,
                None,
                Some(std::ptr::from_mut(&mut disabled).cast()),
                Some(&mut size),
            )
        };
        if read.is_err() {
            break;
        }
        if disabled == 0 {
            runtimes.push(String::from_utf16_lossy(&name[..length as usize]));
        }
    }
    let _ = unsafe { RegCloseKey(key) };
    runtimes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_steamvr_is_replaced_and_only_by_metas_runtime() {
        const STEAMVR: &str = r"D:\Steam\steamapps\common\SteamVR\steamxr_win64.json";
        const META: &str = r"C:\Program Files\Oculus\Support\oculus-runtime\oculus_openxr_64.json";
        const OTHER: &str = r"C:\Program Files\Virtual Desktop Streamer\OpenXR\virtualdesktop.json";
        let all = || [STEAMVR, OTHER, META].map(String::from).to_vec();
        assert_eq!(choose(STEAMVR, all()).as_deref(), Some(META));
        assert_eq!(choose(META, all()), None);
        assert_eq!(choose(OTHER, all()), None);
        assert_eq!(choose(STEAMVR, vec![STEAMVR.into(), OTHER.into()]), None);
    }

    /// `cargo test -- --ignored --nocapture registry`
    #[test]
    #[ignore]
    fn runtimes_in_the_registry() {
        println!("active: {:?}", active_runtime());
        println!("available: {:?}", available_runtimes());
        println!("instead: {:?}", meta_behind_steamvr());
    }
}
