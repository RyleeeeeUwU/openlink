//! The window's building blocks: cards, notices, status dots, copy buttons and setting rows.

use super::theme::{self, blend, strong};
use eframe::egui::{self, Color32, RichText};

pub use crate::stats_window::{marker, Marker};

/// How serious a notice is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Warning,
    Error,
}

impl Level {
    pub fn color(self) -> Color32 {
        match self {
            Level::Warning => theme::YELLOW,
            Level::Error => theme::RED,
        }
    }
}

/// A rounded panel as wide as the window.
pub fn card<R>(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let v = ui.visuals();
    let frame = egui::Frame::new()
        .fill(v.faint_bg_color)
        .stroke(v.widgets.noninteractive.bg_stroke)
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(16, 12));
    let r = frame
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui)
        })
        .inner;
    ui.add_space(4.0);
    r
}

/// A thin line between a card's rows.
pub fn divider(ui: &mut egui::Ui) {
    ui.add(egui::Separator::default().spacing(10.0));
}

/// The button for what the user most likely wants to do next.
pub fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let fill = ui.visuals().selection.bg_fill;
    ui.add(egui::Button::new(RichText::new(text).color(theme::text_on(fill))).fill(fill))
}

/// A button that copies `text`, and says so for a moment.
pub fn copy_button(ui: &mut egui::Ui, label: &str, text: &str) {
    const SHOWN_S: f64 = 1.5;
    let id = ui.scope_id().with(("copied", text));
    let now = ui.input(|i| i.time);
    let copied = ui.data(|d| d.get_temp::<f64>(id)).is_some_and(|t| now - t < SHOWN_S);
    if ui.small_button(if copied { "Copied" } else { label }).on_hover_text("Copies this to the clipboard").clicked() {
        ui.ctx().copy_text(text.to_string());
        ui.data_mut(|d| d.insert_temp(id, now));
    }
}

/// Text in which `backticks` mark what is to be typed or pasted somewhere: each such part gets a
/// box of its own with a Copy button. All of it can be selected with the mouse, too.
pub fn rich_text(ui: &mut egui::Ui, text: &str) {
    for (i, part) in text.split('`').enumerate() {
        if i % 2 == 1 {
            code_box(ui, part);
            continue;
        }
        // Punctuation left over after a command would stand alone on a line.
        let part = part.trim().trim_start_matches(['.', ',']).trim();
        if !part.is_empty() {
            ui.add(egui::Label::new(part).wrap());
        }
    }
}

fn code_box(ui: &mut egui::Ui, code: &str) {
    egui::Frame::new().fill(ui.visuals().extreme_bg_color).corner_radius(6).inner_margin(egui::Margin::symmetric(10, 6)).show(
        ui,
        |ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                copy_button(ui, "Copy", code);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.add(egui::Label::new(RichText::new(code).monospace()).wrap());
                });
            });
        },
    );
}

/// Something that needs attention: what is wrong, what to do about it, and `actions` (laid out
/// from the right) to do it with. The Copy button copies all of it, for a bug report or a search.
pub fn notice(ui: &mut egui::Ui, level: Level, title: &str, text: &str, actions: impl FnOnce(&mut egui::Ui)) {
    let color = level.color();
    let panel = ui.visuals().panel_fill;
    egui::Frame::new()
        .fill(blend(panel, color, 0.09))
        .stroke(egui::Stroke::new(1.0, blend(panel, color, 0.40)))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            // Its buttons in its colour, or they would hardly show on the tint.
            ui.visuals_mut().widgets.inactive.weak_bg_fill = blend(panel, color, 0.28);
            ui.visuals_mut().widgets.hovered.weak_bg_fill = blend(panel, color, 0.42);
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                marker(ui, Marker::Triangle, color);
                ui.label(strong(title, 15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    copy_button(ui, "Copy", &format!("{title}\n{}", text.replace('`', "")));
                    actions(ui);
                });
            });
            rich_text(ui, text);
        });
    ui.add_space(4.0);
}

