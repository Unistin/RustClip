//! Aussehen: dunkles Design mit den Farben aus dem Logo (Rot, Gold), Windows-Schriften
//! und ein paar selbst gezeichnete Bausteine (Navigation, große Knöpfe, Pillen, Tasten-Schilder).

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Margin, Pos2, Rect, RichText, Sense, Stroke,
    TextStyle, Vec2, pos2, vec2,
};
use std::path::PathBuf;
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(12, 14, 19);
pub const SIDEBAR: Color32 = Color32::from_rgb(17, 20, 27);
pub const CARD: Color32 = Color32::from_rgb(23, 27, 36);
pub const CARD_HOVER: Color32 = Color32::from_rgb(33, 38, 50);
pub const BORDER: Color32 = Color32::from_rgb(40, 46, 60);
pub const TEXT: Color32 = Color32::from_rgb(234, 237, 243);
pub const MUTED: Color32 = Color32::from_rgb(138, 147, 166);
pub const ACCENT: Color32 = Color32::from_rgb(255, 56, 72);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(64, 24, 32);
pub const GOLD: Color32 = Color32::from_rgb(255, 186, 36);
pub const GREEN: Color32 = Color32::from_rgb(56, 214, 130);
pub const YELLOW: Color32 = Color32::from_rgb(250, 192, 64);
pub const RED: Color32 = Color32::from_rgb(255, 92, 92);

/// Schriften: Segoe UI (wie Windows selbst) und Segoe UI Symbol für Symbole wie ⚙ oder 🗑.
/// Fehlen sie (sehr altes Windows), bleiben die eingebauten egui-Schriften.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let mut load = |key: &str, file: &str| -> bool {
        match std::fs::read(dir.join(file)) {
            Ok(bytes) => {
                fonts.font_data.insert(key.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    let regular = load("segoe", "segoeui.ttf");
    let semibold = load("segoe-semibold", "seguisb.ttf");
    let symbols = load("segoe-symbol", "seguisym.ttf");

    let mut proportional = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if regular {
        proportional.insert(0, "segoe".to_owned());
    }
    if symbols {
        proportional.push("segoe-symbol".to_owned());
        if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
            mono.push("segoe-symbol".to_owned());
        }
    }
    let mut bold = proportional.clone();
    if semibold {
        bold.insert(0, "segoe-semibold".to_owned());
    }
    fonts.families.insert(FontFamily::Proportional, proportional);
    // Immer anlegen: eine unbekannte Schriftfamilie würde egui abstürzen lassen.
    fonts.families.insert(FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(fonts);
}

/// Halbfette Schrift für Überschriften und Knöpfe.
pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

pub fn apply(ctx: &egui::Context) {
    // Immer dunkel, auch wenn Windows hell eingestellt ist.
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::new(26.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(15.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(15.0, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace)),
        ]
        .into();
        style.spacing.item_spacing = vec2(10.0, 10.0);
        style.spacing.button_padding = vec2(14.0, 7.0);
        style.spacing.interact_size.y = 30.0;
        // Die schmale Leiste reagiert auf ihrer ganzen ausgeklappten Breite (10 px) auf die Maus.
        // So viel Platz (und etwas mehr) bekommt sie auch: Sonst finge sie Klicks auf den rechten
        // Rand des Inhalts ab, z. B. auf den Ende-Griff der Zeitleiste.
        let thin = egui::style::ScrollStyle::thin();
        style.spacing.scroll = egui::style::ScrollStyle { floating_allocated_width: thin.bar_width + 2.0, ..thin };

        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = CARD;
        v.extreme_bg_color = Color32::from_rgb(9, 11, 15);
        v.faint_bg_color = CARD;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(14);
        v.menu_corner_radius = CornerRadius::same(10);
        v.override_text_color = Some(TEXT);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        let r = CornerRadius::same(9);
        v.widgets.noninteractive.bg_fill = CARD;
        v.widgets.noninteractive.weak_bg_fill = CARD;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.corner_radius = r;
        // bg_fill: Ankreuzkästchen und Scrollbalken (Knöpfe nutzen weak_bg_fill), deshalb heller.
        v.widgets.inactive.bg_fill = Color32::from_rgb(58, 66, 86);
        v.widgets.inactive.weak_bg_fill = CARD_HOVER;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.inactive.corner_radius = r;
        v.widgets.hovered.bg_fill = Color32::from_rgb(44, 50, 66);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 50, 66);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(72, 80, 100));
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.hovered.corner_radius = r;
        v.widgets.active.bg_fill = ACCENT;
        v.widgets.active.weak_bg_fill = ACCENT;
        v.widgets.active.bg_stroke = Stroke::NONE;
        v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.active.corner_radius = r;
        v.widgets.open = v.widgets.hovered;
    });
}

