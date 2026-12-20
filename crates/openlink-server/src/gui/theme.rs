//! The window's look: colour themes, fonts and spacing.

use crate::config::Theme;
use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};

pub const GREEN: Color32 = Color32::from_rgb(0x3f, 0xb9, 0x50);
pub const YELLOW: Color32 = Color32::from_rgb(0xe3, 0xb3, 0x41);
pub const RED: Color32 = Color32::from_rgb(0xe5, 0x48, 0x4d);

/// The font family of titles ([`strong`]).
const STRONG: &str = "strong";

/// Sets fonts, text sizes and spacing. Once, at start; colours follow in [`apply`].
pub fn setup(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let defaults = fonts.families[&FontFamily::Proportional].clone();
    let mut strong = defaults.clone();
    // Windows: its own interface font, which is always there. egui's stays behind it for the
    // characters it lacks, and is what other systems use.
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("SystemRoot").map(|r| std::path::PathBuf::from(r).join("Fonts")) {
        let mut load = |name: &str, file: &str, family: &mut Vec<String>| {
            if let Ok(data) = std::fs::read(dir.join(file)) {
                fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
                family.insert(0, name.into());
            }
        };
        let mut body = defaults;
        load("segoe", "segoeui.ttf", &mut body);
        load("segoe-semibold", "seguisb.ttf", &mut strong);
        fonts.families.insert(FontFamily::Proportional, body);
    }
    fonts.families.insert(FontFamily::Name(STRONG.into()), std::mem::take(&mut strong));
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::new(18.0, FontFamily::Name(STRONG.into()))),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.slider_width = 180.0;
        s.spacing.tooltip_width = 420.0;
    });
}

/// Text in the semibold title font.
pub fn strong(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).font(FontId::new(size, FontFamily::Name(STRONG.into())))
}

/// `fg` on `bg` in black or white, whichever reads better: the pride themes' accents range from
/// yellow to navy.
pub fn text_on(bg: Color32) -> Color32 {
    let luma = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if luma > 150.0 {
        Color32::from_rgb(20, 20, 24)
    } else {
        Color32::WHITE
    }
}

/// The colour of things that are fine: green, or the flag's, fading through its stripes.
pub fn ok_color(ui: &egui::Ui) -> Color32 {
    let theme = ui.ctx().data(|d| d.get_temp::<Theme>(egui::Id::unique("openlink_theme"))).unwrap_or_default();
    match flag_colors(theme) {
        Some(flag) => flag_color(flag, ui.input(|i| i.time)),
        None => GREEN,
    }
}

/// One colour of `colors`, faded from one to the next over `time` seconds (8 s per cycle).
fn flag_color(colors: &[Color32], time: f64) -> Color32 {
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
pub fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t) as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// Applies the chosen theme to the whole window (and the statistics window it opens).
pub fn apply(ctx: &egui::Context, theme: Theme) {
    let mut v = match theme {
        Theme::Dark => dark_visuals(),
        Theme::Light => light_visuals(),
        _ => flag_visuals(flag_colors(theme).unwrap_or(&TRANS)),
    };
    let round = CornerRadius::same(6);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = round;
        w.expansion = 0.0;
    }
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_corner_radius = CornerRadius::same(10);
    v.slider_trailing_fill = true;
    ctx.set_visuals(v);
    // The status dots read this to know whether to cycle the flag colours.
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("openlink_theme"), theme));
}

fn dark_visuals() -> egui::Visuals {
    let rgb = Color32::from_rgb;
    let mut v = egui::Visuals::dark();
    let text = rgb(0xe6, 0xe8, 0xec);
    v.panel_fill = rgb(0x16, 0x18, 0x1c);
    v.window_fill = rgb(0x1e, 0x21, 0x26);
    v.faint_bg_color = rgb(0x1e, 0x21, 0x26);
    v.extreme_bg_color = rgb(0x10, 0x12, 0x15);
    v.weak_text_color = Some(rgb(0x9a, 0xa1, 0xac));
    v.selection.bg_fill = rgb(0x3b, 0x6f, 0xe0);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = rgb(0x7a, 0xa5, 0xff);
    widget_colors(&mut v, [rgb(0x2e, 0x32, 0x39), rgb(0x2c, 0x30, 0x37), rgb(0x38, 0x3d, 0x46), rgb(0x43, 0x49, 0x54)], text);
    v
}

fn light_visuals() -> egui::Visuals {
    let rgb = Color32::from_rgb;
    let mut v = egui::Visuals::light();
    let text = rgb(0x1d, 0x21, 0x28);
    v.panel_fill = rgb(0xf4, 0xf5, 0xf7);
    v.window_fill = Color32::WHITE;
    v.faint_bg_color = Color32::WHITE;
    v.extreme_bg_color = rgb(0xe9, 0xeb, 0xef);
    v.weak_text_color = Some(rgb(0x5d, 0x65, 0x72));
    v.selection.bg_fill = rgb(0x2f, 0x62, 0xd6);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = rgb(0x2f, 0x62, 0xd6);
    widget_colors(&mut v, [rgb(0xdc, 0xdf, 0xe5), rgb(0xe6, 0xe8, 0xed), rgb(0xd9, 0xdd, 0xe4), rgb(0xcb, 0xd0, 0xd9)], text);
    v
}

