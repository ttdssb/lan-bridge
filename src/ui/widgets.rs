use std::f32::consts::PI;

use egui::{
    Align2, Color32, CornerRadius, FontId, Id, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui,
    pos2, vec2,
};

use super::anim::{AnimEngine, LiquidVuState};
use super::theme::palette;

/// Draws a razor-thin horizontal hairline divider inset from card edges.
pub fn hairline_divider(ui: &mut Ui, inset_x: f32) {
    let w = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let line_rect = Rect::from_min_max(
            pos2(rect.left() + inset_x, rect.top()),
            pos2((rect.right() - inset_x).max(rect.left() + inset_x), rect.bottom()),
        );
        ui.painter()
            .rect_filled(line_rect, CornerRadius::ZERO, palette::HAIRLINE_DIVIDER);
    }
}

/// Gliding segmented pill selector (used for top navigation tabs and buffer latency presets).
/// Returns `Some(new_index)` when user clicks a different option.
pub fn segmented_pill(
    ui: &mut Ui,
    anim: &mut AnimEngine,
    id: Id,
    labels: &[&str],
    selected: usize,
    seg_width: f32,
    height: f32,
    badge_index: Option<usize>,
) -> Option<usize> {
    let count = labels.len().max(1);
    let pad = 3.0;
    let total_w = seg_width * count as f32 + pad * 2.0;
    let (outer_rect, _) = ui.allocate_exact_size(vec2(total_w, height), Sense::hover());

    // Spring-glided active pill position in segment index space
    let glide = anim.spring(id.with("glide"), selected as f32, 380.0, 38.0);
    let mut clicked_idx = None;

    if ui.is_rect_visible(outer_rect) {
        let p = ui.painter();
        p.rect(
            outer_rect,
            CornerRadius::same(10),
            palette::BG_ELEVATED,
            Stroke::new(1.0_f32, palette::HAIRLINE),
            StrokeKind::Inside,
        );

        let inner_h = height - pad * 2.0;
        let pill_x = outer_rect.left() + pad + glide * seg_width;
        let pill_rect = Rect::from_min_size(
            pos2(pill_x, outer_rect.top() + pad),
            vec2(seg_width, inner_h),
        );

        // Elevated active highlight capsule with subtle top specular hairline
        p.rect(
            pill_rect,
            CornerRadius::same(7),
            palette::BG_PILL_ACTIVE,
            Stroke::new(1.0_f32, palette::HAIRLINE_STRONG),
            StrokeKind::Inside,
        );
    }

    for (idx, &label) in labels.iter().enumerate() {
        let seg_rect = Rect::from_min_size(
            pos2(outer_rect.left() + pad + idx as f32 * seg_width, outer_rect.top() + pad),
            vec2(seg_width, height - pad * 2.0),
        );
        let resp = ui.interact(seg_rect, id.with(("seg", idx)), Sense::click());
        let hov = anim.smooth(
            id.with(("hov", idx)),
            if resp.hovered() { 1.0 } else { 0.0 },
            18.0,
        );
        if resp.clicked() && idx != selected {
            clicked_idx = Some(idx);
        }

        if ui.is_rect_visible(seg_rect) {
            let active_proximity = (1.0 - (glide - idx as f32).abs()).clamp(0.0, 1.0);
            let text_col = lerp_color(
                lerp_color(palette::TEXT_SECONDARY, palette::TEXT_PRIMARY, hov * 0.65),
                palette::TEXT_PRIMARY,
                active_proximity,
            );
            ui.painter().text(
                seg_rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(12.5),
                text_col,
            );

            // Optional subtle notification dot (e.g. pending incoming file transfer)
            if badge_index == Some(idx) {
                ui.painter().circle_filled(
                    pos2(seg_rect.right() - 10.0, seg_rect.top() + 7.0),
                    3.0,
                    palette::ACCENT_AMBER,
                );
            }
        }
    }

    clicked_idx
}

