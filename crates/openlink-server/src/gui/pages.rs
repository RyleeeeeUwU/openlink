//! The Home page (what is going on, what to do next, what needs attention) and the Setup page
//! (what has to be installed on the PC, and installing it).

use super::theme::{self, strong};
use super::widgets::{card, copy_button, divider, dot, marker, notice, primary, rich_text, Level, Marker};
use super::{App, Page};
use crate::config::ConnectionMode;
use crate::firewall::Firewall;
use crate::logcapture::Phase;
use crate::session::{HeadsetStatus, Status, UsbLink};
use crate::setup::{self, Checks, Driver, Snapshot};
use eframe::egui::{self, RichText};
use std::path::Path;

/// What the Home page's button does.
enum Action {
    None,
    OpenSetup,
    StartSteamVr,
}

/// How an item of the setup list is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    Ok,
    Problem,
}

impl App {
    pub(super) fn home_page(&mut self, ui: &mut egui::Ui, st: &Status, setup: &Snapshot) {
        self.next_step(ui, st, setup);
        self.log_result(ui);
        if let Some(e) = &st.last_error {
            notice(ui, Level::Error, "OpenLink could not start", e, |_| {});
        }
        if let Some(e) = &st.steamvr_gpu {
            notice(ui, Level::Warning, "SteamVR's dashboard is invisible", e, |_| {});
        }
        if let Some(e) = &st.audio.error {
            notice(ui, Level::Warning, "Headset audio is not working", e, |_| {});
        }
        microphone_format_notice(ui, st);
        // What lets a headset connect is not in the way.
        if st.headset.is_none() {
            self.firewall_notice(ui, setup);
            self.vpn_notice(ui, st);
        }
        if let Some(h) = &st.headset {
            stream_card(ui, st, h);
        }
    }

    fn firewall_notice(&self, ui: &mut egui::Ui, setup: &Snapshot) {
        let state = setup.checks.as_ref().map_or(Firewall::Open, |c| c.firewall);
        if state == Firewall::Open {
            return;
        }
        let mut text = firewall_text(state).to_string();
        if let Some(Err(e)) = &setup.firewall_outcome {
            text = format!("{text}\n{e}");
        }
        notice(ui, Level::Warning, "Windows Firewall keeps the headset out", &text, |ui| self.firewall_button(ui, state, setup));
    }

    /// Corrects the firewall's rules, where rules are the problem.
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn firewall_button(&self, ui: &mut egui::Ui, state: Firewall, setup: &Snapshot) {
        #[cfg(windows)]
        if matches!(state, Firewall::Closed | Firewall::Blocked) {
            let label = if setup.allowing_firewall { "Allowing…" } else { "Allow" };
            let r = ui.add_enabled_ui(!setup.allowing_firewall, |ui| primary(ui, label)).inner.on_hover_text(
                "Adds a firewall rule for OpenLink's port that only lets in the USB cable and your local network, \
                 and switches off rules that block OpenLink.",
            );
            if r.clicked() {
                self.setup.allow_firewall();
            }
        }
    }

    fn vpn_notice(&self, ui: &mut egui::Ui, st: &Status) {
        if !st.vpn.in_the_way() {
            return;
        }
        let mut text = crate::vpn::advice(&st.vpn.running);
        if let Some(e) = &st.vpn.error {
            text = format!("{text}\nThat did not work: {e}");
        }
        notice(ui, Level::Warning, "A VPN may keep the headset from connecting", &text, |ui| {
            let Some(fix) = &st.vpn.fix else { return };
            let label = if st.vpn.fixing { "Working…" } else { fix.label };
            if ui.add_enabled(!st.vpn.fixing, egui::Button::new(label).small()).clicked() {
                crate::vpn::apply(fix, &self.status);
            }
        });
    }