/// Mischt zwei deckende Farben (t = 0: a, t = 1: b).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// Eine Karte (abgerundete Fläche) mit Innenabstand.
pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(20))
}

/// Rahmen für Rückfragen (Dialoge über dem Fenster).
pub fn dialog_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(Color32::from_rgb(26, 30, 40))
        .stroke(Stroke::new(1.0, Color32::from_rgb(56, 64, 82)))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(24))
        .shadow(egui::Shadow { offset: [0, 10], blur: 30, spread: 0, color: Color32::from_black_alpha(140) })
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

/// Abschnitts-Überschrift in einer Karte.
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).font(bold(18.0)).color(Color32::WHITE));
}

/// Eintrag in der Seitenleiste.
pub fn nav_item(ui: &mut egui::Ui, selected: bool, icon: &str, label: &str, badge: Option<&str>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 10, ACCENT_SOFT);
        p.rect_filled(Rect::from_min_size(rect.min + vec2(0.0, 11.0), vec2(3.5, 22.0)), 2, ACCENT);
    } else if hovered {
        p.rect_filled(rect, 10, CARD_HOVER);
    }
    let color = if selected { Color32::WHITE } else if hovered { TEXT } else { MUTED };
    let icon_color = if selected { ACCENT } else { color };
    p.text(pos2(rect.left() + 24.0, rect.center().y), Align2::CENTER_CENTER, icon, FontId::proportional(17.0), icon_color);
    p.text(pos2(rect.left() + 46.0, rect.center().y), Align2::LEFT_CENTER, label, bold(15.0), color);
    if let Some(b) = badge {
        let width = p.layout_no_wrap(b.to_owned(), FontId::proportional(12.0), MUTED).size().x;
        let size = vec2(width + 14.0, 20.0);
        let chip = Rect::from_min_size(pos2(rect.right() - 12.0 - size.x, rect.center().y - size.y / 2.0), size);
        p.rect_filled(chip, 10, if selected { ACCENT } else { CARD_HOVER });
        let text_color = if selected { Color32::WHITE } else { MUTED };
        p.text(chip.center(), Align2::CENTER_CENTER, b, FontId::proportional(12.0), text_color);
    }
    resp
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Clip,
    Record,
    Stop,
}

/// Großer Aktions-Knopf (z. B. "Clip speichern") mit Symbol, Untertitel und Tasten-Schild.
pub fn action_button(
    ui: &mut egui::Ui,
    enabled: bool,
    glyph: Glyph,
    title: &str,
    subtitle: &str,
    key: Option<&str>,
    fill: Color32,
) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 66.0), sense);
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    let base = if enabled { fill } else { mix(fill, CARD, 0.65) };
    let color = if pressed {
        mix(base, Color32::BLACK, 0.12)
    } else if hovered {
        mix(base, Color32::WHITE, 0.10)
    } else {
        base
    };
    let p = ui.painter();
    p.rect_filled(rect, 14, color);
    let white = Color32::from_white_alpha(if enabled { 255 } else { 120 });

    // Symbol im Kreis
    let c = pos2(rect.left() + 34.0, rect.center().y);
    p.circle_filled(c, 19.0, Color32::from_black_alpha(55));
    paint_glyph(p, glyph, c, white);

    p.text(pos2(rect.left() + 64.0, rect.center().y - 10.0), Align2::LEFT_CENTER, title, bold(17.0), white);
    p.text(
        pos2(rect.left() + 64.0, rect.center().y + 12.0),
        Align2::LEFT_CENTER,
        subtitle,
        FontId::proportional(13.0),
        Color32::from_white_alpha(if enabled { 190 } else { 90 }),
    );
    if let Some(k) = key {
        let width = p.layout_no_wrap(k.to_owned(), bold(13.0), white).size().x;
        let size = vec2(width + 18.0, 26.0);
        let chip = Rect::from_min_size(pos2(rect.right() - 16.0 - size.x, rect.center().y - size.y / 2.0), size);
        p.rect_filled(chip, 7, Color32::from_black_alpha(70));
        p.text(chip.center(), Align2::CENTER_CENTER, k, bold(13.0), white);
    }
    resp
}

pub fn paint_glyph(p: &egui::Painter, glyph: Glyph, c: Pos2, color: Color32) {
    match glyph {
        Glyph::Record => {
            p.circle_filled(c, 7.5, color);
        }
        Glyph::Stop => {
            p.rect_filled(Rect::from_center_size(c, vec2(14.0, 14.0)), 3, color);
        }
        Glyph::Clip => {
            p.text(c, Align2::CENTER_CENTER, "✂", FontId::proportional(19.0), color);
        }
    }
}

