//! The desktop window: navigation on the left, one page on the right.
//!
//! The Home page answers "what do I do now": one line of state with the next step, then
//! anything that needs attention, then the stream's figures. The Setup page lists what has to
//! be installed on the PC and installs it ([`crate::setup`]). The rest are settings.
//!
//! Closing the window destroys it (nothing is drawn, and no GPU memory held, while a game
//! runs), but OpenLink goes on in the tray ([`crate::tray`]), where a new one can be opened.

mod pages;
mod settings;
mod theme;
mod widgets;

use crate::config::{Settings, Theme};
use crate::logcapture::{LogCapture, Phase};
use crate::session::Status;
use crate::setup::{Setup, Snapshot};
use crate::stats_window::StatsWindow;
use crate::tray::{self, Control, Tray};
use eframe::egui::{self, RichText};
use eframe::UserEvent;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use theme::strong;
use widgets::{notice, primary, Level};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::window::WindowId;

/// Shows the window, and again whenever the tray asks for it, until OpenLink is quit there.
/// Without `background`, or where there is no tray, closing the window is quitting.
pub fn run(
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    log_capture: LogCapture,
    background: bool,
) -> Result<(), String> {
    // One event loop for every window and the time between them: a process can only make one,
    // and the desktop expects its messages to be taken off it even without a window. (Windows
    // programs that broadcast one would hang, and Wayland drops a client that does not read.)
    let mut event_loop = EventLoop::<UserEvent>::with_user_event().build().map_err(|e| e.to_string())?;
    let control = Control::new(event_loop.create_proxy());
    let tray = if background { Tray::start(&control) } else { None };
    if background {
        tray::listen(&control);
    }
    let draft = settings.lock().unwrap().clone();
    // Kept from one window to the next, so a new one shows what the last one did.
    let mut app = App {
        status,
        settings,
        draft,
        page: Page::Home,
        save_error: None,
        meters: settings::Meters::default(),
        stats_window: StatsWindow::default(),
        log_capture,
        setup: Setup::default(),
    };
    show(&mut event_loop, &mut app, &control)?;
    while !control.quitting() && tray.as_ref().is_some_and(Tray::shown) {
        log::info!("window closed; OpenLink keeps running in the tray");
        // Anything asked for after this look wakes the loop.
        if !control.wanted() {
            event_loop.run_app_on_demand(&mut Waiting(&control)).map_err(|e| e.to_string())?;
        }
        if control.quitting() {
            break;
        }
        // Not worth ending a stream for.
        if let Err(e) = show(&mut event_loop, &mut app, &control) {
            log::error!("the window could not be opened again: {e}");
        }
    }
    Ok(())
}

/// The event loop's work while there is no window: wait until one is wanted.
struct Waiting<'a>(&'a Control);

impl ApplicationHandler<UserEvent> for Waiting<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    /// [`Control`] woke the loop. (Not in `about_to_wait`: on Windows, winit then sleeps once
    /// more before it ends, until something else happens.)
    fn user_event(&mut self, event_loop: &ActiveEventLoop, _: UserEvent) {
        if self.0.wanted() {
            event_loop.exit();
        }
    }
}

/// Opens the window and returns once it is closed.
fn show(event_loop: &mut EventLoop<UserEvent>, app: &mut App, control: &Control) -> Result<(), String> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../../assets/icon.png")).expect("a valid icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([860.0, 620.0])
            .with_min_inner_size([680.0, 460.0])
            .with_title("OpenLink"),
        ..Default::default()
    };
    let mut opened = false;
    let mut window = eframe::create_native(
        "OpenLink",
        options,
        Box::new(|cc| {
            theme::setup(&cc.egui_ctx);
            control.set_window(Some(cc.egui_ctx.clone()));
            opened = true;
            Ok(Box::new(Window(app)))
        }),
        event_loop,
    );
    let result = event_loop.run_app_on_demand(&mut window);
    drop(window);
    control.set_window(None);
    result.map_err(|e| e.to_string())?;
    // eframe only logs why.
    if opened { Ok(()) } else { Err("no window could be opened".into()) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Setup,
    Video,
    Audio,
    Tracking,
    Connection,
}

