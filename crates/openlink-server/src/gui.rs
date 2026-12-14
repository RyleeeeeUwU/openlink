//! The desktop window.

use crate::config::{CodecPreference, ConnectionMode, HotspotBand, Settings, Theme};
use crate::logcapture::{LogCapture, Phase};
use crate::session::{Status, UsbLink};
use crate::stats_window::StatsWindow;
use eframe::egui;
use openlink_protocol::Codec;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub fn run(status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>, log_capture: LogCapture) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 620.0])
            .with_title("OpenLink"),
        ..Default::default()
    };
    eframe::run_native(
        "OpenLink",
        options,
        Box::new(move |_cc| {
            let draft = settings.lock().unwrap().clone();
            Ok(Box::new(App {
                status,
                settings,
                draft,
                save_error: None,
                meters: Meters::default(),
                stats_window: StatsWindow::default(),
                log_capture,
                #[cfg(windows)]
                devices: AudioDevices::start(),
            }))
        }),
    )
}

struct App {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    /// Edited copy; applied on "Save".
    draft: Settings,
    save_error: Option<String>,
    meters: Meters,
    stats_window: StatsWindow,
    log_capture: LogCapture,
    #[cfg(windows)]
    devices: AudioDevices,
}

/// Windows: whether Steam's virtual audio devices are installed (`audio::install`), checked in
/// the background now and then, and installing them on request.
#[cfg(windows)]
#[derive(Clone)]
struct AudioDevices(Arc<Mutex<DeviceState>>);

#[cfg(windows)]
#[derive(Default)]
struct DeviceState {
    /// Missing devices by name, once checked.
    missing: Option<Result<Vec<&'static str>, String>>,
    checked: Option<std::time::Instant>,
    checking: bool,
    installing: bool,
    /// What the last installation reported.
    outcome: Option<Result<String, String>>,
}

#[cfg(windows)]
impl AudioDevices {
    /// Devices can be added or removed behind our back (Device Manager, Steam): look again
    /// this often.
    const RECHECK: Duration = Duration::from_secs(5);

    fn start() -> Self {
        let d = Self(Arc::new(Mutex::new(DeviceState::default())));
        d.check();
        d
    }

    fn check(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.checking || st.installing {
                return;
            }
            st.checking = true;
        }
        let state = self.0.clone();
        std::thread::spawn(move || {
            let missing = crate::audio::missing_devices();
            let mut st = state.lock().unwrap();
            st.missing = Some(missing);
            st.checked = Some(std::time::Instant::now());
            st.checking = false;
        });
    }

    fn install(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.installing {
                return;
            }
            st.installing = true;
            st.outcome = None;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let outcome = crate::audio::install::install_elevated();
            {
                let mut st = this.0.lock().unwrap();
                st.outcome = Some(outcome);
                st.installing = false;
            }
            this.check();
        });
    }

    fn ui(&self, ui: &mut egui::Ui) {
        let (missing, installing, outcome, due) = {
            let st = self.0.lock().unwrap();
            let due = st.checked.is_some_and(|t| t.elapsed() > Self::RECHECK);
            (st.missing.clone(), st.installing, st.outcome.clone(), due)
        };
        if due {
            self.check();
        }
        ui.label("Audio devices").on_hover_text(
            "Windows cannot add audio devices without a signed driver, so OpenLink uses the virtual \
             speakers and microphone that come with Steam (as Steam Remote Play does). Installing \
             them needs administrator rights once.",
        );
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                match &missing {
                    None => {
                        ui.weak("checking…");
                    }
                    Some(Ok(m)) if m.is_empty() => dot(ui, true, "Steam Streaming Speakers and Microphone installed"),
                    Some(Ok(m)) => dot(ui, false, &format!("missing: {}", m.join(", "))),
                    Some(Err(e)) => dot(ui, false, e),
                }
                let needed = matches!(&missing, Some(Ok(m)) if !m.is_empty());
                if needed || installing {
                    let button = egui::Button::new(if installing { "Installing…" } else { "Install" });
                    if ui
                        .add_enabled(!installing, button)
                        .on_hover_text("Adds the headset's speakers and microphone to Windows (asks for administrator rights)")
                        .clicked()
                    {
                        self.install();
                    }
                }
            });
            match &outcome {
                Some(Ok(t)) if !t.is_empty() => {
                    ui.weak(t);
                }
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                _ => {}
            }
        });
    }
}

