//! The statistics window: every stage of the stream from the game to the headset's display,
//! laid out in the order a frame goes through them, with what looks wrong called out at the
//! top, graphs of the last two minutes, and the app's log.

use crate::logbuf;
use crate::session::{Status, UsbLink};
use crate::stats::{Row, Stats, HISTORY_SECONDS};
use eframe::egui::{self, Color32, RichText};

const GREEN: Color32 = Color32::from_rgb(0x3f, 0xb9, 0x50);
const YELLOW: Color32 = Color32::from_rgb(0xe3, 0xb3, 0x41);
const RED: Color32 = Color32::from_rgb(0xe5, 0x48, 0x4d);
/// Stage colours of the latency bar, in the order a frame passes them.
const STAGE_COLORS: [Color32; 6] = [
    Color32::from_rgb(0x8e, 0x6c, 0xd8), // game
    Color32::from_rgb(0x4c, 0x8b, 0xf5), // encode
    Color32::from_rgb(0x2b, 0xb3, 0xc0), // network
    Color32::from_rgb(0xe3, 0xb3, 0x41), // decoder queue
    Color32::from_rgb(0xe0, 0x7a, 0x3a), // decode
    Color32::from_rgb(0x3f, 0xb9, 0x50), // display
];

#[derive(Default)]
pub struct StatsWindow {
    pub open: bool,
    log: LogView,
}

struct LogView {
    level: log::LevelFilter,
    search: String,
    /// Lines shown last time, refreshed only when new ones arrive.
    cache: Vec<logbuf::Line>,
    seen: u64,
}

impl Default for LogView {
    fn default() -> Self {
        Self { level: log::LevelFilter::Info, search: String::new(), cache: Vec::new(), seen: u64::MAX }
    }
}

/// A snapshot of everything the window shows, taken once per repaint.
struct View<'a> {
    st: &'a Status,
    stats: &'a Stats,
    /// The stream's frame time, from its refresh rate.
    budget_ms: Option<f32>,
    refresh: Option<f32>,
}

impl StatsWindow {
    /// Shows the window (a window of its own) while it is open.
    pub fn show(&mut self, ctx: &egui::Context, status: &Status) {
        if !self.open {
            return;
        }
        let builder = egui::ViewportBuilder::default()
            .with_title("OpenLink statistics")
            .with_inner_size([760.0, 860.0]);
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("openlink-statistics"), builder, |ui, _| {
            if ui.ctx().input(|i| i.viewport().close_requested()) {
                self.open = false;
            }
            egui::CentralPanel::default().show(ui, |ui| self.ui(ui, status));
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui, status: &Status) {
        let refresh = status.headset.as_ref().map(|h| h.stream.refresh_rate);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            {
                // Held only while drawing these: the threads that measure update it.
                let stats = status.stats.lock().unwrap();
                let v = View { st: status, stats: &stats, budget_ms: refresh.map(|r| 1000.0 / r), refresh };
                diagnosis(ui, &v);
                ui.add_space(8.0);
                section(ui, "Latency", true, |ui| latency(ui, &v));
                section(ui, "Connection", true, |ui| connection(ui, &v));
                section(ui, "Game and SteamVR", true, |ui| game(ui, &v));
                section(ui, "Encoder", true, |ui| encoder(ui, &v));
                section(ui, "Network and headset", true, |ui| headset(ui, &v));
                section(ui, "Last two minutes", true, |ui| graphs(ui, &v));
            }
            section(ui, "Log", true, |ui| self.log.ui(ui));
        });
    }
}

fn section(ui: &mut egui::Ui, title: &str, open: bool, body: impl FnOnce(&mut egui::Ui)) {
    egui::CollapsingHeader::new(RichText::new(title).heading()).default_open(open).show(ui, body);
    ui.add_space(4.0);
}

fn grid(ui: &mut egui::Ui, id: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id).num_columns(2).spacing([24.0, 4.0]).striped(true).show(ui, body);
}

fn row(ui: &mut egui::Ui, label: &str, hint: &str, value: impl Into<egui::WidgetText>) {
    let r = ui.label(label);
    if !hint.is_empty() {
        r.on_hover_text(hint);
    }
    ui.label(value);
    ui.end_row();
}

