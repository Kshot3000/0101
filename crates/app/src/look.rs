//! Colors, letters and the few shapes that everything in the window is made of.
//! They match the website.

use std::time::Duration;

use eframe::egui::{
    self, Align2, Button, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily,
    FontId, Frame, Margin, ProgressBar, Rect, Response, RichText, Sense, Stroke, TextStyle, Ui,
    Vec2, Visuals,
    epaint::text::{FontTweak, VariationCoords},
    pos2, vec2,
};

pub const PLUM: Color32 = Color32::from_rgb(0x34, 0x10, 0x20);
pub const DIM: Color32 = Color32::from_rgb(0x5c, 0x2a, 0x3e);
pub const TOMATO: Color32 = Color32::from_rgb(0xf4, 0x68, 0x3f);
pub const PEACH: Color32 = Color32::from_rgb(0xff, 0xe3, 0xd4);
pub const CARD: Color32 = Color32::from_rgb(0xff, 0xf6, 0xf0);
pub const LEMON: Color32 = Color32::from_rgb(0xff, 0xe0, 0x8a);
pub const INK: Color32 = Color32::from_rgb(0x2a, 0x0c, 0x19);
pub const QUIET: Color32 = Color32::from_rgb(0x6b, 0x4a, 0x55);
pub const ALARM: Color32 = Color32::from_rgb(0xa3, 0x1d, 0x12);

const ARCHIVO: &[u8] = include_bytes!("../fonts/Archivo.ttf");

pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn set_up(ctx: &Context) {
    let mut fonts = FontDefinitions::empty();
    for (name, family, weight) in
        [("regular", FontFamily::Proportional, 450.0), ("bold", bold(), 750.0)]
    {
        let tweak = FontTweak {
            coords: VariationCoords::new([(b"wght", weight), (b"wdth", 100.0)]),
            ..FontTweak::default()
        };
        fonts.font_data.insert(name.into(), FontData::from_static(ARCHIVO).tweak(tweak).into());
        fonts.families.insert(family, vec![name.into()]);
    }
    fonts.families.insert(FontFamily::Monospace, vec!["regular".into()]);
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|style| {
        let proportional = |size| FontId::new(size, FontFamily::Proportional);
        style.text_styles = [
            (TextStyle::Small, proportional(14.0)),
            (TextStyle::Body, proportional(16.0)),
            (TextStyle::Monospace, proportional(16.0)),
            (TextStyle::Button, FontId::new(16.0, bold())),
            (TextStyle::Heading, FontId::new(24.0, bold())),
        ]
        .into();
        style.spacing.item_spacing = vec2(10.0, 10.0);
        style.spacing.button_padding = vec2(16.0, 10.0);
        style.spacing.interact_size.y = 40.0;

        let mut visuals = Visuals::light();
        visuals.override_text_color = Some(INK);
        visuals.panel_fill = PEACH;
        visuals.window_fill = CARD;
        visuals.extreme_bg_color = Color32::WHITE;
        visuals.selection.bg_fill = LEMON;
        visuals.selection.stroke = Stroke::new(2.0, INK);
        let widgets = &mut visuals.widgets;
        for widget in [
            &mut widgets.noninteractive,
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.open,
        ] {
            widget.corner_radius = CornerRadius::same(6);
            widget.expansion = 0.0;
            widget.fg_stroke = Stroke::new(1.5, INK);
            widget.bg_stroke = Stroke::new(1.5, INK);
            widget.weak_bg_fill = CARD;
            widget.bg_fill = CARD;
        }
        visuals.widgets.noninteractive.bg_stroke =
            Stroke::new(1.0, Color32::from_rgb(0xe5, 0xc4, 0xb5));
        visuals.widgets.hovered.weak_bg_fill = LEMON;
        visuals.widgets.active.weak_bg_fill = LEMON;
        style.visuals = visuals;
    });
}

/// The button for what people most likely want to do.
pub fn main_button(ui: &mut Ui, text: &str, is_enabled: bool) -> Response {
    let button = Button::new(RichText::new(text).color(PEACH)).fill(INK);
    ui.add_enabled(is_enabled, button.min_size(vec2(0.0, 44.0)))
}

pub fn button(ui: &mut Ui, text: &str, is_enabled: bool) -> Response {
    ui.add_enabled(is_enabled, Button::new(text).min_size(vec2(0.0, 44.0)))
}

