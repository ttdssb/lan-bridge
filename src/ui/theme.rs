use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow, Stroke,
    Style, TextStyle, Visuals,
};

/// Refined dark audio-studio palette for LanBridge.
pub mod palette {
    use egui::Color32;

    // Backgrounds & surfaces
    pub const BG_APP: Color32 = Color32::from_rgb(17, 21, 28); // #11151C
    pub const BG_TOPBAR: Color32 = Color32::from_rgb(21, 26, 36); // #151A24
    pub const BG_CARD: Color32 = Color32::from_rgb(26, 32, 44); // #1A202C
    pub const BG_CARD_ACTIVE: Color32 = Color32::from_rgb(29, 37, 52); // #1D2534
    pub const BG_SURFACE: Color32 = Color32::from_rgb(19, 24, 34); // #131822
    pub const BG_BUTTON: Color32 = Color32::from_rgb(34, 42, 58); // #222A3A
    pub const BG_BUTTON_HOVER: Color32 = Color32::from_rgb(45, 56, 77); // #2D384D
    pub const BG_BUTTON_ACTIVE: Color32 = Color32::from_rgb(54, 67, 92); // #36435C

    // Borders
    pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(42, 51, 68); // #2A3344
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(62, 76, 102); // #3E4C66

    // Text hierarchy
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 247); // #EEF2F7
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(154, 168, 191); // #9AA8BF
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(106, 121, 148); // #6A7994

    // Semantic accents
    pub const ACCENT_SKY: Color32 = Color32::from_rgb(56, 189, 248); // #38BDF8
    pub const ACCENT_CYAN: Color32 = Color32::from_rgb(34, 211, 238); // #22D3EE
    pub const ACCENT_EMERALD: Color32 = Color32::from_rgb(52, 211, 153); // #34D399
    pub const ACCENT_VIOLET: Color32 = Color32::from_rgb(167, 139, 250); // #A78BFA
    pub const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36); // #FBBF24
    pub const ACCENT_CORAL: Color32 = Color32::from_rgb(248, 113, 113); // #F87171

    // Translucent tints for badges and states
    pub const TINT_SKY_BG: Color32 = Color32::from_rgba_premultiplied(16, 46, 66, 255);
    pub const TINT_SKY_BORDER: Color32 = Color32::from_rgb(41, 116, 158);

    pub const TINT_EMERALD_BG: Color32 = Color32::from_rgba_premultiplied(16, 52, 44, 255);
    pub const TINT_EMERALD_BORDER: Color32 = Color32::from_rgb(38, 128, 98);

    pub const TINT_VIOLET_BG: Color32 = Color32::from_rgba_premultiplied(40, 32, 66, 255);
    pub const TINT_VIOLET_BORDER: Color32 = Color32::from_rgb(107, 86, 173);

    pub const TINT_AMBER_BG: Color32 = Color32::from_rgba_premultiplied(56, 44, 18, 255);
    pub const TINT_AMBER_BORDER: Color32 = Color32::from_rgb(158, 118, 30);

    pub const TINT_CORAL_BG: Color32 = Color32::from_rgba_premultiplied(64, 26, 30, 255);
    pub const TINT_CORAL_BORDER: Color32 = Color32::from_rgb(166, 62, 68);

    // VU meter specific
    pub const VU_OFF: Color32 = Color32::from_rgb(46, 58, 80);
    pub const VU_OFF_DISABLED: Color32 = Color32::from_rgb(35, 44, 62);
    pub const VU_OFF_MUTED: Color32 = Color32::from_rgb(58, 36, 44);
    pub const VU_GREEN: Color32 = Color32::from_rgb(46, 213, 132);
    pub const VU_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
    pub const VU_RED: Color32 = Color32::from_rgb(248, 113, 113);
}

/// Candidate Windows Chinese UI font paths ordered by visual sharpness.
const WINDOWS_CJK_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\simsun.ttc",
];

/// Windows Unicode symbol fallback font (provides crisp ✓, ⇄, ▶, etc. missing in msyh.ttc).
const WINDOWS_SYMBOL_FONT_CANDIDATES: &[&str] = &[r"C:\Windows\Fonts\seguisym.ttf"];