/// Green within `warn`, yellow up to `bad`, red past it (for figures where more is worse).
fn graded(value: f32, warn: f32, bad: f32, text: String) -> RichText {
    let color = if value > bad {
        RED
    } else if value > warn {
        YELLOW
    } else {
        GREEN
    };
    RichText::new(text).color(color)
}

#[derive(Clone, Copy)]
pub enum Marker {
    Circle,
    Triangle,
    Square,
}

/// A small coloured mark, drawn rather than written: egui's bundled fonts have no ●, ▲ or ■.
pub fn marker(ui: &mut egui::Ui, shape: Marker, color: Color32) {
    let size = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size * 0.8, size), egui::Sense::hover());
    let c = rect.center();
    let r = size * 0.3;
    let painter = ui.painter();
    match shape {
        Marker::Circle => {
            painter.circle_filled(c, r, color);
        }
        Marker::Square => {
            painter.rect_filled(egui::Rect::from_center_size(c, egui::vec2(2.0 * r, 2.0 * r)), 1.0, color);
        }
        Marker::Triangle => {
            let points = vec![c + egui::vec2(0.0, -r * 1.1), c + egui::vec2(r * 1.1, r * 0.8), c + egui::vec2(-r * 1.1, r * 0.8)];
            painter.add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
        }
    }
}

/// Whether a game submits frames: without one, SteamVR's timing has no game work in it.
fn game_running(g: &openlink_protocol::GameTiming) -> bool {
    g.game_gpu_ms > 0.0 || g.game_frame_interval_ms > 0.0
}

fn waiting(ui: &mut egui::Ui, text: &str) {
    ui.weak(text);
}

// ------------------------------------------------------------------------------------------------
// What looks wrong
// ------------------------------------------------------------------------------------------------

enum Severity {
    Ok,
    Warn,
    Bad,
}