/// What the audio meters show: peaks that fall back slowly, like a hardware meter, so a short
/// sound stays visible.
#[derive(Default)]
struct Meters {
    speakers: f32,
    microphone: f32,
    last: Option<std::time::Instant>,
}

impl Meters {
    /// Folds in the peaks reported since the last frame.
    fn update(&mut self, (speakers, microphone): (f32, f32)) {
        let now = std::time::Instant::now();
        let dt = self.last.map_or(0.0, |t| (now - t).as_secs_f32());
        self.last = Some(now);
        // Fall about 30 dB per second.
        let fall = 10f32.powf(-1.5 * dt);
        self.speakers = speakers.max(self.speakers * fall);
        self.microphone = microphone.max(self.microphone * fall);
    }
}

impl App {
    fn status_ui(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.horizontal(|ui| {
            ui.heading("Status");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.stats_window.open { "Close statistics" } else { "Statistics" };
                if ui
                    .button(label)
                    .on_hover_text("Latency, bitrate, encoder, game and network figures, graphs and the log")
                    .clicked()
                {
                    self.stats_window.open = !self.stats_window.open;
                }
                self.log_button(ui);
            });
        });
        self.log_result(ui);
        egui::Grid::new("status")
            .num_columns(2)
            .spacing([24.0, 6.0])
            .show(ui, |ui| {
                ui.label("SteamVR driver");
                dot(ui, st.driver_connected, if st.driver_connected { "connected" } else { "not running" });
                ui.end_row();

                ui.label("Headset");
                match &st.headset {
                    Some(h) => dot(ui, true, &h.info.model),
                    None => dot(ui, false, "waiting for headset"),
                }
                ui.end_row();

                // How it is connected; over the cable, which of its two ways (or what USB mode
                // is waiting for).
                let connection = match &st.headset {
                    Some(h) if h.addr.ip().is_loopback() => Some(match st.usb_link {
                        Some(UsbLink::NetworkLink) => "USB cable (USB network link)".to_string(),
                        Some(UsbLink::Adb) => "USB cable (ADB, developer mode)".to_string(),
                        None => "USB cable".to_string(),
                    }),
                    Some(h) if st.hotspot.running && st.hotspot.subnet.is_some_and(|s| s.contains(h.addr.ip())) => {
                        Some(format!("OpenLink hotspot ({})", h.addr.ip()))
                    }
                    Some(h) => Some(format!("Wi-Fi ({})", h.addr.ip())),
                    None => st.usb.clone().or_else(|| st.hotspot.state.as_ref().map(|s| format!("Hotspot {s}"))),
                };
                if let Some(c) = connection {
                    ui.label("Connection");
                    ui.label(c);
                    ui.end_row();
                }

                if let Some(h) = &st.headset {
                    if let Some(b) = h.battery.and_then(|b| b.hmd) {
                        ui.label("Battery");
                        ui.label(format!("{:.0}%{}", b.level * 100.0, if b.charging { " (charging)" } else { "" }));
                        ui.end_row();
                    }
                    ui.label("Stream");
                    let (cw, ch) = h.stream.coded_eye_size();
                    ui.label(format!(
                        "{}×{} per eye{} @ {} Hz",
                        h.stream.eye_width,
                        h.stream.eye_height,
                        if h.stream.foveation.is_some() { format!(", foveated to {cw}×{ch}") } else { String::new() },
                        h.stream.refresh_rate,
                    ));
                    ui.end_row();
                    if let Some(ms) = h.photon_latency_ms {
                        ui.label("Latency");
                        ui.label(format!("{ms:.1} ms present to photons"));
                        ui.end_row();
                    }
                    ui.label("Audio");
                    let a = &st.audio;
                    let text = match (a.speakers, a.microphone, cfg!(windows)) {
                        (true, true, false) => "OpenLink output and microphone ready",
                        (true, false, false) => "OpenLink output ready",
                        (false, true, false) => "OpenLink microphone ready",
                        (true, true, true) => "speakers and microphone streaming",
                        (true, false, true) => "speakers streaming",
                        (false, true, true) => "microphone streaming",
                        (false, false, _) => "off",
                    };
                    dot(ui, a.speakers || a.microphone, text);
                    ui.end_row();
                }
            });
        for e in [&st.last_error, &st.audio.error, &st.steamvr_gpu].into_iter().flatten() {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }

    /// "Gather logs" / "Stop gathering logs", for bug reports.
    fn log_button(&self, ui: &mut egui::Ui) {
        match self.log_capture.phase() {
            Phase::Idle | Phase::Done(_) => {
                if ui
                    .button("Gather logs")
                    .on_hover_text(
                        "For a bug report: press, make the problem happen, press again. Everything                          from now until then (OpenLink's, SteamVR's, Steam's and the headset's logs,                          crash dumps, system logs, and a description of this PC: GPUs, drivers,                          audio, network) is packed into one zip file in your Downloads folder.\n\n\
                         It can contain personal details (user and computer names, network names, \
                         your Steam account name), so share it only with the developers.",
                    )
                    .clicked()
                {
                    self.log_capture.start();
                }
            }
            Phase::Starting => {
                ui.add_enabled(false, egui::Button::new("Starting…"));
            }
            Phase::Gathering { since } => {
                let secs = since.elapsed().as_secs();
                let text = egui::RichText::new(format!("⏺ Stop gathering logs ({}:{:02})", secs / 60, secs % 60))
                    .color(egui::Color32::from_rgb(0xe5, 0x48, 0x4d));
                if ui
                    .button(text)
                    .on_hover_text("Stops and packs everything gathered into a zip file (takes up to a minute)")
                    .clicked()
                {
                    self.log_capture.stop();
                }
            }
            Phase::Packing { .. } => {
                ui.add_enabled(false, egui::Button::new("Packing logs…"));
                ui.spinner();
            }
        }
    }

    /// Where the logs went, or what is being done to them.
    fn log_result(&self, ui: &mut egui::Ui) {
        match self.log_capture.phase() {
            Phase::Packing { step } => {
                ui.weak(format!("Packing logs: {step}…"));
            }
            Phase::Done(Ok(path)) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Logs saved to");
                    ui.label(egui::RichText::new(path.display().to_string()).monospace());
                    if ui.small_button("Show in folder").clicked() {
                        crate::logcapture::show_in_folder(&path);
                    }
                    if ui.small_button("Dismiss").clicked() {
                        self.log_capture.dismiss();
                    }
                });
            }
            Phase::Done(Err(e)) => {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                    if ui.small_button("Dismiss").clicked() {
                        self.log_capture.dismiss();
                    }
                });
            }
            Phase::Idle | Phase::Starting | Phase::Gathering { .. } => {}
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let (audio, headset, hotspot) = {
            let st = self.status.lock().unwrap();
            (st.audio.clone(), st.headset.as_ref().map(|h| h.info.clone()), st.hotspot.clone())
        };
        self.meters.update(audio.levels.take());
        // The refresh rate is saved as soon as it is picked, here or in SteamVR, so the draft
        // always shows the saved one.
        let saved_rate = self.settings.lock().unwrap().refresh_rate;
        self.draft.refresh_rate = saved_rate;
        let d = &mut self.draft;
        ui.heading("Appearance");
        egui::Grid::new("appearance").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
            ui.label("Theme");
            egui::ComboBox::from_id_salt("theme").selected_text(d.theme.label()).show_ui(ui, |ui| {
                for theme in Theme::ALL {
                    ui.selectable_value(&mut d.theme, theme, theme.label());
                }
            });
            ui.end_row();
        });
        ui.separator();

        ui.heading("Video");
        egui::Grid::new("video")
            .num_columns(2)
            .spacing([24.0, 6.0])
            .show(ui, |ui| {
                ui.label("Codec");
                egui::ComboBox::from_id_salt("codec")
                    .selected_text(codec_label(d.codec))
                    .show_ui(ui, |ui| {
                        for c in [
                            CodecPreference::Auto,
                            CodecPreference::Fixed(Codec::Av1),
                            CodecPreference::Fixed(Codec::H265),
                            CodecPreference::Fixed(Codec::H264),
                        ] {
                            let encodable = match c {
                                CodecPreference::Auto => true,
                                CodecPreference::Fixed(c) => crate::encoder::CODECS.contains(&c),
                            };
                            ui.add_enabled_ui(encodable, |ui| {
                                ui.selectable_value(&mut d.codec, c, codec_label(c))
                            })
                            .response
                            .on_disabled_hover_text("Not supported yet: OpenLink only encodes HEVC.");
                        }
                    });
                ui.end_row();

                ui.label(if d.adaptive_bitrate { "Maximum bitrate" } else { "Bitrate" });
                ui.add(
                    egui::Slider::new(&mut d.bitrate_mbps, 20..=1000)
                        .suffix(" Mbps")
                        .logarithmic(true),
                );
                ui.end_row();

                ui.label("");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut d.adaptive_bitrate, "Adaptive bitrate").on_hover_text(
                        "Lowers the bitrate while the network loses or delays video, and raises it                          again, up to the bitrate above, once it is clean. Applies live.",
                    );
                    ui.checkbox(&mut d.error_correction, "Error correction").on_hover_text(
                        "Sends parity with every frame (5% on a clean network, up to 40% while it                          loses packets), so the headset rebuilds lost packets instead of freezing                          until the next keyframe. Applies live.",
                    );
                });
                ui.end_row();

                ui.label("Center resolution");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Slider::new(&mut d.center_resolution_percent, 50..=150)
                            .step_by(5.0)
                            .suffix("%"),
                    )
                    .on_hover_text(
                        "Streamed detail at the center of view, relative to what SteamVR renders \
                         at its 100% (the panel enlarged for the lens, as a native headset's 100% \
                         is). At 100% the center is streamed 1:1, as sharp as the lens shows it; \
                         lower values stream it softer. Foveated encoding keeps the picture's \
                         size in check by squeezing the edges. SteamVR's own render resolution \
                         setting supersamples on top. Applies live.",
                    );
                    match &headset {
                        Some(info) => {
                            let (w, h) = info.encoded_size(d.center_resolution_percent);
                            let (rw, rh) = info.render_size();
                            ui.label(format!("{w} × {h} per eye at full resolution (SteamVR 100%: {rw} × {rh})"));
                        }
                        None => {
                            ui.weak("connect a headset to see the size");
                        }
                    }
                });
                ui.end_row();

                ui.label("Foveated encoding");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Slider::new(&mut d.foveation_band_percent, 20..=100)
                            .step_by(5.0)
                            // The suffix would also follow "off", so the formatter adds the %.
                            .custom_formatter(|v, _| if v >= 100.0 { "off".into() } else { format!("{v:.0}%") })
                            .custom_parser(|s| {
                                let s = s.trim();
                                if s.eq_ignore_ascii_case("off") {
                                    Some(100.0)
                                } else {
                                    s.trim_end_matches('%').trim().parse().ok()
                                }
                            }),
                    )
                    .on_hover_text(
                        "How much of each eye's width and height, around the center of the lens, \
                         is encoded at full resolution. Outside it, resolution falls off smoothly \
                         to a quarter at the very edges, where the lens blurs anyway: the encoder \
                         has fewer pixels to code and spends the bitrate on the center. Where the \
                         GPU supports quantization maps, the encoder also gives fewer bits to a \
                         ring around the lens center, falling off toward the edges. Lower saves \
                         more. 100% turns it off (heavy at a 100% center: 2.4x the pixels of the \
                         panel). Applies live.",
                    );
                    if let Some(info) = &headset {
                        let full = info.encoded_size(d.center_resolution_percent);
                        let fraction = d.foveation_band_percent as f32 / 100.0;
                        match openlink_protocol::foveation::Foveation::new(fraction, &info.fov, full) {
                            Some(f) => {
                                let (w, h) = f.coded_eye_size();
                                let pct = 100.0 * (w * h) as f32 / (full.0 * full.1) as f32;
                                ui.label(format!("{w} × {h} per eye encoded ({pct:.0}% of the pixels)"));
                            }
                            None => {
                                ui.weak("whole picture at full resolution");
                            }
                        }
                    }
                });
                ui.end_row();

                ui.label("Refresh rate");
                ui.horizontal(|ui| {
                    let high = headset.as_ref().map_or(&[][..], |h| h.high_refresh_rates());
                    egui::ComboBox::from_id_salt("hz")
                        .selected_text(format!("{} Hz", d.refresh_rate))
                        .show_ui(ui, |ui| {
                            for &hz in [72.0, 80.0, 90.0, 120.0].iter().chain(high) {
                                ui.selectable_value(&mut d.refresh_rate, hz, format!("{hz} Hz"));
                            }
                        })
                        .response
                        .on_hover_text(
                            "Applies at once, like the refresh rate in SteamVR's video settings, \
                             which follow it. Quest 3 on Horizon OS v2.7 or later also runs at 144, \
                             165 and 207 Hz, and at 240 Hz in developer mode with display scaling \
                             on. The stream uses the closest rate the headset currently accepts.",
                        );
                    if d.refresh_rate != saved_rate {
                        let mut settings = self.settings.lock().unwrap();
                        settings.refresh_rate = d.refresh_rate;
                        self.save_error = settings.save().err().map(|e| format!("could not save settings: {e}"));
                    }
                    // The session streams at the closest rate the headset's runtime lists; say so
                    // when that is not the one picked (e.g. 240 Hz outside developer mode).
                    if let Some(h) = &headset {
                        let closest = h
                            .refresh_rates
                            .iter()
                            .copied()
                            .min_by(|a, b| (a - d.refresh_rate).abs().total_cmp(&(b - d.refresh_rate).abs()));
                        if let Some(hz) = closest.filter(|hz| (hz - d.refresh_rate).abs() > 0.5) {
                            ui.weak(format!("headset does not offer it now; streams at {hz} Hz"));
                        }
                    }
                });
                ui.end_row();
            });

        ui.add_space(12.0);
        ui.heading("Audio");
        egui::Grid::new("audio")
            .num_columns(2)
            .spacing([24.0, 6.0])
            .show(ui, |ui| {
                ui.checkbox(&mut d.speakers, "Headset speakers").on_hover_text(crate::audio::SPEAKERS_HINT);
                meter(ui, self.meters.speakers, audio.speakers)
                    .on_hover_text("Sound being sent to the headset");
                ui.end_row();
                ui.checkbox(&mut d.microphone, "Headset microphone").on_hover_text(crate::audio::MICROPHONE_HINT);
                meter(ui, self.meters.microphone, audio.microphone)
                    .on_hover_text("Sound arriving from the headset's microphone");
                ui.end_row();
                #[cfg(windows)]
                {
                    self.devices.ui(ui);
                    ui.end_row();
                    ui.label("Microphone plays into").on_hover_text(
                        "Leave empty for Steam Streaming Microphone. Otherwise an output device, by \
                         (part of) its name, such as a virtual audio cable's (VB-CABLE's \"CABLE \
                         Input\"); applications then record from the cable's other end. A name that \
                         matches no device falls back to Steam Streaming Microphone.",
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut d.microphone_device).hint_text("Steam Streaming Microphone"),
                    );
                    ui.end_row();
                }
            });

        ui.add_space(12.0);
        ui.heading("Connection");
        ui.horizontal(|ui| {
            ui.radio_value(&mut d.connection, ConnectionMode::WiFi, "Wi-Fi");
            ui.radio_value(&mut d.connection, ConnectionMode::Usb, "USB cable");
            if crate::hotspot::SUPPORTED {
                ui.radio_value(&mut d.connection, ConnectionMode::Hotspot, "PC hotspot");
            }
        });
        if d.connection == ConnectionMode::Usb {
            ui.label(
                "Wired only: the headset streams over its USB cable, as a USB network link (the \
                 headset asks once for permission) or, in developer mode, through adb. Headsets \
                 on Wi-Fi are ignored. Applies on Save.",
            );
        }
        if d.connection == ConnectionMode::Hotspot {
            hotspot_ui(ui, d, &hotspot, &mut self.save_error, &self.settings);
        }

        ui.add_space(12.0);
        let dirty = *self.settings.lock().unwrap() != self.draft;
        ui.horizontal(|ui| {
            if ui.add_enabled(dirty, egui::Button::new("Save")).clicked() {
                *self.settings.lock().unwrap() = self.draft.clone();
                self.save_error = self
                    .draft
                    .save()
                    .err()
                    .map(|e| format!("could not save settings: {e}"));
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.draft = self.settings.lock().unwrap().clone();
            }
            ui.weak(
                "Resolution, foveation and bitrate apply to a connected headset right away; \
                 the rest on its next connection. The refresh rate applies as soon as it is picked.",
            );
        });
        if let Some(e) = &self.save_error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        apply_theme(&ctx, self.draft.theme);
        let status = self.status.lock().unwrap().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                self.status_ui(ui, &status);
                ui.separator();
                self.settings_ui(ui);
            });
        });
        self.stats_window.show(&ctx, &status);
        // Status comes from other threads; poll at a gentle rate, or smoothly enough for the
        // audio meters while they can move.
        let fast = status.audio.speakers || status.audio.microphone;
        let after = if fast {
            33
        } else if flag_colors(self.draft.theme).is_some() {
            // The status dots fade through the flag; 20 fps is smooth enough and cheap.
            50
        } else {
            250
        };
        ctx.request_repaint_after(Duration::from_millis(after));
    }
}