/// The controls' colours: `[lines, idle, hovered, pressed]`.
fn widget_colors(v: &mut egui::Visuals, [line, idle, hovered, pressed]: [Color32; 4], text: Color32) {
    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, line);
    w.noninteractive.fg_stroke = Stroke::new(1.0, text);
    for (w, fill) in [(&mut w.inactive, idle), (&mut w.hovered, hovered), (&mut w.active, pressed), (&mut w.open, hovered)] {
        // Radio buttons, switches and slider rails: they need to stand out more than buttons do.
        w.bg_fill = blend(fill, text, 0.15);
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::NONE;
        w.fg_stroke = Stroke::new(1.0, text);
    }
}

const TRANS: [Color32; 5] = [
    Color32::from_rgb(91, 206, 250),
    Color32::from_rgb(245, 169, 184),
    Color32::WHITE,
    Color32::from_rgb(245, 169, 184),
    Color32::from_rgb(91, 206, 250),
];
const LESBIAN: [Color32; 5] = [
    Color32::from_rgb(214, 41, 0),
    Color32::from_rgb(255, 154, 86),
    Color32::WHITE,
    Color32::from_rgb(212, 97, 166),
    Color32::from_rgb(165, 0, 98),
];
const GAY: [Color32; 6] = [
    Color32::from_rgb(228, 3, 3),
    Color32::from_rgb(255, 140, 0),
    Color32::from_rgb(255, 237, 0),
    Color32::from_rgb(0, 128, 38),
    Color32::from_rgb(36, 64, 142),
    Color32::from_rgb(115, 41, 130),
];
const BISEXUAL: [Color32; 3] = [
    Color32::from_rgb(214, 2, 112),
    Color32::from_rgb(155, 79, 150),
    Color32::from_rgb(0, 56, 168),
];
const PANSEXUAL: [Color32; 3] = [
    Color32::from_rgb(255, 33, 140),
    Color32::from_rgb(255, 216, 0),
    Color32::from_rgb(33, 177, 255),
];
const ASEXUAL: [Color32; 4] = [
    Color32::BLACK,
    Color32::from_rgb(163, 163, 163),
    Color32::WHITE,
    Color32::from_rgb(128, 0, 128),
];
const AROMANTIC: [Color32; 5] = [
    Color32::from_rgb(61, 165, 66),
    Color32::from_rgb(167, 211, 121),
    Color32::WHITE,
    Color32::from_rgb(169, 169, 169),
    Color32::BLACK,
];
const NONBINARY: [Color32; 4] = [
    Color32::from_rgb(255, 244, 48),
    Color32::WHITE,
    Color32::from_rgb(156, 89, 209),
    Color32::BLACK,
];
const GENDERFLUID: [Color32; 5] = [
    Color32::from_rgb(255, 117, 162),
    Color32::WHITE,
    Color32::from_rgb(190, 24, 214),
    Color32::BLACK,
    Color32::from_rgb(51, 62, 189),
];
const INTERSEX: [Color32; 3] = [
    Color32::from_rgb(255, 216, 0),
    Color32::from_rgb(122, 2, 170),
    Color32::from_rgb(255, 216, 0),
];
const GENDERQUEER: [Color32; 3] = [
    Color32::from_rgb(181, 126, 220),
    Color32::WHITE,
    Color32::from_rgb(74, 129, 35),
];
/// Hyfetch's `femboy` preset, as it prints it.
const FEMBOY: [Color32; 4] = [
    Color32::from_rgb(221, 117, 178),
    Color32::from_rgb(228, 175, 205),
    Color32::from_rgb(254, 254, 254),
    Color32::from_rgb(87, 206, 248),
];

/// The flag's stripes for a pride theme, `None` for the plain ones.
fn flag_colors(theme: Theme) -> Option<&'static [Color32]> {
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
fn flag_visuals(colors: &[Color32]) -> egui::Visuals {
    // Skipping black stripes: buttons in that colour would vanish into the dark window.
    let accent = colors.iter().copied().find(|c| c.intensity() > 0.1).unwrap_or(Color32::LIGHT_BLUE);
    let accent2 = colors.get(colors.len() / 2).copied().unwrap_or(accent);
    let base = Color32::from_rgb(18, 16, 24);
    let panel = Color32::from_rgb(22, 20, 29);
    let text = Color32::from_rgb(237, 234, 242);

    let mut v = egui::Visuals::dark();
    v.panel_fill = panel;
    v.window_fill = blend(base, accent, 0.06);
    v.extreme_bg_color = blend(base, accent, 0.10);
    v.faint_bg_color = blend(panel, accent2, 0.07);
    v.weak_text_color = Some(blend(text, panel, 0.35));
    v.selection.bg_fill = blend(base, accent, 0.65);
    v.selection.stroke = Stroke::new(1.0, text_on(v.selection.bg_fill));
    v.hyperlink_color = blend(accent2, Color32::WHITE, 0.25);
    widget_colors(
        &mut v,
        [blend(panel, accent, 0.16), blend(panel, accent, 0.18), blend(panel, accent2, 0.32), blend(panel, accent, 0.55)],
        text,
    );
    v
}