/// One line per stage that does not keep up, worst first, or a line saying all is well.
fn diagnosis(ui: &mut egui::Ui, v: &View) {
    let mut findings: Vec<(Severity, String)> = Vec::new();
    let driver = v.stats.driver();
    let encoder = v.stats.encoder();
    if !v.st.driver_connected {
        findings.push((Severity::Warn, "SteamVR is not running (or the OpenLink driver is not installed).".into()));
    }
    if v.st.headset.is_none() {
        findings.push((Severity::Warn, "No headset connected.".into()));
    }
    if let (Some(budget), Some(refresh)) = (v.budget_ms, v.refresh) {
        // Nothing to judge while SteamVR is not producing frames.
        if driver.is_some_and(|d| d.presents_per_s < refresh * 0.5) || (v.st.driver_connected && encoder.is_none()) {
            findings.push((
                Severity::Warn,
                format!(
                    "SteamVR presents only {:.0} frames a second, so little or nothing is streamed: SteamVR is idle, starting, or the headset is not being worn.",
                    driver.map_or(0.0, |d| d.presents_per_s)
                ),
            ));
        }
        if let Some(d) = driver {
            if let Some(g) = d.game.filter(game_running) {
                if g.game_gpu_ms > budget * 0.95 {
                    findings.push((
                        Severity::Bad,
                        format!(
                            "The game's GPU time ({:.1} ms) does not fit the {:.1} ms a frame has at {refresh} Hz: lower the game's settings, SteamVR's render resolution or the refresh rate.",
                            g.game_gpu_ms, budget
                        ),
                    ));
                } else if g.game_frame_interval_ms > budget * 1.1 && d.throttle == 0 {
                    findings.push((
                        Severity::Bad,
                        format!(
                            "The game takes {:.1} ms between frames ({:.1} ms budget) while its GPU time is fine: the game is CPU bound.",
                            g.game_frame_interval_ms, budget
                        ),
                    ));
                }
            }
            if d.new_frames_per_s > 0.0 && d.new_frames_per_s < refresh * 0.9 && d.throttle == 0 {
                findings.push((
                    Severity::Warn,
                    format!(
                        "The game delivers {:.0} new frames a second at {refresh} Hz; SteamVR repeats the last one {:.0} times a second.",
                        d.new_frames_per_s, d.repeated_frames_per_s
                    ),
                ));
            }
            if d.starved_per_s > 1.0 {
                findings.push((
                    Severity::Warn,
                    format!("SteamVR found all its textures still held by the encoder {:.0} times a second.", d.starved_per_s),
                ));
            }
        }
        if let Some(e) = encoder {
            let total = e.convert_ms + e.encode_ms;
            if total > budget {
                findings.push((
                    Severity::Bad,
                    format!(
                        "The encoder needs {total:.1} ms a frame, more than the {budget:.1} ms it has: lower the center resolution, foveate more or lower the refresh rate."
                    ),
                ));
            }
            if e.mbps > e.target_mbps * 1.3 {
                findings.push((
                    Severity::Warn,
                    format!("The stream uses {:.0} Mbit/s, well over the {:.0} asked for.", e.mbps, e.target_mbps),
                ));
            }
            if e.target_mbps < e.max_mbps * 0.9 {
                findings.push((
                    Severity::Warn,
                    format!(
                        "Adaptive bitrate is holding the stream at {:.0} of {:.0} Mbit/s because the network lost or delayed video.",
                        e.target_mbps, e.max_mbps
                    ),
                ));
            }
            if e.send_errors > 0 {
                findings.push((
                    Severity::Warn,
                    format!("{} frames a second were ready before the previous one was sent: the bitrate is too high for the pacing.", e.send_errors),
                ));
            }
        }
        if let Some(h) = &v.stats.headset {
            if h.lost_per_s > 0.0 || h.dropped_per_s > 0.0 {
                findings.push((
                    Severity::Bad,
                    format!(
                        "{:.1} frames a second arrive incomplete on the headset, more than error correction rebuilds (and {:.1} more are dropped waiting for the next keyframe): the network loses packets. Lower the bitrate, move closer to the access point, or use 5/6 GHz or the USB cable.",
                        h.lost_per_s, h.dropped_per_s
                    ),
                ));
            }
            if h.overflow_per_s > 0.0 {
                findings.push((
                    Severity::Bad,
                    format!(
                        "The headset's decoder falls behind ({:.1} frames dropped a second): lower the resolution or the refresh rate.",
                        h.overflow_per_s
                    ),
                ));
            }
        }
        if let Some(l) = &v.stats.latency {
            if l.network_ms > budget.max(8.0) {
                findings.push((
                    Severity::Warn,
                    format!("Frames spend {:.1} ms on the network: Wi-Fi is slow or congested.", l.network_ms),
                ));
            }
        }
    }
    findings.sort_by_key(|(s, _)| match s {
        Severity::Bad => 0,
        Severity::Warn => 1,
        Severity::Ok => 2,
    });
    if findings.is_empty() {
        findings.push((Severity::Ok, "Every stage keeps up with the headset's display.".into()));
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        for (severity, text) in findings {
            let (color, mark) = match severity {
                Severity::Ok => (GREEN, Marker::Circle),
                Severity::Warn => (YELLOW, Marker::Triangle),
                Severity::Bad => (RED, Marker::Square),
            };
            ui.horizontal_wrapped(|ui| {
                marker(ui, mark, color);
                ui.label(text);
            });
        }
    });
}

// ------------------------------------------------------------------------------------------------
// Sections
// ------------------------------------------------------------------------------------------------

