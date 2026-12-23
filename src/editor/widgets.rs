//! Small custom-painted, animated controls in a flat, blocky style.

use std::f32::consts::{PI, TAU};

use nih_plug_egui::egui::{
    Align2, Color32, Context, CornerRadius, CursorIcon, FontId, Id, Painter, Pos2, Rect, Response, Sense,
    Shadow, Shape, Stroke, StrokeKind, Ui, Vec2, emath::easing, pos2, vec2,
};

use super::theme::{Palette, lerp_color};

pub(crate) const HOVER_TIME: f32 = 0.10;
pub(crate) const PRESS_TIME: f32 = 0.06;

pub(crate) fn font(size: f32) -> FontId {
    FontId::proportional(size)
}

pub(crate) fn hover_t(ctx: &Context, id: Id, hovered: bool) -> f32 {
    ctx.animate_bool_with_time(id.with("hover"), hovered, HOVER_TIME)
}

pub(crate) fn press_t(ctx: &Context, id: Id, pressed: bool) -> f32 {
    ctx.animate_bool_with_time(id.with("press"), pressed, PRESS_TIME)
}

/// A square check box. The box pops when toggled and the tick is drawn in stroke by stroke.
/// `highlight` lights the box up as if hovered, for when its label is hovered.
pub(crate) fn checkbox(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    checked: &mut bool,
    highlight: bool,
    pal: &Palette,
) -> Response {
    let response = ui.interact(rect, id, Sense::click());
    if response.clicked() {
        *checked = !*checked;
    }
    let ctx = ui.ctx();
    let fill_t = ctx.animate_bool_with_time_and_easing(id.with("fill"), *checked, 0.16, easing::cubic_out);
    let tick_t = ctx.animate_bool_with_time_and_easing(id.with("tick"), *checked, 0.24, easing::cubic_in_out);
    let hover = hover_t(ctx, id, response.hovered() || highlight);
    let press = press_t(ctx, id, response.is_pointer_button_down_on());

    let pop = (fill_t * PI).sin() * 0.12;
    let scale = 1.0 - 0.12 * press + pop;
    let rect = Rect::from_center_size(rect.center(), rect.size() * scale);
    let off = lerp_color(pal.field, pal.field_hover, hover);
    let on = lerp_color(pal.accent, pal.accent_hover, hover);
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, lerp_color(off, on, fill_t));

    if tick_t > 0.0 {
        let at = |x: f32, y: f32| rect.min + vec2(x, y) * rect.size();
        let tick = [at(0.24, 0.53), at(0.42, 0.71), at(0.77, 0.31)];
        let points = partial_polyline(&tick, tick_t);
        if points.len() >= 2 {
            painter.add(Shape::line(points, Stroke::new(rect.width() * 0.12, pal.check)));
        }
    }
    response
}

/// The first `t` (0..1) of a polyline, by length.
fn partial_polyline(points: &[Pos2], t: f32) -> Vec<Pos2> {
    let total: f32 = points.windows(2).map(|w| w[0].distance(w[1])).sum();
    let mut remaining = total * t.clamp(0.0, 1.0);
    let mut out = vec![points[0]];
    for w in points.windows(2) {
        let length = w[0].distance(w[1]);
        if remaining >= length {
            out.push(w[1]);
            remaining -= length;
        } else {
            if remaining > 0.0 {
                out.push(w[0] + (w[1] - w[0]) * (remaining / length));
            }
            break;
        }
    }
    out
}

/// The settings button. The gear turns by one tooth when the menu opens.
pub(crate) fn gear_button(ui: &mut Ui, rect: Rect, id: Id, open: bool, pal: &Palette) -> Response {
    let response = ui.interact(rect.expand(4.0), id, Sense::click());
    let ctx = ui.ctx();
    let hover = hover_t(ctx, id, response.hovered());
    let press = press_t(ctx, id, response.is_pointer_button_down_on());
    let open_t = ctx.animate_bool_with_time_and_easing(id.with("open"), open, 0.32, easing::cubic_out);

    let teeth = 8;
    let angle = open_t * TAU / teeth as f32 + hover * 0.12;
    let color = lerp_color(lerp_color(pal.text, pal.text_dim, 0.15 * (1.0 - hover)), pal.accent, open_t);
    let radius = rect.width() * 0.5 * (1.0 - 0.1 * press);
    paint_gear(ui.painter(), rect.center(), radius, angle, teeth, color, pal.bar);
    response
}

