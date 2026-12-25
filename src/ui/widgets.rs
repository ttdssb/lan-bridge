use egui::{
    Color32, CornerRadius, Id, Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui,
    pos2, vec2,
};

use super::theme::palette;

/// Per-channel smoothed VU level & peak-hold tracker for buttery 30fps studio meters.
#[derive(Debug, Clone, Default)]
pub struct VuMeterState {
    pub smooth_level: f32,
    pub peak_level: f32,
    peak_hold_ticks: u8,
}

impl VuMeterState {
    pub fn update(&mut self, raw_level: f32, active: bool) {
        let target = if active {
            // Slight perceptual curve so quiet speech/music is still nicely visible on the meter.
            raw_level.clamp(0.0, 1.0).powf(0.68)
        } else {
            0.0
        };

        // Fast attack, smooth decay
        if target >= self.smooth_level {
            self.smooth_level = self.smooth_level * 0.25 + target * 0.75;
        } else {
            self.smooth_level = (self.smooth_level * 0.84).max(target);
            if self.smooth_level < 0.004 {
                self.smooth_level = 0.0;
            }
        }

        // Peak hold with gentle falloff
        if self.smooth_level >= self.peak_level {
            self.peak_level = self.smooth_level;
            self.peak_hold_ticks = 16; // ~0.5s hold at 30fps
        } else if self.peak_hold_ticks > 0 {
            self.peak_hold_ticks -= 1;
        } else {
            self.peak_level = (self.peak_level - 0.028).max(self.smooth_level);
        }
    }
}

/// Modern desktop pill toggle switch with smooth animated thumb.
pub fn toggle_switch(ui: &mut Ui, on: &mut bool, active_color: Color32) -> Response {
    let desired_size = vec2(36.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
        let radius = rect.height() * 0.5;

        let track_color = lerp_color(Color32::from_rgb(45, 55, 74), active_color, how_on);
        let border_color = if response.hovered() {
            Color32::from_rgba_unmultiplied(255, 255, 255, 100)
        } else {
            lerp_color(palette::BORDER_STRONG, active_color, how_on * 0.6)
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(radius.round() as u8),
            track_color,
            Stroke::new(1.0_f32, border_color),
            StrokeKind::Inside,
        );

        let pad = 2.5;
        let thumb_r = radius - pad;
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let center = pos2(cx, rect.center().y);

        // Subtle thumb halo + crisp white knob
        painter.circle_filled(
            center + vec2(0.0, 0.5),
            thumb_r + 0.5,
            Color32::from_black_alpha(55),
        );
        painter.circle_filled(center, thumb_r, Color32::from_rgb(245, 248, 252));
    }

    response
}