/// Tactile Apple-style spring toggle switch with smooth knob slide, color crossfade & hover glow.
pub fn spring_toggle(
    ui: &mut Ui,
    anim: &mut AnimEngine,
    id: Id,
    on: &mut bool,
    active_color: Color32,
    compact: bool,
) -> Response {
    let size = if compact {
        vec2(30.0, 17.0)
    } else {
        vec2(36.0, 20.0)
    };
    let (rect, mut response) = ui.push_id(id, |ui| ui.allocate_exact_size(size, Sense::click())).inner;
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }

    let pos = anim.spring(id.with("pos"), if *on { 1.0 } else { 0.0 }, 420.0, 38.0);
    let hover = anim.smooth(
        id.with("hov"),
        if response.hovered() { 1.0 } else { 0.0 },
        18.0,
    );

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let r = rect.height() * 0.5;
        let off_col = lerp_color(Color32::from_rgb(38, 43, 56), Color32::from_rgb(48, 54, 70), hover);
        let track_col = lerp_color(off_col, active_color, pos.clamp(0.0, 1.0));

        // Subtle outer glow when hovered & active
        if hover > 0.02 && pos > 0.05 {
            let glow_alpha = (hover * pos * 42.0).round() as u8;
            p.rect_filled(
                rect.expand(2.0),
                CornerRadius::same((r + 2.0).round() as u8),
                Color32::from_rgba_unmultiplied(
                    active_color.r(),
                    active_color.g(),
                    active_color.b(),
                    glow_alpha,
                ),
            );
        }

        p.rect(
            rect,
            CornerRadius::same(r.round() as u8),
            track_col,
            Stroke::new(
                1.0_f32,
                lerp_color(palette::HAIRLINE_STRONG, Color32::from_rgba_unmultiplied(255, 255, 255, 45), pos * 0.5),
            ),
            StrokeKind::Inside,
        );

        let pad = 2.5;
        let thumb_r = r - pad;
        let min_cx = rect.left() + r;
        let max_cx = rect.right() - r;
        let cx = min_cx + (max_cx - min_cx) * pos.clamp(0.0, 1.0);
        let center = pos2(cx, rect.center().y);

        p.circle_filled(center + vec2(0.0, 0.6), thumb_r, Color32::from_black_alpha(65));
        p.circle_filled(center, thumb_r, Color32::from_rgb(248, 250, 252));
    }

    response
}