/// Optional crisp monospace font for IP addresses, bitrates, and PowerShell commands.
const WINDOWS_MONO_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\consola.ttf",
    r"C:\Windows\Fonts\lucon.ttf",
];

/// Loads native Windows Chinese UI fonts and configures the LanBridge dark studio theme.
pub fn configure_fonts_and_theme(ctx: &egui::Context) {
    install_chinese_fonts(ctx);
    apply_dark_studio_style(ctx);
}

fn install_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut cjk_loaded = false;
    let mut mono_loaded = false;

    for path in WINDOWS_CJK_FONT_CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let font_name = "windows_cjk".to_owned();
            let mut data = FontData::from_owned(bytes);
            data.index = 0; // Face 0 in msyh.ttc is Microsoft YaHei Regular
            fonts.font_data.insert(font_name.clone(), Arc::new(data));

            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, font_name.clone());

            // Also keep CJK as fallback in Monospace so Chinese paths/text inside monospace never turn into boxes.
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

    // Load Segoe UI Symbol right after CJK/Mono so glyphs like ✓, ⇄, ▶ render crisply with zero tofu.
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
            let mono_idx = (usize::from(mono_loaded) + usize::from(cjk_loaded) + 1).min(mono_family.len());
            mono_family.insert(mono_idx, sym_name);
            break;
        }
    }

    ctx.set_fonts(fonts);
}

fn apply_dark_studio_style(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = palette::BG_APP;
    visuals.window_fill = palette::BG_CARD;
    visuals.extreme_bg_color = palette::BG_SURFACE;
    visuals.faint_bg_color = Color32::from_rgb(22, 28, 39);
    visuals.code_bg_color = palette::BG_SURFACE;
    visuals.override_text_color = Some(palette::TEXT_PRIMARY);
    visuals.hyperlink_color = palette::ACCENT_SKY;
    visuals.warn_fg_color = palette::ACCENT_AMBER;
    visuals.error_fg_color = palette::ACCENT_CORAL;

    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.window_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    visuals.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(130),
    };

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 64);
    visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_SKY);

    // Non-interactive surfaces
    visuals.widgets.noninteractive.bg_fill = palette::BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = palette::BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_SECONDARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    // Inactive buttons & inputs
    visuals.widgets.inactive.bg_fill = palette::BG_BUTTON;
    visuals.widgets.inactive.weak_bg_fill = palette::BG_BUTTON;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    // Hovered widgets
    visuals.widgets.hovered.bg_fill = palette::BG_BUTTON_HOVER;
    visuals.widgets.hovered.weak_bg_fill = palette::BG_BUTTON_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_SKY);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, palette::TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    // Active / pressed widgets
    visuals.widgets.active.bg_fill = palette::BG_BUTTON_ACTIVE;
    visuals.widgets.active.weak_bg_fill = palette::BG_BUTTON_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.2_f32, palette::ACCENT_SKY);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    // Open dropdowns / menus
    visuals.widgets.open.bg_fill = palette::BG_BUTTON_HOVER;
    visuals.widgets.open.weak_bg_fill = palette::BG_BUTTON_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_SKY);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.open.corner_radius = CornerRadius::same(6);

    let mut style = Style {
        visuals,
        ..Default::default()
    };

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 4.5);
    style.spacing.window_margin = Margin::same(14);
    style.spacing.combo_height = 220.0;
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.bar_outer_margin = 2.0;

    style
        .text_styles
        .insert(TextStyle::Heading, FontId::new(16.0, FontFamily::Proportional));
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

    // Lock egui 0.31 to Dark studio theme even when Windows 11 uses Light App Mode,
    // and populate both Dark and Light style slots so TextEdit/ComboBox/Window stay dark.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

/// Elevated studio card frame with optional active accent highlight.
pub fn card_frame(active: bool, accent: Color32) -> egui::Frame {
    let fill = if active {
        palette::BG_CARD_ACTIVE
    } else {
        palette::BG_CARD
    };
    let border = if active {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 115)
    } else {
        palette::BORDER_SUBTLE
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
}

/// Recessed surface well for lists, dropzones, and command blocks.
pub fn well_frame(stroke_color: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(palette::BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, stroke_color))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cjk_font_candidate_exists() {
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
