//! Lets other programs close the application gracefully.
//!
//! .NET's `Process.CloseMainWindow()` and `taskkill` without `/F` send WM_CLOSE to
//! a window. .NET only considers visible ones without an owner, which rules out
//! the window of the tray icon. The one created here counts as visible, but has
//! no size and appears neither in the taskbar nor in Alt+Tab.

use std::{
    cell::RefCell,
    sync::{mpsc::channel, Arc, Mutex},
};

use anyhow::Context;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
            ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DispatchMessageW,
            GetMessageW, RegisterClassW, ShowWindow, MSG, MSGFLT_ALLOW, SW_SHOWNOACTIVATE,
            WM_CLOSE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        },
    },
};

use super::{
    commands::{AppCommands, AppState},
    single_instance,
};

pub(super) const CLASS: PCWSTR = w!("VRScreenCapCloseWindow");

thread_local!(static STATE: RefCell<Option<Arc<Mutex<AppState>>>> = RefCell::new(None));

/// Opens the window on a thread of its own, where it stays until the process ends.
pub(crate) fn open(state: &Arc<Mutex<AppState>>) -> anyhow::Result<()> {
    let state = state.clone();
    let (sender, receiver) = channel();
    std::thread::Builder::new()
        .name("close-window".into())
        .spawn(move || {
            STATE.with(|cell| *cell.borrow_mut() = Some(state));
            let window = create();
            let created = window.is_ok();
            let _ = sender.send(window.map(|_| ()));
            if created {
                let mut message = MSG::default();
                // 0 is WM_QUIT, -1 an error.
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                    unsafe { DispatchMessageW(&message) };
                }
            }
        })?;
    receiver.recv().context("The window thread died")?
}

fn create() -> anyhow::Result<HWND> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        lpszClassName: CLASS,
        ..Default::default()
    };
    let window = unsafe {
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.lpszClassName,
            w!("VR Screen Cap"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    };
    if window.0 == 0 {
        return Err(windows::core::Error::from_win32()).context("Cannot create the close window");
    }
    // Also for programs without administrator rights if we have them.
    for message in [WM_CLOSE, single_instance::ASK] {
        let allowed = unsafe { ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, None) };
        if let Err(err) = allowed {
            log::warn!("Only administrators can close VRScreenCap gracefully: {err}");
        }
    }
    unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
    Ok(window)
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_CLOSE {
        log::info!("Asked to close by another program");
        STATE.with(|cell| {
            if let Some(Ok(mut state)) = cell.borrow().as_ref().map(|state| state.lock()) {
                state.message = Some(&AppCommands::Quit);
            }
        });
        // The window stays, the main loop shuts everything down.
        return LRESULT(0);
    }
    if message == single_instance::ASK {
        let answer = STATE.with(|cell| {
            let state = cell.borrow();
            let mut state = state.as_ref()?.lock().ok()?;
            Some(single_instance::answer(wparam.0, lparam.0 != 0, &mut state))
        });
        return LRESULT(answer.unwrap_or_default() as isize);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{
            FindWindowW, GetWindow, GetWindowRect, IsWindowVisible, SendMessageW, GW_OWNER,
        },
    };

    #[test]
    fn close_message_quits_the_app() {
        let state = Arc::new(Mutex::new(AppState::default()));
        open(&state).unwrap();
        let window = unsafe { FindWindowW(CLASS, None) };
        assert_ne!(window.0, 0);

        // What .NET requires of a main window.
        assert!(unsafe { IsWindowVisible(window) }.as_bool());
        assert_eq!(unsafe { GetWindow(window, GW_OWNER) }.0, 0);
        let mut area = RECT::default();
        unsafe { GetWindowRect(window, &mut area) }.unwrap();
        assert_eq!((area.right, area.bottom), (area.left, area.top));

        unsafe { SendMessageW(window, WM_CLOSE, None, None) };
        assert!(state.lock().unwrap().quit_requested());
    }
}
