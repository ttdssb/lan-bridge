use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow, Stroke,
    Style, TextStyle, Visuals,
};

/// Minimalist matte-obsidian palette inspired by Apple / Linear / Raycast.
pub mod palette {
    use egui::Color32;

    const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
        Color32::from_rgba_premultiplied(
            ((r as u16 * a as u16 + 127) / 255) as u8,
            ((g as u16 * a as u16 + 127) / 255) as u8,
            ((b as u16 * a as u16 + 127) / 255) as u8,
            a,
        )
    }

    // Matte obsidian surfaces
    pub const BG_CANVAS: Color32 = Color32::from_rgb(11, 12, 16); // #0B0C10
    pub const BG_ELEVATED: Color32 = Color32::from_rgb(19, 21, 27); // #13151B
    pub const BG_SUBTLE_BAR: Color32 = Color32::from_rgb(16, 18, 24); // #101218
    pub const BG_CONTROL: Color32 = Color32::from_rgb(26, 29, 38); // #1A1D26
    pub const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(34, 38, 50); // #222632
    pub const BG_CONTROL_ACTIVE: Color32 = Color32::from_rgb(42, 47, 62); // #2A2F3E
    pub const BG_PILL_ACTIVE: Color32 = Color32::from_rgb(31, 36, 48); // #1F2430
    pub const BG_INPUT: Color32 = Color32::from_rgb(14, 16, 22); // #0E1016

    // Razor-thin hairline borders
    pub const HAIRLINE: Color32 = rgba(255, 255, 255, 16); // ~0.06
    pub const HAIRLINE_DIVIDER: Color32 = rgba(255, 255, 255, 13);
    pub const HAIRLINE_STRONG: Color32 = rgba(255, 255, 255, 28);

    // Crisp monochrome text hierarchy
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(243, 244, 246); // #F3F4F6
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(139, 147, 163); // #8B93A3
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(92, 99, 115); // #5C6373

    // Restrained semantic accents (ONE primary studio blue + calm emerald for live/ready dots)
    pub const ACCENT_BLUE: Color32 = Color32::from_rgb(79, 140, 255); // #4F8CFF
    pub const ACCENT_BLUE_SOFT: Color32 = rgba(79, 140, 255, 28);
    pub const ACCENT_BLUE_BORDER: Color32 = rgba(79, 140, 255, 92);

    pub const ACCENT_EMERALD: Color32 = Color32::from_rgb(52, 211, 153); // #34D399
    pub const ACCENT_EMERALD_SOFT: Color32 = rgba(52, 211, 153, 24);
    pub const ACCENT_EMERALD_BORDER: Color32 = rgba(52, 211, 153, 82);

    pub const ACCENT_AMBER: Color32 = Color32::from_rgb(234, 179, 8); // #EAB308
    pub const ACCENT_CORAL: Color32 = Color32::from_rgb(248, 113, 113); // #F87171
    pub const ACCENT_CORAL_SOFT: Color32 = rgba(248, 113, 113, 26);
    pub const ACCENT_CORAL_BORDER: Color32 = rgba(248, 113, 113, 88);

    // Liquid VU track
    pub const VU_TRACK: Color32 = Color32::from_rgb(28, 32, 42);
}

const WINDOWS_CJK_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\simsun.ttc",
];

/// Windows Unicode symbol fallback font (ensures ✓, ⇄, ▶, →, ← never render as tofu).
const WINDOWS_SYMBOL_FONT_CANDIDATES: &[&str] = &[r"C:\Windows\Fonts\seguisym.ttf"];

const WINDOWS_MONO_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\consola.ttf",
    r"C:\Windows\Fonts\lucon.ttf",
];

/// Installs crisp Windows Chinese + symbol + monospace fonts and locks matte obsidian dark mode.
pub fn configure_fonts_and_theme(ctx: &egui::Context) {
    install_fonts(ctx);
    apply_obsidian_style(ctx);
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut cjk_loaded = false;
    let mut mono_loaded = false;

    for path in WINDOWS_CJK_FONT_CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let font_name = "windows_cjk".to_owned();
            let mut data = FontData::from_owned(bytes);
            data.index = 0;
            fonts.font_data.insert(font_name.clone(), Arc::new(data));

            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, font_name.clone());

            let mono_family = fonts.families.entry(FontFamily::Monospace).or_default();
            if mono_family.is_empty() {
                mono_family.push(font_name);
            } else {
                mono_family.insert(1, font_name);
            }
            cjk_loaded = true;
            break;
        }
    }

    for path in WINDOWS_MONO_FONT_CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let mono_name = "windows_mono".to_owned();
            fonts
                .font_data
                .insert(mono_name.clone(), Arc::new(FontData::from_owned(bytes)));
            let mono_family = fonts.families.entry(FontFamily::Monospace).or_default();
            mono_family.insert(0, mono_name);
            mono_loaded = true;
            break;
        }
    }

    for path in WINDOWS_SYMBOL_FONT_CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let sym_name = "windows_symbols".to_owned();
            fonts
                .font_data
                .insert(sym_name.clone(), Arc::new(FontData::from_owned(bytes)));

            let prop_family = fonts.families.entry(FontFamily::Proportional).or_default();
            let prop_idx = usize::from(cjk_loaded).min(prop_family.len());
            prop_family.insert(prop_idx, sym_name.clone());

            let mono_family = fonts.families.entry(FontFamily::Monospace).or_default();
            let mono_idx =
                (usize::from(mono_loaded) + usize::from(cjk_loaded) + 1).min(mono_family.len());
            mono_family.insert(mono_idx, sym_name);
            break;
        }
    }

    ctx.set_fonts(fonts);
}