/// Minimalist 4px studio slider with glowing active fill, expanding thumb on hover/drag,
/// subtle unity notch, and smooth animated glide on double-click reset.
pub fn minimal_slider(
    ui: &mut Ui,
    anim: &mut AnimEngine,
    id: Id,
    width: f32,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    unity_mark: Option<f32>,
    accent: Color32,
    active_tint: bool,
) -> Response {
    let height = 18.0;
    let (rect, mut response) = ui
        .push_id(id, |ui| {
            ui.allocate_exact_size(vec2(width.max(48.0), height), Sense::click_and_drag())
        })
        .inner;

    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(f32::EPSILON);

    let pad_x = 7.0;
    let track_left = rect.left() + pad_x;
    let track_right = (rect.right() - pad_x).max(track_left + 1.0);
    let track_w = track_right - track_left;

    let interacting = response.dragged() || response.clicked();
    if interacting && !response.double_clicked() {
        if let Some(ptr) = response.interact_pointer_pos() {
            let t = ((ptr.x - track_left) / track_w).clamp(0.0, 1.0);
            let raw = min + t * span;
            let snapped = if let Some(u) = unity_mark {
                if (raw - u).abs() < span * 0.015 {
                    u
                } else {
                    raw
                }
            } else {
                raw
            };
            if (*value - snapped).abs() > 0.0005 {
                *value = snapped;
                response.mark_changed();
            }
        }
    }

    if response.double_clicked() {
        if let Some(u) = unity_mark {
            *value = u;
            response.mark_changed();
        }
    }

    // Track visual position: immediate 1:1 while dragging, silky exponential glide on double-click/programmatic change
    let visual_val = if response.dragged() {
        anim.reset_smooth(id.with("val"), *value, 22.0);
        *value
    } else {
        anim.smooth(id.with("val"), *value, 22.0)
    };

    let hover = anim.smooth(
        id.with("hov"),
        if response.hovered() || response.dragged() {
            1.0
        } else {
            0.0
        },
        20.0,
    );

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let cy = rect.center().y;
        let track_h = 4.0;
        let track_rect = Rect::from_min_max(
            pos2(track_left, cy - track_h * 0.5),
            pos2(track_right, cy + track_h * 0.5),
        );

        // Recessed sleek 4px track
        p.rect_filled(track_rect, CornerRadius::same(2), Color32::from_rgb(30, 34, 46));

        // Quiet unity notch at 100%
        if let Some(u) = unity_mark {
            let ut = ((u - min) / span).clamp(0.0, 1.0);
            let ux = track_left + ut * track_w;
            p.line_segment(
                [pos2(ux, cy - 5.0), pos2(ux, cy + 5.0)],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 32)),
            );
        }

        let t = ((visual_val - min) / span).clamp(0.0, 1.0);
        let knob_x = track_left + t * track_w;
        let fill_col = if active_tint {
            accent
        } else {
            Color32::from_rgb(76, 84, 102)
        };

        if knob_x > track_left + 1.0 {
            let fill_rect = Rect::from_min_max(
                pos2(track_left, cy - track_h * 0.5),
                pos2(knob_x, cy + track_h * 0.5),
            );
            // Soft ambient glow under active fill
            if active_tint && hover > 0.02 {
                p.rect_filled(
                    fill_rect.expand2(vec2(0.0, 1.5)),
                    CornerRadius::same(3),
                    Color32::from_rgba_unmultiplied(
                        fill_col.r(),
                        fill_col.g(),
                        fill_col.b(),
                        (hover * 52.0).round() as u8,
                    ),
                );
            }
            p.rect_filled(fill_rect, CornerRadius::same(2), fill_col);
        }

        // Thumb expands smoothly from 4.6px -> 6.6px on hover/drag
        let knob_r = 4.6 + hover * 2.0;
        let knob_center = pos2(knob_x, cy);
        if hover > 0.02 {
            p.circle_filled(
                knob_center,
                knob_r + 3.5 * hover,
                Color32::from_rgba_unmultiplied(
                    fill_col.r(),
                    fill_col.g(),
                    fill_col.b(),
                    (hover * 44.0).round() as u8,
                ),
            );
        }
        p.circle_filled(
            knob_center,
            knob_r,
            if active_tint {
                Color32::from_rgb(245, 247, 250)
            } else {
                Color32::from_rgb(168, 176, 192)
            },
        );
    }

    response
}

/// Ultra-thin sleek liquid continuous VU bar (no chunky segmented blocks!)
/// with smooth blue->emerald->amber gradient fill + tiny floating peak dot.
pub fn liquid_vu_bar(ui: &mut Ui, state: &LiquidVuState, enabled: bool, muted: bool, accent: Color32) {
    let w = ui.available_width().max(48.0);
    let h = 4.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }

    let p = ui.painter();
    let track_col = if muted {
        Color32::from_rgb(44, 28, 34)
    } else if enabled {
        palette::VU_TRACK
    } else {
        Color32::from_rgb(22, 25, 34)
    };
    p.rect_filled(rect, CornerRadius::same(2), track_col);

    if !enabled || muted {
        return;
    }

    let lvl = state.level.clamp(0.0, 1.0);
    if lvl > 0.004 {
        let fill_w = (rect.width() * lvl).max(4.0);
        let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
        let fill_col = if lvl > 0.88 {
            palette::ACCENT_CORAL
        } else if lvl > 0.72 {
            lerp_color(accent, palette::ACCENT_AMBER, (lvl - 0.72) / 0.16)
        } else {
            accent
        };
        p.rect_filled(fill_rect, CornerRadius::same(2), fill_col);
    }

    // Tiny floating peak dot
    let peak = state.peak.clamp(0.0, 1.0);
    if peak > 0.025 {
        let px = rect.left() + (rect.width() - 3.0) * peak + 1.5;
        let peak_col = if peak > 0.88 {
            palette::ACCENT_CORAL
        } else if peak > 0.72 {
            palette::ACCENT_AMBER
        } else {
            Color32::from_rgb(226, 234, 248)
        };
        p.circle_filled(pos2(px, rect.center().y), 2.1, peak_col);
    }
}

