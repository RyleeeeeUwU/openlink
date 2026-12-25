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

/// The colour of status dots that are off. Grey in the pride themes too: their secondary text has
/// a flag's colour, in which a dot would look like [`ok_color`].
pub fn off_color(ui: &egui::Ui) -> Color32 {
    let theme = ui.ctx().data(|d| d.get_temp::<Theme>(egui::Id::unique("openlink_theme"))).unwrap_or_default();
    match flag_colors(theme) {
        Some(_) => Color32::from_rgb(150, 148, 156),
        None => ui.visuals().weak_text_color(),
    }
}

/// The colour of things that are fine: green, or the flag's, fading through its stripes.
pub fn ok_color(ui: &egui::Ui) -> Color32 {
    let theme = ui.ctx().data(|d| d.get_temp::<Theme>(egui::Id::unique("openlink_theme"))).unwrap_or_default();
    match flag_colors(theme) {
        Some(flag) => {
            // Without the black stripes, in which the dot would vanish into the dark window.
            let visible: Vec<Color32> = flag.iter().copied().filter(|c| *c != Color32::BLACK).collect();
            flag_color(&visible, ui.input(|i| i.time))
        }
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
        _ => flag_visuals(flag_palette(theme)),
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

/// Which of a flag's colours goes where in the window.
struct FlagPalette {
    /// Tints the page's background.
    page: Color32,
    /// Darkened into the navigation, cards and buttons. Pale stripes turn brown or grey when
    /// darkened, so where the flag has only those this is a stronger shade of one.
    surface: Color32,
    /// The selected page, main buttons and switches, at full strength.
    selection: Color32,
    /// Lines, links and secondary text. A lighter shade where the flag's own is hard to read.
    light: Color32,
}

/// Chosen by hand for each flag: picking stripes by position gave white or black accents, which
/// left several themes grey.
fn flag_palette(theme: Theme) -> FlagPalette {
    let rgb = Color32::from_rgb;
    let palette = |page, surface, selection, light| FlagPalette { page, surface, selection, light };
    match theme {
        Theme::Dark | Theme::Light | Theme::Transgender => palette(TRANS[0], rgb(240, 90, 150), TRANS[0], TRANS[1]),
        Theme::Lesbian => palette(LESBIAN[4], rgb(225, 60, 20), LESBIAN[1], rgb(240, 150, 205)),
        Theme::Gay => palette(rgb(40, 90, 220), rgb(170, 60, 190), GAY[0], GAY[1]),
        Theme::Bisexual => palette(rgb(0, 70, 210), rgb(170, 70, 165), BISEXUAL[0], rgb(240, 120, 185)),
        Theme::Pansexual => palette(PANSEXUAL[2], PANSEXUAL[0], PANSEXUAL[1], rgb(110, 205, 255)),
        Theme::Asexual => palette(rgb(150, 0, 150), ASEXUAL[1], ASEXUAL[3], rgb(215, 140, 215)),
        Theme::Aromantic => palette(AROMANTIC[3], AROMANTIC[0], AROMANTIC[1], AROMANTIC[1]),
        Theme::Nonbinary => palette(Color32::BLACK, NONBINARY[2], NONBINARY[0], rgb(205, 160, 240)),
        Theme::Genderfluid => palette(rgb(60, 75, 230), GENDERFLUID[2], GENDERFLUID[0], GENDERFLUID[0]),
        Theme::Intersex => palette(INTERSEX[1], rgb(150, 20, 205), INTERSEX[0], INTERSEX[0]),
        Theme::Genderqueer => palette(rgb(90, 160, 40), rgb(150, 80, 210), GENDERQUEER[0], rgb(165, 215, 130)),
        Theme::Femboy => palette(FEMBOY[3], rgb(225, 80, 165), FEMBOY[0], FEMBOY[3]),
    }
}

/// A dark egui theme in a flag's colours: dark enough to read comfortably, with the flag plain
/// to see on the navigation, cards, controls and selections.
fn flag_visuals(p: FlagPalette) -> egui::Visuals {
    let base = Color32::from_rgb(18, 16, 24);
    let mut v = egui::Visuals::dark();
    v.panel_fill = blend(base, p.page, 0.14);
    v.window_fill = blend(base, p.surface, 0.18);
    v.extreme_bg_color = blend(base, p.page, 0.05);
    v.faint_bg_color = blend(base, p.surface, 0.24);
    v.weak_text_color = Some(blend(p.light, Color32::WHITE, 0.35));
    v.selection.bg_fill = p.selection;
    v.selection.stroke = Stroke::new(1.0, text_on(p.selection));
    v.hyperlink_color = p.light;
    // The fills stop short of the full colour: the white text on them has to stay readable.
    let fill = |t| blend(base, p.surface, t);
    widget_colors(&mut v, [blend(base, p.light, 0.60), fill(0.48), fill(0.58), fill(0.66)], Color32::WHITE);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG contrast ratio, 1 to 21.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let luminance = |c: Color32| {
            let [r, g, b, _] = egui::Rgba::from(c).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
        };
        let (a, b) = (luminance(a), luminance(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn flag_themes_stay_readable() {
        for theme in Theme::ALL.into_iter().filter(|t| flag_colors(*t).is_some()) {
            let v = flag_visuals(flag_palette(theme));
            let w = &v.widgets;
            let mut pairs = vec![("selection", v.selection.stroke.color, v.selection.bg_fill)];
            for (name, bg) in [("page", v.panel_fill), ("card", v.faint_bg_color), ("menu", v.window_fill), ("field", v.extreme_bg_color)] {
                pairs.extend([(name, Color32::WHITE, bg), (name, v.weak_text_color(), bg), (name, v.hyperlink_color, bg)]);
            }
            for (name, w) in [("idle", &w.inactive), ("hovered", &w.hovered), ("pressed", &w.active)] {
                pairs.push((name, w.fg_stroke.color, w.weak_bg_fill));
            }
            for (name, fg, bg) in pairs {
                let c = contrast(fg, bg);
                assert!(c >= 4.5, "{}: {name} text has a contrast of {c:.1}", theme.label());
            }
        }
    }
}