fn paint_gear(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    angle: f32,
    teeth: usize,
    color: Color32,
    hole: Color32,
) {
    let body = radius * 0.72;
    let root = body * 0.9;
    let half_tip = radius * 0.17;
    let half_root = radius * 0.24;
    for i in 0..teeth {
        let direction = Vec2::angled(angle + i as f32 * TAU / teeth as f32);
        let across = direction.rot90();
        let points = vec![
            center + direction * root - across * half_root,
            center + direction * radius - across * half_tip,
            center + direction * radius + across * half_tip,
            center + direction * root + across * half_root,
        ];
        painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
    }
    painter.circle_filled(center, body, color);
    painter.circle_filled(center, radius * 0.3, hole);
}

/// A small cross that closes the window.
pub(crate) fn close_button(ui: &mut Ui, center: Pos2, id: Id, pal: &Palette) -> Response {
    let response = ui.interact(Rect::from_center_size(center, Vec2::splat(16.0)), id, Sense::click());
    let hover = hover_t(ui.ctx(), id, response.hovered());
    let press = press_t(ui.ctx(), id, response.is_pointer_button_down_on());
    let arm = 4.0 * (1.0 - 0.12 * press);
    let stroke = Stroke::new(1.5f32, lerp_color(lerp_color(pal.text, pal.text_dim, 0.3), pal.text, hover));
    let painter = ui.painter();
    painter.rect_filled(Rect::from_center_size(center, Vec2::splat(15.0)), 3.0, pal.field_hover.gamma_multiply(hover));
    painter.line_segment([center - Vec2::splat(arm), center + Vec2::splat(arm)], stroke);
    painter.line_segment([center + vec2(-arm, arm), center + vec2(arm, -arm)], stroke);
    response
}

/// A flat push button with a text label.
pub(crate) fn text_button(ui: &mut Ui, rect: Rect, id: Id, label: &str, pal: &Palette) -> Response {
    let response = ui.interact(rect, id, Sense::click());
    let ctx = ui.ctx();
    let hover = hover_t(ctx, id, response.hovered());
    let press = press_t(ctx, id, response.is_pointer_button_down_on());
    let field = rect.shrink(press);
    let painter = ui.painter();
    painter.rect_filled(field, 0.0, lerp_color(pal.field, pal.field_hover, hover));
    painter.text(field.center(), Align2::CENTER_CENTER, label, font(13.0), pal.text);
    response
}

/// A horizontal slider in the style of the value fields: the filled part shows `value` (0 to 1),
/// with `text` on top. Press or drag to set it, scroll to nudge it, double-click to put it back to
/// `default`. Returns the response and whether the value changed.
pub(crate) fn slider(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    value: &mut f32,
    default: f32,
    text: &str,
    pal: &Palette,
) -> (Response, bool) {
    let response = ui.interact(rect, id, Sense::click_and_drag());
    let ctx = ui.ctx().clone();
    let active = response.hovered() || response.dragged();
    let hover = hover_t(&ctx, id, active);
    let before = *value;
    if response.double_clicked() {
        *value = default;
    } else if (response.is_pointer_button_down_on() || response.dragged())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        *value = ((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    } else if response.hovered() {
        let scroll = ctx.input(|i| i.smooth_scroll_delta.y + i.smooth_scroll_delta.x);
        *value = (*value + scroll * 0.002).clamp(0.0, 1.0);
    }
    if active {
        ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
    }

    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, lerp_color(pal.field, pal.field_hover, hover));
    let split = rect.left() + rect.width() * value.clamp(0.0, 1.0);
    let filled = Rect::from_min_max(rect.min, pos2(split, rect.bottom()));
    let rest = Rect::from_min_max(pos2(split, rect.top()), rect.max);
    painter.rect_filled(filled, 0.0, lerp_color(pal.accent, pal.accent_hover, hover));
    // The text changes colour where the fill ends.
    let clip = painter.clip_rect();
    for (part, color) in [(filled, pal.on_accent), (rest, pal.text)] {
        painter
            .with_clip_rect(part.intersect(clip))
            .text(rect.center(), Align2::CENTER_CENTER, text, font(12.0), color);
    }
    (response, *value != before)
}

