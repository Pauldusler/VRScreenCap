//! Settings that can be changed in the headset while a game is running.
//!
//! Three threads work together: the input thread catches the mouse, the panel
//! thread draws the settings into memory, and the render loop shows the result.
//! The render loop must never wait for one of the others.

use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{channel, Receiver, Sender},
        Arc, Mutex, TryLockError,
    },
};

use anyhow::Context;

use crate::{config::ScreenSettings, loaders::StereoMode, utils::commands::AppCommands};

use self::input::{MouseEvent, OverlayInput};

mod input;
mod ui;

/// Size of the panel in the units of `overlay.slint`.
pub const PANEL_SIZE: (f32, f32) = (720.0, 560.0);
const SCALE: u32 = 2;
pub const PANEL_PIXELS: (u32, u32) = (PANEL_SIZE.0 as u32 * SCALE, PANEL_SIZE.1 as u32 * SCALE);

/// Position in the panel, from its top left corner.
type Position = (f32, f32);

#[derive(Clone, Copy, Debug, PartialEq)]
enum PanelEvent {
    Opened(Position),
    Move(Position),
    Press(Position),
    Release(Position),
    Wheel(Position, i16),
    Closed,
    /// The game has administrator rights and we do not, so the mouse does not arrive.
    Blocked,
    /// Tell how to open the overlay, for a few seconds.
    Hint,
    State(PanelState),
}

/// Where the picture comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The shared texture that games with a 3D mod provide.
    Katanga,
    Desktop,
    Nothing,
}

/// What the panel shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelState {
    pub settings: ScreenSettings,
    pub source: Source,
    pub stereo_mode: StereoMode,
}

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    #[cfg(test)]
    pub const PANEL: Self = Self {
        x: 0,
        y: 0,
        width: PANEL_PIXELS.0,
        height: PANEL_PIXELS.1,
    };

    fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }
}

struct Picture {
    /// RGBA, multiplied with alpha.
    pixels: Vec<[u8; 4]>,
    /// What the render loop has not seen yet.
    changed: Option<Area>,
}

/// What the threads know of each other.
struct Shared {
    open: AtomicBool,
    blocked: AtomicBool,
    /// The panel shows the hint. It does not take the mouse.
    hint: AtomicBool,
    hotkey_works: AtomicBool,
    /// Two `f32`.
    pointer: AtomicU64,
    picture: Mutex<Picture>,
}

impl Shared {
    fn new() -> Self {
        Self {
            open: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            hint: AtomicBool::new(false),
            hotkey_works: AtomicBool::new(false),
            pointer: AtomicU64::new(0),
            picture: Mutex::new(Picture {
                pixels: vec![[0; 4]; (PANEL_PIXELS.0 * PANEL_PIXELS.1) as usize],
                changed: None,
            }),
        }
    }

    fn pointer(&self) -> Position {
        let bits = self.pointer.load(Ordering::Relaxed);
        (
            f32::from_bits((bits >> 32) as u32),
            f32::from_bits(bits as u32),
        )
    }

    fn set_pointer(&self, (x, y): Position) {
        let bits = (u64::from(x.to_bits()) << 32) | u64::from(y.to_bits());
        self.pointer.store(bits, Ordering::Relaxed);
    }
}

/// The input thread's way to the panel.
struct PanelInput {
    events: Sender<PanelEvent>,
    commands: Sender<AppCommands>,
    shared: Arc<Shared>,
}

impl PanelInput {
    fn open(&self) -> anyhow::Result<()> {
        let center = (PANEL_SIZE.0 / 2.0, PANEL_SIZE.1 / 2.0);
        self.events
            .send(PanelEvent::Opened(center))
            .context("The panel is gone")?;
        self.shared.set_pointer(center);
        self.shared.blocked.store(false, Ordering::Relaxed);
        self.shared.hint.store(false, Ordering::Release);
        self.shared.open.store(true, Ordering::Release);
        Ok(())
    }

    fn close(&self) {
        self.shared.open.store(false, Ordering::Release);
        let _ = self.events.send(PanelEvent::Closed);
    }

    fn set_hotkey_works(&self) {
        self.shared.hotkey_works.store(true, Ordering::Relaxed);
    }

    /// Explains why the mouse does not work.
    fn block(&self) {
        self.shared.blocked.store(true, Ordering::Relaxed);
        let _ = self.events.send(PanelEvent::Blocked);
    }

    fn restart_as_admin(&self) {
        let _ = self.commands.send(AppCommands::RestartAsAdmin);
    }

    /// Called by the mouse hook, so it has to be quick. `speed` converts movements.
    fn mouse(&self, event: MouseEvent, speed: f32) {
        let mut pointer = self.shared.pointer();
        let event = match event {
            MouseEvent::Move { x, y } => {
                pointer.0 = (pointer.0 + x as f32 * speed).clamp(0.0, PANEL_SIZE.0 - 1.0);
                pointer.1 = (pointer.1 + y as f32 * speed).clamp(0.0, PANEL_SIZE.1 - 1.0);
                self.shared.set_pointer(pointer);
                PanelEvent::Move(pointer)
            }
            MouseEvent::Press(0) => PanelEvent::Press(pointer),
            MouseEvent::Release(0) => PanelEvent::Release(pointer),
            MouseEvent::Wheel(delta) => PanelEvent::Wheel(pointer, delta),
            _ => return,
        };
        let _ = self.events.send(event);
    }
}