/// A coloured dot and a text: green (or the flag's colours) when `ok`, grey otherwise.
pub fn dot(ui: &mut egui::Ui, ok: bool, text: &str) {
    let color = if ok { theme::ok_color(ui) } else { ui.visuals().weak_text_color() };
    ui.horizontal(|ui| {
        marker(ui, Marker::Circle, color);
        ui.label(text);
    });
}

/// One setting: its name with a line of help on the left (`details` on hover), the control on
/// the right.
pub fn setting(ui: &mut egui::Ui, name: &str, help: &str, details: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        let width = ui.available_width();
        let left = if help.is_empty() {
            // Centered beside the control, which is taller.
            ui.label(name)
        } else {
            ui.vertical(|ui| {
                ui.set_width(width * 0.5);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(name);
                ui.add(egui::Label::new(RichText::new(help).small().weak()).wrap());
            })
            .response
        };
        if !details.is_empty() {
            left.on_hover_text(details);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

/// An on/off switch.
pub fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(38.0, 22.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *on, ""));
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let off = ui.style().interact(&response).bg_fill;
    let fill = blend(off, ui.visuals().selection.bg_fill, t);
    let r = rect.height() / 2.0;
    ui.painter().rect_filled(rect, r, fill);
    let x = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    let knob = blend(ui.visuals().weak_text_color(), theme::text_on(ui.visuals().selection.bg_fill), t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), r - 4.0, knob);
    if response.has_focus() {
        ui.painter().rect_stroke(rect, r, ui.visuals().widgets.hovered.fg_stroke, egui::StrokeKind::Outside);
    }
    response
}

/// A horizontal level meter for a peak `level` (0..1), on a -60..0 dBFS scale. Empty when the
/// device does not exist (`active` false).
pub fn meter(ui: &mut egui::Ui, level: f32, active: bool) -> egui::Response {
    const FLOOR_DB: f32 = -60.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(140.0, 8.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    if active && level > 0.0 {
        let db = 20.0 * level.log10();
        let frac = ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
        let color = if db > -1.0 {
            theme::RED
        } else if db > -12.0 {
            theme::YELLOW
        } else {
            theme::GREEN
        };
        let mut fill = rect;
        fill.set_width(rect.width() * frac);
        painter.rect_filled(fill, 4.0, color);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, OutputCommand, PointerButton, Rect};

    /// Presses the one button `show` draws and returns what reached the clipboard.
    fn copied_by(show: impl Fn(&mut egui::Ui) -> Rect) -> Option<String> {
        let ctx = egui::Context::default();
        theme::setup(&ctx);
        let mut at = egui::Pos2::ZERO;
        let mut copied = None;
        for pressed in [None, None, Some(true), Some(false)] {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0))),
                ..Default::default()
            };
            input.events.push(Event::PointerMoved(at));
            if let Some(pressed) = pressed {
                let button = PointerButton::Primary;
                input.events.push(Event::PointerButton { pos: at, button, pressed, modifiers: Default::default() });
            }
            let mut out = ctx.run_ui(input, |ui| at = show(ui).right_top() + egui::vec2(-32.0, 24.0));
            // Nothing draws here; egui insists that the font texture is not just dropped.
            out.textures_delta.clear();
            copied = copied.or(out.platform_output.commands.into_iter().find_map(|c| match c {
                OutputCommand::CopyText(t) => Some(t),
                _ => None,
            }));
        }
        copied
    }

    #[test]
    fn a_notice_copies_all_of_it() {
        let text = copied_by(|ui| {
            let top = ui.cursor().min;
            notice(ui, Level::Warning, "Title", "Run `steam -x` now", |_| {});
            Rect::from_min_max(top, egui::pos2(ui.min_rect().right(), ui.min_rect().bottom()))
        });
        assert_eq!(text.as_deref(), Some("Title\nRun steam -x now"));
    }
}