fn latency(ui: &mut egui::Ui, v: &View) {
    let game = v.stats.driver().and_then(|d| d.game).filter(game_running).map(|g| g.game_latency_ms);
    let Some(l) = v.stats.latency else {
        waiting(ui, "The headset reports latency while it shows the stream.");
        return;
    };
    let stages = [
        ("Game", game.unwrap_or(0.0), "From the game asking SteamVR for poses to its frame being ready (SteamVR's frame timing). Not part of present-to-photon, which starts when SteamVR presents the finished frame."),
        ("PC", l.pc_ms, "From SteamVR presenting the frame to it being encoded and going out: copying it into the encoder's format, encoding it, and waiting for the previous frame to finish sending."),
        ("Network", l.network_ms, "From then to the frame's last datagram arriving on the headset: pacing it onto the network, Wi-Fi or USB, and the headset's network stack. Over USB, with an AMD GPU on Windows, most of the frame goes out while it is still being encoded."),
        ("Decoder queue", l.decoder_wait_ms, "Complete on the headset, waiting for the decoder to take it."),
        ("Decode", l.decode_ms, "The headset's hardware decoder."),
        ("Display", l.display_ms, "Decoded to photons: waiting for the headset's next display refresh and showing the picture."),
    ];
    stacked_bar(ui, &stages);
    ui.add_space(4.0);
    grid(ui, "latency", |ui| {
        for (i, (name, ms, hint)) in stages.iter().enumerate() {
            if i == 0 && game.is_none() {
                continue;
            }
            let r = ui.horizontal(|ui| {
                marker(ui, Marker::Square, STAGE_COLORS[i]);
                ui.label(*name)
            });
            r.inner.on_hover_text(*hint);
            ui.label(format!("{ms:.1} ms"));
            ui.end_row();
        }
        let budget = v.budget_ms.unwrap_or(11.1);
        row(
            ui,
            "Present to photons",
            "From SteamVR presenting a frame to it lighting up the headset's display: what SteamVR predicts poses over. Median and 95th percentile over the last second.",
            graded(
                l.total_ms,
                budget * 4.0,
                budget * 6.0,
                format!("{:.1} ms median, {:.1} ms p95 ({} frames)", l.total_ms, l.total_p95_ms, l.frames),
            ),
        );
        if let Some(g) = game {
            row(
                ui,
                "Game to photons",
                "The game's own latency on top: from it asking for poses to the picture on the display.",
                format!("{:.1} ms", g + l.total_ms),
            );
        }
    });
}

/// One bar, each stage a share of it, labelled where it fits.
fn stacked_bar(ui: &mut egui::Ui, stages: &[(&str, f32, &str)]) {
    let total: f32 = stages.iter().map(|s| s.1.max(0.0)).sum();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
    if total <= 0.0 {
        return;
    }
    let mut x = rect.left();
    for (i, (name, ms, _)) in stages.iter().enumerate() {
        let w = rect.width() * ms.max(0.0) / total;
        if w <= 0.0 {
            continue;
        }
        let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height()));
        painter.rect_filled(r, 0.0, STAGE_COLORS[i]);
        let text = format!("{name} {ms:.1}");
        let galley = painter.layout_no_wrap(text, egui::FontId::proportional(11.0), Color32::BLACK);
        if galley.size().x + 6.0 < w {
            painter.galley(r.center() - galley.size() / 2.0, galley, Color32::BLACK);
        }
        x += w;
    }
}

fn connection(ui: &mut egui::Ui, v: &View) {
    let st = v.st;
    grid(ui, "connection", |ui| {
        row(ui, "SteamVR driver", "", if st.driver_connected { "connected" } else { "not running" });
        let Some(h) = &st.headset else {
            row(ui, "Headset", "", "waiting for headset");
            if let Some(usb) = &st.usb {
                row(ui, "USB", "", usb.as_str());
            }
            return;
        };
        row(ui, "Headset", "", h.info.model.as_str());
        let link = if h.addr.ip().is_loopback() {
            match st.usb_link {
                Some(UsbLink::NetworkLink) => "USB cable: USB network link (NCM, no developer mode)".to_string(),
                Some(UsbLink::Adb) => "USB cable: ADB tunnel (developer mode)".to_string(),
                None => "USB cable".to_string(),
            }
        } else {
            format!("Wi-Fi ({})", h.addr.ip())
        };
        row(ui, "Connection", "", link);
        row(
            ui,
            "Battery",
            "The headset's charge. Meta's runtime does not tell apps the controllers' charge.",
            h.battery.and_then(|b| b.hmd).map_or("–".into(), |b| {
                format!("{:.0}%{}", b.level * 100.0, if b.charging { " (charging)" } else { "" })
            }),
        );
        row(
            ui,
            "Clock sync",
            "Round trip of the clock pings: the network's latency floor in each direction is about half of it.",
            match (h.clock_offset_ns, h.min_rtt_ns) {
                (Some(_), Some(rtt)) => format!("locked, min round trip {:.2} ms", rtt as f64 * 1e-6),
                _ => "syncing…".into(),
            },
        );
        row(
            ui,
            "Tracking",
            "Head and controller samples per second, and how old the newest was when it reached the PC.",
            format!("{:.0} Hz, {:.1} ms old on arrival", h.tracking_hz, h.sample_age_ms),
        );
        let (cw, ch) = h.stream.coded_eye_size();
        row(
            ui,
            "Stream",
            "",
            format!(
                "{}×{} per eye{}, {} Hz, {:?}, {} Mbit/s asked for",
                h.stream.eye_width,
                h.stream.eye_height,
                if h.stream.foveation.is_some() { format!(" (foveated to {cw}×{ch})") } else { String::new() },
                h.stream.refresh_rate,
                h.stream.codec,
                h.stream.bitrate_bps / 1_000_000
            ),
        );
    });
}