/// Segmented horizontal studio LED VU meter inside a recessed hardware trough,
/// with green -> amber -> red gradient & peak-hold indicator.
pub fn vu_meter(ui: &mut Ui, state: &VuMeterState, enabled: bool, muted: bool) {
    let width = ui.available_width().max(60.0);
    let height = 14.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());

    if !ui.is_rect_visible(rect) {
        return;
    }

    let painter = ui.painter();

    // Recessed studio meter trough so all 4 meters read clearly even at idle
    painter.rect(
        rect,
        CornerRadius::same(4),
        palette::BG_SURFACE,
        Stroke::new(1.0_f32, palette::BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(vec2(3.0, 2.5));
    let segments: usize = 24;
    let gap = 2.0;
    let seg_w = ((inner.width() - gap * (segments as f32 - 1.0)) / segments as f32).max(2.0);
    let active_live = enabled && !muted;

    let lit_count = if active_live {
        (state.smooth_level.clamp(0.0, 1.0) * segments as f32).round() as usize
    } else {
        0
    };

    let peak_idx = if active_live && state.peak_level > 0.03 {
        Some(
            ((state.peak_level.clamp(0.0, 1.0) * segments as f32).ceil() as usize)
                .saturating_sub(1)
                .min(segments - 1),
        )
    } else {
        None
    };

    for i in 0..segments {
        let x0 = inner.left() + i as f32 * (seg_w + gap);
        let seg_rect = Rect::from_min_size(pos2(x0, inner.top()), vec2(seg_w, inner.height()));
        let base_color = if i < 15 {
            palette::VU_GREEN
        } else if i < 20 {
            palette::VU_AMBER
        } else {
            palette::VU_RED
        };

        let color = if i < lit_count {
            base_color
        } else if peak_idx == Some(i) {
            Color32::from_rgba_unmultiplied(base_color.r(), base_color.g(), base_color.b(), 235)
        } else if !enabled {
            palette::VU_OFF_DISABLED
        } else if muted {
            palette::VU_OFF_MUTED
        } else {
            palette::VU_OFF
        };

        painter.rect_filled(seg_rect, CornerRadius::same(2), color);
    }
}

/// Studio-style volume control row: 0%..=200% custom fader with 100% unity notch,
/// double-click reset to 100%, monospace percentage readout, and Mute button.
/// Returns `(volume_changed, mute_toggled)`.
pub fn volume_control(
    ui: &mut Ui,
    id_salt: &str,
    volume: &mut f32,
    muted: &mut bool,
    accent: Color32,
    enabled: bool,
    mute_tooltip: &str,
) -> (bool, bool) {
    let mut volume_changed = false;
    let mut mute_toggled = false;

    let total_w = ui.available_width().max(140.0);
    let readout_w = 42.0;
    let mute_w = 56.0;
    let spacing = 6.0;
    let slider_w = (total_w - readout_w - mute_w - spacing * 2.0).max(54.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = spacing;

        // 1. Custom 0%..=200% studio slider with center 100% tick mark & double-click reset
        let slider_resp = studio_slider(
            ui,
            Id::new(id_salt).with("vol_slider"),
            slider_w,
            volume,
            0.0..=2.0,
            Some(1.0),
            if *muted {
                palette::TEXT_MUTED
            } else if enabled {
                accent
            } else {
                palette::BORDER_STRONG
            },
        );
        if slider_resp.changed() {
            volume_changed = true;
        }
        if slider_resp.double_clicked() {
            *volume = 1.0;
            volume_changed = true;
        }
        slider_resp.on_hover_text("拖动调节音量 (0% - 200%)，双击恢复 100%");

        // 2. Monospace percentage readout (click/double-click resets to 100%)
        let pct = (*volume * 100.0).round() as i32;
        let pct_color = if *muted {
            palette::ACCENT_CORAL
        } else if pct > 130 {
            palette::ACCENT_AMBER
        } else if enabled {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_MUTED
        };
        let pct_resp = ui.add_sized(
            vec2(readout_w, 22.0),
            egui::Button::new(
                RichText::new(format!("{pct}%"))
                    .monospace()
                    .size(11.5)
                    .color(pct_color),
            )
            .fill(palette::BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(5)),
        );
        if pct_resp.double_clicked() {
            *volume = 1.0;
            volume_changed = true;
        }
        pct_resp.on_hover_text("双击恢复 100%");

        // 3. Mute / Unmute button
        let (mute_label, mute_fg, mute_bg, mute_border) = if *muted {
            (
                "已静音",
                palette::ACCENT_CORAL,
                palette::TINT_CORAL_BG,
                palette::TINT_CORAL_BORDER,
            )
        } else {
            (
                "静音",
                palette::TEXT_SECONDARY,
                palette::BG_BUTTON,
                palette::BORDER_SUBTLE,
            )
        };
        let mute_btn = ui
            .add_sized(
                vec2(mute_w, 22.0),
                egui::Button::new(RichText::new(mute_label).size(11.5).color(mute_fg))
                    .fill(mute_bg)
                    .stroke(Stroke::new(1.0_f32, mute_border))
                    .corner_radius(CornerRadius::same(5)),
            )
            .on_hover_text(mute_tooltip);
        if mute_btn.clicked() {
            *muted = !*muted;
            mute_toggled = true;
        }
    });

    (volume_changed, mute_toggled)
}

/// Reusable precision dark-studio horizontal slider with optional unity notch.
pub fn studio_slider(
    ui: &mut Ui,
    id: Id,
    width: f32,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    unity_mark: Option<f32>,
    accent: Color32,
) -> Response {
    let height = 22.0;
    let (rect, mut response) = ui
        .push_id(id, |ui| {
            ui.allocate_exact_size(vec2(width, height), Sense::click_and_drag())
        })
        .inner;

    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(f32::EPSILON);

    let pad_x = 7.0;
    let track_left = rect.left() + pad_x;
    let track_right = (rect.right() - pad_x).max(track_left + 1.0);
    let track_w = track_right - track_left;

    if (response.dragged() || response.clicked()) && !response.double_clicked() {
        if let Some(pointer_pos) = response.interact_pointer_pos() {
            let t = ((pointer_pos.x - track_left) / track_w).clamp(0.0, 1.0);
            let new_val = min + t * span;
            // Gentle magnetic snap near unity (1.0) when dragging
            let snapped = if let Some(u) = unity_mark {
                if (new_val - u).abs() < span * 0.015 {
                    u
                } else {
                    new_val
                }
            } else {
                new_val
            };
            if (*value - snapped).abs() > 0.0005 {
                *value = snapped;
                response.mark_changed();
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let cy = rect.center().y;
        let track_h = 4.5;
        let track_rect = Rect::from_min_max(
            pos2(track_left, cy - track_h * 0.5),
            pos2(track_right, cy + track_h * 0.5),
        );

        // Background track (crisp recessed rail against dark card surface)
        painter.rect(
            track_rect,
            CornerRadius::same(3),
            palette::BG_SURFACE,
            Stroke::new(1.0_f32, palette::BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        // Optional unity-gain notch (e.g. 100%)
        if let Some(u) = unity_mark {
            let ut = ((u - min) / span).clamp(0.0, 1.0);
            let ux = track_left + ut * track_w;
            painter.line_segment(
                [pos2(ux, cy - 6.5), pos2(ux, cy + 6.5)],
                Stroke::new(1.0_f32, palette::BORDER_STRONG),
            );
        }

        // Filled active track
        let t = ((*value - min) / span).clamp(0.0, 1.0);
        let knob_x = track_left + t * track_w;
        if knob_x > track_left + 1.0 {
            let fill_rect = Rect::from_min_max(
                pos2(track_left, cy - track_h * 0.5),
                pos2(knob_x, cy + track_h * 0.5),
            );
            painter.rect_filled(fill_rect, CornerRadius::same(3), accent);
        }

        // Thumb knob
        let hovered = response.hovered() || response.dragged();
        let knob_r = if hovered { 6.5 } else { 5.5 };
        if hovered {
            painter.circle_filled(
                pos2(knob_x, cy),
                knob_r + 3.0,
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 45),
            );
        }
        painter.circle_filled(pos2(knob_x, cy), knob_r, Color32::from_rgb(241, 245, 249));
        painter.circle_stroke(pos2(knob_x, cy), knob_r, Stroke::new(1.5_f32, accent));
    }

    response
}

/// Compact rounded semantic badge pill.
pub fn status_badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).color(fg));
        });
}