/// Thin animated progress bar for file transfers.
pub fn smooth_progress_bar(ui: &mut Ui, anim: &mut AnimEngine, id: Id, fraction: f32, color: Color32) {
    let w = ui.available_width().max(40.0);
    let h = 3.5;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let smooth_frac = anim.smooth(id, fraction.clamp(0.0, 1.0), 14.0);
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(2), palette::VU_TRACK);
    if smooth_frac > 0.004 {
        let fill = Rect::from_min_size(rect.min, vec2((rect.width() * smooth_frac).max(4.0), h));
        p.rect_filled(fill, CornerRadius::same(2), color);
    }
}

/// Breathing status dot with calm animated pulse halo when `breathing` is true.
pub fn breathing_dot(ui: &mut Ui, color: Color32, breathing: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let c = rect.center();
    if breathing {
        let t = ui.ctx().input(|i| i.time) as f32;
        let wave = (t * 2.4).sin() * 0.5 + 0.5; // 0..1 gentle breathing
        let halo_r = 4.2 + wave * 2.2;
        let alpha = (28.0 + (1.0 - wave) * 44.0).round() as u8;
        p.circle_filled(
            c,
            halo_r,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha),
        );
    }
    p.circle_filled(c, 3.3, color);
}

/// Minimalist mute/unmute icon button with painted speaker + diagonal slash when muted.
pub fn mute_icon_button(
    ui: &mut Ui,
    anim: &mut AnimEngine,
    id: Id,
    muted: &mut bool,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui
        .push_id(id, |ui| ui.allocate_exact_size(vec2(26.0, 22.0), Sense::click()))
        .inner;
    let hov = anim.smooth(
        id.with("hov"),
        if resp.hovered() { 1.0 } else { 0.0 },
        18.0,
    );
    let toggled = resp.clicked();
    if toggled {
        *muted = !*muted;
    }
    resp.on_hover_text(tooltip);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if *muted {
            palette::ACCENT_CORAL_SOFT
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, (hov * 18.0).round() as u8)
        };
        let border = if *muted {
            palette::ACCENT_CORAL_BORDER
        } else if hov > 0.05 {
            palette::HAIRLINE
        } else {
            Color32::TRANSPARENT
        };
        p.rect(
            rect,
            CornerRadius::same(6),
            bg,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );

        let icon_col = if *muted {
            palette::ACCENT_CORAL
        } else {
            lerp_color(palette::TEXT_MUTED, palette::TEXT_PRIMARY, hov)
        };
        let c = rect.center();
        let s = 12.0;
        let o = pos2(c.x - s * 0.5, c.y - s * 0.5);

        // Mini speaker cone
        p.rect_filled(
            Rect::from_min_max(
                pos2(o.x + s * 0.10, o.y + s * 0.36),
                pos2(o.x + s * 0.30, o.y + s * 0.64),
            ),
            CornerRadius::same(1),
            icon_col,
        );
        p.add(egui::Shape::convex_polygon(
            vec![
                pos2(o.x + s * 0.28, o.y + s * 0.36),
                pos2(o.x + s * 0.56, o.y + s * 0.16),
                pos2(o.x + s * 0.56, o.y + s * 0.84),
                pos2(o.x + s * 0.28, o.y + s * 0.64),
            ],
            icon_col,
            Stroke::NONE,
        ));

        let st = Stroke::new(1.4_f32, icon_col);
        if *muted {
            // Crisp diagonal mute cross
            p.line_segment(
                [pos2(o.x + s * 0.66, o.y + s * 0.32), pos2(o.x + s * 0.94, o.y + s * 0.68)],
                st,
            );
            p.line_segment(
                [pos2(o.x + s * 0.94, o.y + s * 0.32), pos2(o.x + s * 0.66, o.y + s * 0.68)],
                st,
            );
        } else {
            // Subtle sound wave
            p.line_segment(
                [pos2(o.x + s * 0.72, o.y + s * 0.34), pos2(o.x + s * 0.82, o.y + s * 0.50)],
                st,
            );
            p.line_segment(
                [pos2(o.x + s * 0.82, o.y + s * 0.50), pos2(o.x + s * 0.72, o.y + s * 0.66)],
                st,
            );
        }
    }

    toggled
}