fn game(ui: &mut egui::Ui, v: &View) {
    let Some(d) = v.stats.driver() else {
        waiting(ui, "The SteamVR driver reports while SteamVR runs.");
        return;
    };
    let budget = v.budget_ms.unwrap_or(1000.0 / d.presents_per_s.max(1.0));
    let refresh = v.refresh.unwrap_or(d.presents_per_s);
    grid(ui, "game", |ui| {
        if let Some(g) = d.game.filter(game_running) {
            row(
                ui,
                "Game GPU time",
                "The game's rendering on the GPU per frame (SteamVR's frame timing). Must fit the frame time.",
                graded(g.game_gpu_ms, budget * 0.8, budget * 0.95, format!("{:.2} ms of {:.1} ms", g.game_gpu_ms, budget)),
            );
            row(
                ui,
                "Game frame interval",
                "Time between the game's frames. Over the frame time while the GPU time fits: the game's CPU is the limit.",
                graded(g.game_frame_interval_ms, budget * 1.05, budget * 1.3, format!("{:.2} ms", g.game_frame_interval_ms)),
            );
            row(
                ui,
                "Game latency",
                "From the game asking for poses to its frame being ready.",
                format!("{:.1} ms", g.game_latency_ms),
            );
            row(
                ui,
                "SteamVR compositor",
                "SteamVR's own work per frame (overlays, the dashboard, the frame for the stream).",
                format!("{:.2} ms GPU, {:.2} ms CPU", g.compositor_gpu_ms, g.compositor_cpu_ms),
            );
            let reprojected = 100.0 * g.reprojected as f32 / g.frames.max(1) as f32;
            row(
                ui,
                "Reprojected",
                "Frames SteamVR reprojected because the game's frame was late (SteamVR's frame timing).",
                graded(reprojected, 1.0, 5.0, format!("{reprojected:.1}% of frames")),
            );
        } else if let Some(g) = d.game {
            row(ui, "Game", "", RichText::new("no game running (SteamVR's own scene)").weak());
            row(
                ui,
                "SteamVR compositor",
                "SteamVR's own work per frame (overlays, the dashboard, the frame for the stream).",
                format!("{:.2} ms GPU, {:.2} ms CPU", g.compositor_gpu_ms, g.compositor_cpu_ms),
            );
        } else {
            row(ui, "Game timing", "", RichText::new("SteamVR reports no frame timing").weak());
        }
        row(
            ui,
            "Game frames",
            "Presents whose picture was new, and those that repeated the last one because the game had no new frame yet.",
            graded(
                (refresh - d.new_frames_per_s).max(0.0),
                refresh * 0.03,
                refresh * 0.1,
                format!("{:.1} new/s, {:.1} repeated/s", d.new_frames_per_s, d.repeated_frames_per_s),
            ),
        );
        row(
            ui,
            "Compositor",
            "SteamVR's presents per second (one per vsync), and whether the driver has to hold SteamVR until vsync because it would otherwise run faster than the display.",
            format!(
                "{:.0} presents/s{}",
                d.presents_per_s,
                if d.pacing_compositor { ", held to vsync by the driver" } else { "" }
            ),
        );
        row(
            ui,
            "Frames to encoder",
            "Frames the driver handed to the encoder, and presents that found every texture still being encoded.",
            graded(d.starved_per_s, 0.5, 5.0, format!("{:.1}/s, {:.1} starved/s", d.frames_to_encoder_per_s, d.starved_per_s)),
        );
        if d.throttle > 0 {
            row(
                ui,
                "Throttling",
                "SteamVR's per-app throttling or motion smoothing: the game renders every other (or third...) vsync on purpose.",
                format!(
                    "{} frame(s) skipped per frame{}",
                    d.throttle,
                    if d.motion_smoothing { " (motion smoothing)" } else { "" }
                ),
            );
        }
    });
}