    /// The state in one line, and what to do next.
    fn next_step(&mut self, ui: &mut egui::Ui, st: &Status, setup: &Snapshot) {
        // A driver that talks to us works, whatever the files look like.
        let needs_setup =
            st.driver_mismatch.is_some() || (!st.driver_connected && setup.checks.as_ref().is_some_and(|c| !c.can_stream()));
        let start = if st.driver_connected { Action::None } else { Action::StartSteamVr };
        let (title, text, action) = if needs_setup {
            (
                "Finish setting up".to_string(),
                "Something OpenLink needs on this PC is missing or out of date.".to_string(),
                Action::OpenSetup,
            )
        } else if let Some(h) = &st.headset {
            let next = if st.driver_connected { "Put on the headset and start a game." } else { "Now start SteamVR." };
            (format!("Connected to {}", h.info.model), next.to_string(), start)
        } else {
            let text = match self.settings.lock().unwrap().connection {
                ConnectionMode::WiFi => "It finds this PC by itself when both are on the same network.".to_string(),
                ConnectionMode::Usb => match &st.usb {
                    Some(s) => format!("Connect it to this PC with the USB cable. Status: {s}"),
                    None => "Connect it to this PC with the USB cable.".into(),
                },
                ConnectionMode::Hotspot => match &st.hotspot.state {
                    Some(s) => format!("Connect it to the \"{}\" Wi-Fi network. Hotspot {s}", crate::hotspot::SSID),
                    None => format!("Connect it to the \"{}\" Wi-Fi network.", crate::hotspot::SSID),
                },
            };
            ("Open OpenLink on your headset".to_string(), text, start)
        };
        card(ui, |ui| {
            ui.add_space(2.0);
            ui.label(strong(title, 18.0));
            ui.add(egui::Label::new(RichText::new(text).weak()).wrap());
            match action {
                Action::None => {}
                Action::OpenSetup => {
                    ui.add_space(4.0);
                    if primary(ui, "Open setup").clicked() {
                        self.page = Page::Setup;
                    }
                }
                Action::StartSteamVr => {
                    ui.add_space(4.0);
                    // The next thing to do once the headset is there; before that, just possible.
                    let next = st.headset.is_some();
                    let button = if next { primary(ui, "Start SteamVR") } else { ui.button("Start SteamVR") };
                    if button.clicked() {
                        setup::open_link(setup::START_STEAMVR);
                    }
                }
            }
            divider(ui);
            ui.columns(3, |c| {
                let on = st.headset.is_some();
                dot(&mut c[0], on, if on { "Headset connected" } else { "No headset yet" });
                let on = st.driver_connected;
                dot(&mut c[1], on, if on { "SteamVR running" } else { "SteamVR not running" });
                let (ok, text) = match &setup.checks {
                    None => (false, "Checking setup…"),
                    Some(c) if c.all_ok() => (true, "Everything installed"),
                    Some(_) => (false, "Setup needs attention"),
                };
                dot(&mut c[2], ok, text);
            });
        });
    }

