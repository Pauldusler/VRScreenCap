//! Takes the mouse away from the game while the overlay is open.
//!
//! Two things are needed. A low level hook swallows clicks and keeps the pointer
//! of Windows in place, but raw input still reaches the program with the keyboard
//! focus. Bringing a window of our own to the front would take that, too, but many
//! games slow down to a few frames per second once they are not in front. So an
//! invisible child of the game's window gets the focus: the game stays in front,
//! while Windows delivers raw input to us. Games that ask for raw input at a certain
//! window, as the Unreal Engine does, get it anyway unless the child also captures the
//! mouse.

use std::{
    cell::{Cell, OnceCell},
    sync::mpsc::channel,
    time::Instant,
};

use anyhow::{bail, ensure, Context};
use thread_priority::{set_current_thread_priority, ThreadPriority};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{E_ACCESSDENIED, HWND, LPARAM, LRESULT, POINT, WPARAM},
        UI::{
            HiDpi::{
                GetWindowDpiAwarenessContext, SetThreadDpiAwarenessContext,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
            Input::KeyboardAndMouse::{
                GetCapture, GetFocus, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus,
                UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT, VK_ESCAPE, VK_F10, VK_F9,
            },
            WindowsAndMessaging::{
                CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics, KillTimer,
                PostMessageW, RegisterClassW, SendMessageTimeoutW, SetTimer, SetWindowsHookExW,
                UnhookWindowsHookEx, HHOOK, HWND_MESSAGE, MSG, MSLLHOOKSTRUCT, SMTO_NORMAL,
                SM_CXSCREEN, WH_MOUSE_LL, WM_APP, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
                WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
                WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
                WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_CHILD, WS_EX_NOPARENTNOTIFY,
            },
        },
    },
};

use crate::utils::elevation::is_elevated;

use super::{PanelInput, PANEL_SIZE};

/// Hotkeys.
const TOGGLE_KEY: i32 = 0;
const RESTART_KEY: i32 = 1;

const CLASS: PCWSTR = w!("VRScreenCapOverlayInput");

const TOGGLE: u32 = WM_APP;
const CLOSE: u32 = WM_APP + 1;
/// Posted by the hook, which cannot remove itself while it is running.
const DRAINED: u32 = WM_APP + 2;

const WATCHDOG: usize = 1;
const WATCHDOG_INTERVAL_MS: u32 = 100;

/// Something the mouse did, as far as the overlay is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MouseEvent {
    Move { x: i32, y: i32 },
    Press(u8),
    Release(u8),
    Wheel(i16),
    Other,
}

impl MouseEvent {
    /// `data` is the event of the hook, `pointer` where Windows shows the pointer.
    fn new(message: u32, data: &MSLLHOOKSTRUCT, pointer: POINT) -> Self {
        let extra = (data.mouseData >> 16) as u16;
        match message {
            // The pointer never gets there, so this is the movement since then.
            WM_MOUSEMOVE => Self::Move {
                x: data.pt.x - pointer.x,
                y: data.pt.y - pointer.y,
            },
            WM_LBUTTONDOWN => Self::Press(0),
            WM_LBUTTONUP => Self::Release(0),
            WM_RBUTTONDOWN => Self::Press(1),
            WM_RBUTTONUP => Self::Release(1),
            WM_MBUTTONDOWN => Self::Press(2),
            WM_MBUTTONUP => Self::Release(2),
            WM_XBUTTONDOWN => Self::Press(2 + extra.clamp(1, 2) as u8),
            WM_XBUTTONUP => Self::Release(2 + extra.clamp(1, 2) as u8),
            WM_MOUSEWHEEL => Self::Wheel(extra as i16),
            _ => Self::Other,
        }
    }
}

/// Decides which events other programs may see.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MouseFilter {
    open: bool,
    /// Buttons whose press was swallowed: nobody must see the release either.
    held: u8,
}

impl MouseFilter {
    /// Returns whether to swallow the event.
    fn handle(&mut self, event: MouseEvent) -> bool {
        match event {
            MouseEvent::Press(button) => {
                let bit = 1 << button;
                self.held &= !bit;
                if self.open {
                    self.held |= bit;
                }
                self.open
            }
            // A button that was already down when the overlay opened has to come up
            // for everybody, or Windows would consider it held forever.
            MouseEvent::Release(button) => {
                let bit = 1 << button;
                let swallow = self.held & bit != 0;
                self.held &= !bit;
                swallow
            }
            _ => self.open,
        }
    }