/// Minimalist rotating circular refresh icon button.
pub fn refresh_icon_button(
    ui: &mut Ui,
    anim: &mut AnimEngine,
    id: Id,
    spin_turns: &mut f32,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui
        .push_id(id, |ui| ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click()))
        .inner;
    let hov = anim.smooth(
        id.with("hov"),
        if resp.hovered() { 1.0 } else { 0.0 },
        18.0,
    );
    let clicked = resp.clicked();
    if clicked {
        *spin_turns += 1.0;
    }
    let angle = anim.smooth(id.with("spin"), *spin_turns * 2.0 * PI, 10.0);
    resp.on_hover_text(tooltip);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(
            rect,
            CornerRadius::same(8),
            lerp_color(palette::BG_ELEVATED, palette::BG_CONTROL_HOVER, hov),
            Stroke::new(1.0_f32, lerp_color(palette::HAIRLINE, palette::HAIRLINE_STRONG, hov)),
            StrokeKind::Inside,
        );

        let col = lerp_color(palette::TEXT_SECONDARY, palette::TEXT_PRIMARY, hov);
        let c = rect.center();
        let r = 5.4;
        let pts: Vec<Pos2> = (0..=14)
            .map(|i| {
                let a = angle - 0.55 + (i as f32 / 14.0) * (1.65 * PI);
                pos2(c.x + a.cos() * r, c.y + a.sin() * r)
            })
            .collect();
        if let Some(&tip) = pts.last() {
            let tip_a = angle - 0.55 + 1.65 * PI;
            let tang = vec2(-tip_a.sin(), tip_a.cos());
            let rad = vec2(tip_a.cos(), tip_a.sin());
            p.line_segment([tip, tip - tang * 3.0 + rad * 1.5], Stroke::new(1.4_f32, col));
            p.line_segment([tip, tip - tang * 3.0 - rad * 2.2], Stroke::new(1.4_f32, col));
        }
        p.add(egui::Shape::line(pts, Stroke::new(1.4_f32, col)));
    }

    clicked
}

/// Clean painted chevron rotating smoothly between down (`open=0.0`) and up (`open=1.0`).
pub fn draw_chevron(ui: &mut Ui, open_t: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let c = rect.center();
    let dy = 2.0 * (1.0 - 2.0 * open_t.clamp(0.0, 1.0));
    let s = Stroke::new(1.4_f32, color);
    ui.painter().add(egui::Shape::line(
        vec![
            pos2(c.x - 3.5, c.y - dy * 0.5),
            pos2(c.x, c.y + dy),
            pos2(c.x + 3.5, c.y - dy * 0.5),
        ],
        s,
    ));
}