/// Hotspot mode's settings, and what to do on the headset.
fn hotspot_ui(
    ui: &mut egui::Ui,
    d: &mut Settings,
    hotspot: &crate::hotspot::HotspotStatus,
    save_error: &mut Option<String>,
    settings: &Mutex<Settings>,
) {
    ui.label(
        "Wireless, without a router: the PC hosts a Wi-Fi network of its own on one of its \
         wireless cards, and the headset streams over it directly. Headsets on other networks \
         are ignored. The hotspot runs while this mode is saved and OpenLink is open. Applies \
         on Save.",
    );
    egui::Grid::new("hotspot").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
        ui.label("Band");
        ui.horizontal(|ui| {
            for band in [HotspotBand::FiveGHz, HotspotBand::SixGHz] {
                let supported = crate::hotspot::band_supported(band);
                ui.add_enabled_ui(supported, |ui| ui.radio_value(&mut d.hotspot_band, band, band.label()))
                    .response
                    .on_disabled_hover_text("NetworkManager cannot host a 6 GHz hotspot.");
            }
        })
        .response
        .on_hover_text(
            "5 GHz works with every Quest. 6 GHz (Wi-Fi 6E) is the quietest band, but needs a 6E \
             card in the PC and a Quest 3 or 3S, and reaches less far through walls. If the card \
             is also connected to a router, it may only host on the router's band.",
        );
        ui.end_row();

        ui.label("Wireless card");
        let selected = hotspot
            .adapters
            .iter()
            .find(|a| a.id == d.hotspot_adapter)
            .or(if d.hotspot_adapter.is_empty() { hotspot.adapters.first() } else { None })
            .map_or_else(
                || {
                    if hotspot.adapters.is_empty() { "no wireless card found" } else { "not found (uses the first)" }
                        .to_string()
                },
                |a| a.name.clone(),
            );
        egui::ComboBox::from_id_salt("hotspot_adapter").selected_text(selected).width(320.0).show_ui(ui, |ui| {
            for a in &hotspot.adapters {
                ui.selectable_value(&mut d.hotspot_adapter, a.id.clone(), &a.name);
            }
        });
        ui.end_row();

        ui.label("Network");
        ui.label(egui::RichText::new(crate::hotspot::SSID).monospace().strong());
        ui.end_row();

        ui.label("Password");
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&d.hotspot_password).monospace().strong().size(16.0));
            if ui
                .small_button("New password")
                .on_hover_text("Makes a new one, saved at once; the headset then has to join again with it.")
                .clicked()
            {
                d.hotspot_password = crate::config::new_hotspot_password();
                let mut s = settings.lock().unwrap();
                s.hotspot_password = d.hotspot_password.clone();
                *save_error = s.save().err().map(|e| format!("could not save settings: {e}"));
            }
        });
        ui.end_row();
    });
    ui.weak(
        "On the headset, once: Settings > Wi-Fi, choose \"OpenLink streaming\" and type the \
         password above (no developer mode needed). It remembers the network; then start \
         OpenLink on the headset as usual.",
    );
}