    fn is_needed(&self) -> bool {
        self.open || self.held != 0
    }
}

/// Panel units per pixel of mouse movement. The panel takes up about half as much of
/// the view as the screen, so half of the usual way across the desktop crosses it.
fn pointer_speed() -> f32 {
    let width = unsafe {
        let dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let width = GetSystemMetrics(SM_CXSCREEN);
        SetThreadDpiAwarenessContext(dpi);
        width
    };
    2.0 * PANEL_SIZE.0 / width.max(640) as f32
}

/// The input thread's data. Windows calls back into us from within many of its
/// functions, so nothing here may stay borrowed: hence cells.
#[derive(Default)]
struct InputState {
    filter: Cell<MouseFilter>,
    panel: OnceCell<PanelInput>,
    pointer_speed: Cell<f32>,
    hook: Cell<Option<HHOOK>>,
    window: Cell<HWND>,
    /// The window in front, usually the game's.
    game: Cell<HWND>,
    /// The child of the game's window, while it has the focus.
    focus: Cell<HWND>,
    previous_focus: Cell<HWND>,
    previous_capture: Cell<HWND>,
    /// The game has administrator rights and we do not.
    blocked: Cell<bool>,
    escape_down: Cell<bool>,
}

thread_local! {
    static INPUT: InputState = InputState::default();
}

impl InputState {
    fn toggle(&self) {
        if self.filter.get().open {
            self.close();
        } else if let Err(err) = self.open() {
            log::error!("Cannot open the overlay: {err:#}");
        }
    }

