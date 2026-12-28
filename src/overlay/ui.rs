//! The panel, drawn into memory.

use std::{
    rc::Rc,
    sync::{
        atomic::Ordering,
        mpsc::{Receiver, RecvTimeoutError, Sender},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context};
use slint::{
    platform::{
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
        Platform, PointerEventButton, WindowAdapter, WindowEvent,
    },
    LogicalPosition, ModelRc, PhysicalSize, PlatformError, SharedString,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
};

use crate::{
    config::ScreenSettings, language::Language, loaders::StereoMode, utils::commands::AppCommands,
};

use super::{Area, PanelEvent, PanelState, Position, Shared, Source, PANEL_PIXELS, SCALE};

slint::include_modules!();

/// Between two drawings, about what a headset can show.
const DRAW_INTERVAL: Duration = Duration::from_millis(8);
/// How long the hint stays, and how long it takes to fade.
const HINT_TIME: Duration = Duration::from_secs(8);
const FADE_TIME: Duration = Duration::from_millis(300);
/// What Windows reports for one notch of the mouse wheel.
const WHEEL_NOTCH: i32 = 120;

/// In the order of `overlay.slint`.
const STEREO_MODES: [(StereoMode, &str); 5] = [
    (StereoMode::Mono, "Mono"),
    (StereoMode::Sbs, "Half SBS"),
    (StereoMode::FullSbs, "Full SBS"),
    (StereoMode::Tab, "Half TAB"),
    (StereoMode::FullTab, "Full TAB"),
];

/// Runs the panel thread, which sleeps while nothing happens. `dismiss` closes the
/// overlay.
pub(super) fn start(
    shared: Arc<Shared>,
    events: Receiver<PanelEvent>,
    commands: Sender<AppCommands>,
    dismiss: impl Fn() + Send + 'static,
) -> anyhow::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("overlay-panel".into())
        .spawn(move || {
            // The process has a high priority, but the game needs the time more.
            if let Err(err) =
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) }
            {
                log::warn!("Failed to lower the panel thread priority: {err}");
            }
            match Panel::new(shared) {
                Ok(mut panel) => {
                    panel.ui.on_dismiss(dismiss);
                    panel.connect(commands);
                    panel.run(&events);
                }
                Err(err) => log::error!("Cannot create the overlay panel: {err:#}"),
            }
        })
        .context("Cannot start the panel thread")
}

struct PanelPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for PanelPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

struct Panel {
    window: Rc<MinimalSoftwareWindow>,
    ui: OverlayPanel,
    /// Slint only draws what changed, so it needs its own copy.
    pixels: Vec<PremultipliedRgbaColor>,
    shared: Arc<Shared>,
    pressed: bool,
    /// Fine wheels report parts of a notch.
    wheel: i32,
}

