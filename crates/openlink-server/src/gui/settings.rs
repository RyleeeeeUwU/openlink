//! The settings pages: video, audio, tracking and connection. They edit the draft, which the bar at the
//! bottom of the window saves.

use super::widgets::{card, copy_button, divider, meter, rich_text, setting, toggle};
use super::App;
use crate::config::{CodecPreference, ConnectionMode, HotspotBand};
use crate::session::Status;
use eframe::egui::{self, RichText};
use openlink_protocol::{Codec, PredictionMode, Sharpening};

const CENTER_DETAILS: &str =
    "Streamed detail at the center of view, relative to what SteamVR renders at its 100% (the panel \
     enlarged for the lens, as a native headset's 100% is). At 100% the center is streamed 1:1, as sharp as \
     the lens shows it; lower values stream it softer. Foveated encoding keeps the picture's size in check by \
     squeezing the edges. SteamVR's own render resolution setting supersamples on top.";
const FOVEATION_DETAILS: &str =
    "How much of each eye's width and height, around the center of the lens, is encoded at full resolution. \
     Outside it, resolution falls off smoothly to a quarter at the very edges, where the lens blurs anyway: \
     the encoder has fewer pixels to code and spends the bitrate on the center. Where the GPU supports \
     quantization maps, the encoder also gives fewer bits to a ring around the lens center. 100% turns it \
     off, which is heavy at a 100% center: 2.4x the pixels of the panel.";
const SHARPENING_DETAILS: &str =
    "Done by the headset as it draws the picture, so it costs the PC and the stream nothing. Normal is the \
     lightest. Quality is stronger and uses more of the headset's GPU; it can draw halos around text. Oculus \
     Link has the same choices.";
const REFRESH_DETAILS: &str =
    "Follows the refresh rate in SteamVR's video settings, and the other way round. Quest 3 on Horizon OS \
     v2.7 or later also runs at 144, 165 and 207 Hz, and at 240 Hz in developer mode with display scaling on. \
     The stream uses the closest rate the headset currently accepts.";
const SMOOTHING_DETAILS: &str =
    "Holds a game that cannot keep up at half the headset's refresh rate and fills in every other frame from \
     the motion in its last two. Fast objects can show small distortions around their edges. SteamVR's own \
     settings show it as not supported for this headset, so it is switched here. While it is on, choices made \
     for single games in SteamVR apply; off, it is off for every game.";
const ADB_DETAILS: &str =
    "Unticked, OpenLink connects over the USB network link only and never runs adb for the connection. \
     Leave it unticked unless the cable does not connect without it.";
const BAND_DETAILS: &str =
    "6 GHz (Wi-Fi 6E) is the quietest band, but needs a 6E card in the PC and a Quest 3 or 3S, and reaches \
     less far through walls. If the card is also connected to a router, it may only host on the router's band.";

/// What the audio meters show: peaks that fall back slowly, like a hardware meter, so a short
/// sound stays visible.
#[derive(Default)]
pub struct Meters {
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

fn codec_label(c: CodecPreference) -> &'static str {
    match c {
        CodecPreference::Auto => "Auto (best available)",
        CodecPreference::Fixed(Codec::Av1) => "AV1",
        CodecPreference::Fixed(Codec::H265) => "HEVC (H.265)",
        CodecPreference::Fixed(Codec::H264) => "H.264",
    }
}

fn sharpening_label(s: Sharpening) -> &'static str {
    match s {
        Sharpening::Off => "Off",
        Sharpening::Normal => "Normal",
        Sharpening::Quality => "Quality",
    }
}

/// One of several exclusive choices, with a line about it below.
fn choice<T: PartialEq>(ui: &mut egui::Ui, current: &mut T, value: T, name: &str, help: &str) {
    ui.radio_value(current, value, name);
    indented(ui, |ui| help_line(ui, help));
    ui.add_space(4.0);
}

/// Lines `body` up with the text of the radio button or checkbox above it.
fn indented(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    let left = (ui.spacing().icon_width + ui.spacing().icon_spacing) as i8;
    egui::Frame::new().inner_margin(egui::Margin { left, ..Default::default() }).show(ui, body);
}

fn help_line(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).small().weak()).wrap());
}

