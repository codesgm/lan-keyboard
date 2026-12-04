//! Canvas: tela local fixa no centro, tela remota arrastável que gruda numa borda.

use super::theme::{ACCENT, BORDER, MUTED, TEXT};
use crate::config::{Config, Side};
use crate::monitors::{self, Monitor};
use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2};

pub fn show(ui: &mut egui::Ui, cfg: &mut Config, local_mons: &[Monitor], local_name: &str, remote_name: &str) {
    let avail = ui.available_size();
    let (resp, painter) = ui.allocate_painter(avail, Sense::drag());
    let area = resp.rect;

    // Fundo pontilhado.
    let step = 22.0;
    let mut y = area.top() + step / 2.0;
    while y < area.bottom() {
        let mut x = area.left() + step / 2.0;
        while x < area.right() {
            painter.circle_filled(pos2(x, y), 1.0, Color32::from_rgb(38, 44, 58));
            x += step;
        }
        y += step;
    }

    let local = Vec2::new(cfg.local_size.0 as f32, cfg.local_size.1 as f32);
    let remote = Vec2::new(cfg.remote_size.0 as f32, cfg.remote_size.1 as f32);
    // Escala fixa p/ caber lado a lado ou empilhadas (não muda ao arrastar).
    let span = Vec2::new(local.x + remote.x, local.y + remote.y);
    let scale = (area.width() / span.x).min(area.height() / span.y) * 0.82;
    let l = local * scale;
    let r = remote * scale;
    // Centraliza o conjunto (local + remota) na área.
    let base = Rect::from_center_size(Pos2::ZERO, l);
    let union = base.union(remote_rect(base, r, cfg.remote_side, clamp_offset(cfg.remote_side, cfg.remote_offset, l, r)));
    let local_rect = base.translate(area.center() - union.center());

    let dragging = resp.dragged();
    if let Some(p) = resp.interact_pointer_pos().filter(|_| dragging) {
        let (side, offset) = side_from_pointer(p, local_rect);
        cfg.remote_side = side;
        cfg.remote_offset = offset;
    }
    cfg.remote_offset = clamp_offset(cfg.remote_side, cfg.remote_offset, l, r);
    let remote_rect = remote_rect(local_rect, r, cfg.remote_side, cfg.remote_offset);

    let over_remote = resp.hover_pos().is_some_and(|p| remote_rect.contains(p));
    if dragging {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    draw_group(&painter, local_rect, local_mons, cfg.local_size, local_name, "ESTE PC", Color32::from_rgb(37, 99, 235), false);
    draw_group(
        &painter,
        remote_rect,
        &cfg.remote_monitors,
        cfg.remote_size,
        remote_name,
        "OUTRO PC",
        Color32::from_rgb(22, 163, 74),
        dragging || over_remote,
    );

    // Borda de passagem em destaque.
    let (a, b) = shared_edge(local_rect, remote_rect, cfg.remote_side);
    painter.line_segment([a, b], Stroke::new(4.0, ACCENT));
    painter.circle_filled(a, 3.0, ACCENT);
    painter.circle_filled(b, 3.0, ACCENT);

    if !dragging {
        painter.text(
            area.center_bottom() - vec2(0.0, 12.0),
            egui::Align2::CENTER_BOTTOM,
            "arraste para reposicionar",
            FontId::proportional(12.0),
            MUTED,
        );
    }
}

/// Trecho da borda comum entre as duas telas.
fn shared_edge(l: Rect, r: Rect, side: Side) -> (Pos2, Pos2) {
    match side {
        Side::Left | Side::Right => {
            let x = if side == Side::Left { l.left() } else { l.right() };
            (pos2(x, l.top().max(r.top())), pos2(x, l.bottom().min(r.bottom())))
        }
        Side::Top | Side::Bottom => {
            let y = if side == Side::Top { l.top() } else { l.bottom() };
            (pos2(l.left().max(r.left()), y), pos2(l.right().min(r.right()), y))
        }
    }
}

/// Desenha cada monitor do PC na posição real dentro de `rect` (área total).
/// O maior leva nome e etiqueta; os outros só a resolução.
#[allow(clippy::too_many_arguments)]
fn draw_group(painter: &egui::Painter, rect: Rect, mons: &[Monitor], total: (u32, u32), name: &str, tag: &str, color: Color32, highlight: bool) {
    let (bw, bh) = monitors::bounds(mons);
    if mons.len() < 2 || bw == 0 || bh == 0 {
        let res = match mons.first() {
            Some(m) => format!("{} × {}", m.w, m.h),
            None => format!("{} × {}", total.0, total.1),
        };
        return draw_screen(painter, rect, Some((name, tag)), &res, color, highlight);
    }
    let sx = rect.width() / bw as f32;
    let sy = rect.height() / bh as f32;
    let main = mons.iter().enumerate().max_by_key(|(_, m)| m.w as u64 * m.h as u64).map(|(i, _)| i);
    for (i, m) in mons.iter().enumerate() {
        let r = Rect::from_min_size(
            rect.min + vec2(m.x as f32 * sx, m.y as f32 * sy),
            vec2(m.w as f32 * sx, m.h as f32 * sy),
        );
        let label = (Some(i) == main).then_some((name, tag));
        draw_screen(painter, r, label, &format!("{} × {}", m.w, m.h), color, highlight);
    }
}

fn draw_screen(painter: &egui::Painter, rect: Rect, label: Option<(&str, &str)>, res: &str, color: Color32, highlight: bool) {
    let rect = rect.shrink(3.0);
    // Sombra.
    painter.rect_filled(rect.translate(vec2(0.0, 6.0)).expand(2.0), 12.0, Color32::from_black_alpha(90));
    // Moldura.
    let bezel = if highlight { Color32::from_rgb(52, 60, 78) } else { Color32::from_rgb(30, 35, 46) };
    painter.rect(rect, 12.0, bezel, Stroke::new(1.0, if highlight { TEXT.gamma_multiply(0.6) } else { BORDER }), StrokeKind::Inside);
    // Tela.
    let screen = rect.shrink(6.0);
    painter.rect_filled(screen, CornerRadius::same(7), color.gamma_multiply(0.85));
    // Brilho no topo.
    let gloss = Rect::from_min_max(screen.min, pos2(screen.max.x, screen.min.y + screen.height() * 0.45));
    painter.rect_filled(gloss, CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 }, Color32::from_white_alpha(14));

    let c = screen.center();
    let mut big = (screen.height() * 0.16).clamp(11.0, 20.0);
    let Some((name, tag)) = label else {
        painter.text(c, egui::Align2::CENTER_CENTER, res, FontId::proportional(big * 0.68), Color32::from_white_alpha(190));
        return;
    };
    // Nome longo: diminui p/ caber na tela.
    let w = painter.layout_no_wrap(name.to_owned(), FontId::proportional(big), Color32::WHITE).size().x;
    if w > screen.width() - 16.0 {
        big *= (screen.width() - 16.0) / w;
    }
    painter.text(c - vec2(0.0, big * 0.9), egui::Align2::CENTER_CENTER, tag, FontId::proportional(big * 0.62), Color32::from_white_alpha(170));
    painter.text(c + vec2(0.0, big * 0.15), egui::Align2::CENTER_CENTER, name, FontId::proportional(big), Color32::WHITE);
    if !res.is_empty() {
        painter.text(c + vec2(0.0, big * 1.25), egui::Align2::CENTER_CENTER, res, FontId::proportional(big * 0.68), Color32::from_white_alpha(190));
    }
}