// ---------------------------------------------------------------------------
// Crisp Minimalist Painted Vector Icons (zero emoji tofu!)
// ---------------------------------------------------------------------------

pub fn draw_speaker_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.4_f32, color);

    p.rect_filled(
        Rect::from_min_max(
            pos2(o.x + s * 0.14, o.y + s * 0.37),
            pos2(o.x + s * 0.33, o.y + s * 0.63),
        ),
        CornerRadius::same(1),
        color,
    );
    p.add(egui::Shape::convex_polygon(
        vec![
            pos2(o.x + s * 0.31, o.y + s * 0.37),
            pos2(o.x + s * 0.55, o.y + s * 0.19),
            pos2(o.x + s * 0.55, o.y + s * 0.81),
            pos2(o.x + s * 0.31, o.y + s * 0.63),
        ],
        color,
        Stroke::NONE,
    ));
    p.line_segment(
        [pos2(o.x + s * 0.69, o.y + s * 0.36), pos2(o.x + s * 0.76, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.76, o.y + s * 0.50), pos2(o.x + s * 0.69, o.y + s * 0.64)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.81, o.y + s * 0.25), pos2(o.x + s * 0.89, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.89, o.y + s * 0.50), pos2(o.x + s * 0.81, o.y + s * 0.75)],
        stroke,
    );
}

pub fn draw_headphones_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let pts: Vec<Pos2> = (0..=10)
        .map(|i| {
            let a = PI + (i as f32 / 10.0) * PI;
            pos2(o.x + s * 0.50 + a.cos() * s * 0.34, o.y + s * 0.54 + a.sin() * s * 0.34)
        })
        .collect();
    p.add(egui::Shape::line(pts, Stroke::new(1.5_f32, color)));
    p.rect_filled(
        Rect::from_min_max(
            pos2(o.x + s * 0.13, o.y + s * 0.50),
            pos2(o.x + s * 0.28, o.y + s * 0.81),
        ),
        CornerRadius::same(3),
        color,
    );
    p.rect_filled(
        Rect::from_min_max(
            pos2(o.x + s * 0.72, o.y + s * 0.50),
            pos2(o.x + s * 0.87, o.y + s * 0.81),
        ),
        CornerRadius::same(3),
        color,
    );
}

pub fn draw_mic_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.4_f32, color);

    p.rect_filled(
        Rect::from_min_max(
            pos2(o.x + s * 0.36, o.y + s * 0.14),
            pos2(o.x + s * 0.64, o.y + s * 0.55),
        ),
        CornerRadius::same(5),
        color,
    );
    let cradle: Vec<Pos2> = (0..=8)
        .map(|i| {
            let a = (i as f32 / 8.0) * PI;
            pos2(o.x + s * 0.50 + a.cos() * s * 0.25, o.y + s * 0.45 + a.sin() * s * 0.24)
        })
        .collect();
    p.add(egui::Shape::line(cradle, stroke));
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.69), pos2(o.x + s * 0.50, o.y + s * 0.86)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.33, o.y + s * 0.86), pos2(o.x + s * 0.67, o.y + s * 0.86)],
        stroke,
    );
}

pub fn draw_virtual_mic_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.4_f32, color);

    p.circle_stroke(pos2(o.x + s * 0.25, o.y + s * 0.50), s * 0.15, stroke);
    p.circle_filled(pos2(o.x + s * 0.75, o.y + s * 0.50), s * 0.15, color);
    p.line_segment(
        [pos2(o.x + s * 0.40, o.y + s * 0.50), pos2(o.x + s * 0.59, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.37), pos2(o.x + s * 0.60, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.63), pos2(o.x + s * 0.60, o.y + s * 0.50)],
        stroke,
    );
}

