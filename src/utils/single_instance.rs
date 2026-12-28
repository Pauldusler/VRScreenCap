//! Only one instance at a time: the headset can show a single screen.
//!
//! Starting the same program again changes nothing. Anything else takes over from the
//! running instance: another version, other arguments, or administrator rights.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use windows::{
    core::{w, PWSTR},
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                CreateMutexW, GetCurrentProcess, GetProcessTimes, OpenMutexW, OpenProcess,
                QueryFullProcessImageNameW, ReleaseMutex, TerminateProcess, WaitForSingleObject,
                PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE, SYNCHRONIZATION_SYNCHRONIZE,
            },
        },
        UI::WindowsAndMessaging::{
            FindWindowExW, GetWindowThreadProcessId, PostMessageW, SendMessageTimeoutW,
            SMTO_ABORTIFHUNG, WM_APP, WM_CLOSE,
        },
    },
};

use super::{
    close_window,
    commands::{AppCommands, AppState},
    elevation::{is_elevated, WAIT_ARGUMENT},
};

const PROGRAM: &str = "vr-screen-cap.exe";

/// Sent to the window of a running instance, with the identity of the new one and
/// whether that has administrator rights.
pub(super) const ASK: u32 = WM_APP + 1;
/// The answers. Versions without this give `NEEDED`.
const NEEDED: usize = 0;
const NOT_NEEDED: usize = 1;
/// Still waits for its turn to decide, or has decided to end.
const NOT_RUNNING: usize = 2;

/// For an instance to open its window, which it does first. Early versions have none.
const START_TIME: Duration = Duration::from_secs(1);
const ANSWER_TIME_MS: u32 = 2000;
/// For the others to decide, one after the other.
const TURN_TIME_MS: u32 = 30_000;
/// To save the settings and let go of the headset.
const CLOSE_TIME: Duration = Duration::from_secs(5);
const KILL_TIME: Duration = Duration::from_secs(2);

/// Makes sure that no other instance is running. Returns false if this one has to
/// end instead.
pub fn claim(state: &Mutex<AppState>) -> bool {
    // Before anybody replaces the file.
    identity();
    // Several may have been started at once.
    let turn = Turn::wait();
    let claimed = replace_others();
    if claimed {
        if let Ok(mut state) = state.lock() {
            state.running = true;
        }
    }
    drop(turn);
    claimed
}

fn replace_others() -> bool {
    let mut is_needed = true;
    let mut running = vec![];
    for other in other_instances() {
        match other.ask() {
            NOT_RUNNING => {}
            NOT_NEEDED if is_needed => {
                log::info!(
                    "Already running as process {}, ending this one",
                    other.process
                );
                is_needed = false;
            }
            _ => running.push(other),
        }
    }
    for other in running {
        let path = other.path().unwrap_or_default();
        log::info!(
            "Taking over from process {}, {}",
            other.process,
            path.display()
        );
        if !other.end() {
            log::error!("It cannot be closed, ending this one. Does it run as administrator?");
            is_needed = false;
        }
    }
    is_needed
}

/// Only one instance at a time looks for the others.
struct Turn(HANDLE);