    fn open(&self) -> anyhow::Result<()> {
        self.escape_down.set(false);
        self.pointer_speed.set(pointer_speed());
        // It may still be there, waiting for a button to be released.
        if self.hook.get().is_none() {
            let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) }
                .context("Cannot hook the mouse")?;
            self.hook.set(Some(hook));
        }
        // Before taking the focus, which has to wait for a game that is busy.
        if let Err(err) = self
            .panel
            .get()
            .context("There is no panel")
            .and_then(PanelInput::open)
        {
            self.unhook_if_unneeded();
            return Err(err);
        }
        self.filter.set(MouseFilter {
            open: true,
            ..self.filter.get()
        });
        let start = Instant::now();
        self.game.set(unsafe { GetForegroundWindow() });
        if let Err(err) = self.take_focus() {
            log::warn!("Cannot take the focus, the game may see mouse movements: {err:#}");
            let denied = err
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|err| err.code() == E_ACCESSDENIED);
            if denied && !is_elevated() {
                self.offer_restart();
            }
        }
        unsafe { SetTimer(self.window.get(), WATCHDOG, WATCHDOG_INTERVAL_MS, None) };
        log::info!("Overlay opened in {:?}", start.elapsed());
        Ok(())
    }

    /// Without administrator rights, not even the hook gets the mouse of a game that
    /// has them. Hotkeys still work.
    fn offer_restart(&self) {
        self.blocked.set(true);
        if let Some(panel) = self.panel.get() {
            panel.block();
        }
        let modifiers = MOD_CONTROL | MOD_NOREPEAT;
        let window = self.window.get();
        if let Err(err) = unsafe { RegisterHotKey(window, RESTART_KEY, modifiers, VK_F10.0.into()) }
        {
            log::warn!("Ctrl+F10 is taken, only the tray offers the restart: {err}");
        }
    }

    fn close(&self) {
        let mut filter = self.filter.get();
        if !filter.open {
            return;
        }
        filter.open = false;
        self.filter.set(filter);
        if let Some(panel) = self.panel.get() {
            panel.close();
        }
        let _ = unsafe { KillTimer(self.window.get(), WATCHDOG) };
        if self.blocked.take() {
            let _ = unsafe { UnregisterHotKey(self.window.get(), RESTART_KEY) };
        }
        self.unhook_if_unneeded();
        self.give_focus_back();
        log::info!("Overlay closed");
    }

    /// Windows does not tell us when the game crashes, and the mouse would stay
    /// caught without anything to use it on.
    fn close_if_game_is_gone(&self) {
        let focus = self.focus.get();
        let in_front = unsafe { GetForegroundWindow() } == self.game.get();
        if !in_front || (focus.0 != 0 && unsafe { GetFocus() } != focus) {
            self.close();
        } else if focus.0 != 0 && unsafe { GetCapture() } != focus {
            // The game wants it back.
            unsafe { SetCapture(focus) };
        }
    }

    fn take_focus(&self) -> anyhow::Result<()> {
        unsafe {
            let game = self.game.get();
            ensure!(game.0 != 0, "No window is in front");
            // A child has to treat pixels the way its parent does.
            let own_dpi = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(game));
            // Being its child also connects our input to the game's, without which
            // Windows would not let us move the focus.
            let child = CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                CLASS,
                None,
                WS_CHILD,
                0,
                0,
                0,
                0,
                game,
                None,
                None,
                None,
            );
            let error = windows::core::Error::from_win32();
            SetThreadDpiAwarenessContext(own_dpi);
            if child.0 == 0 {
                return Err(error).context("Cannot create the focus window");
            }
            self.previous_focus.set(GetFocus());
            self.focus.set(child);
            SetFocus(child);
            if GetFocus() != child || GetForegroundWindow() != game {
                self.give_focus_back();
                bail!("Windows refuses");
            }
            self.previous_capture.set(SetCapture(child));
        }
        Ok(())
    }

    fn give_focus_back(&self) {
        let child = self.focus.take();
        if child.0 == 0 {
            return;
        }
        unsafe {
            if GetCapture() == child {
                let previous = self.previous_capture.take();
                if previous.0 != 0 {
                    SetCapture(previous);
                }
                if GetCapture() == child {
                    let _ = ReleaseCapture();
                }
            }
            // Not if the user went on to another window.
            if GetFocus() == child {
                SetFocus(self.previous_focus.get());
            }
            // Fails if the game took it along when it closed.
            let _ = DestroyWindow(child);
        }
    }

    fn unhook_if_unneeded(&self) {
        if self.filter.get().is_needed() {
            return;
        }
        if let Some(hook) = self.hook.take() {
            if let Err(err) = unsafe { UnhookWindowsHookEx(hook) } {
                log::warn!("Cannot remove the mouse hook: {err}");
            }
        }
    }

    /// Returns whether to swallow the event. Every mouse movement in Windows waits
    /// for this, so it has to be quick.
    fn mouse(&self, message: u32, data: &MSLLHOOKSTRUCT) -> bool {
        let mut pointer = data.pt;
        unsafe {
            // `data` is in physical pixels. Windows calls hooks with the setting of
            // the process, so it has to be changed every time.
            let dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = GetCursorPos(&mut pointer);
            SetThreadDpiAwarenessContext(dpi);
        }
        let event = MouseEvent::new(message, data, pointer);

        let mut filter = self.filter.get();
        let swallow = filter.handle(event);
        #[cfg(test)]
        tests::observe(event, data, swallow);
        self.filter.set(filter);
        if filter.open && swallow {
            if let Some(panel) = self.panel.get() {
                panel.mouse(event, self.pointer_speed.get());
            }
        }
        if !filter.is_needed() {
            let _ = unsafe { PostMessageW(self.window.get(), DRAINED, None, None) };
        }
        swallow
    }
}

extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let data = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if INPUT.with(|input| input.mouse(wparam.0 as u32, data)) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    const ESCAPE: usize = VK_ESCAPE.0 as usize;
    INPUT.with(|input| {
        match message {
            WM_HOTKEY if wparam.0 as i32 == RESTART_KEY => {
                if let Some(panel) = input.panel.get() {
                    panel.restart_as_admin();
                }
            }
            WM_HOTKEY | TOGGLE => input.toggle(),
            CLOSE => input.close(),
            WM_TIMER => input.close_if_game_is_gone(),
            DRAINED => input.unhook_if_unneeded(),
            // Only on release: the repeated presses of a held key would reach the game.
            WM_KEYDOWN if wparam.0 == ESCAPE => input.escape_down.set(true),
            WM_KEYUP if wparam.0 == ESCAPE && input.escape_down.get() => input.close(),
            // Switched to another window, or the game was closed.
            WM_KILLFOCUS | WM_DESTROY if window == input.focus.get() => input.close(),
            _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
        LRESULT(0)
    })
}