impl Page {
    const ALL: [Page; 6] =
        [Page::Home, Page::Setup, Page::Video, Page::Audio, Page::Tracking, Page::Connection];

    fn label(self) -> &'static str {
        match self {
            Page::Home => "Home",
            Page::Setup => "Setup",
            Page::Video => "Video",
            Page::Audio => "Audio",
            Page::Tracking => "Tracking",
            Page::Connection => "Connection",
        }
    }
}

struct App {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    /// Edited copy; applied on "Save".
    draft: Settings,
    page: Page,
    save_error: Option<String>,
    meters: settings::Meters,
    stats_window: StatsWindow,
    log_capture: LogCapture,
    setup: Setup,
}

/// What one window shows of the [`App`], which outlives it.
struct Window<'a>(&'a mut App);

impl eframe::App for Window<'_> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.ui(ui);
    }
}

impl App {
    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.sync_draft();
        theme::apply(&ctx, self.draft.theme);
        let visuals = ctx.global_style().visuals.clone();
        // This frame's `ui` was made before the theme was set.
        *ui.visuals_mut() = visuals.clone();
        let status = self.status.lock().unwrap().clone();
        let setup = self.setup.snapshot();

        let raised = egui::Frame::new().fill(visuals.faint_bg_color);
        let side = raised.inner_margin(egui::Margin::symmetric(12, 16));
        egui::Panel::left("navigation").resizable(false).exact_size(184.0).frame(side).show(ui, |ui| {
            self.navigation(ui, &status, &setup);
        });
        if *self.settings.lock().unwrap() != self.draft {
            let bar = raised.inner_margin(egui::Margin::symmetric(24, 10));
            egui::Panel::bottom("save").resizable(false).frame(bar).show(ui, |ui| self.save_bar(ui));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(visuals.panel_fill)).show(ui, |ui| {
            // One scroll position per page.
            egui::ScrollArea::vertical().id_salt(self.page.label()).auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin::symmetric(24, 18)).show(ui, |ui| {
                    ui.label(strong(self.page.label(), 22.0));
                    ui.add_space(6.0);
                    if let Some(e) = &self.save_error {
                        notice(ui, Level::Error, "Settings were not saved", e, |_| {});
                    }
                    match self.page {
                        Page::Home => self.home_page(ui, &status, &setup),
                        Page::Setup => self.setup_page(ui, &status, &setup),
                        Page::Video => self.video_page(ui, &status),
                        Page::Audio => self.audio_page(ui, &status),
                        Page::Tracking => self.tracking_page(ui),
                        Page::Connection => self.connection_page(ui, &status),
                    }
                });
            });
        });
        self.stats_window.show(&ctx, &status);

        // Status comes from other threads; poll at a gentle rate, or smoothly enough for the
        // audio meters while they are shown and can move.
        let after = if self.page == Page::Audio && (status.audio.speakers || status.audio.microphone) {
            33
        } else if !matches!(self.draft.theme, Theme::Dark | Theme::Light) {
            // The status dots fade through the flag; 20 fps is smooth enough and cheap.
            50
        } else {
            250
        };
        ctx.request_repaint_after(Duration::from_millis(after));
    }

    /// These are saved as soon as they are picked (the refresh rate in SteamVR, too), so the draft
    /// always shows the saved ones.
    fn sync_draft(&mut self) {
        let saved = self.settings.lock().unwrap();
        self.draft.refresh_rate = saved.refresh_rate;
        self.draft.motion_smoothing = saved.motion_smoothing;
        self.draft.prediction = saved.prediction;
        self.draft.theme = saved.theme;
    }

    /// Changes the saved settings at once, leaving the draft's other changes unsaved.
    fn save_now(&mut self, change: impl FnOnce(&mut Settings)) {
        let mut s = self.settings.lock().unwrap();
        change(&mut s);
        self.save_error = s.save().err().map(|e| e.to_string());
    }

    fn save_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("You have unsaved changes").on_hover_text(
                "Once saved, resolution, foveation, bitrate, error correction and the connection apply right \
                 away; the rest when the headset next connects.",
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary(ui, "Save").clicked() {
                    let draft = self.draft.clone();
                    self.save_now(|s| *s = draft);
                }
                if ui.button("Discard").clicked() {
                    self.draft = self.settings.lock().unwrap().clone();
                }
            });
        });
    }

    fn navigation(&mut self, ui: &mut egui::Ui, st: &Status, setup: &Snapshot) {
        ui.label(strong("OpenLink", 20.0));
        ui.add_space(10.0);
        for page in Page::ALL {
            let size = egui::vec2(ui.available_width(), 34.0);
            // An empty grow atom pushes the label to the left of the wide button.
            let label = (page.label(), egui::Atom::grow());
            let r = ui.add(egui::Button::selectable(self.page == page, label).min_size(size));
            if r.clicked() {
                self.page = page;
            }
            // A dot where something is to be done.
            let checks = setup.checks.as_ref();
            if page == Page::Setup && (st.driver_mismatch.is_some() || checks.is_some_and(|c| !c.all_ok(self.over_usb()))) {
                ui.painter().circle_filled(r.rect.right_center() - egui::vec2(16.0, 0.0), 4.0, theme::YELLOW);
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.label(RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).small().weak()).on_hover_text(
                format!(
                    "Protocol {}: this app, the SteamVR driver and the headset app must all have it.",
                    openlink_protocol::PROTOCOL_VERSION
                ),
            );
            let mut picked = self.draft.theme;
            let width = ui.available_width();
            egui::ComboBox::from_id_salt("theme").width(width).selected_text(picked.label()).show_ui(ui, |ui| {
                for theme in Theme::ALL {
                    ui.selectable_value(&mut picked, theme, theme.label());
                }
            });
            if picked != self.draft.theme {
                self.save_now(|s| s.theme = picked);
            }
            ui.label(RichText::new("Theme").small().weak());
            ui.add_space(6.0);
            let wide = egui::vec2(width, 0.0);
            self.log_button(ui, wide);
            let label = if self.stats_window.open { "Close statistics" } else { "Statistics" };
            if ui
                .add(egui::Button::new(label).min_size(wide))
                .on_hover_text("Latency, bitrate, encoder, game and network figures, graphs and the log")
                .clicked()
            {
                self.stats_window.open = !self.stats_window.open;
            }
        });
    }

    /// "Gather logs" / "Stop gathering", for bug reports. The Home page shows where they went.
    fn log_button(&mut self, ui: &mut egui::Ui, size: egui::Vec2) {
        let button = |text: RichText| egui::Button::new(text).min_size(size);
        match self.log_capture.phase() {
            Phase::Idle | Phase::Done(_) => {
                if ui
                    .add(button("Gather logs".into()))
                    .on_hover_text(
                        "For a bug report: press, make the problem happen, press again. Everything from now \
                         until then (OpenLink's, SteamVR's, Steam's and the headset's logs, crash dumps, system \
                         logs, and a description of this PC: GPUs, drivers, audio, network) is packed into one \
                         zip file in your Downloads folder.\n\n\
                         It can contain personal details (user and computer names, network names, your Steam \
                         account name), so share it only with the developers.",
                    )
                    .clicked()
                {
                    self.log_capture.start();
                }
            }
            Phase::Starting => {
                ui.add_enabled(false, button("Starting…".into()));
            }
            Phase::Gathering { since } => {
                let secs = since.elapsed().as_secs();
                let text = RichText::new(format!("Stop gathering ({}:{:02})", secs / 60, secs % 60)).color(theme::RED);
                if ui
                    .add(button(text))
                    .on_hover_text("Stops and packs everything gathered into a zip file (takes up to a minute)")
                    .clicked()
                {
                    self.log_capture.stop();
                    self.page = Page::Home;
                }
            }
            Phase::Packing { step } => {
                ui.add_enabled(false, button("Packing logs…".into())).on_disabled_hover_text(step);
            }
        }
    }
}