impl App {
    pub(super) fn video_page(&mut self, ui: &mut egui::Ui, st: &Status) {
        let headset = st.headset.as_ref().map(|h| &h.info);
        card(ui, |ui| {
            self.refresh_rate(ui, headset);
            divider(ui);
            self.motion_smoothing(ui);
            divider(ui);
            let d = &mut self.draft;
            let mut help = String::from("How sharp the middle of the picture is.");
            let mut details = String::from(CENTER_DETAILS);
            if let Some(info) = headset {
                let size = info.stream_size(d.center_resolution_percent, d.foveation_band_percent);
                let (w, h) = size.eye;
                help += &format!(" Now {w} × {h} per eye.");
                if size.center_percent < d.center_resolution_percent {
                    help += &format!(
                        " Limited to {}%, the most the headset can decode; lower foveated encoding to go higher.",
                        size.center_percent
                    );
                }
                let (w, h) = info.render_size();
                details += &format!(" SteamVR's 100% for this headset is {w} × {h} per eye.");
            }
            setting(ui, "Center resolution", &help, &details, |ui| {
                ui.add(egui::Slider::new(&mut d.center_resolution_percent, 50..=150).step_by(5.0).suffix("%"));
            });
            divider(ui);
            let mut help = String::from("How much is sent at full detail; the edges get less. Lower is faster.");
            if let Some(info) = headset {
                let size = info.stream_size(d.center_resolution_percent, d.foveation_band_percent);
                if size.foveation.is_some() {
                    let ((w, h), full) = (size.coded_eye_size(), size.eye);
                    let pct = 100.0 * (w * h) as f32 / (full.0 * full.1) as f32;
                    help += &format!(" Now {w} × {h} per eye, {pct:.0}% of the pixels.");
                }
            }
            setting(ui, "Foveated encoding", &help, FOVEATION_DETAILS, |ui| {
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
                );
            });
            divider(ui);
            setting(ui, "Sharpening", "Makes edges and text crisper.", SHARPENING_DETAILS, |ui| {
                egui::ComboBox::from_id_salt("sharpening").selected_text(sharpening_label(d.sharpening)).show_ui(ui, |ui| {
                    for s in [Sharpening::Off, Sharpening::Normal, Sharpening::Quality] {
                        ui.selectable_value(&mut d.sharpening, s, sharpening_label(s));
                    }
                });
            });
        });