    /// Where the gathered logs went, or why they did not.
    fn log_result(&self, ui: &mut egui::Ui) {
        match self.log_capture.phase() {
            Phase::Done(Ok(path)) => card(ui, |ui| {
                ui.horizontal(|ui| {
                    let ok = theme::ok_color(ui);
                    marker(ui, Marker::Circle, ok);
                    ui.label(strong("Logs saved", 15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            self.log_capture.dismiss();
                        }
                        if ui.small_button("Show in folder").clicked() {
                            crate::logcapture::show_in_folder(&path);
                        }
                    });
                });
                rich_text(ui, &format!("`{}`", path.display()));
            }),
            Phase::Done(Err(e)) => notice(ui, Level::Error, "The logs were not saved", &e, |ui| {
                if ui.small_button("Dismiss").clicked() {
                    self.log_capture.dismiss();
                }
            }),
            Phase::Idle | Phase::Starting | Phase::Gathering { .. } | Phase::Packing { .. } => {}
        }
    }

    pub(super) fn setup_page(&mut self, ui: &mut egui::Ui, st: &Status, setup: &Snapshot) {
        let Some(c) = &setup.checks else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking what is installed…");
            });
            return;
        };
        ui.horizontal(|ui| {
            ui.weak(if c.all_ok() && st.driver_mismatch.is_none() {
                "Everything OpenLink needs on this PC is installed."
            } else {
                "Work through the marked items from top to bottom."
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Check again").clicked() {
                    self.setup.check();
                }
            });
        });
        card(ui, |ui| {
            steamvr_item(ui, c);
            divider(ui);
            self.driver_item(ui, st, c, setup);
            divider(ui);
            self.audio_item(ui, c, setup);
            #[cfg(windows)]
            {
                divider(ui);
                self.firewall_item(ui, c, setup);
            }
        });
        outcome(ui, "The driver was not installed", &setup.driver_outcome);
        outcome(ui, "The audio devices were not set up", &setup.audio_outcome);
        outcome(ui, "Windows Firewall was not changed", &setup.firewall_outcome);
        let hint = "The headset app has to come from the same OpenLink release as this one. After updating, \
                    come back here to install the new driver.";
        ui.add(egui::Label::new(RichText::new(hint).small().weak()).wrap());
    }

    fn driver_item(&self, ui: &mut egui::Ui, st: &Status, c: &Checks, setup: &Snapshot) {
        let (state, text, paths): (Item, String, Vec<&Path>) = match (&c.driver, st.driver_mismatch) {
            (_, Some(theirs)) => (
                Item::Problem,
                format!(
                    "SteamVR is running an OpenLink driver that does not fit this app (protocol {theirs}, this app \
                     has {}). Close SteamVR, then install the latest one.",
                    openlink_protocol::PROTOCOL_VERSION
                ),
                vec![],
            ),
            (Driver::Ready(p), _) if c.no_bundle.is_some() => (Item::Ok, "Installed.".into(), vec![p]),
            (Driver::Ready(p), _) => (Item::Ok, "Installed and up to date.".into(), vec![p]),
            (Driver::Missing, _) => (Item::Problem, "Not installed in SteamVR yet.".into(), vec![]),
            (Driver::Broken(p), _) => {
                (Item::Problem, "SteamVR looks for it in a folder that was moved or deleted.".into(), vec![p])
            }
            (Driver::Outdated(p), _) => {
                (Item::Problem, "SteamVR has a different version than the one for this app.".into(), vec![p])
            }
            (Driver::Duplicates(all), _) => (
                Item::Problem,
                "SteamVR has several copies and may load an old one. Installing keeps only the latest.".into(),
                all.iter().map(|p| p.as_path()).collect(),
            ),
            (Driver::Blocked(_), _) => (
                Item::Problem,
                "Installed, but turned off in SteamVR, which does that after a crash. In SteamVR, open Settings > \
                 Startup / Shutdown > Manage Add-Ons, turn openlink on and restart SteamVR."
                    .into(),
                vec![],
            ),
        };
        // Installing does not help against that; the settings do.
        let blocked = matches!(c.driver, Driver::Blocked(_)) && st.driver_mismatch.is_none();
        let urgent = state == Item::Problem && !blocked;
        item(ui, state, "OpenLink driver", &text, |ui| {
            let label = if setup.installing_driver {
                "Installing…"
            } else if !urgent {
                "Reinstall"
            } else if c.driver == Driver::Missing {
                "Install"
            } else {
                "Install latest"
            };
            let why_not = if c.steamvr.is_none() {
                Some("Install SteamVR first.")
            } else if c.steamvr_running {
                Some("Close SteamVR first: it keeps the driver's files open.")
            } else {
                c.no_bundle.as_deref()
            };
            let r = ui
                .add_enabled_ui(why_not.is_none() && !setup.installing_driver, |ui| {
                    if urgent { primary(ui, label) } else { ui.button(label) }
                })
                .inner
                .on_hover_text(
                    "Installs the driver that came with this app and removes older OpenLink drivers from SteamVR.",
                )
                .on_disabled_hover_text(why_not.unwrap_or("Installing…").replace('`', ""));
            if r.clicked() {
                self.setup.install_driver();
            }
        });
        under_item(ui, |ui| {
            for p in paths {
                path_line(ui, p);
            }
            // Why the button is off, when that is not obvious from the rest.
            if urgent && c.steamvr.is_some() {
                if let Some(e) = &c.no_bundle {
                    rich_text(ui, e);
                } else if c.steamvr_running && st.driver_mismatch.is_none() {
                    ui.label("Close SteamVR to install it.");
                }
            }
        });
    }

    #[cfg(windows)]
    fn firewall_item(&self, ui: &mut egui::Ui, c: &Checks, setup: &Snapshot) {
        let ok = c.firewall == Firewall::Open;
        let text = if ok { "Lets the headset in." } else { firewall_text(c.firewall) };
        item(ui, if ok { Item::Ok } else { Item::Problem }, "Windows Firewall", text, |ui| {
            self.firewall_button(ui, c.firewall, setup);
        });
    }

    #[cfg(windows)]
    fn audio_item(&self, ui: &mut egui::Ui, c: &Checks, setup: &Snapshot) {
        use crate::setup::Audio;
        let text = match &c.audio {
            Audio::Ready => "Steam Streaming Speakers and Microphone are installed and working.".to_string(),
            Audio::Missing(m) => format!(
                "Missing: {}. They come with Steam and carry the headset's sound. Installing asks for \
                 administrator rights once.",
                m.join(" and ")
            ),
            Audio::Duplicated(d) => format!(
                "Installed more than once: {}. Only one of each carries the headset's sound. Removing the \
                 others asks for administrator rights once. Close SteamVR first.",
                d.join(" and ")
            ),
            Audio::Failed(e) => format!("Not working: {e}"),
        };
        let ok = c.audio == Audio::Ready;
        item(ui, if ok { Item::Ok } else { Item::Problem }, "Steam streaming audio", &text, |ui| {
            if ok {
                return;
            }
            let label = match (&c.audio, setup.installing_audio) {
                (Audio::Duplicated(_), false) => "Remove duplicates",
                (Audio::Duplicated(_), true) => "Removing…",
                (_, false) => "Install",
                (_, true) => "Installing…",
            };
            if ui.add_enabled_ui(!setup.installing_audio, |ui| primary(ui, label)).inner.clicked() {
                self.setup.install_audio();
            }
        });
    }

    #[cfg(not(windows))]
    fn audio_item(&self, ui: &mut egui::Ui, _: &Checks, _: &Snapshot) {
        let text = "Nothing to install: OpenLink adds its own speakers and microphone while a headset is connected.";
        item(ui, Item::Ok, "Headset audio", text, |_| {});
    }
}