fn dot(ui: &mut egui::Ui, ok: bool, text: &str) {
    let theme = ui
        .ctx()
        .data(|d| d.get_temp::<Theme>(egui::Id::unique("openlink_theme")))
        .unwrap_or_default();
    let color = if !ok {
        ui.visuals().weak_text_color()
    } else if let Some(flag) = flag_colors(theme) {
        flag_color(flag, ui.input(|i| i.time))
    } else {
        egui::Color32::from_rgb(0x3f, 0xb9, 0x50)
    };
    ui.horizontal(|ui| {
        crate::stats_window::marker(ui, crate::stats_window::Marker::Circle, color);
        ui.label(text);
    });
}

/// One colour of `colors`, faded from one to the next over `time` seconds (8 s per cycle).
fn flag_color(colors: &[egui::Color32], time: f64) -> egui::Color32 {
    use egui::Color32;

    if colors.is_empty() {
        return Color32::WHITE;
    }
    let phase = (time / 8.0).rem_euclid(1.0) * colors.len() as f64;
    let i = phase as usize % colors.len();
    let f = phase.fract() as f32;
    let (a, b) = (colors[i], colors[(i + 1) % colors.len()]);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f) as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// `a` faded `t` (0..1) toward `b`.
fn blend(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t) as u8;
    egui::Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// A horizontal level meter for a peak `level` (0..1), on a -60..0 dBFS scale. Empty when the