fn encoder(ui: &mut egui::Ui, v: &View) {
    grid(ui, "encoder", |ui| {
        if let Some(g) = &v.stats.gpu {
            row(
                ui,
                "GPU",
                "",
                format!(
                    "{}, {}×{} encoded{}",
                    g.name,
                    g.width,
                    g.height,
                    if g.quantization_map { ", foveated quality map" } else { "" }
                ),
            );
        }
        let Some(e) = v.stats.encoder() else {
            row(ui, "Encoder", "", RichText::new("idle (SteamVR presents nothing to encode)").weak());
            return;
        };
        let budget = v.budget_ms.unwrap_or(1000.0 / e.fps.max(1.0));
        row(ui, "Frames", "", format!("{:.1}/s", e.fps));
        row(
            ui,
            "Bitrate",
            "Measured over the last second, against what the encoder is asked for: the bitrate setting, or less while adaptive bitrate has backed off.",
            graded(
                e.mbps / e.target_mbps.max(1.0),
                1.15,
                1.3,
                format!("{:.1} Mbit/s (asked {:.0})", e.mbps, e.target_mbps),
            ),
        );
        row(
            ui,
            "Adaptive bitrate",
            "What the encoder is asked for, of the bitrate setting. It backs off while the headset reports lost or delayed video and creeps back up after a few clean seconds.",
            graded(
                1.0 - e.target_mbps / e.max_mbps.max(1.0),
                0.1,
                0.4,
                format!("{:.0} of {:.0} Mbit/s", e.target_mbps, e.max_mbps),
            ),
        );
        row(
            ui,
            "Error correction",
            "Parity sent with every frame, in percent of its packets: the headset rebuilds up to that many lost packets per block without a keyframe. It rises with the packet loss.",
            if e.fec_percent == 0 { RichText::new("off") } else { RichText::new(format!("{}% parity", e.fec_percent)) },
        );
        row(
            ui,
            "Frame size",
            "Average and largest encoded frame, and keyframes (IDRs) sent: each is several times a normal frame, sent at connection and after every loss.",
            format!("{:.0} KB average, {:.0} KB largest, {} keyframes", e.kb_per_frame, e.max_kb, e.idrs),
        );
        row(
            ui,
            "Waiting for SteamVR",
            "From SteamVR handing over a frame to the game and SteamVR finishing rendering it on the GPU. Long waits mean the GPU is busy with the game, not that the encoder is slow.",
            graded(e.wait_ms, budget * 0.3, budget * 0.6, format!("{:.2} ms, worst {:.2} ms", e.wait_ms, e.wait_max_ms)),
        );
        row(
            ui,
            "Convert",
            "Copying SteamVR's picture into the encoder's format (and foveating it). Average and worst frame.",
            graded(e.convert_ms, budget * 0.3, budget * 0.6, format!("{:.2} ms, worst {:.2} ms", e.convert_ms, e.convert_max_ms)),
        );
        row(
            ui,
            "Encode",
            "The hardware encoder. Average and worst frame. Convert and encode overlap where the encoder is pipelined, but together must fit the frame time.",
            graded(
                e.convert_ms + e.encode_ms,
                budget * 0.8,
                budget,
                format!("{:.2} ms, worst {:.2} ms", e.encode_ms, e.encode_max_ms),
            ),
        );
        row(
            ui,
            "Motion smoothing",
            "Frames synthesized from the game's last two because it had no new one (SteamVR's motion smoothing setting).",
            format!("{:.0} frames/s synthesized", e.synthesized_fps),
        );
        row(
            ui,
            "Skipped",
            "Frames SteamVR presented while the encoder was still busy (only the newest is encoded), and frames the network sender was still busy with.",
            graded(
                (e.skipped + e.send_errors) as f32,
                0.5,
                5.0,
                format!("{} skipped, {} sender busy", e.skipped, e.send_errors),
            ),
        );
    });
}