fn firewall_text(state: Firewall) -> &'static str {
    match state {
        Firewall::Open => "",
        Firewall::Closed => {
            "OpenLink is not allowed on the network the headset uses (the USB cable counts as a public one). \
             Allowing it asks for administrator rights once."
        }
        Firewall::Blocked => {
            "A firewall rule blocks OpenLink, which Windows adds when its question is closed or declined. Allowing \
             it asks for administrator rights once."
        }
        Firewall::BlocksAll => {
            "Windows is set to block all incoming connections. To let the headset in, open Windows Security > \
             Firewall & network protection, pick the network marked as active (Public network for the USB cable) \
             and untick \"Blocks all incoming connections\"."
        }
    }
}

/// Windows: the virtual microphone's settings distort the headset's voice.
pub(super) fn microphone_format_notice(ui: &mut egui::Ui, st: &Status) {
    if let Some(text) = &st.audio.microphone_format {
        notice(ui, Level::Warning, "Your voice may sound slow and deep", text, |_| {});
    }
}

/// One line of the setup list: a mark, what it is, how it is, and a button.
fn item(ui: &mut egui::Ui, state: Item, name: &str, text: &str, button: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        match state {
            Item::Ok => {
                let ok = theme::ok_color(ui);
                marker(ui, Marker::Circle, ok);
            }
            Item::Problem => marker(ui, Marker::Triangle, theme::YELLOW),
        }
        let width = ui.available_width();
        ui.vertical(|ui| {
            ui.set_width(width - 130.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(strong(name, 15.0));
            ui.add(egui::Label::new(RichText::new(text).weak()).wrap());
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), button);
    });
}

