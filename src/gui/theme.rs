//! Tema escuro + componentes visuais reutilizáveis.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Frame, Margin, Response, RichText, Sense, Shadow, Stroke,
    TextStyle, Ui, Vec2, pos2, vec2,
};

pub const BG: Color32 = Color32::from_rgb(13, 15, 20);
pub const SIDEBAR: Color32 = Color32::from_rgb(18, 21, 28);
pub const CARD: Color32 = Color32::from_rgb(24, 28, 37);
pub const CARD_HI: Color32 = Color32::from_rgb(31, 36, 48);
pub const BORDER: Color32 = Color32::from_rgb(40, 46, 60);
pub const TEXT: Color32 = Color32::from_rgb(230, 233, 240);
pub const MUTED: Color32 = Color32::from_rgb(138, 146, 166);
pub const ACCENT: Color32 = Color32::from_rgb(59, 130, 246);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(30, 58, 110);
pub const GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const RED: Color32 = Color32::from_rgb(239, 68, 68);

pub fn apply(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    style.text_styles = [
        (TextStyle::Heading, FontId::proportional(24.0)),
        (TextStyle::Body, FontId::proportional(14.5)),
        (TextStyle::Button, FontId::proportional(14.5)),
        (TextStyle::Small, FontId::proportional(12.0)),
        (TextStyle::Monospace, FontId::monospace(14.0)),
    ]
    .into();
    let s = &mut style.spacing;
    s.item_spacing = vec2(10.0, 10.0);
    s.button_padding = vec2(14.0, 8.0);
    s.interact_size = vec2(40.0, 30.0);
    s.slider_width = 220.0;
    s.slider_rail_height = 6.0;

    let v = &mut style.visuals;
    *v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = Color32::from_rgb(15, 18, 24);
    v.text_edit_bg_color = Some(Color32::from_rgb(15, 18, 24));
    v.faint_bg_color = CARD_HI;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT_DIM;
    v.selection.stroke = Stroke::new(1.5, ACCENT);
    v.slider_trailing_fill = true;
    v.window_shadow = Shadow::NONE;
    v.popup_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(120) };
    let r = CornerRadius::same(8);
    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    w.noninteractive.corner_radius = r;
    for (wv, fill, stroke) in [
        (&mut w.inactive, CARD_HI, BORDER),
        (&mut w.hovered, Color32::from_rgb(40, 47, 62), Color32::from_rgb(70, 80, 100)),
        (&mut w.active, Color32::from_rgb(48, 56, 74), ACCENT),
        (&mut w.open, CARD_HI, ACCENT),
    ] {
        wv.bg_fill = fill;
        wv.weak_bg_fill = fill;
        wv.bg_stroke = Stroke::new(1.0, stroke);
        wv.fg_stroke = Stroke::new(1.5, TEXT);
        wv.corner_radius = r;
        wv.expansion = 0.0;
    }
    ctx.set_global_style(style);
}

pub fn card() -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
}

/// Título de seção dentro de um card.
pub fn section(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title.to_uppercase()).size(11.5).color(MUTED).strong());
    ui.add_space(2.0);
}

pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).heading().strong());
    ui.label(RichText::new(subtitle).color(MUTED));
    ui.add_space(8.0);
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// Interruptor estilo iOS.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let size = vec2(44.0, 24.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on);
    let radius = rect.height() / 2.0;
    let off = if resp.hovered() { Color32::from_rgb(70, 78, 96) } else { Color32::from_rgb(55, 62, 78) };
    ui.painter().rect_filled(rect, radius, lerp_color(off, ACCENT, t));
    let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
    ui.painter().circle_filled(pos2(x, rect.center().y), radius - 3.0, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Linha de ajuste: título + descrição à esquerda, controle à direita.
pub fn setting_row(ui: &mut Ui, title: &str, desc: &str, control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let w = ui.available_width();
        ui.allocate_ui_with_layout(vec2(w * 0.55, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).strong());
            ui.label(RichText::new(desc).small().color(MUTED));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

/// Botão principal (cheio, colorido).
pub fn primary_button(ui: &mut Ui, text: &str, color: Color32, width: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 46.0), Sense::click());
    let fill = if resp.is_pointer_button_down_on() {
        color.gamma_multiply(0.8)
    } else if resp.hovered() {
        lerp_color(color, Color32::WHITE, 0.1)
    } else {
        color
    };
    let p = ui.painter();
    p.rect_filled(rect.translate(vec2(0.0, 3.0)), 10.0, color.gamma_multiply(0.25));
    p.rect_filled(rect, 10.0, fill);
    p.text(rect.center(), egui::Align2::CENTER_CENTER, text, FontId::proportional(16.0), Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Pílula de status: bolinha colorida + texto.
pub fn status_pill(ui: &mut Ui, color: Color32, text: &str) {
    Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, color);
                ui.label(RichText::new(text).color(color).strong().size(13.0));
            });
        });
}

/// Tecla desenhada (atalhos).
pub fn keycap(ui: &mut Ui, key: &str) {
    Frame::new()
        .fill(CARD_HI)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(key).monospace().size(12.5));
        });
}

/// Card selecionável grande (escolha de modo).
pub fn choice_card(ui: &mut Ui, selected: bool, icon: &str, title: &str, desc: &str, width: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 96.0), Sense::click());
    let hovered = resp.hovered();
    let (fill, stroke) = if selected {
        (ACCENT.gamma_multiply(0.12), Stroke::new(1.5, ACCENT))
    } else if hovered {
        (CARD_HI, Stroke::new(1.0, Color32::from_rgb(70, 80, 100)))
    } else {
        (CARD, Stroke::new(1.0, BORDER))
    };
    let p = ui.painter();
    p.rect(rect, 12.0, fill, stroke, egui::StrokeKind::Inside);
    let icon_c = if selected { ACCENT } else { MUTED };
    p.text(rect.left_center() + vec2(22.0, 0.0), egui::Align2::LEFT_CENTER, icon, FontId::proportional(30.0), icon_c);
    p.text(rect.left_top() + vec2(70.0, 26.0), egui::Align2::LEFT_CENTER, title, FontId::proportional(15.5), TEXT);
    let galley = p.layout(desc.to_owned(), FontId::proportional(12.5), MUTED, width - 90.0);
    p.galley(rect.left_top() + vec2(70.0, 42.0), galley, MUTED);
    if selected {
        let c = rect.right_top() + vec2(-18.0, 18.0);
        p.circle_filled(c, 8.0, ACCENT);
        p.text(c, egui::Align2::CENTER_CENTER, "✔", FontId::proportional(10.0), Color32::WHITE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}