fn side_from_pointer(p: Pos2, local: Rect) -> (Side, f32) {
    let d = p - local.center();
    let nx = d.x / local.width();
    let ny = d.y / local.height();
    if nx.abs() >= ny.abs() {
        (if nx < 0.0 { Side::Left } else { Side::Right }, ny)
    } else {
        (if ny < 0.0 { Side::Top } else { Side::Bottom }, nx)
    }
}

/// Garante sobreposição de pelo menos 10% ao longo da borda.
fn clamp_offset(side: Side, offset: f32, l: Vec2, r: Vec2) -> f32 {
    let (ll, rl) = match side {
        Side::Left | Side::Right => (l.y, r.y),
        Side::Top | Side::Bottom => (l.x, r.x),
    };
    let max = ((ll + rl) / 2.0 - 0.1 * ll.min(rl)) / ll;
    offset.clamp(-max, max)
}

fn remote_rect(local: Rect, r: Vec2, side: Side, offset: f32) -> Rect {
    let c = local.center();
    let center = match side {
        Side::Left => Pos2::new(local.left() - r.x / 2.0, c.y + offset * local.height()),
        Side::Right => Pos2::new(local.right() + r.x / 2.0, c.y + offset * local.height()),
        Side::Top => Pos2::new(c.x + offset * local.width(), local.top() - r.y / 2.0),
        Side::Bottom => Pos2::new(c.x + offset * local.width(), local.bottom() + r.y / 2.0),
    };
    Rect::from_center_size(center, r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_picks_side() {
        let local = Rect::from_center_size(Pos2::ZERO, Vec2::new(100.0, 50.0));
        assert_eq!(side_from_pointer(Pos2::new(90.0, 0.0), local).0, Side::Right);
        assert_eq!(side_from_pointer(Pos2::new(-90.0, 5.0), local).0, Side::Left);
        assert_eq!(side_from_pointer(Pos2::new(0.0, -60.0), local).0, Side::Top);
        assert_eq!(side_from_pointer(Pos2::new(10.0, 60.0), local).0, Side::Bottom);
    }

    #[test]
    fn offset_keeps_overlap() {
        let l = Vec2::new(100.0, 50.0);
        let off = clamp_offset(Side::Right, 10.0, l, l);
        assert!(off < 1.0 && off > 0.8);
    }
}