fn apply_obsidian_style(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = palette::BG_CANVAS;
    visuals.window_fill = palette::BG_ELEVATED;
    visuals.extreme_bg_color = palette::BG_INPUT;
    visuals.faint_bg_color = palette::BG_SUBTLE_BAR;
    visuals.code_bg_color = palette::BG_INPUT;
    visuals.override_text_color = Some(palette::TEXT_PRIMARY);
    visuals.hyperlink_color = palette::ACCENT_BLUE;
    visuals.warn_fg_color = palette::ACCENT_AMBER;
    visuals.error_fg_color = palette::ACCENT_CORAL;

    visuals.window_corner_radius = CornerRadius::same(14);
    visuals.menu_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, palette::HAIRLINE_STRONG);
    visuals.window_shadow = Shadow {
        offset: [0, 12],
        blur: 32,
        spread: 0,
        color: Color32::from_black_alpha(150),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 8],
        blur: 20,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(79, 140, 255, 62);
    visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_BLUE);

    // Non-interactive
    visuals.widgets.noninteractive.bg_fill = palette::BG_ELEVATED;
    visuals.widgets.noninteractive.weak_bg_fill = palette::BG_INPUT;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_SECONDARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    // Inactive buttons, inputs, dropdowns
    visuals.widgets.inactive.bg_fill = palette::BG_CONTROL;
    visuals.widgets.inactive.weak_bg_fill = palette::BG_CONTROL;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::HAIRLINE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    // Hovered
    visuals.widgets.hovered.bg_fill = palette::BG_CONTROL_HOVER;
    visuals.widgets.hovered.weak_bg_fill = palette::BG_CONTROL_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::HAIRLINE_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.1_f32, palette::TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    // Active / pressed
    visuals.widgets.active.bg_fill = palette::BG_CONTROL_ACTIVE;
    visuals.widgets.active.weak_bg_fill = palette::BG_CONTROL_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_BLUE);
    visuals.widgets.active.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    // Open dropdowns
    visuals.widgets.open.bg_fill = palette::BG_CONTROL_HOVER;
    visuals.widgets.open.weak_bg_fill = palette::BG_CONTROL_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_BLUE_BORDER);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.open.corner_radius = CornerRadius::same(8);

    let mut style = Style {
        visuals,
        ..Default::default()
    };

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(11.0, 5.0);
    style.spacing.window_margin = Margin::same(16);
    style.spacing.combo_height = 220.0;
    style.spacing.scroll.bar_width = 5.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.bar_outer_margin = 2.0;

    style
        .text_styles
        .insert(TextStyle::Heading, FontId::new(15.5, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(13.0, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::new(12.5, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Small, FontId::new(11.0, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace));

    // Lock egui 0.31 to Dark obsidian styling even on Windows 11 Light App Mode.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

/// Primary elevated obsidian surface with razor-thin hairline border.
pub fn surface_card() -> egui::Frame {
    egui::Frame::new()
        .fill(palette::BG_ELEVATED)
        .stroke(Stroke::new(1.0_f32, palette::HAIRLINE))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(0))
}

/// Recessed code / dropzone / well container.
pub fn inset_well() -> egui::Frame {
    egui::Frame::new()
        .fill(palette::BG_INPUT)
        .stroke(Stroke::new(1.0_f32, palette::HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 9))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cjk_and_symbol_fonts_exist() {
        #[cfg(windows)]
        {
            let found = WINDOWS_CJK_FONT_CANDIDATES
                .iter()
                .any(|p| std::path::Path::new(p).exists());
            assert!(found, "Expected at least one Windows CJK font in C:\\Windows\\Fonts");
            let sym_found = WINDOWS_SYMBOL_FONT_CANDIDATES
                .iter()
                .any(|p| std::path::Path::new(p).exists());
            assert!(sym_found, "Expected seguisym.ttf in C:\\Windows\\Fonts");
        }
    }
}