        let d = &mut self.draft;
        card(ui, |ui| {
            let (name, help) = if d.adaptive_bitrate {
                ("Maximum bitrate", "Higher looks better but needs a better connection.")
            } else {
                ("Bitrate", "Always used, whatever the connection does.")
            };
            setting(ui, name, help, "150 to 200 Mbps is a good start on Wi-Fi.", |ui| {
                ui.add(egui::Slider::new(&mut d.bitrate_mbps, 20..=1000).suffix(" Mbps").logarithmic(true));
            });
            divider(ui);
            setting(
                ui,
                "Adaptive bitrate",
                "Lowers the bitrate while the connection struggles.",
                "Lowers the bitrate while the network loses or delays video, and raises it again, up to the \
                 bitrate above, once it is clean.",
                |ui| {
                    toggle(ui, &mut d.adaptive_bitrate);
                },
            );
            divider(ui);
            setting(
                ui,
                "Error correction",
                "Repairs lost packets instead of freezing.",
                "Sends parity with every frame (5% on a clean network, up to 40% while it loses packets), so \
                 the headset rebuilds lost packets instead of freezing until the next keyframe.",
                |ui| {
                    toggle(ui, &mut d.error_correction);
                },
            );
            divider(ui);
            setting(ui, "Codec", "", "OpenLink only encodes HEVC for now.", |ui| {
                egui::ComboBox::from_id_salt("codec").width(180.0).selected_text(codec_label(d.codec)).show_ui(ui, |ui| {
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
                        ui.add_enabled_ui(encodable, |ui| ui.selectable_value(&mut d.codec, c, codec_label(c)))
                            .response
                            .on_disabled_hover_text("Not supported yet: OpenLink only encodes HEVC.");
                    }
                });
            });
        });
    }

    /// The refresh rate is saved as soon as it is picked, here or in SteamVR, so the draft always
    /// shows the saved one ([`App::sync_draft`]).
    fn refresh_rate(&mut self, ui: &mut egui::Ui, headset: Option<&openlink_protocol::HeadsetInfo>) {
        let mut picked = self.draft.refresh_rate;
        // The session streams at the closest rate the headset's runtime lists; say so when that is
        // not the one picked (e.g. 240 Hz outside developer mode).
        let closest = headset
            .and_then(|h| {
                h.refresh_rates.iter().copied().min_by(|a, b| (a - picked).abs().total_cmp(&(b - picked).abs()))
            })
            .filter(|hz| (hz - picked).abs() > 0.5);
        let help = match closest {
            Some(hz) => format!("The headset does not offer this rate now, so it streams at {hz} Hz."),
            None => "Applies right away.".into(),
        };
        setting(ui, "Refresh rate", &help, REFRESH_DETAILS, |ui| {
            let high = headset.map_or(&[][..], |h| h.high_refresh_rates());
            egui::ComboBox::from_id_salt("hz").selected_text(format!("{picked} Hz")).show_ui(ui, |ui| {
                for &hz in [72.0, 80.0, 90.0, 120.0].iter().chain(high) {
                    ui.selectable_value(&mut picked, hz, format!("{hz} Hz"));
                }
            });
        });
        if picked != self.draft.refresh_rate {
            self.draft.refresh_rate = picked;
            self.save_now(|s| s.refresh_rate = picked);
        }
    }

    /// Saved at once, like the refresh rate, so its effect on a running game can be compared.
    fn motion_smoothing(&mut self, ui: &mut egui::Ui) {
        let help = "Fills in frames when a game is too slow. Applies right away.";
        let mut on = self.draft.motion_smoothing;
        setting(ui, "Motion smoothing", help, SMOOTHING_DETAILS, |ui| {
            toggle(ui, &mut on);
        });
        if on != self.draft.motion_smoothing {
            self.draft.motion_smoothing = on;
            self.save_now(|s| s.motion_smoothing = on);
        }
    }

    /// How controllers are predicted. Saved at once: the way to choose is to try both in a game.
    pub(super) fn tracking_page(&mut self, ui: &mut egui::Ui) {
        let mut picked = self.draft.prediction;
        card(ui, |ui| {
            ui.label("Controller prediction");
            help_line(
                ui,
                "The picture takes a moment to reach your eyes, so controllers are shown where they are about to \
                 be. Applies right away.",
            );
            ui.add_space(6.0);
            choice(
                ui,
                &mut picked,
                PredictionMode::OculusLink,
                "Oculus Link",
                "A 1 to 1 replica of Oculus Link's predictions. Better for Beat Saber and low latency predictions.",
            );
            choice(
                ui,
                &mut picked,
                PredictionMode::Precise,
                "Precise",
                "More accurate and less prone to overshooting: controllers stop where your hands stop, but follow \
                 fast swings a little later.",
            );
        });
        if picked != self.draft.prediction {
            self.draft.prediction = picked;
            self.save_now(|s| s.prediction = picked);
        }
    }

    pub(super) fn audio_page(&mut self, ui: &mut egui::Ui, st: &Status) {
        self.meters.update(st.audio.levels.take());
        super::pages::microphone_format_notice(ui, st);
        let d = &mut self.draft;
        card(ui, |ui| {
            setting(ui, "Headset speakers", "Hear the PC's sound in the headset.", crate::audio::SPEAKERS_HINT, |ui| {
                toggle(ui, &mut d.speakers);
                meter(ui, self.meters.speakers, st.audio.speakers).on_hover_text("Sound being sent to the headset");
            });
            divider(ui);
            setting(ui, "Headset microphone", "Talk through the headset's microphone.", crate::audio::MICROPHONE_HINT, |ui| {
                toggle(ui, &mut d.microphone);
                meter(ui, self.meters.microphone, st.audio.microphone)
                    .on_hover_text("Sound arriving from the headset's microphone");
            });
            #[cfg(windows)]
            {
                divider(ui);
                setting(
                    ui,
                    "Microphone output device",
                    "Leave empty unless you use a virtual audio cable.",
                    "Empty means Steam Streaming Microphone. Otherwise an output device, by (part of) its \
                     name, such as a virtual audio cable's (VB-CABLE's \"CABLE Input\"); applications then \
                     record from the cable's other end. A name that matches no device falls back to Steam \
                     Streaming Microphone.",
                    |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut d.microphone_device)
                                .desired_width(220.0)
                                .hint_text("Steam Streaming Microphone"),
                        );
                    },
                );
            }
        });
        #[cfg(windows)]
        ui.weak("The Setup page shows whether the audio devices are installed.");
    }

    pub(super) fn connection_page(&mut self, ui: &mut egui::Ui, st: &Status) {
        card(ui, |ui| {
            let d = &mut self.draft;
            choice(
                ui,
                &mut d.connection,
                ConnectionMode::Usb,
                "USB cable",
                "The headset streams over its cable only, and asks once for permission.",
            );
            indented(ui, |ui| {
                ui.add_enabled_ui(d.connection == ConnectionMode::Usb, |ui| {
                    ui.checkbox(&mut d.usb_adb, "ADB fallback").on_hover_text(ADB_DETAILS);
                    indented(ui, |ui| {
                        help_line(
                            ui,
                            "Also connects through ADB when the USB network link does not come up. Needs \
                             developer mode on the headset and adb on this PC.",
                        );
                    });
                });
            });
            ui.add_space(4.0);
            choice(
                ui,
                &mut d.connection,
                ConnectionMode::WiFi,
                "Wi-Fi",
                "PC and headset are on the same network. Works best with the PC wired to the router.",
            );
            if crate::hotspot::SUPPORTED {
                choice(
                    ui,
                    &mut d.connection,
                    ConnectionMode::Hotspot,
                    "PC hotspot",
                    "No router needed: the PC makes its own Wi-Fi network for the headset while OpenLink runs.",
                );
            }
        });
        if self.draft.connection == ConnectionMode::Hotspot {
            self.hotspot(ui, &st.hotspot);
        }
    }

    /// Hotspot mode's settings, and what to do on the headset.
    fn hotspot(&mut self, ui: &mut egui::Ui, hotspot: &crate::hotspot::HotspotStatus) {
        let mut new_password = false;
        let d = &mut self.draft;
        card(ui, |ui| {
            rich_text(
                ui,
                "On the headset, once: open Settings > Wi-Fi, choose the network below and type its password. \
                 Then start OpenLink there as usual.",
            );
            divider(ui);
            setting(ui, "Network", "", "", |ui| {
                copy_button(ui, "Copy", crate::hotspot::SSID);
                ui.label(RichText::new(crate::hotspot::SSID).monospace().size(15.0));
            });
            setting(ui, "Password", "", "", |ui| {
                new_password = ui
                    .small_button("New")
                    .on_hover_text("Makes a new password, saved at once. The headset then has to join again with it.")
                    .clicked();
                copy_button(ui, "Copy", &d.hotspot_password);
                ui.label(RichText::new(&d.hotspot_password).monospace().size(15.0));
            });
            divider(ui);
            setting(ui, "Band", "5 GHz works with every Quest.", BAND_DETAILS, |ui| {
                // Laid out from the right, so the last one comes first.
                for band in [HotspotBand::SixGHz, HotspotBand::FiveGHz] {
                    let supported = crate::hotspot::band_supported(band);
                    ui.add_enabled_ui(supported, |ui| ui.radio_value(&mut d.hotspot_band, band, band.label()))
                        .response
                        .on_disabled_hover_text("NetworkManager cannot host a 6 GHz hotspot.");
                }
            });
            divider(ui);
            let selected = hotspot
                .adapters
                .iter()
                .find(|a| a.id == d.hotspot_adapter)
                .or(if d.hotspot_adapter.is_empty() { hotspot.adapters.first() } else { None })
                .map_or_else(
                    || {
                        if hotspot.adapters.is_empty() { "No wireless card found" } else { "Not found (uses the first)" }
                            .to_string()
                    },
                    |a| a.name.clone(),
                );
            setting(ui, "Wireless card", "", "", |ui| {
                egui::ComboBox::from_id_salt("hotspot_adapter").selected_text(selected).width(240.0).truncate().show_ui(
                    ui,
                    |ui| {
                        for a in &hotspot.adapters {
                            ui.selectable_value(&mut d.hotspot_adapter, a.id.clone(), &a.name);
                        }
                    },
                );
            });
        });
        if new_password {
            let password = crate::config::new_hotspot_password();
            self.draft.hotspot_password = password.clone();
            self.save_now(|s| s.hotspot_password = password);
        }
    }
}