impl Panel {
    /// Once per thread.
    fn new(shared: Arc<Shared>) -> anyhow::Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(PanelPlatform(window.clone())))
            .map_err(|err| anyhow!("{err}"))?;
        let ui = OverlayPanel::new()?;
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: SCALE as f32,
        });
        window.set_size(PhysicalSize::new(PANEL_PIXELS.0, PANEL_PIXELS.1));
        ui.show()?;
        Ok(Self {
            window,
            ui,
            pixels: vec![Default::default(); (PANEL_PIXELS.0 * PANEL_PIXELS.1) as usize],
            shared,
            pressed: false,
            wheel: 0,
        })
    }

    /// Sends what the user wants to the render loop.
    fn connect(&self, commands: Sender<AppCommands>) {
        let ui = self.ui.as_weak();
        let sender = commands.clone();
        let send_settings = move || {
            if let Some(ui) = ui.upgrade() {
                let _ = sender.send(AppCommands::ApplySettings {
                    settings: ScreenSettings {
                        distance: ui.get_distance(),
                        scale: ui.get_screen_size(),
                        x_curvature: ui.get_x_curvature(),
                        swap_eyes: ui.get_swap_eyes(),
                        flip_x: ui.get_flip_x(),
                        flip_y: ui.get_flip_y(),
                        ambient: ui.get_ambient(),
                    },
                    changing: ui.get_dragging(),
                });
            }
        };
        self.ui.on_settings_changed(send_settings.clone());
        self.ui.on_dragging_changed(send_settings);
        let sender = commands.clone();
        self.ui.on_stereo_mode_chosen(move |index| {
            if let Some((mode, _)) = STEREO_MODES.get(index as usize) {
                let _ = sender.send(AppCommands::SetStereoMode(*mode));
            }
        });
        let sender = commands.clone();
        self.ui.on_language_chosen(move |index| {
            // The first one is the automatic choice.
            let language = (index as usize)
                .checked_sub(1)
                .and_then(|index| Language::all().nth(index));
            let _ = sender.send(AppCommands::SetLanguage(language));
        });
        let sender = commands.clone();
        self.ui.on_recenter(move |level| {
            let _ = sender.send(AppCommands::Recenter(level));
        });
        let send = |command: AppCommands| {
            let sender = commands.clone();
            move || {
                let _ = sender.send(command.clone());
            }
        };
        self.ui.on_reload(send(AppCommands::Reload));
        self.ui.on_reset(send(AppCommands::ResetSettings));
        self.ui.on_quit(send(AppCommands::Quit));
    }

    fn show(&self, state: PanelState) {
        let PanelState {
            settings,
            source,
            stereo_mode,
            language: chosen_language,
        } = state;
        let language = chosen_language.unwrap_or_else(Language::of_system);
        if let Err(err) = slint::select_bundled_translation(language.code()) {
            log::error!("The panel does not know {}: {err}", language.name());
        }
        let names = Language::all().map(Language::name);
        let names: Vec<SharedString> = std::iter::once(language.text("Automatic"))
            .chain(names)
            .map(Into::into)
            .collect();
        self.ui.set_languages(ModelRc::from(names.as_slice()));
        let index = Language::all().position(|language| Some(language) == chosen_language);
        self.ui
            .set_language(index.map_or(0, |index| index as i32 + 1));
        self.ui.set_distance(settings.distance);
        self.ui.set_screen_size(settings.scale);
        self.ui.set_x_curvature(settings.x_curvature);
        self.ui.set_swap_eyes(settings.swap_eyes);
        self.ui.set_flip_x(settings.flip_x);
        self.ui.set_flip_y(settings.flip_y);
        self.ui.set_ambient(settings.ambient);
        let index = STEREO_MODES
            .iter()
            .position(|(mode, _)| *mode == stereo_mode);
        let index = index.unwrap_or_default();
        self.ui.set_stereo_mode(index as i32);
        self.ui.set_stereo_is_fixed(source == Source::Katanga);
        let source = match source {
            Source::Katanga => format!("Katanga · {}", STEREO_MODES[index].1),
            Source::Desktop => format!("Desktop · {}", STEREO_MODES[index].1),
            Source::Nothing => language.text("No picture").to_owned(),
        };
        self.ui.set_source(source.into());
    }

    fn run(&mut self, events: &Receiver<PanelEvent>) {
        // The first time before anybody opens it, because that takes longest.
        loop {
            let start = Instant::now();
            let drawn = self.draw();
            let next = if self.window.has_active_animations() {
                let rest = DRAW_INTERVAL.saturating_sub(start.elapsed());
                events.recv_timeout(rest)
            } else if let Some(timer) = slint::platform::duration_until_next_timer_update() {
                events.recv_timeout(timer)
            } else {
                events.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            let first = match next {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            // A mouse reports far more movements than anybody can see.
            if drawn {
                std::thread::sleep(DRAW_INTERVAL.saturating_sub(start.elapsed()));
            }
            self.handle_all(first.into_iter().chain(events.try_iter()));
        }
    }

    /// Of movements in a row, only the last one matters.
    fn handle_all(&mut self, events: impl Iterator<Item = PanelEvent>) {
        slint::platform::update_timers_and_animations();
        let mut events = events.peekable();
        while let Some(event) = events.next() {
            let is_move = |event: &PanelEvent| matches!(event, PanelEvent::Move(_));
            if !(is_move(&event) && events.peek().is_some_and(is_move)) {
                self.handle(event);
            }
        }
    }

    fn handle(&mut self, event: PanelEvent) {
        let at = |(x, y): Position| LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        match event {
            PanelEvent::Opened(position) => {
                self.wheel = 0;
                self.ui.invoke_opened();
                self.ui.set_needs_admin(false);
                self.ui.set_hint(false);
                self.shared.hint.store(false, Ordering::Release);
                self.window.dispatch_event(WindowEvent::PointerMoved {
                    position: at(position),
                });
            }
            PanelEvent::Move(position) => self.window.dispatch_event(WindowEvent::PointerMoved {
                position: at(position),
            }),
            PanelEvent::Press(position) => {
                self.pressed = true;
                self.window.dispatch_event(WindowEvent::PointerPressed {
                    position: at(position),
                    button,
                });
            }
            PanelEvent::Release(position) => self.release(position),
            PanelEvent::Wheel(position, delta) => {
                self.wheel += i32::from(delta);
                let notches = self.wheel / WHEEL_NOTCH;
                self.wheel -= notches * WHEEL_NOTCH;
                for _ in 0..notches.abs() {
                    self.window.dispatch_event(WindowEvent::PointerScrolled {
                        position: at(position),
                        delta_x: 0.0,
                        delta_y: notches.signum() as f32,
                    });
                }
            }
            PanelEvent::Blocked => self.ui.set_needs_admin(true),
            PanelEvent::Hint => self.show_hint(),
            PanelEvent::State(state) => self.show(state),
            PanelEvent::Closed => {
                // Closed in the middle of a click: outside, so that it does nothing.
                self.release((-1000.0, -1000.0));
                self.window.dispatch_event(WindowEvent::PointerExited);
            }
        }
    }

    fn show_hint(&mut self) {
        let works = self.shared.hotkey_works.load(Ordering::Relaxed);
        self.ui.set_hotkey_works(works);
        self.ui.set_hint_visible(false);
        self.ui.set_hint(true);
        // Not before the panel has made room for it.
        self.draw();
        self.shared.hint.store(true, Ordering::Release);
        self.ui.set_hint_visible(true);
        let ui = self.ui.as_weak();
        slint::Timer::single_shot(HINT_TIME, move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_hint_visible(false);
            }
        });
        let (ui, shared) = (self.ui.as_weak(), self.shared.clone());
        slint::Timer::single_shot(HINT_TIME + FADE_TIME, move || {
            shared.hint.store(false, Ordering::Release);
            if let Some(ui) = ui.upgrade() {
                ui.set_hint(false);
            }
        });
    }

    fn release(&mut self, position: Position) {
        // A button that was down before the overlay opened only comes up here.
        if std::mem::take(&mut self.pressed) {
            self.window.dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(position.0, position.1),
                button: PointerEventButton::Left,
            });
        }
    }

    /// Returns whether there was something to draw.
    fn draw(&mut self) -> bool {
        slint::platform::update_timers_and_animations();
        let mut changed: Option<Area> = None;
        let drawn = self.window.draw_if_needed(|renderer| {
            let region = renderer.render(&mut self.pixels, PANEL_PIXELS.0 as usize);
            let (origin, size) = (region.bounding_box_origin(), region.bounding_box_size());
            if size.width > 0 && size.height > 0 {
                changed = Some(Area {
                    x: origin.x as u32,
                    y: origin.y as u32,
                    width: size.width,
                    height: size.height,
                });
            }
        });
        if let Some(area) = changed {
            self.publish(area);
        }
        drawn
    }

    fn publish(&self, area: Area) {
        let pixels: &[[u8; 4]] = bytemuck::cast_slice(&self.pixels);
        let mut picture = self
            .shared
            .picture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for y in area.y..area.y + area.height {
            let start = (y * PANEL_PIXELS.0 + area.x) as usize;
            let row = start..start + area.width as usize;
            picture.pixels[row.clone()].copy_from_slice(&pixels[row]);
        }
        picture.changed = Some(picture.changed.map_or(area, |before| before.union(area)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Draws until the animations are over.
    fn settle(panel: &mut Panel, what: &str) {
        let end = Instant::now() + Duration::from_millis(250);
        let mut times = vec![];
        loop {
            let last = Instant::now() > end;
            let start = Instant::now();
            if panel.draw() {
                times.push(start.elapsed());
            }
            if last {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let sum: Duration = times.iter().sum();
        println!(
            "{what}: drawn {} times, first {:?}, longest {:?}, average {:?}",
            times.len(),
            times.first(),
            times.iter().max(),
            sum / times.len().max(1) as u32
        );
        // The render loop gets everything although only parts are drawn.
        let picture = panel.shared.picture.lock().unwrap();
        assert!(picture.pixels == bytemuck::cast_slice::<_, [u8; 4]>(&panel.pixels));
    }

    fn click(panel: &mut Panel, x: f32, y: f32) {
        for event in [
            PanelEvent::Move((x, y)),
            PanelEvent::Press((x, y)),
            PanelEvent::Release((x, y)),
        ] {
            panel.handle(event);
        }
    }

    /// Operates the panel and writes `target/overlay-*.png` to look at.
    #[test]
    fn panel_reacts_and_can_be_looked_at() {
        let shared = Arc::new(Shared::new());
        let mut panel = Panel::new(shared.clone()).unwrap();
        let changes = Rc::new(Cell::new(0));
        let counter = changes.clone();
        panel
            .ui
            .on_settings_changed(move || counter.set(counter.get() + 1));
        let state = PanelState {
            settings: crate::config::AppConfig::default().settings(),
            source: Source::Katanga,
            stereo_mode: StereoMode::FullSbs,
            language: Some(Language::ENGLISH),
        };
        panel.handle(PanelEvent::State(state));
        assert_eq!(panel.ui.get_source(), "Katanga · Full SBS");
        settle(&mut panel, "first page");
        assert_eq!(shared.picture.lock().unwrap().changed, Some(Area::PANEL));
        save("screen", &panel);

        panel.handle(PanelEvent::Opened((360.0, 280.0)));
        // The handle is where the input thread takes it to be.
        let (right, bottom) = super::super::HANDLE;
        for (position, inside) in [
            ((1.0, 1.0), true),
            ((200.0, 40.0), true),
            ((right - 1.0, bottom - 1.0), true),
            ((right + 1.0, 40.0), false),
            ((200.0, bottom + 1.0), false),
        ] {
            panel.handle(PanelEvent::Move(position));
            panel.handle(PanelEvent::Press(position));
            assert_eq!(panel.ui.get_moving(), inside, "{position:?}");
            if position == (200.0, 40.0) {
                settle(&mut panel, "moving");
                save("moving", &panel);
            }
            panel.handle(PanelEvent::Release(position));
            assert!(!panel.ui.get_moving());
        }
        settle(&mut panel, "let go");

        // Drag the distance.
        panel.handle(PanelEvent::Move((200.0, 196.0)));
        panel.handle(PanelEvent::Press((200.0, 196.0)));
        settle(&mut panel, "pressing");
        shared.picture.lock().unwrap().changed = None;
        panel.handle_all(
            [300.0, 350.0, 400.0]
                .map(|x| PanelEvent::Move((x, 196.0)))
                .into_iter(),
        );
        settle(&mut panel, "dragging");
        let changed = shared.picture.lock().unwrap().changed.unwrap();
        assert!(changed.height < 300, "{changed:?}");
        assert!(panel.ui.get_dragging());
        assert!((30.0..40.0).contains(&panel.ui.get_distance()));
        assert_eq!(changes.get(), 2, "one for pressing, one for all movements");
        panel.handle(PanelEvent::Release((400.0, 196.0)));
        settle(&mut panel, "released");
        assert!(!panel.ui.get_dragging());

        // Fine wheels send parts of a notch.
        let before = panel.ui.get_distance();
        for _ in 0..3 {
            panel.handle(PanelEvent::Wheel((400.0, 196.0), 60));
        }
        assert_eq!(panel.ui.get_distance(), before + 0.5);
        panel.handle(PanelEvent::Wheel((400.0, 196.0), -120));
        // 60 left from before.
        assert_eq!(panel.ui.get_distance(), before + 0.5);
        panel.handle(PanelEvent::Wheel((400.0, 196.0), -60));
        assert_eq!(panel.ui.get_distance(), before);

        // Closing in the middle of dragging lets go without moving anything.
        panel.handle(PanelEvent::Press((400.0, 196.0)));
        settle(&mut panel, "holding");
        assert!(panel.ui.get_dragging());
        let before = panel.ui.get_distance();
        panel.handle(PanelEvent::Closed);
        settle(&mut panel, "closed");
        assert!(!panel.ui.get_dragging());
        assert_eq!(panel.ui.get_distance(), before);
        panel.handle(PanelEvent::Opened((360.0, 280.0)));

        click(&mut panel, 360.0, 102.0);
        settle(&mut panel, "switching the page");
        assert_eq!(panel.ui.get_page(), 1);
        // Swap eyes.
        click(&mut panel, 100.0, 176.0);
        assert!(!panel.ui.get_swap_eyes());
        // The stereo mode belongs to the game.
        click(&mut panel, 100.0, 350.0);
        assert_eq!(panel.ui.get_stereo_mode(), 2);
        settle(&mut panel, "toggling");
        save("picture", &panel);

        let quit = Rc::new(Cell::new(false));
        let asked = quit.clone();
        panel.ui.on_quit(move || asked.set(true));
        click(&mut panel, 600.0, 102.0);
        settle(&mut panel, "switching the page");
        click(&mut panel, 630.0, 407.0);
        assert!(!quit.get(), "quits without asking");
        settle(&mut panel, "asking");
        save("system", &panel);
        // The question does not wait for the next time.
        panel.handle(PanelEvent::Closed);
        panel.handle(PanelEvent::Opened((360.0, 280.0)));
        settle(&mut panel, "opened again");
        click(&mut panel, 630.0, 407.0);
        assert!(!quit.get(), "quits without asking");
        settle(&mut panel, "asking");
        click(&mut panel, 630.0, 407.0);
        assert!(quit.get());

        let closed = Rc::new(Cell::new(false));
        let asked = closed.clone();
        panel.ui.on_dismiss(move || asked.set(true));
        click(&mut panel, 674.0, 42.0);
        assert!(closed.get());

        panel.handle(PanelEvent::Blocked);
        settle(&mut panel, "blocked");
        save("admin", &panel);
        panel.handle(PanelEvent::Opened((360.0, 280.0)));
        assert!(!panel.ui.get_needs_admin());
    }

    /// Writes `target/overlay-de-*.png` to look at.
    #[test]
    fn panel_speaks_every_language() {
        let shared = Arc::new(Shared::new());
        shared.hotkey_works.store(true, Ordering::Relaxed);
        let mut panel = Panel::new(shared).unwrap();
        let mut settings = crate::config::AppConfig::default().settings();
        settings.distance = 20.5;
        let state = |language| {
            PanelEvent::State(PanelState {
                settings,
                source: Source::Nothing,
                stereo_mode: StereoMode::Mono,
                language,
            })
        };
        let mut pictures = vec![];
        for (index, language) in Language::all().enumerate() {
            panel.handle(PanelEvent::Opened((360.0, 270.0)));
            panel.handle(state(Some(language)));
            assert_eq!(panel.ui.get_language(), index as i32 + 1);
            assert_eq!(panel.ui.get_source(), language.text("No picture"));
            for (page, name) in ["screen", "picture", "system"].into_iter().enumerate() {
                panel.ui.set_page(page as i32);
                settle(&mut panel, name);
                let picture: Vec<[u8; 4]> = bytemuck::cast_slice(&panel.pixels).to_vec();
                assert!(!pictures.contains(&picture), "{name} is the same");
                pictures.push(picture);
                save(&format!("{}-{name}", language.code()), &panel);
            }
            panel.ui.set_choosing_language(true);
            settle(&mut panel, "languages");
            save(&format!("{}-languages", language.code()), &panel);
            panel.handle(PanelEvent::Blocked);
            settle(&mut panel, "admin");
            save(&format!("{}-admin", language.code()), &panel);
            panel.handle(PanelEvent::Hint);
            std::thread::sleep(FADE_TIME);
            settle(&mut panel, "hint");
            save(&format!("{}-hint", language.code()), &panel);
        }
        panel.handle(state(None));
        assert_eq!(panel.ui.get_language(), 0);
        assert_eq!(
            panel.ui.get_source(),
            Language::of_system().text("No picture")
        );

        // There is room for many more, and Windows has the letters.
        const ROOM: usize = 18;
        assert!(Language::all().count() < ROOM);
        let names = [
            "Automatisch",
            "English",
            "Deutsch",
            "Français",
            "Español",
            "Italiano",
            "Português (Brasil)",
            "Polski",
            "Čeština",
            "Türkçe",
            "Русский",
            "Українська",
            "日本語",
            "한국어",
            "简体中文",
            "繁體中文",
            "العربية",
            "ไทย",
        ]
        .map(SharedString::from);
        assert_eq!(names.len(), ROOM);
        panel.handle(PanelEvent::Opened((360.0, 270.0)));
        assert!(!panel.ui.get_choosing_language());
        panel.ui.set_languages(ModelRc::from(names.as_slice()));
        panel.ui.set_choosing_language(true);
        settle(&mut panel, "many languages");
        save("many-languages", &panel);
    }

    #[test]
    fn hint_comes_and_goes() {
        let shared = Arc::new(Shared::new());
        shared.hotkey_works.store(true, Ordering::Relaxed);
        let mut panel = Panel::new(shared.clone()).unwrap();
        settle(&mut panel, "panel");
        panel.handle(PanelEvent::Hint);
        assert!(shared.hint.load(Ordering::Relaxed));
        // Nothing of the panel is left when it becomes visible.
        assert!(panel.pixels.iter().all(|pixel| pixel.alpha == 0));
        std::thread::sleep(FADE_TIME);
        settle(&mut panel, "hint");
        save("hint", &panel);
        let visible = |panel: &Panel| panel.pixels.iter().filter(|pixel| pixel.alpha > 0).count();
        let share = visible(&panel) as f32 / panel.pixels.len() as f32;
        assert!((0.02..0.1).contains(&share), "{share}");
        // In the upper right corner.
        for (index, pixel) in panel.pixels.iter().enumerate() {
            let (x, y) = (index as u32 % PANEL_PIXELS.0, index as u32 / PANEL_PIXELS.0);
            if x < PANEL_PIXELS.0 * 2 / 5 || y > PANEL_PIXELS.1 / 10 {
                assert_eq!(pixel.alpha, 0, "{x} {y}");
            }
        }

        // Opening the overlay replaces it.
        panel.handle(PanelEvent::Opened((360.0, 280.0)));
        settle(&mut panel, "opened");
        assert!(!shared.hint.load(Ordering::Relaxed));
        assert!(visible(&panel) as f32 / panel.pixels.len() as f32 > 0.9);

        panel.handle(PanelEvent::Hint);
        std::thread::sleep(HINT_TIME + FADE_TIME);
        settle(&mut panel, "over");
        assert!(!shared.hint.load(Ordering::Relaxed));
        assert!(!panel.ui.get_hint());
    }

    #[test]
    fn panel_sends_what_the_user_wants() {
        let mut panel = Panel::new(Arc::new(Shared::new())).unwrap();
        let (sender, commands) = std::sync::mpsc::channel();
        panel.connect(sender);
        let settings = ScreenSettings {
            distance: 30.0,
            scale: 50.0,
            x_curvature: -0.3,
            swap_eyes: false,
            flip_x: true,
            flip_y: false,
            ambient: false,
        };
        panel.handle(PanelEvent::State(PanelState {
            settings,
            source: Source::Desktop,
            stereo_mode: StereoMode::Mono,
            language: Some(Language::ENGLISH),
        }));
        panel.draw();
        assert_eq!(commands.try_iter().count(), 0, "only the user sends");

        // Dragging: the last message says that it is over.
        panel.handle(PanelEvent::Move((200.0, 196.0)));
        panel.handle(PanelEvent::Press((200.0, 196.0)));
        panel.draw();
        panel.handle(PanelEvent::Move((400.0, 196.0)));
        panel.draw();
        let sent = |commands: &Receiver<AppCommands>| {
            commands
                .try_iter()
                .map(|command| match command {
                    AppCommands::ApplySettings { settings, changing } => (settings, changing),
                    _ => panic!("something else was sent"),
                })
                .last()
                .expect("nothing was sent")
        };
        let (dragged, changing) = sent(&commands);
        assert!(changing && dragged.distance > 30.0);
        // What the user did not touch stays, even outside of the slider's range.
        assert_eq!(
            dragged,
            ScreenSettings {
                distance: dragged.distance,
                ..settings
            }
        );
        panel.handle(PanelEvent::Release((400.0, 196.0)));
        panel.draw();
        assert_eq!(sent(&commands), (dragged, false));

        click(&mut panel, 360.0, 102.0);
        panel.draw();
        click(&mut panel, 100.0, 176.0);
        assert!(sent(&commands).0.swap_eyes);
        click(&mut panel, 360.0, 350.0);
        assert!(matches!(
            commands.try_recv(),
            Ok(AppCommands::SetStereoMode(StereoMode::FullSbs))
        ));
        click(&mut panel, 90.0, 512.0);
        assert!(matches!(
            commands.try_recv(),
            Ok(AppCommands::Recenter(true))
        ));
        click(&mut panel, 240.0, 512.0);
        assert!(matches!(
            commands.try_recv(),
            Ok(AppCommands::Recenter(false))
        ));
        click(&mut panel, 600.0, 102.0);
        panel.draw();
        click(&mut panel, 620.0, 179.0);
        assert!(matches!(commands.try_recv(), Ok(AppCommands::Reload)));
        click(&mut panel, 620.0, 255.0);
        assert!(matches!(
            commands.try_recv(),
            Ok(AppCommands::ResetSettings)
        ));
        // The automatic choice, then every language.
        let choices = std::iter::once(None).chain(Language::all().map(Some));
        for (index, choice) in choices.enumerate() {
            click(&mut panel, 620.0, 331.0);
            assert!(panel.ui.get_choosing_language());
            panel.draw();
            // Next to the choices: what is below stays untouched.
            click(&mut panel, 90.0, 520.0);
            assert!(commands.try_recv().is_err());
            let (column, row) = (index % 3, index / 3);
            let x = 138.0 + 222.0 * column as f32;
            click(&mut panel, x, 172.0 + 62.0 * row as f32);
            assert!(matches!(
                commands.try_recv(),
                Ok(AppCommands::SetLanguage(language)) if language == choice
            ));
            assert!(!panel.ui.get_choosing_language());
            panel.draw();
        }
        click(&mut panel, 620.0, 331.0);
        panel.draw();
        click(&mut panel, 640.0, 100.0);
        assert!(!panel.ui.get_choosing_language());
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn panel_thread_draws_reacts_and_ends() {
        let shared = Arc::new(Shared::new());
        let (events, received) = std::sync::mpsc::channel();
        let (dismissed, asked) = std::sync::mpsc::channel();
        let thread = start(
            shared.clone(),
            received,
            std::sync::mpsc::channel().0,
            move || {
                let _ = dismissed.send(());
            },
        )
        .unwrap();
        let wait = Duration::from_secs(5);
        let end = Instant::now() + wait;
        while shared.picture.lock().unwrap().changed != Some(Area::PANEL) {
            assert!(Instant::now() < end, "nothing was drawn");
            std::thread::sleep(Duration::from_millis(5));
        }
        for event in [
            PanelEvent::Opened((360.0, 280.0)),
            PanelEvent::Move((674.0, 42.0)),
            PanelEvent::Press((674.0, 42.0)),
            PanelEvent::Release((674.0, 42.0)),
        ] {
            events.send(event).unwrap();
        }
        asked.recv_timeout(wait).unwrap();
        drop(events);
        let end = Instant::now() + wait;
        while !thread.is_finished() {
            assert!(Instant::now() < end, "the thread goes on");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// In front of a grey wall, like the panel would be in front of a game.
    fn save(name: &str, panel: &Panel) {
        let image = image::RgbaImage::from_fn(PANEL_PIXELS.0, PANEL_PIXELS.1, |x, y| {
            let pixel = panel.pixels[(y * PANEL_PIXELS.0 + x) as usize];
            let mix = |color: u8| color + ((255 - u32::from(pixel.alpha)) * 90 / 255) as u8;
            image::Rgba([mix(pixel.red), mix(pixel.green), mix(pixel.blue), 255])
        });
        let path = format!("{}/target/overlay-{name}.png", env!("CARGO_MANIFEST_DIR"));
        image.save(path).unwrap();
    }
}