pub fn heading(ui: &mut Ui, text: &str) {
    ui.heading(text);
}

pub fn quiet(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).color(QUIET).size(15.0));
}

pub fn problem(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).color(ALARM));
}

pub fn card<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> R {
    let frame = Frame::new().fill(CARD).corner_radius(8).inner_margin(Margin::same(18));
    let result = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        content(ui)
    });
    result.inner
}

pub fn progress(ui: &mut Ui, percent: u8) {
    let bar = ProgressBar::new(f32::from(percent) / 100.0).fill(LEMON).corner_radius(4);
    ui.add(bar.text(format!("{percent} %")));
}

/// The name in lit windows, as on the website. They are dark while the computer
/// does not mine.
pub fn sign(ui: &mut Ui, is_lit: bool) {
    const ZERO: [&str; 7] = ["####", "#..#", "#..#", "#..#", "#..#", "#..#", "####"];
    const ONE: [&str; 7] = ["##", ".#", ".#", ".#", ".#", ".#", ".#"];
    const CELL: Vec2 = vec2(6.0, 6.0);
    const STEP: f32 = 7.5;
    let columns: f32 = 4.0 + 2.0 + 4.0 + 2.0 + 3.0;
    let (rect, response) = ui.allocate_exact_size(vec2(columns * STEP, 7.0 * STEP), Sense::hover());
    let is_enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, is_enabled, "0101"));
    let color = if is_lit { LEMON } else { TOMATO };
    let mut left = 0.0;
    for digit in [ZERO, ONE, ZERO, ONE] {
        for (row, cells) in digit.iter().enumerate() {
            for (column, cell) in cells.chars().enumerate() {
                let at = pos2(
                    rect.left() + (left + column as f32) * STEP,
                    rect.top() + row as f32 * STEP,
                );
                let color = if cell == '#' { color } else { DIM };
                ui.painter().rect_filled(Rect::from_min_size(at, CELL), 1.0, color);
            }
        }
        left += digit[0].len() as f32 + 1.0;
    }
}

/// The picture for the task bar: a lit window.
pub fn icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = Vec::new();
    for y in 0..SIZE {
        for x in 0..SIZE {
            // Two by two panes with a frame around them.
            let is_frame = |at: u32| !(8..SIZE - 8).contains(&at) || (28..36).contains(&at);
            let color = if is_frame(x) || is_frame(y) { PLUM } else { LEMON };
            rgba.extend(color.to_array());
        }
    }
    egui::IconData { rgba, width: SIZE, height: SIZE }
}

/// One of the places to go to at the top of the window.
pub fn tab(ui: &mut Ui, text: &str, is_open: bool) -> Response {
    let font = FontId::new(16.0, bold());
    let width = ui.painter().layout_no_wrap(text.into(), font.clone(), PEACH).size().x;
    let (rect, response) = ui.allocate_exact_size(vec2(width + 28.0, 40.0), Sense::click());
    let is_enabled = ui.is_enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, is_enabled, is_open, text));
    let (fill, color) = match (is_open, response.hovered() || response.has_focus()) {
        (true, _) => (PEACH, INK),
        (false, true) => (DIM, PEACH),
        (false, false) => (PLUM, PEACH),
    };
    let corners = CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 };
    ui.painter().rect_filled(rect, corners, fill);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font, color);
    response
}

/// Four windows that light up in turn. This moves only a few times a second,
/// because the node and the miner need the processor.
pub fn waiting(ui: &mut Ui) {
    const STEP: Duration = Duration::from_millis(300);
    const SIDE: f32 = 9.0;
    let (place, _) = ui.allocate_exact_size(vec2(4.0 * 13.0 - 4.0, 18.0), Sense::hover());
    let lit = (ui.input(|input| input.time) / STEP.as_secs_f64()) as u64 % 4;
    for number in 0..4u8 {
        let corner = pos2(place.left() + 13.0 * f32::from(number), place.center().y - SIDE / 2.0);
        let color = if u64::from(number) == lit { TOMATO } else { PEACH };
        ui.painter().rect_filled(Rect::from_min_size(corner, vec2(SIDE, SIDE)), 2.0, color);
    }
    ui.ctx().request_repaint_after(STEP);
}
