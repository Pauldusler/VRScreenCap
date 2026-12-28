//! Administrator rights. Windows keeps the mouse of a game that runs as administrator
//! away from programs that do not, so the overlay needs them, too.

use std::sync::{Arc, Mutex};

use anyhow::{bail, Context};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HANDLE},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForSingleObject,
            PROCESS_SYNCHRONIZE,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

use super::commands::{AppCommands, AppState};

pub(super) const WAIT_ARGUMENT: &str = "--wait-for-process";
const WAIT_LIMIT_MS: u32 = 15_000;

/// Whether this process runs as administrator.
pub fn is_elevated() -> bool {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let known = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        known.is_ok() && elevation.TokenIsElevated != 0
    }
}

/// Lets Windows ask the user, starts a second instance as administrator, and quits
/// this one. Without the permission, everything stays as it is.
pub fn restart_as_admin(state: &Arc<Mutex<AppState>>) {
    let state = state.clone();
    // Windows only returns once the user has answered.
    let spawned = std::thread::Builder::new()
        .name("restart-as-admin".into())
        .spawn(move || match start_as_admin() {
            Ok(true) => {
                log::info!("Restarting as administrator");
                if let Ok(mut state) = state.lock() {
                    state.message = Some(&AppCommands::Quit);
                }
            }
            Ok(false) => log::info!("Not restarting, the user refused administrator rights"),
            Err(err) => log::error!("Cannot restart as administrator: {err:#}"),
        });
    if let Err(err) = spawned {
        log::error!("Cannot restart as administrator: {err}");
    }
}

fn start_as_admin() -> anyhow::Result<bool> {
    let program = HSTRING::from(std::env::current_exe()?.as_os_str());
    // The log and relative paths depend on it.
    let directory = HSTRING::from(std::env::current_dir()?.as_os_str());
    let arguments = arguments_for_restart(std::env::args().skip(1), std::process::id());
    let arguments = HSTRING::from(arguments);
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            &program,
            &arguments,
            &directory,
            SW_SHOWNORMAL,
        )
    };
    // Up to 32 are errors.
    if result.0 > 32 {
        return Ok(true);
    }
    match unsafe { GetLastError() } {
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(err) => Err(err).context("Windows refuses"),
        Ok(()) => bail!("Windows refuses, error {}", result.0),
    }
}

/// The same ones, and which process has to end first.
fn arguments_for_restart(arguments: impl Iterator<Item = String>, process: u32) -> String {
    arguments
        .filter(|argument| !argument.starts_with(WAIT_ARGUMENT))
        .chain([format!("{WAIT_ARGUMENT}={process}")])
        .map(|argument| quote(&argument))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Undoes what programs do to split their command line: backslashes only count
/// double in front of quotation marks.
fn quote(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        if character == '"' {
            quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
        }
        backslashes = if character == '\\' {
            backslashes + 1
        } else {
            0
        };
        quoted.push(character);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// The previous instance still holds the hotkey and the headset.
pub fn wait_for_process(process: u32) {
    unsafe {
        // Fails if it is gone already.
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, process) {
            WaitForSingleObject(handle, WAIT_LIMIT_MS);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    #[test]
    fn restart_keeps_the_arguments() {
        let arguments = [
            "--distance=5",
            "--wait-for-process=7",
            r"--config-file=C:\My Games\",
            r#"a"b"#,
            "",
        ];
        assert_eq!(
            arguments_for_restart(arguments.iter().map(|a| a.to_string()), 42),
            r#"--distance=5 "--config-file=C:\My Games\\" "a\"b" "" --wait-for-process=42"#
        );
    }

    #[test]
    fn waits_until_the_process_has_ended() {
        let mut process = Command::new("ping")
            .args(["-n", "2", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        wait_for_process(process.id());
        assert!(start.elapsed() > Duration::from_millis(500));
        assert!(process.try_wait().unwrap().is_some());
    }
}