/// device does not exist (`active` false).
fn meter(ui: &mut egui::Ui, level: f32, active: bool) -> egui::Response {
    const FLOOR_DB: f32 = -60.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(160.0, 10.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    if active && level > 0.0 {
        let db = 20.0 * level.log10();
        let frac = ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
        let color = if db > -1.0 {
            egui::Color32::from_rgb(0xe5, 0x48, 0x4d)
        } else if db > -12.0 {
            egui::Color32::from_rgb(0xe3, 0xb3, 0x41)
        } else {
            egui::Color32::from_rgb(0x3f, 0xb9, 0x50)
        };
        let mut fill = rect;
        fill.set_width(rect.width() * frac);
        painter.rect_filled(fill, 2.0, color);
    }
    response
}

fn codec_label(c: CodecPreference) -> &'static str {
    match c {
        CodecPreference::Auto => "Auto (best available)",
        CodecPreference::Fixed(Codec::Av1) => "AV1",
        CodecPreference::Fixed(Codec::H265) => "HEVC (H.265)",
        CodecPreference::Fixed(Codec::H264) => "H.264",
    }
}

/// Applies the chosen theme to the whole window (and the statistics window it opens).
fn apply_theme(ctx: &egui::Context, theme: Theme) {
    ctx.set_visuals(match theme {
        Theme::Dark => egui::Visuals::dark(),
        Theme::Light => egui::Visuals::light(),
        _ => flag_visuals(flag_colors(theme).unwrap_or(&TRANS)),
    });
    // The status dots read this to know whether to cycle the flag colours.
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("openlink_theme"), theme));
}