fn headset(ui: &mut egui::Ui, v: &View) {
    let Some(h) = &v.stats.headset else {
        waiting(ui, "The headset reports while it streams.");
        return;
    };
    let refresh = v.refresh.unwrap_or(90.0);
    grid(ui, "headset", |ui| {
        row(ui, "Frames received", "Frames that arrived complete on the headset.", format!("{:.1}/s", h.received_per_s));
        row(
            ui,
            "Lost on the network",
            "Frames missing datagrams, and complete frames thrown away while waiting for the keyframe that follows a loss. Any loss shows as a glitch.",
            graded(
                h.lost_per_s + h.dropped_per_s,
                0.0,
                1.0,
                format!("{:.1} incomplete/s, {:.1} dropped waiting for a keyframe/s", h.lost_per_s, h.dropped_per_s),
            ),
        );
        row(
            ui,
            "Packet loss",
            "Video packets lost on the network, and frames that lost some and were rebuilt from the error correction's parity (no glitch).",
            graded(
                h.shard_loss_percent,
                0.5,
                5.0,
                format!("{:.2}%, {:.1} frames rebuilt/s", h.shard_loss_percent, h.recovered_per_s),
            ),
        );
        row(
            ui,
            "Decoder overflow",
            "Frames dropped because the headset's decoder fell behind.",
            graded(h.overflow_per_s, 0.0, 1.0, format!("{:.1}/s", h.overflow_per_s)),
        );
        row(
            ui,
            "Keyframe requests",
            "The headset asks for a keyframe after every loss; each costs bandwidth and a glitch.",
            graded(h.idr_requests_per_s, 0.0, 1.0, format!("{:.1}/s", h.idr_requests_per_s)),
        );
        row(
            ui,
            "Frames shown",
            "New pictures that reached the headset's display. Below the refresh rate, the headset repeats (reprojects) the last one.",
            graded(
                (refresh - h.displayed_per_s).max(0.0),
                refresh * 0.03,
                refresh * 0.1,
                format!("{:.1}/s at {refresh} Hz", h.displayed_per_s),
            ),
        );
    });
}

// ------------------------------------------------------------------------------------------------
// Graphs
// ------------------------------------------------------------------------------------------------

fn graphs(ui: &mut egui::Ui, v: &View) {
    let rows = &v.stats.history.rows;
    if rows.is_empty() {
        waiting(ui, "Graphs start once a headset is connected.");
        return;
    }
    let budget = v.budget_ms;
    let refresh = v.refresh;
    // Name, unit, the row's value, the dashed reference line, colour.
    type Graph = (&'static str, &'static str, fn(&Row) -> Option<f32>, Option<f32>, Color32);
    let graphs: [Graph; 12] = [
        ("Game frames", "/s", |r| r.game_fps, refresh, STAGE_COLORS[0]),
        ("Game GPU", "ms", |r| r.game_gpu_ms, budget, STAGE_COLORS[0]),
        ("Game frame interval", "ms", |r| r.game_frame_ms, budget, STAGE_COLORS[0]),
        ("Convert + encode", "ms", |r| r.encode_ms, budget, STAGE_COLORS[1]),
        ("Bitrate", "Mbit/s", |r| r.mbps, None, STAGE_COLORS[1]),
        ("Adaptive bitrate", "Mbit/s", |r| r.target_mbps, None, STAGE_COLORS[1]),
        ("Network", "ms", |r| r.network_ms, None, STAGE_COLORS[2]),
        ("Packet loss", "%", |r| r.shard_loss_percent, None, STAGE_COLORS[2]),
        ("Lost frames", "/s", |r| r.lost_per_s, None, RED),
        ("Decode", "ms", |r| r.decode_ms, budget, STAGE_COLORS[4]),
        ("Frames shown", "/s", |r| r.displayed_fps, refresh, STAGE_COLORS[5]),
        ("Present to photons", "ms", |r| r.photon_ms, None, STAGE_COLORS[5]),
    ];
    ui.weak("Dashed: the frame time (or the refresh rate). One point per second.");
    // Room for the scroll bar on the right.
    let width = ((ui.available_width() - 32.0) / 2.0).max(160.0);
    egui::Grid::new("graphs").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        for (i, (name, unit, f, reference, color)) in graphs.iter().enumerate() {
            ui.vertical(|ui| {
                ui.set_width(width);
                let values: Vec<Option<f32>> = rows.iter().map(f).collect();
                let current = values.iter().rev().flatten().next();
                ui.horizontal(|ui| {
                    ui.label(*name);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.monospace(current.map_or("–".into(), |c| format!("{c:.1} {unit}")));
                    });
                });
                sparkline(ui, width, &values, *reference, *color);
            });
            if i % 2 == 1 {
                ui.end_row();
            }
        }
    });
}