/// A number that's dragged like a value in Live: `per_point` for every point the pointer moves
/// right or up, a tenth of that with Shift. Scroll to nudge it by `step`. Returns the response and whether the value changed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drag_number(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    per_point: f32,
    text: &str,
    pal: &Palette,
) -> (Response, bool) {
    let response = ui.interact(rect, id, Sense::click_and_drag());
    let ctx = ui.ctx().clone();
    let active = response.hovered() || response.dragged();
    let hover = hover_t(&ctx, id, active);
    let before = *value;
    // The unrounded value during a drag, or the scrolling that hasn't made up a step yet.
    let raw_id = id.with("raw");
    let (shift, scroll) = ctx.input(|i| (i.modifiers.shift, i.smooth_scroll_delta.y));
    if response.dragged() {
        let start = if response.drag_started() { *value } else { ctx.data(|d| d.get_temp(raw_id)).unwrap_or(*value) };
        let delta = response.drag_delta();
        let raw = start + (delta.x - delta.y) * per_point * if shift { 0.1 } else { 1.0 };
        let raw = raw.clamp(*range.start(), *range.end());
        ctx.data_mut(|d| d.insert_temp(raw_id, raw));
        *value = raw;
    } else if response.hovered() {
        let scrolled = ctx.data(|d| d.get_temp::<f32>(id.with("scroll"))).unwrap_or(0.0) + scroll;
        let notches = (scrolled / 24.0).trunc();
        ctx.data_mut(|d| d.insert_temp(id.with("scroll"), scrolled - notches * 24.0));
        *value = (*value + notches * step).clamp(*range.start(), *range.end());
    }
    if active {
        ctx.set_cursor_icon(CursorIcon::ResizeVertical);
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, lerp_color(pal.field, pal.field_hover, hover));
    painter.text(rect.center(), Align2::CENTER_CENTER, text, font(12.0), pal.text);
    (response, *value != before)
}

/// The triangle of a fold button: pointing down while the thing it folds is open (`open_t` 1),
/// right while it's folded away (`open_t` 0).
pub(crate) fn paint_fold_triangle(painter: &Painter, center: Pos2, size: f32, open_t: f32, color: Color32) {
    let direction = Vec2::angled(open_t * PI / 2.0);
    let across = direction.rot90();
    // Centred on its centroid, so it turns in place.
    let tip = center + direction * size * 0.58;
    let back = center - direction * size * 0.29;
    let points = vec![tip, back + across * size * 0.5, back - across * size * 0.5];
    painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
}

/// A row of options with a highlight that slides to the selected one.
pub(crate) fn segmented(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    options: &[&str],
    selected: &mut usize,
    pal: &Palette,
) -> bool {
    let ctx = ui.ctx().clone();
    let width = rect.width() / options.len() as f32;
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 2.0, pal.field);

    let mut changed = false;
    let mut hovered = None;
    for (index, _) in options.iter().enumerate() {
        let segment = Rect::from_min_size(rect.min + vec2(width * index as f32, 0.0), vec2(width, rect.height()));
        let response = ui.interact(segment, id.with(index), Sense::click());
        if response.hovered() {
            hovered = Some(index);
        }
        if response.clicked() && *selected != index {
            *selected = index;
            changed = true;
        }
    }

    let position = ctx.animate_value_with_time(id.with("knob"), *selected as f32, 0.16);
    let knob = Rect::from_min_size(rect.min + vec2(width * position, 0.0), vec2(width, rect.height())).shrink(2.0);
    painter.rect_filled(knob, 2.0, pal.accent);

    for (index, label) in options.iter().enumerate() {
        let segment = Rect::from_min_size(rect.min + vec2(width * index as f32, 0.0), vec2(width, rect.height()));
        let on = 1.0 - (position - index as f32).abs().min(1.0);
        let hover = hover_t(&ctx, id.with(index), hovered == Some(index) && *selected != index);
        let idle = lerp_color(pal.text_dim, pal.text, hover);
        painter.text(segment.center(), Align2::CENTER_CENTER, *label, font(12.0), lerp_color(idle, pal.on_accent, on));
    }
    changed
}