/// Runs the input thread. Closes the overlay when dropped.
pub struct OverlayInput {
    window: HWND,
}

impl OverlayInput {
    pub(super) fn start(panel: PanelInput) -> anyhow::Result<Self> {
        let (sender, receiver) = channel();
        std::thread::Builder::new()
            .name("overlay-input".into())
            .spawn(move || {
                let window = create(panel);
                let created = window.is_ok();
                let _ = sender.send(window);
                if created {
                    let mut message = MSG::default();
                    // 0 is WM_QUIT, -1 an error.
                    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                        unsafe { DispatchMessageW(&message) };
                    }
                }
            })?;
        let window = receiver.recv().context("The input thread died")??;
        Ok(Self { window })
    }

    /// Opens or closes the overlay.
    pub fn toggle(&self) {
        if let Err(err) = unsafe { PostMessageW(self.window, TOGGLE, None, None) } {
            log::error!("Cannot reach the overlay: {err}");
        }
    }

    /// Something to close the overlay with from another thread.
    pub fn closer(&self) -> impl Fn() + Send + 'static {
        let window = self.window;
        move || {
            if let Err(err) = unsafe { PostMessageW(window, CLOSE, None, None) } {
                log::error!("Cannot close the overlay: {err}");
            }
        }
    }
}

impl Drop for OverlayInput {
    fn drop(&mut self) {
        // Wait, so that the focus is back before the process ends.
        unsafe { SendMessageTimeoutW(self.window, CLOSE, None, None, SMTO_NORMAL, 1000, None) };
    }
}