impl Turn {
    fn wait() -> Option<Self> {
        let name = w!("Local\\VRScreenCapStart");
        // An administrator's may only be opened, not created again.
        let mutex = unsafe {
            CreateMutexW(None, false, name)
                .or_else(|_| OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, name))
        };
        match mutex {
            Ok(mutex) => {
                // Also if its owner has crashed.
                unsafe { WaitForSingleObject(mutex, TURN_TIME_MS) };
                Some(Self(mutex))
            }
            Err(err) => {
                log::warn!("Cannot wait for other instances that are starting: {err}");
                None
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe {
            // Fails if it took too long to get.
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// How a running instance answers `ASK`.
pub(super) fn answer(identity_of_new: usize, is_new_elevated: bool, state: &mut AppState) -> usize {
    if !state.running {
        return NOT_RUNNING;
    }
    let needed = identity_of_new != identity()
        || (is_new_elevated && !is_elevated())
        || state.quitting
        || state.quit_requested();
    if needed {
        return NEEDED;
    }
    log::info!("Started again, but already running");
    state.message = Some(&AppCommands::ShowHint);
    NOT_NEEDED
}

/// The same for the same file with the same arguments.
fn identity() -> usize {
    static IDENTITY: OnceLock<usize> = OnceLock::new();
    *IDENTITY.get_or_init(|| {
        let path = std::env::current_exe().unwrap_or_default();
        let file = path.metadata().ok();
        let version = file.map(|file| (file.len(), file.modified().ok()));
        let path = path.to_string_lossy().to_lowercase();
        hash((path, version, relevant(std::env::args().skip(1))))
    })
}

fn relevant(arguments: impl Iterator<Item = String>) -> Vec<String> {
    arguments
        .filter(|argument| !argument.starts_with(WAIT_ARGUMENT))
        .collect()
}

fn hash(value: impl Hash) -> usize {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish() as usize
}

struct Instance {
    process: u32,
    /// Not for all processes if they run as administrator and we do not.
    handle: Option<HANDLE>,
}

impl Instance {
    fn new(process: u32) -> Self {
        let basic = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let handle = [basic | PROCESS_TERMINATE, basic]
            .into_iter()
            .find_map(|access| unsafe { OpenProcess(access, false, process) }.ok());
        Self { process, handle }
    }

    fn start_time(&self) -> Option<u64> {
        start_time(self.handle?)
    }

    fn path(&self) -> Option<PathBuf> {
        let mut name = [0; 1024];
        let mut length = name.len() as u32;
        let buffer = PWSTR(name.as_mut_ptr());
        unsafe {
            QueryFullProcessImageNameW(self.handle?, PROCESS_NAME_WIN32, buffer, &mut length)
        }
        .ok()?;
        Some(std::ffi::OsString::from_wide(&name[..length as usize]).into())
    }

    /// Whether it ends within this time.
    fn ends_within(&self, time: Duration) -> bool {
        if let Some(handle) = self.handle {
            return unsafe { WaitForSingleObject(handle, time.as_millis() as u32) }
                == WAIT_OBJECT_0;
        }
        wait_for(time, || {
            (!processes().contains(&self.process)).then_some(())
        })
        .is_some()
    }

    fn window(&self) -> Option<HWND> {
        close_windows()
            .into_iter()
            .find(|&(_, process)| process == self.process)
            .map(|(window, _)| window)
    }

    /// Whether it needs this instance.
    fn ask(&self) -> usize {
        let window = wait_for(START_TIME, || {
            let ended = self.handle.is_some() && self.ends_within(Duration::ZERO);
            self.window().map(Some).or(ended.then_some(None))
        });
        let window = match window {
            Some(Some(window)) => window,
            Some(None) => return NOT_RUNNING,
            None => return NEEDED,
        };
        let mut answer = NEEDED;
        unsafe {
            SendMessageTimeoutW(
                window,
                ASK,
                WPARAM(identity()),
                LPARAM(is_elevated().into()),
                SMTO_ABORTIFHUNG,
                ANSWER_TIME_MS,
                Some(&mut answer),
            )
        };
        answer
    }

    /// Returns whether it is gone.
    fn end(&self) -> bool {
        if let Some(window) = self.window() {
            let asked = unsafe { PostMessageW(window, WM_CLOSE, None, None) };
            if asked.is_ok() && self.ends_within(CLOSE_TIME) {
                return true;
            }
        }
        // It hangs, or is too old to have a window for this.
        log::warn!("Process {} does not close by itself", self.process);
        if let Some(handle) = self.handle {
            if let Err(err) = unsafe { TerminateProcess(handle, 0) } {
                log::warn!("Cannot end process {}: {err}", self.process);
            }
        }
        self.ends_within(KILL_TIME)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(handle) = self.handle {
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

fn other_instances() -> Vec<Instance> {
    let own = std::process::id();
    let own_start = start_time(unsafe { GetCurrentProcess() });
    // Also those whose file was renamed.
    let with_window: Vec<_> = close_windows().into_iter().map(|(_, id)| id).collect();
    let mut found = processes();
    found.extend(&with_window);
    found.sort();
    found.dedup();
    found
        .into_iter()
        .filter(|&process| process != own && session(process) == session(own))
        .map(Instance::new)
        // A newer one without a window is just starting and will find this one.
        .filter(|other| with_window.contains(&other.process) || other.start_time() <= own_start)
        .collect()
}

/// All processes with the name of this program.
fn processes() -> Vec<u32> {
    let mut found = vec![];
    unsafe {
        let snapshot = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                log::warn!("Cannot look for other instances: {err}");
                return found;
            }
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() {
            let name = entry.szExeFile.split(|&unit| unit == 0).next();
            let name = String::from_utf16_lossy(name.unwrap_or_default());
            if name.eq_ignore_ascii_case(PROGRAM) {
                found.push(entry.th32ProcessID);
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

/// The windows of all instances, with their processes.
fn close_windows() -> Vec<(HWND, u32)> {
    let mut found = vec![];
    let mut window = HWND::default();
    loop {
        window = unsafe { FindWindowExW(None, window, close_window::CLASS, None) };
        if window.0 == 0 {
            return found;
        }
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        found.push((window, process));
    }
}

/// Other users have headsets of their own.
fn session(process: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(process, &mut session) }.ok()?;
    Some(session)
}

fn start_time(process: HANDLE) -> Option<u64> {
    let mut start = FILETIME::default();
    let (mut exit, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut start, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

fn wait_for<T>(time: Duration, mut look: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + time;
    loop {
        let found = look();
        if found.is_some() || Instant::now() >= end {
            return found;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_start_is_redundant() {
        let mut state = AppState::default();
        assert_eq!(answer(identity(), false, &mut state), NOT_RUNNING);
        state.running = true;
        assert_eq!(answer(identity() ^ 1, false, &mut state), NEEDED);
        assert!(state.message.is_none());
        assert_eq!(answer(identity(), is_elevated(), &mut state), NOT_NEEDED);
        assert!(matches!(state.message, Some(AppCommands::ShowHint)));
        if !is_elevated() {
            assert_eq!(answer(identity(), true, &mut state), NEEDED);
        }
        // About to end: the new one is needed.
        state.message = Some(&AppCommands::Quit);
        assert_eq!(answer(identity(), false, &mut state), NEEDED);
        assert!(state.quit_requested());
        state = AppState {
            running: true,
            quitting: true,
            ..Default::default()
        };
        assert_eq!(answer(identity(), false, &mut state), NEEDED);

        let arguments = |list: &[&str]| relevant(list.iter().map(|text| text.to_string()));
        assert_eq!(
            hash(arguments(&["--distance=5", "--wait-for-process=7"])),
            hash(arguments(&["--distance=5"]))
        );
        assert_ne!(hash(arguments(&["--distance=5"])), hash(arguments(&[])));
    }

    #[test]
    fn processes_can_be_examined() {
        let own = Instance::new(std::process::id());
        assert_eq!(own.path(), std::env::current_exe().ok());
        assert!(own.start_time().is_some());
        assert!(!own.ends_within(Duration::ZERO));
        assert!(session(own.process).is_some());
    }
}