/// Thin smooth progress bar with rounded ends.
pub fn progress_bar(ui: &mut Ui, fraction: f32, color: Color32) {
    let w = ui.available_width().max(40.0);
    let h = 5.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(31, 39, 54));
    let frac = fraction.clamp(0.0, 1.0);
    if frac > 0.002 {
        let fill = Rect::from_min_size(rect.min, vec2((rect.width() * frac).max(4.0), h));
        painter.rect_filled(fill, CornerRadius::same(3), color);
    }
}

/// Painted status dot with optional soft outer glow halo.
pub fn status_dot(ui: &mut Ui, color: Color32, glow: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let c = rect.center();
    let painter = ui.painter();
    if glow {
        painter.circle_filled(
            c,
            5.0,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 58),
        );
    }
    painter.circle_filled(c, 3.0, color);
}

// ---------------------------------------------------------------------------
// Crisp Custom Vector Icons (painted via egui::Painter — zero emoji tofu!)
// ---------------------------------------------------------------------------

/// LanBridge dual-node wave emblem in the top header.
pub fn draw_brand_logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(6),
        palette::TINT_SKY_BG,
        Stroke::new(1.0_f32, palette::TINT_SKY_BORDER),
        StrokeKind::Inside,
    );

    let c = rect.center();
    let r = size * 0.13;
    let left_node = pos2(c.x - size * 0.22, c.y);
    let right_node = pos2(c.x + size * 0.22, c.y);

    // Bridge arcs
    p.line_segment(
        [pos2(left_node.x + r, c.y - 2.5), pos2(right_node.x - r, c.y - 2.5)],
        Stroke::new(1.5_f32, palette::ACCENT_SKY),
    );
    p.line_segment(
        [pos2(left_node.x + r, c.y + 2.5), pos2(right_node.x - r, c.y + 2.5)],
        Stroke::new(1.5_f32, palette::ACCENT_EMERALD),
    );
    p.circle_filled(left_node, r, palette::ACCENT_SKY);
    p.circle_filled(right_node, r, palette::ACCENT_EMERALD);
}

/// Speaker + outgoing waves icon (Send System Audio).
pub fn draw_speaker_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.5_f32, color);

    // Speaker body + cone
    let body = Rect::from_min_max(
        pos2(o.x + s * 0.14, o.y + s * 0.36),
        pos2(o.x + s * 0.34, o.y + s * 0.64),
    );
    p.rect_filled(body, CornerRadius::same(1), color);
    p.add(egui::Shape::convex_polygon(
        vec![
            pos2(o.x + s * 0.32, o.y + s * 0.36),
            pos2(o.x + s * 0.56, o.y + s * 0.18),
            pos2(o.x + s * 0.56, o.y + s * 0.82),
            pos2(o.x + s * 0.32, o.y + s * 0.64),
        ],
        color,
        Stroke::NONE,
    ));

    // Sound waves
    p.line_segment(
        [pos2(o.x + s * 0.68, o.y + s * 0.36), pos2(o.x + s * 0.74, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.74, o.y + s * 0.50), pos2(o.x + s * 0.68, o.y + s * 0.64)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.80, o.y + s * 0.25), pos2(o.x + s * 0.88, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.88, o.y + s * 0.50), pos2(o.x + s * 0.80, o.y + s * 0.75)],
        stroke,
    );
}