fn create(panel: PanelInput) -> anyhow::Result<HWND> {
    if set_current_thread_priority(ThreadPriority::Max).is_err() {
        log::warn!("Failed to raise the input thread priority");
    }
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        lpszClassName: CLASS,
        ..Default::default()
    };
    let window = unsafe {
        RegisterClassW(&class);
        CreateWindowExW(
            Default::default(),
            CLASS,
            None,
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )
    };
    if window.0 == 0 {
        return Err(windows::core::Error::from_win32()).context("Cannot create the input window");
    }
    INPUT.with(|input| {
        input.window.set(window);
        let _ = input.panel.set(panel);
    });

    let hotkey = unsafe {
        RegisterHotKey(
            window,
            TOGGLE_KEY,
            MOD_CONTROL | MOD_NOREPEAT,
            VK_F9.0.into(),
        )
    };
    match hotkey {
        Ok(()) => {
            log::info!("Ctrl+F9 opens the overlay");
            INPUT.with(|input| {
                if let Some(panel) = input.panel.get() {
                    panel.set_hotkey_works();
                }
            });
        }
        Err(err) => log::warn!("Ctrl+F9 is taken, the overlay only opens from the tray: {err}"),
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::Relaxed};

    /// Events that did not come from the test but from the user's hand.
    static REAL_EVENTS: AtomicU32 = AtomicU32::new(0);
    /// Events that got past the hook while it was there.
    static PASSED_EVENTS: AtomicU32 = AtomicU32::new(0);
    static MOVED_X: AtomicI32 = AtomicI32::new(0);
    static MOVED_Y: AtomicI32 = AtomicI32::new(0);

    pub(super) fn observe(event: MouseEvent, data: &MSLLHOOKSTRUCT, swallow: bool) {
        if let MouseEvent::Move { x, y } = event {
            MOVED_X.fetch_add(x, Relaxed);
            MOVED_Y.fetch_add(y, Relaxed);
        }
        const INJECTED: u32 = 1;
        REAL_EVENTS.fetch_add(u32::from(data.flags & INJECTED == 0), Relaxed);
        PASSED_EVENTS.fetch_add(u32::from(!swallow), Relaxed);
    }

    struct PrintLog(Instant);
    impl log::Log for PrintLog {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            println!("LOG {:?}: {}", self.0.elapsed(), record.args());
        }
        fn flush(&self) {}
    }

    const MOVE: MouseEvent = MouseEvent::Move { x: 1, y: 1 };

    #[test]
    fn open_overlay_swallows_everything() {
        let mut filter = MouseFilter {
            open: true,
            held: 0,
        };
        for event in [
            MOVE,
            MouseEvent::Press(0),
            MouseEvent::Release(0),
            MouseEvent::Wheel(120),
            MouseEvent::Other,
        ] {
            assert!(filter.handle(event), "{event:?}");
        }
        filter.open = false;
        assert!(!filter.is_needed());
        assert!(!filter.handle(MOVE));
    }

    #[test]
    fn button_held_while_opening_is_released_for_everybody() {
        let mut filter = MouseFilter {
            open: true,
            held: 0,
        };
        assert!(!filter.handle(MouseEvent::Release(0)));
    }

    #[test]
    fn button_held_while_closing_is_swallowed_to_the_end() {
        let mut filter = MouseFilter {
            open: true,
            held: 0,
        };
        assert!(filter.handle(MouseEvent::Press(1)));
        filter.open = false;
        assert!(filter.is_needed());
        assert!(!filter.handle(MOVE));
        assert!(!filter.handle(MouseEvent::Press(0)));
        assert!(filter.handle(MouseEvent::Release(1)));
        assert!(!filter.is_needed());
    }

    #[test]
    fn movement_is_relative_to_the_resting_pointer() {
        let data = MSLLHOOKSTRUCT {
            pt: POINT { x: 95, y: -3 },
            mouseData: (-120i16 as u16 as u32) << 16,
            ..Default::default()
        };
        let pointer = POINT { x: 100, y: 0 };
        assert_eq!(
            MouseEvent::new(WM_MOUSEMOVE, &data, pointer),
            MouseEvent::Move { x: -5, y: -3 }
        );
        assert_eq!(
            MouseEvent::new(WM_MOUSEWHEEL, &data, pointer),
            MouseEvent::Wheel(-120)
        );
    }

    /// Stands in for a game in a process of its own: prints the mouse input it gets
    /// until it is killed. Started by the test below.
    #[test]
    #[ignore]
    fn fake_game() {
        use windows::Win32::UI::{
            Input::{RegisterRawInputDevices, RAWINPUTDEVICE},
            WindowsAndMessaging::{
                WM_ACTIVATE, WM_ACTIVATEAPP, WM_INPUT, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
            },
        };
        if std::env::var_os("VRSC_FAKE_GAME").is_none() {
            return;
        }
        extern "system" fn proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            match message {
                WM_INPUT => println!("\nGAME raw"),
                WM_LBUTTONDOWN => {
                    println!("\nGAME click");
                    if std::env::var_os("VRSC_UNREAL_GAME").is_some() {
                        unsafe { SetCapture(window) };
                    }
                }
                WM_KEYDOWN => println!("\nGAME key"),
                WM_ACTIVATE | WM_ACTIVATEAPP => println!("\nGAME active {}", w.0 & 0xffff != 0),
                WM_TIMER => {
                    println!(
                        "\nGAME front {}",
                        unsafe { GetForegroundWindow() } == window
                    );
                    println!("\nGAME captured {}", unsafe { GetCapture() } == window);
                    // A game that only gets to its messages now and then.
                    if std::env::var_os("VRSC_SLOW_GAME").is_some() {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                }
                _ => {}
            }
            unsafe { DefWindowProcW(window, message, w, l) }
        }
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(proc),
                lpszClassName: w!("VRScreenCapFakeGame"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WS_EX_TOPMOST,
                class.lpszClassName,
                w!("Fake game"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                400,
                400,
                None,
                None,
                None,
                None,
            );
            RegisterRawInputDevices(
                &[RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 2,
                    // The way the Unreal Engine does it.
                    hwndTarget: if std::env::var_os("VRSC_UNREAL_GAME").is_some() {
                        window
                    } else {
                        HWND(0)
                    },
                    ..Default::default()
                }],
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            )
            .unwrap();
            SetTimer(window, 1, 50, None);
            println!("\nGAME window {}", window.0);
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                DispatchMessageW(&message);
            }
        }
    }

    /// Moves the real mouse and takes the focus for a few seconds, once nobody has
    /// used the computer for a moment: `cargo test -- --ignored --nocapture mouse_stays_away`
    #[test]
    #[ignore]
    fn mouse_stays_away_from_the_game() {
        play_against_the_overlay(None);
    }

    #[test]
    #[ignore]
    fn mouse_stays_away_from_an_unreal_game() {
        play_against_the_overlay(Some("VRSC_UNREAL_GAME"));
    }

    #[test]
    #[ignore]
    fn mouse_stays_away_from_a_slow_game() {
        play_against_the_overlay(Some("VRSC_SLOW_GAME"));
    }

    fn play_against_the_overlay(kind: Option<&str>) {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
            sync::{Arc, Mutex},
            time::Duration,
        };
        use windows::Win32::UI::{
            Input::KeyboardAndMouse::{
                GetLastInputInfo, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
                KEYBDINPUT, KEYEVENTF_KEYUP, LASTINPUTINFO, MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
                VK_CONTROL,
            },
            WindowsAndMessaging::SetCursorPos,
        };

        let hotkey_is_free;
        unsafe {
            // A running VRScreenCap would answer instead.
            hotkey_is_free = RegisterHotKey(None, 1, MOD_CONTROL, VK_F9.0.into()).is_ok();
            let _ = UnregisterHotKey(None, 1);
        }
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let slowest = Cell::new(Duration::ZERO);
        let mouse = |flags: MOUSE_EVENT_FLAGS, dx| {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            // Returns once the hooks are done.
            let start = Instant::now();
            unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            slowest.set(slowest.get().max(start.elapsed()));
            std::thread::sleep(Duration::from_millis(20));
        };
        let key = |key: VIRTUAL_KEY, up: bool| {
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: key,
                        dwFlags: if up {
                            KEYEVENTF_KEYUP
                        } else {
                            Default::default()
                        },
                        ..Default::default()
                    },
                },
            };
            unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            std::thread::sleep(Duration::from_millis(20));
        };
        let settle = || std::thread::sleep(Duration::from_millis(500));
        let play = || {
            for _ in 0..10 {
                mouse(MOUSEEVENTF_MOVE, 5);
            }
            mouse(MOUSEEVENTF_LEFTDOWN, 0);
            mouse(MOUSEEVENTF_LEFTUP, 0);
        };
        let pointer = || {
            let mut point = POINT::default();
            unsafe { GetCursorPos(&mut point) }.unwrap();
            (point.x, point.y)
        };

        let mut game = Command::new(std::env::current_exe().unwrap());
        if let Some(kind) = kind {
            game.env(kind, "1");
        }
        let mut game = game
            .args(["--ignored", "--nocapture", "fake_game"])
            .env("VRSC_FAKE_GAME", "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let output = BufReader::new(game.stdout.take().unwrap());
        let sink = lines.clone();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if let Some(line) = line.strip_prefix("GAME ") {
                    sink.lock().unwrap().push(line.to_owned());
                }
            }
        });
        let take = || {
            settle();
            std::mem::take(&mut *lines.lock().unwrap())
        };
        let count = |lines: &[String], what| lines.iter().filter(|line| *line == what).count();
        settle();
        settle();
        let last_input = || {
            let mut info = LASTINPUTINFO {
                cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
                ..Default::default()
            };
            assert!(unsafe { GetLastInputInfo(&mut info) }.as_bool());
            info.dwTime
        };
        let mut idle = 0;
        for _ in 0..60 {
            let before = last_input();
            settle();
            idle = if last_input() == before { idle + 1 } else { 0 };
            if idle == 4 {
                break;
            }
        }
        if idle < 4 {
            game.kill().unwrap();
            panic!("The computer is in use");
        }

        let _ = log::set_boxed_logger(Box::new(PrintLog(Instant::now())));
        log::set_max_level(log::LevelFilter::Info);
        let (events, _received) = channel();
        let overlay = OverlayInput::start(PanelInput {
            events,
            commands: channel().0,
            shared: Arc::new(crate::overlay::Shared::new()),
            moving: Cell::new(false),
        })
        .unwrap();
        // A click brings the game to the front, as it would be while playing.
        unsafe { SetCursorPos(200, 200) }.unwrap();
        mouse(MOUSEEVENTF_LEFTDOWN, 0);
        mouse(MOUSEEVENTF_LEFTUP, 0);
        take();

        play();
        let before = take();
        let hotkey = || {
            if !hotkey_is_free {
                overlay.toggle();
                return;
            }
            key(VK_CONTROL, false);
            key(VK_F9, false);
            key(VK_F9, true);
            key(VK_CONTROL, true);
        };
        hotkey();
        let opened = take();
        let resting = pointer();
        log::info!("Playing while open");
        slowest.set(Duration::ZERO);
        play();
        key(VK_F9, false);
        key(VK_F9, true);
        let slowest_open = slowest.get();
        let while_open = take();
        let moved_to = pointer();
        let moved_by = (MOVED_X.load(Relaxed), MOVED_Y.load(Relaxed));
        log::info!(
            "Played: moved by {moved_by:?}, {} real events, {} got past the hook",
            REAL_EVENTS.load(Relaxed),
            PASSED_EVENTS.load(Relaxed)
        );
        hotkey();
        let closed = take();
        play();
        let after = take();

        // For comparison: the hook alone, without taking the focus.
        let hook_only = std::thread::spawn(|| {
            extern "system" fn swallow(_: i32, _: WPARAM, _: LPARAM) -> LRESULT {
                LRESULT(1)
            }
            let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(swallow), None, 0) }.unwrap();
            let end = std::time::Instant::now() + Duration::from_secs(1);
            let mut message = MSG::default();
            while std::time::Instant::now() < end {
                use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};
                unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) };
                std::thread::sleep(Duration::from_millis(1));
            }
            unsafe { UnhookWindowsHookEx(hook) }.unwrap();
        });
        std::thread::sleep(Duration::from_millis(100));
        play();
        hook_only.join().unwrap();
        let hooked = take();

        // A game that dies must not take the mouse with it.
        hotkey();
        settle();
        let resting_again = pointer();
        mouse(MOUSEEVENTF_MOVE, 5);
        assert_eq!(pointer(), resting_again, "the overlay did not open again");
        game.kill().unwrap();
        game.wait().unwrap();
        let killed = Instant::now();
        log::info!("The game is gone");
        while pointer() == resting_again && killed.elapsed() < Duration::from_secs(3) {
            mouse(MOUSEEVENTF_MOVE, 5);
        }
        log::info!("The mouse is free after {:?}", killed.elapsed());
        assert!(
            killed.elapsed() < Duration::from_secs(1),
            "the mouse was caught"
        );
        drop(overlay);
        for (phase, lines) in [
            ("before", &before),
            ("opened", &opened),
            ("while open", &while_open),
            ("closed", &closed),
            ("after", &after),
            ("hook only", &hooked),
        ] {
            println!(
                "{phase}: raw {}, clicks {}, keys {}, in front {}, behind {}, {:?}",
                count(lines, "raw"),
                count(lines, "click"),
                count(lines, "key"),
                count(lines, "front true"),
                count(lines, "front false"),
                lines
                    .iter()
                    .filter(|line| line.starts_with("active"))
                    .collect::<Vec<_>>()
            );
        }
        println!("pointer {resting:?} -> {moved_to:?}, slowest event {slowest_open:?}");
        assert!(count(&before, "raw") > 0 && count(&before, "click") > 0);
        assert!(count(&while_open, "front true") > 0);
        assert!(while_open
            .iter()
            .all(|line| line == "front true" || line == "captured false"));
        // It gets back what it had, without another click.
        let captured = |lines: &[String]| {
            let last = lines.iter().rfind(|line| line.starts_with("captured"));
            last.cloned()
        };
        println!("{:?} -> {:?}", captured(&before), captured(&closed));
        assert!(captured(&before).is_some());
        assert_eq!(captured(&before), captured(&closed));
        assert_eq!(resting, moved_to);
        if REAL_EVENTS.load(Relaxed) == 0 {
            // 50, but Windows accelerates.
            assert!(
                (10..200).contains(&moved_by.0) && moved_by.1 == 0,
                "{moved_by:?}"
            );
        }
        for lines in [&opened, &closed] {
            assert_eq!(
                count(lines, "active false") + count(lines, "front false"),
                0
            );
        }
        assert!(count(&after, "raw") > 0 && count(&after, "click") > 0);
    }
}
