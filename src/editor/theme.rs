use nih_plug_egui::egui::{Color32, Stroke, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum ThemeType {
    #[default]
    #[serde(rename = "dark")]
    Dark,
    #[serde(rename = "light")]
    Light,
}

/// Every colour the editor paints with. Switching themes blends between two palettes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Palette {
    /// Top bar.
    pub bar: Color32,
    /// The band around the waveform panel.
    pub band: Color32,
    pub panel: Color32,
    /// Neutral controls (the unit field, an unticked box).
    pub field: Color32,
    pub field_hover: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    /// Text on an accent fill.
    pub on_accent: Color32,
    pub check: Color32,
    pub wave: Color32,
    /// The waveform inside the selection. It has to stand out from `wave`, since a loud waveform
    /// covers most of the selection's fill.
    pub wave_selected: Color32,
    pub selection: Color32,
    pub popup: Color32,
    pub popup_border: Color32,
    pub shadow: Color32,
    pub warning: Color32,
}

pub(crate) const DARK: Palette = Palette {
    bar: Color32::from_rgb(31, 31, 31),
    band: Color32::from_rgb(15, 15, 15),
    panel: Color32::from_rgb(31, 31, 31),
    field: Color32::from_rgb(46, 46, 46),
    field_hover: Color32::from_rgb(60, 60, 60),
    text: Color32::from_rgb(209, 209, 209),
    text_dim: Color32::from_rgb(128, 128, 128),
    accent: Color32::from_rgb(64, 158, 245),
    accent_hover: Color32::from_rgb(94, 175, 250),
    on_accent: Color32::from_rgb(240, 244, 248),
    check: Color32::from_rgb(24, 24, 24),
    wave: Color32::from_rgb(85, 171, 255),
    wave_selected: Color32::from_rgb(216, 233, 250),
    selection: Color32::from_rgb(90, 90, 90),
    popup: Color32::from_rgb(40, 40, 40),
    popup_border: Color32::from_rgb(60, 60, 60),
    shadow: Color32::from_black_alpha(120),
    warning: Color32::from_rgb(245, 166, 35),
};

pub(crate) const LIGHT: Palette = Palette {
    bar: Color32::from_rgb(240, 240, 240),
    band: Color32::from_rgb(224, 224, 224),
    panel: Color32::from_rgb(240, 240, 240),
    field: Color32::from_rgb(209, 209, 209),
    field_hover: Color32::from_rgb(195, 195, 195),
    text: Color32::from_rgb(46, 46, 46),
    text_dim: Color32::from_rgb(118, 118, 118),
    accent: Color32::from_rgb(64, 158, 245),
    accent_hover: Color32::from_rgb(92, 173, 250),
    on_accent: Color32::from_rgb(30, 30, 30),
    check: Color32::from_rgb(31, 31, 31),
    wave: Color32::from_rgb(46, 128, 212),
    wave_selected: Color32::from_rgb(16, 48, 88),
    selection: Color32::from_rgb(181, 181, 181),
    popup: Color32::from_rgb(250, 250, 250),
    popup_border: Color32::from_rgb(205, 205, 205),
    shadow: Color32::from_black_alpha(50),
    warning: Color32::from_rgb(214, 128, 0),
};

/// Blends two colours component-wise.
pub(crate) fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

impl Palette {
    pub fn lerp(a: &Palette, b: &Palette, t: f32) -> Palette {
        Palette {
            bar: lerp_color(a.bar, b.bar, t),
            band: lerp_color(a.band, b.band, t),
            panel: lerp_color(a.panel, b.panel, t),
            field: lerp_color(a.field, b.field, t),
            field_hover: lerp_color(a.field_hover, b.field_hover, t),
            text: lerp_color(a.text, b.text, t),
            text_dim: lerp_color(a.text_dim, b.text_dim, t),
            accent: lerp_color(a.accent, b.accent, t),
            accent_hover: lerp_color(a.accent_hover, b.accent_hover, t),
            on_accent: lerp_color(a.on_accent, b.on_accent, t),
            check: lerp_color(a.check, b.check, t),
            wave: lerp_color(a.wave, b.wave, t),
            wave_selected: lerp_color(a.wave_selected, b.wave_selected, t),
            selection: lerp_color(a.selection, b.selection, t),
            popup: lerp_color(a.popup, b.popup, t),
            popup_border: lerp_color(a.popup_border, b.popup_border, t),
            shadow: lerp_color(a.shadow, b.shadow, t),
            warning: lerp_color(a.warning, b.warning, t),
        }
    }

    /// egui visuals for the few stock widgets in use (text entry, tooltips, the resize corner).
    pub fn visuals(&self, dark: bool) -> Visuals {
        let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
        visuals.panel_fill = self.band;
        visuals.window_fill = self.popup;
        visuals.window_stroke = Stroke::new(1.0f32, self.popup_border);
        visuals.extreme_bg_color = self.field;
        visuals.override_text_color = Some(self.text);
        visuals.selection.bg_fill = self.accent.gamma_multiply(0.45);
        visuals.selection.stroke = Stroke::new(1.0f32, self.text);
        visuals.text_cursor.stroke = Stroke::new(1.5f32, self.on_accent);
        visuals.widgets.noninteractive.fg_stroke.color = self.text_dim;
        visuals.widgets.inactive.fg_stroke.color = self.text_dim;
        visuals.widgets.hovered.fg_stroke.color = self.text;
        visuals.widgets.active.fg_stroke.color = self.text;
        visuals
    }
}

/// `[r, g, b, a]`, unmultiplied, for software rendering.
pub(crate) fn to_rgba(color: Color32) -> [u8; 4] {
    color.to_srgba_unmultiplied()
}