/// Play-Dreieck (für Vorschaubilder).
pub fn paint_play(p: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let pts = vec![pos2(c.x - r * 0.42, c.y - r * 0.6), pos2(c.x + r * 0.62, c.y), pos2(c.x - r * 0.42, c.y + r * 0.6)];
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Runder Auswahl-Knopf ("Pille"), z. B. für FPS oder Clip-Länge.
pub fn pill(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
    let font = FontId::proportional(14.0);
    let width = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), TEXT).size().x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width + 30.0, 32.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let hovered = resp.hovered() && ui.is_enabled();
    let (fill, color) = if selected {
        (ACCENT, Color32::WHITE)
    } else if hovered {
        (Color32::from_rgb(48, 55, 72), Color32::WHITE)
    } else {
        (CARD_HOVER, TEXT)
    };
    let p = ui.painter();
    p.rect_filled(rect, 16, fill);
    p.text(rect.center(), Align2::CENTER_CENTER, text, font, color);
    resp
}

/// Kleines Schild, das eine Taste zeigt (z. B. "F8"). Feste Größe, auch in hohen Zeilen.
pub fn key_chip(ui: &mut egui::Ui, text: &str, highlight: bool) -> egui::Response {
    let (fill, stroke, color) = if highlight {
        (ACCENT_SOFT, Stroke::new(1.0, ACCENT), Color32::WHITE)
    } else {
        (Color32::from_rgb(30, 35, 46), Stroke::new(1.0, Color32::from_rgb(64, 72, 92)), TEXT)
    };
    let galley = ui.painter().layout_no_wrap(text.to_owned(), bold(14.0), color);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(20.0, 10.0), Sense::hover());
    let p = ui.painter();
    p.rect(rect, 7, fill, stroke, egui::StrokeKind::Inside);
    p.galley(rect.center() - galley.size() / 2.0, galley, color);
    resp
}

/// Kleine Info-Kapsel, z. B. "60 FPS".
pub fn info_chip(ui: &mut egui::Ui, text: &str) {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(13.0), MUTED);
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(22.0, 10.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 255, Color32::from_rgb(30, 35, 46));
    p.galley(rect.center() - galley.size() / 2.0, galley, MUTED);
}

/// Farbiger Punkt für den Status.
pub fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

/// Kleines Schild auf einem Vorschaubild ("CLIP", "0:12"); `anchor` gibt an, welche Ecke bei `pos` liegt.
pub fn paint_badge(p: &egui::Painter, pos: Pos2, anchor: Align2, text: &str, bg: Color32, fg: Color32) {
    let font = bold(11.5);
    let size = p.layout_no_wrap(text.to_owned(), font.clone(), fg).size();
    let rect = anchor.anchor_size(pos, size + vec2(14.0, 6.0));
    p.rect_filled(rect, 6, bg);
    p.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
}

/// Schmaler Fortschrittsbalken.
pub fn progress(ui: &mut egui::Ui, fraction: f32, color: Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 8.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(36, 41, 54));
    let mut fill = rect;
    fill.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    if fill.width() > 0.5 {
        painter.rect_filled(fill, CornerRadius::same(4), color);
    }
}

/// Knopf in normaler Größe mit eigener Farbe (für Dialoge).
pub fn color_button(ui: &mut egui::Ui, text: &str, fill: Color32) -> egui::Response {
    let font = bold(15.0);
    let width = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), TEXT).size().x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width + 36.0, 38.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let fill = if resp.hovered() { mix(fill, Color32::WHITE, 0.10) } else { fill };
    let p = ui.painter();
    p.rect_filled(rect, 10, fill);
    p.text(rect.center(), Align2::CENTER_CENTER, text, font, Color32::WHITE);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ein Klick ganz rechts auf den Inhalt einer Seite mit Bildlauf (z. B. auf den Ende-Griff der
    /// Zeitleiste) gehört dem Inhalt, nicht der Bildlaufleiste daneben.
    #[test]
    fn die_bildlaufleiste_faengt_keine_klicks_am_rand_des_inhalts_ab() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut time = 0.0;
        let mut frame = |events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 400.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let (mut rect, mut down) = (egui::Rect::NOTHING, false);
            ctx.run_ui(input, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let size = egui::vec2(ui.available_width(), 60.0);
                    let (r, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
                    ui.add_space(2000.0);
                    (rect, down) = (r, response.is_pointer_button_down_on());
                });
            })
            .drop_without_applying_deltas();
            (rect, down)
        };
        // Erst ein paar Bilder: Dann kennt die Seite ihre Höhe und zeigt die Leiste.
        let mut rect = egui::Rect::NOTHING;
        for _ in 0..3 {
            rect = frame(Vec::new()).0;
        }
        let p = egui::pos2(rect.right() - 0.5, rect.center().y);
        frame(vec![egui::Event::PointerMoved(p)]);
        let press = egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE };
        let (_, down) = frame(vec![press]);
        assert!(down, "Klick bei x = {} (Inhalt bis {}) ging an die Bildlaufleiste", p.x, rect.right());
    }
}