/// The render loop's view of the overlay. Closes it when dropped.
pub struct Overlay {
    input: OverlayInput,
    shared: Arc<Shared>,
    events: Sender<PanelEvent>,
    commands: Receiver<AppCommands>,
    /// What the panel shows already.
    known: Cell<Option<PanelState>>,
}

impl Overlay {
    pub fn start() -> anyhow::Result<Self> {
        let shared = Arc::new(Shared::new());
        let (events, received) = channel();
        let (sender, commands) = channel();
        let input = OverlayInput::start(PanelInput {
            events: events.clone(),
            commands: sender.clone(),
            shared: shared.clone(),
        })?;
        ui::start(shared.clone(), received, sender, input.closer())?;
        Ok(Self {
            input,
            shared,
            events,
            commands,
            known: Cell::new(None),
        })
    }

    /// What the user wants since the last time.
    pub fn commands(&self) -> impl Iterator<Item = AppCommands> + '_ {
        self.commands.try_iter().inspect(|command| {
            // The panel shows its own changes already. Sending them back would move
            // a slider that has gone on in the meantime.
            if let Some(mut known) = self.known.get() {
                match command {
                    AppCommands::ApplySettings { settings, .. } => known.settings = *settings,
                    AppCommands::SetStereoMode(mode) => known.stereo_mode = *mode,
                    _ => {}
                }
                self.known.set(Some(known));
            }
        })
    }

    /// Keeps the panel up to date, whoever changed something.
    pub fn show(&self, state: PanelState) {
        if self.known.replace(Some(state)) != Some(state) {
            let _ = self.events.send(PanelEvent::State(state));
        }
    }

    /// Opens or closes the overlay.
    pub fn toggle(&self) {
        self.input.toggle();
    }

    pub fn close(&self) {
        self.input.closer()();
    }

    pub fn is_open(&self) -> bool {
        self.shared.open.load(Ordering::Acquire)
    }

    /// Tells how to open the overlay, for a few seconds.
    pub fn show_hint(&self) {
        let _ = self.events.send(PanelEvent::Hint);
    }

    pub fn hide_hint(&self) {
        self.shared.hint.store(false, Ordering::Release);
    }

    /// The panel is to be seen, but only as a hint.
    pub fn shows_hint(&self) -> bool {
        self.shared.hint.load(Ordering::Acquire)
    }

    /// Where the mouse pointer is, if the mouse works.
    pub fn pointer(&self) -> Option<Position> {
        let blocked = self.shared.blocked.load(Ordering::Relaxed);
        (self.is_open() && !blocked).then(|| self.shared.pointer())
    }

    /// Hands over what was drawn since the last time: all pixels, and the part of
    /// them that changed. Skipped if the panel is busy; the next frame will do.
    pub fn take_changes(&self, upload: impl FnOnce(&[[u8; 4]], Area)) -> bool {
        let mut picture = match self.shared.picture.try_lock() {
            Ok(picture) => picture,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let Some(area) = picture.changed.take() else {
            return false;
        };
        upload(&picture.pixels, area);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_stays_on_the_panel() {
        let shared = Arc::new(Shared::new());
        let (events, received) = channel();
        let input = PanelInput {
            events,
            commands: channel().0,
            shared: shared.clone(),
        };
        input.open().unwrap();
        assert!(shared.open.load(Ordering::Relaxed));
        input.mouse(MouseEvent::Move { x: 10, y: -20 }, 0.5);
        assert_eq!(shared.pointer(), (365.0, 270.0));
        input.mouse(MouseEvent::Move { x: 5000, y: -5000 }, 0.5);
        assert_eq!(shared.pointer(), (719.0, 0.0));
        // Moves back at once, without the way it was pushed beyond the edge.
        input.mouse(MouseEvent::Move { x: -2, y: 2 }, 0.5);
        input.mouse(MouseEvent::Press(0), 0.5);
        input.mouse(MouseEvent::Press(1), 0.5);
        input.close();
        assert!(!shared.open.load(Ordering::Relaxed));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [
                PanelEvent::Opened((360.0, 280.0)),
                PanelEvent::Move((365.0, 270.0)),
                PanelEvent::Move((719.0, 0.0)),
                PanelEvent::Move((718.0, 1.0)),
                PanelEvent::Press((718.0, 1.0)),
                PanelEvent::Closed,
            ]
        );
    }

    #[test]
    fn changed_areas_are_combined() {
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            area(10, 20, 5, 5).union(area(12, 0, 10, 4)),
            area(10, 0, 12, 25)
        );
    }
}