const TRANS: [egui::Color32; 5] = [
    egui::Color32::from_rgb(91, 206, 250),
    egui::Color32::from_rgb(245, 169, 184),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(245, 169, 184),
    egui::Color32::from_rgb(91, 206, 250),
];
const LESBIAN: [egui::Color32; 5] = [
    egui::Color32::from_rgb(214, 41, 0),
    egui::Color32::from_rgb(255, 154, 86),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(212, 97, 166),
    egui::Color32::from_rgb(165, 0, 98),
];
const GAY: [egui::Color32; 6] = [
    egui::Color32::from_rgb(228, 3, 3),
    egui::Color32::from_rgb(255, 140, 0),
    egui::Color32::from_rgb(255, 237, 0),
    egui::Color32::from_rgb(0, 128, 38),
    egui::Color32::from_rgb(36, 64, 142),
    egui::Color32::from_rgb(115, 41, 130),
];
const BISEXUAL: [egui::Color32; 3] = [
    egui::Color32::from_rgb(214, 2, 112),
    egui::Color32::from_rgb(155, 79, 150),
    egui::Color32::from_rgb(0, 56, 168),
];
const PANSEXUAL: [egui::Color32; 3] = [
    egui::Color32::from_rgb(255, 33, 140),
    egui::Color32::from_rgb(255, 216, 0),
    egui::Color32::from_rgb(33, 177, 255),
];
const ASEXUAL: [egui::Color32; 4] = [
    egui::Color32::BLACK,
    egui::Color32::from_rgb(163, 163, 163),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(128, 0, 128),
];
const AROMANTIC: [egui::Color32; 5] = [
    egui::Color32::from_rgb(61, 165, 66),
    egui::Color32::from_rgb(167, 211, 121),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(169, 169, 169),
    egui::Color32::BLACK,
];
const NONBINARY: [egui::Color32; 4] = [
    egui::Color32::from_rgb(255, 244, 48),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(156, 89, 209),
    egui::Color32::BLACK,
];
const GENDERFLUID: [egui::Color32; 5] = [
    egui::Color32::from_rgb(255, 117, 162),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(190, 24, 214),
    egui::Color32::BLACK,
    egui::Color32::from_rgb(51, 62, 189),
];
const INTERSEX: [egui::Color32; 3] = [
    egui::Color32::from_rgb(255, 216, 0),
    egui::Color32::from_rgb(122, 2, 170),
    egui::Color32::from_rgb(255, 216, 0),
];
const GENDERQUEER: [egui::Color32; 3] = [
    egui::Color32::from_rgb(181, 126, 220),
    egui::Color32::WHITE,
    egui::Color32::from_rgb(74, 129, 35),
];
/// Hyfetch's `femboy` preset, as it prints it.
const FEMBOY: [egui::Color32; 4] = [
    egui::Color32::from_rgb(221, 117, 178),
    egui::Color32::from_rgb(228, 175, 205),
    egui::Color32::from_rgb(254, 254, 254),
    egui::Color32::from_rgb(87, 206, 248),
];

