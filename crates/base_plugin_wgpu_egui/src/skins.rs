use base_plugin_core::{HardwareSkinId, SkinPalette};
use egui::{Color32, Stroke, Visuals};

#[inline]
pub const fn to_color32(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

#[inline]
pub fn with_alpha(rgb: [u8; 3], alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], alpha)
}

pub fn visuals_for_skin(skin: HardwareSkinId) -> Visuals {
    let pal: SkinPalette = skin.palette();
    let mut visuals = if pal.is_light {
        Visuals::light()
    } else {
        Visuals::dark()
    };

    let bg_primary = to_color32(pal.bg_primary);
    let bg_panel = to_color32(pal.bg_panel);
    let bg_recessed = to_color32(pal.bg_recessed);
    let border = to_color32(pal.border_hairline);
    let text_primary = to_color32(pal.text_primary);
    let accent = to_color32(pal.accent_primary);

    visuals.dark_mode = !pal.is_light;
    visuals.override_text_color = Some(text_primary);
    visuals.window_fill = bg_primary;
    visuals.panel_fill = bg_panel;
    visuals.faint_bg_color = bg_recessed;
    visuals.extreme_bg_color = bg_recessed;
    visuals.code_bg_color = bg_recessed;

    visuals.widgets.noninteractive.bg_fill = bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = bg_recessed;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, text_primary);

    visuals.widgets.inactive.bg_fill = bg_recessed;
    visuals.widgets.inactive.weak_bg_fill = bg_recessed;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, text_primary);

    visuals.widgets.hovered.bg_fill = bg_panel;
    visuals.widgets.hovered.weak_bg_fill = bg_panel;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, text_primary);

    visuals.widgets.active.bg_fill = with_alpha(pal.accent_primary, 48);
    visuals.widgets.active.weak_bg_fill = with_alpha(pal.accent_primary, 48);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5_f32, accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5_f32, text_primary);

    visuals.selection.bg_fill = with_alpha(pal.accent_primary, 52);
    visuals.selection.stroke = Stroke::new(1.0_f32, accent);
    visuals.window_stroke = Stroke::new(1.0_f32, border);
    visuals
}