fn sparkline(ui: &mut egui::Ui, width: f32, values: &[Option<f32>], reference: Option<f32>, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 52.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
    let max = values
        .iter()
        .flatten()
        .copied()
        .chain(reference)
        .fold(0.0f32, f32::max)
        .max(1e-3)
        * 1.15;
    let step = rect.width() / (HISTORY_SECONDS - 1) as f32;
    // The newest second at the right edge.
    let x0 = rect.right() - step * (values.len().saturating_sub(1)) as f32;
    let y = |v: f32| rect.bottom() - (v / max) * (rect.height() - 4.0) - 2.0;
    if let Some(r) = reference {
        let stroke = egui::Stroke::new(1.0, ui.visuals().weak_text_color());
        painter.extend(egui::Shape::dashed_line(&[egui::pos2(rect.left(), y(r)), egui::pos2(rect.right(), y(r))], stroke, 4.0, 4.0));
    }
    let mut run: Vec<egui::Pos2> = Vec::new();
    let flush = |run: &mut Vec<egui::Pos2>| {
        if run.len() > 1 {
            painter.add(egui::Shape::line(std::mem::take(run), egui::Stroke::new(1.5, color)));
        } else {
            run.clear();
        }
    };
    for (i, v) in values.iter().enumerate() {
        match v {
            Some(v) => run.push(egui::pos2(x0 + step * i as f32, y(*v))),
            None => flush(&mut run),
        }
    }
    flush(&mut run);
}

// ------------------------------------------------------------------------------------------------
// Log
// ------------------------------------------------------------------------------------------------

impl LogView {
    fn ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("log-level").selected_text(format!("{}", self.level)).show_ui(ui, |ui| {
                for l in [log::LevelFilter::Error, log::LevelFilter::Warn, log::LevelFilter::Info, log::LevelFilter::Debug] {
                    ui.selectable_value(&mut self.level, l, l.to_string());
                }
            });
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Filter").desired_width(200.0));
            if ui.button("Copy").on_hover_text("Copies the lines shown").clicked() {
                let text: String = self.shown().map(|l| format!("{} {:5} {}: {}\n", l.time, l.level, l.target, l.message)).collect();
                ui.ctx().copy_text(text);
            }
            if ui.button("Clear").clicked() {
                logbuf::clear();
                self.seen = u64::MAX;
            }
        });
        let added = logbuf::added();
        if added != self.seen {
            self.cache = logbuf::snapshot().0;
            self.seen = added;
        }
        let lines: Vec<&logbuf::Line> = self.shown().collect();
        let height = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both()
            .id_salt("log")
            .max_height(360.0)
            .stick_to_bottom(true)
            .auto_shrink([false, true])
            .show_rows(ui, height, lines.len(), |ui, range| {
                for l in &lines[range] {
                    let color = match l.level {
                        log::Level::Error => RED,
                        log::Level::Warn => YELLOW,
                        log::Level::Info => ui.visuals().text_color(),
                        _ => ui.visuals().weak_text_color(),
                    };
                    let text = format!("{} {:5} {}: {}", l.time, l.level, l.target, l.message);
                    ui.add(egui::Label::new(RichText::new(text).monospace().color(color)).extend());
                }
            });
    }

    fn shown(&self) -> impl Iterator<Item = &logbuf::Line> {
        let search = self.search.to_lowercase();
        self.cache.iter().filter(move |l| {
            l.level <= self.level
                && (search.is_empty()
                    || l.message.to_lowercase().contains(&search)
                    || l.target.to_lowercase().contains(&search))
        })
    }
}