/// The flag's stripes for a pride theme, `None` for the plain ones.
fn flag_colors(theme: Theme) -> Option<&'static [egui::Color32]> {
    match theme {
        Theme::Dark | Theme::Light => None,
        Theme::Transgender => Some(&TRANS),
        Theme::Lesbian => Some(&LESBIAN),
        Theme::Gay => Some(&GAY),
        Theme::Bisexual => Some(&BISEXUAL),
        Theme::Pansexual => Some(&PANSEXUAL),
        Theme::Asexual => Some(&ASEXUAL),
        Theme::Aromantic => Some(&AROMANTIC),
        Theme::Nonbinary => Some(&NONBINARY),
        Theme::Genderfluid => Some(&GENDERFLUID),
        Theme::Intersex => Some(&INTERSEX),
        Theme::Genderqueer => Some(&GENDERQUEER),
        Theme::Femboy => Some(&FEMBOY),
    }
}

/// A dark egui theme tinted with a flag's colours: dark enough to read comfortably, with the
/// flag on the controls and selections.
fn flag_visuals(colors: &[egui::Color32]) -> egui::Visuals {
    use egui::{Color32, Stroke};

    let accent = colors.first().copied().unwrap_or(Color32::LIGHT_BLUE);
    let accent2 = colors.get(colors.len() / 2).copied().unwrap_or(accent);
    let base = Color32::from_rgb(18, 16, 24);
    let panel = Color32::from_rgb(22, 20, 29);
    let text = Color32::from_rgb(237, 234, 242);

    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.override_text_color = Some(text);
    v.panel_fill = panel;
    v.window_fill = blend(base, accent, 0.06);
    v.extreme_bg_color = blend(base, accent, 0.10);
    v.faint_bg_color = blend(base, accent2, 0.08);
    v.selection.bg_fill = blend(base, accent, 0.65);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = blend(accent2, Color32::WHITE, 0.25);
    v.widgets.noninteractive.bg_fill = blend(panel, accent, 0.10);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
    v.widgets.inactive.bg_fill = blend(panel, accent, 0.18);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
    v.widgets.hovered.bg_fill = blend(panel, accent2, 0.32);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    v.widgets.active.bg_fill = blend(panel, accent, 0.55);
    v.widgets.active.fg_stroke = Stroke::new(2.0, Color32::WHITE);
    v
}