/// Background, border and soft shadow of a popup.
pub(crate) fn popup_frame(painter: &Painter, rect: Rect, pal: &Palette) {
    let shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: pal.shadow,
    };
    painter.add(shadow.as_shape(rect, 4));
    painter.rect_filled(rect, 4.0, pal.popup);
    painter.rect_stroke(rect, 4.0, Stroke::new(1.0f32, pal.popup_border), StrokeKind::Inside);
}

/// Corner radii for a full-height rectangle inside a rounded panel: the sides that touch the
/// panel's edges get the panel's rounding so they don't poke out of its corners.
pub(crate) fn inner_corners(rect: Rect, panel: Rect, radius: u8) -> CornerRadius {
    let left = if rect.left() <= panel.left() + 0.5 { radius } else { 0 };
    let right = if rect.right() >= panel.right() - 0.5 { radius } else { 0 };
    CornerRadius {
        nw: left,
        sw: left,
        ne: right,
        se: right,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Info,
    Success,
    Warning,
}

struct Toast {
    text: String,
    tone: Tone,
    shown_at: f64,
}

/// One short message at a time, at the bottom of the waveform panel.
#[derive(Default)]
pub(crate) struct Toasts {
    current: Option<Toast>,
}

impl Toasts {
    pub fn show(&mut self, ctx: &Context, text: impl Into<String>, tone: Tone) {
        self.current = Some(Toast {
            text: text.into(),
            tone,
            shown_at: ctx.input(|i| i.time),
        });
    }

    /// Shows a value while it's being changed: it stays put instead of sliding in every time.
    pub fn show_live(&mut self, ctx: &Context, text: impl Into<String>) {
        let was_visible = self.is_visible();
        self.show(ctx, text, Tone::Info);
        if was_visible && let Some(toast) = &mut self.current {
            toast.shown_at -= 0.18;
        }
    }

    pub fn is_visible(&self) -> bool {
        self.current.is_some()
    }

    pub fn paint(&mut self, ui: &Ui, area: Rect, pal: &Palette) {
        let Some(toast) = &self.current else {
            return;
        };
        let now = ui.input(|i| i.time);
        let life = if toast.tone == Tone::Warning { 3.2 } else { 2.2 };
        let age = (now - toast.shown_at) as f32;
        if age >= life {
            self.current = None;
            return;
        }
        let appear = easing::cubic_out((age / 0.18).min(1.0));
        let vanish = ((life - age) / 0.35).min(1.0);
        let alpha = appear.min(vanish);

        let painter = ui.painter().clone();
        let galley = painter.layout_no_wrap(toast.text.clone(), font(12.0), pal.text);
        let dot = 6.0;
        let size = galley.size() + vec2(24.0 + dot + 8.0, 12.0);
        let center = pos2(area.center().x, area.bottom() - 12.0 - size.y / 2.0 + (1.0 - appear) * 6.0);
        let rect = Rect::from_center_size(center, size);

        let mut faded = painter.clone();
        faded.set_opacity(alpha);
        popup_frame(&faded, rect, pal);
        let dot_color = match toast.tone {
            Tone::Info => pal.text_dim,
            Tone::Success => pal.accent,
            Tone::Warning => pal.warning,
        };
        faded.circle_filled(pos2(rect.left() + 12.0 + dot / 2.0, rect.center().y), dot / 2.0, dot_color);
        faded.galley(
            pos2(rect.left() + 12.0 + dot + 8.0, rect.center().y - galley.size().y / 2.0),
            galley,
            pal.text,
        );
        ui.ctx().request_repaint();
    }
}