/// Studio headphones icon (Receive Remote System Audio).
pub fn draw_headphones_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.6_f32, color);

    // Headband arch using smooth polyline
    let pts: Vec<Pos2> = (0..=10)
        .map(|i| {
            let angle = std::f32::consts::PI + (i as f32 / 10.0) * std::f32::consts::PI;
            pos2(
                o.x + s * 0.50 + angle.cos() * (s * 0.34),
                o.y + s * 0.54 + angle.sin() * (s * 0.34),
            )
        })
        .collect();
    p.add(egui::Shape::line(pts, stroke));

    // Left & right earcups
    let left_cup = Rect::from_min_max(
        pos2(o.x + s * 0.12, o.y + s * 0.50),
        pos2(o.x + s * 0.28, o.y + s * 0.82),
    );
    let right_cup = Rect::from_min_max(
        pos2(o.x + s * 0.72, o.y + s * 0.50),
        pos2(o.x + s * 0.88, o.y + s * 0.82),
    );
    p.rect_filled(left_cup, CornerRadius::same(3), color);
    p.rect_filled(right_cup, CornerRadius::same(3), color);
}

/// Studio capsule microphone icon (Send Local Mic).
pub fn draw_mic_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.5_f32, color);

    // Capsule
    let capsule = Rect::from_min_max(
        pos2(o.x + s * 0.36, o.y + s * 0.14),
        pos2(o.x + s * 0.64, o.y + s * 0.56),
    );
    p.rect_filled(capsule, CornerRadius::same(5), color);

    // U-cradle arc
    let cradle: Vec<Pos2> = (0..=8)
        .map(|i| {
            let angle = (i as f32 / 8.0) * std::f32::consts::PI;
            pos2(
                o.x + s * 0.50 + angle.cos() * (s * 0.25),
                o.y + s * 0.46 + angle.sin() * (s * 0.24),
            )
        })
        .collect();
    p.add(egui::Shape::line(cradle, stroke));

    // Stem + base
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.70), pos2(o.x + s * 0.50, o.y + s * 0.86)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.32, o.y + s * 0.86), pos2(o.x + s * 0.68, o.y + s * 0.86)],
        stroke,
    );
}

/// Virtual cable / remote mic output icon (Receive Remote Mic).
pub fn draw_virtual_mic_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.5_f32, color);

    // Audio jack / virtual routing nodes
    p.circle_stroke(pos2(o.x + s * 0.26, o.y + s * 0.50), s * 0.16, stroke);
    p.circle_filled(pos2(o.x + s * 0.74, o.y + s * 0.50), s * 0.16, color);
    p.line_segment(
        [pos2(o.x + s * 0.42, o.y + s * 0.50), pos2(o.x + s * 0.58, o.y + s * 0.50)],
        stroke,
    );
    // Arrowhead pointing into output node
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.36), pos2(o.x + s * 0.60, o.y + s * 0.50)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.64), pos2(o.x + s * 0.60, o.y + s * 0.50)],
        stroke,
    );
}

/// Dropzone tray + upward arrow icon.
pub fn draw_drop_icon(ui: &mut Ui, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let s = size;
    let o = rect.min;
    let stroke = Stroke::new(1.7_f32, color);

    // Tray bottom
    p.add(egui::Shape::line(
        vec![
            pos2(o.x + s * 0.16, o.y + s * 0.62),
            pos2(o.x + s * 0.16, o.y + s * 0.84),
            pos2(o.x + s * 0.84, o.y + s * 0.84),
            pos2(o.x + s * 0.84, o.y + s * 0.62),
        ],
        stroke,
    ));

    // Upward arrow shaft + head
    p.line_segment(
        [pos2(o.x + s * 0.50, o.y + s * 0.66), pos2(o.x + s * 0.50, o.y + s * 0.20)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.30, o.y + s * 0.38), pos2(o.x + s * 0.50, o.y + s * 0.18)],
        stroke,
    );
    p.line_segment(
        [pos2(o.x + s * 0.70, o.y + s * 0.38), pos2(o.x + s * 0.50, o.y + s * 0.18)],
        stroke,
    );
}

// ---------------------------------------------------------------------------
// Formatting & String Helpers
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

/// Truncates a string cleanly by Unicode scalar count so Chinese text never breaks UTF-8 boundaries.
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
        // Strip Unicode Bidi override/isolate spoofing chars and DEL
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

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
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

    #[test]
    fn vu_meter_tracks_peak_and_decays() {
        let mut vu = VuMeterState::default();
        vu.update(0.8, true);
        assert!(vu.smooth_level > 0.5);
        assert!(vu.peak_level >= vu.smooth_level);
        for _ in 0..40 {
            vu.update(0.0, true);
        }
        assert!(vu.smooth_level < 0.05);
    }
}