/// More about an item, lined up with its text.
fn under_item(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    let margin = egui::Margin { left: 20, ..Default::default() };
    egui::Frame::new().inner_margin(margin).show(ui, body);
}

/// A folder, with a button to copy it. Where it is too long its start goes: the end tells copies of
/// the driver apart.
fn path_line(ui: &mut egui::Ui, path: &Path) {
    let path = path.display().to_string();
    let font = egui::FontId::monospace(12.0);
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            copy_button(ui, "Copy", &path);
            let fits = (ui.available_width() / ui.fonts_mut(|f| f.glyph_width(&font, 'm'))) as usize;
            let len = path.chars().count();
            let shown = if len > fits {
                format!("…{}", path.chars().skip(len + 1 - fits.max(1)).collect::<String>())
            } else {
                path.clone()
            };
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(shown).font(font).weak()).truncate()).on_hover_text(&path);
            });
        });
    });
}

fn steamvr_item(ui: &mut egui::Ui, c: &Checks) {
    let (state, text) = match (&c.steamvr, c.steam) {
        (Some(_), _) => (Item::Ok, "Installed."),
        (None, true) => (Item::Problem, "Not installed. It is free on Steam."),
        (None, false) => (Item::Problem, "Steam was not found. Install Steam first, then SteamVR from it."),
    };
    item(ui, state, "SteamVR", text, |ui| {
        if c.steamvr.is_none() {
            let (label, link) =
                if c.steam { ("Install", setup::INSTALL_STEAMVR) } else { ("Get Steam", setup::GET_STEAM) };
            if primary(ui, label).clicked() {
                setup::open_link(link);
            }
        }
    });
    if let Some(p) = &c.steamvr {
        under_item(ui, |ui| path_line(ui, p));
    }
}

/// What an installation reported.
fn outcome(ui: &mut egui::Ui, failed: &str, outcome: &Option<setup::Outcome>) {
    match outcome {
        Some(Ok(t)) if !t.is_empty() => card(ui, |ui| dot(ui, true, t)),
        Some(Err(e)) => notice(ui, Level::Error, failed, e, |_| {}),
        _ => {}
    }
}

/// The connected headset's stream.
fn stream_card(ui: &mut egui::Ui, st: &Status, h: &HeadsetStatus) {
    fn row(ui: &mut egui::Ui, name: &str, value: String) {
        ui.weak(name);
        ui.label(value);
        ui.end_row();
    }
    card(ui, |ui| {
        ui.label(strong("Stream", 15.0));
        egui::Grid::new("stream").num_columns(2).spacing([32.0, 6.0]).show(ui, |ui| {
            // How it is connected; over the cable, which of its two ways.
            let ip = h.addr.ip();
            let connection = if ip.is_loopback() {
                match st.usb_link {
                    Some(UsbLink::NetworkLink) => "USB cable (USB network link)".to_string(),
                    Some(UsbLink::Adb) => "USB cable (ADB, developer mode)".to_string(),
                    None => "USB cable".to_string(),
                }
            } else if st.hotspot.running && st.hotspot.subnet.is_some_and(|s| s.contains(ip)) {
                format!("OpenLink hotspot ({ip})")
            } else {
                format!("Wi-Fi ({ip})")
            };
            row(ui, "Connection", connection);
            if let Some(b) = h.battery.and_then(|b| b.hmd) {
                row(ui, "Battery", format!("{:.0}%{}", b.level * 100.0, if b.charging { " (charging)" } else { "" }));
            }
            let s = &h.stream;
            row(ui, "Picture", format!("{} × {} per eye at {} Hz", s.eye_width, s.eye_height, s.refresh_rate));
            if let Some(ms) = h.photon_latency_ms {
                row(ui, "Latency", format!("{ms:.1} ms"));
            }
            let audio = match (st.audio.speakers, st.audio.microphone) {
                (true, true) => "Speakers and microphone",
                (true, false) => "Speakers",
                (false, true) => "Microphone",
                (false, false) => "Off",
            };
            row(ui, "Audio", audio.into());
        });
    });
}