pub fn draw_drop_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.6_f32, color);

    p.add(egui::Shape::line(
        vec![
            pos2(o.x + s * 0.18, o.y + s * 0.64),
            pos2(o.x + s * 0.18, o.y + s * 0.84),
            pos2(o.x + s * 0.82, o.y + s * 0.84),
            pos2(o.x + s * 0.82, o.y + s * 0.64),
        ],
        stroke,
    ));
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.65), pos2(o.x + s * 0.50, o.y + s * 0.20)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.32, o.y + s * 0.37), pos2(o.x + s * 0.50, o.y + s * 0.19)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.68, o.y + s * 0.37), pos2(o.x + s * 0.50, o.y + s * 0.19)],
        stroke,
    );
}

// ---------------------------------------------------------------------------
// Formatting & Safe Bounded Preview Helpers
// ---------------------------------------------------------------------------

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed(bps: f64) -> String {
    if bps <= 1.0 {
        return "0 KB/s".to_owned();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bps >= MB {
        format!("{:.1} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.0} KB/s", bps / KB)
    } else {
        format!("{bps:.0} B/s")
    }
}

pub fn format_kbps(kbps: f32) -> String {
    if kbps >= 1000.0 {
        format!("{:.2}M", kbps / 1000.0)
    } else {
        format!("{:.0}k", kbps.max(0.0))
    }
}

/// Truncates a string cleanly by Unicode scalar count (UTF-8 safe for Chinese).
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    for ch in chars.by_ref().take(max_chars) {
        out.push(ch);
    }
    if chars.next().is_some() && max_chars >= 4 {
        out.pop();
        out.push('…');
    }
    out
}

/// Builds a bounded, sanitized single-line preview directly from the prefix of `text`
/// without allocating or scanning the entire string (safe for large clipboard payloads).
/// Collapses whitespace/control chars and strips Unicode Bidi override characters.
pub fn sanitize_preview(text: &str, max_chars: usize) -> String {
    let limit = max_chars.clamp(4, 256);
    let mut out = String::with_capacity(limit.min(text.len()).saturating_add(4));
    let mut count = 0usize;
    let mut truncated = false;

    for ch in text.chars() {
        if matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{007F}') {
            continue;
        }
        let mapped = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };

        if count >= limit {
            truncated = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }

    if truncated {
        out.pop();
        out.push('…');
    }
    out
}

/// Truncates a filesystem path keeping the start and tail folder name readable.
pub fn truncate_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars || max_chars < 10 {
        return path.to_owned();
    }
    let head_len = max_chars / 3;
    let tail_len = max_chars - head_len - 1;
    let head: String = path.chars().take(head_len).collect();
    let tail: String = path.chars().skip(count - tail_len).collect();
    format!("{head}…{tail}")
}

pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| -> u8 { (u as f32 + (v as f32 - u as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_helpers_produce_clean_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_speed(2.5 * 1024.0 * 1024.0), "2.5 MB/s");
        assert_eq!(format_kbps(1536.0), "1.54M");
        assert_eq!(format_kbps(768.0), "768k");
    }

    #[test]
    fn utf8_safe_truncation_handles_chinese() {
        let s = "这是一个非常长的中文设备名称用于测试截断安全";
        let truncated = truncate_chars(s, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('…'));

        let path = r"C:\Users\Administrator\Downloads\LanBridge\非常长的子文件夹名称";
        let tp = truncate_path(path, 24);
        assert!(tp.chars().count() <= 24);
        assert!(tp.contains('…'));
    }

    #[test]
    fn sanitize_preview_bounds_large_text_and_strips_bidi() {
        let huge = "A\nB".repeat(200_000);
        let preview = sanitize_preview(&huge, 44);
        assert_eq!(preview.chars().count(), 44);
        assert!(preview.ends_with('…'));
        assert!(!preview.contains('\n'));

        let spoof = "invoice\u{202E}fdp.exe\r\nnext";
        let clean = sanitize_preview(spoof, 64);
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\n'));
        assert_eq!(clean, "invoicefdp.exe  next");
    }
}
