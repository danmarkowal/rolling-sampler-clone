//! The plugin's egui editor.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crossbeam::channel::{self, Receiver, TryRecvError};
use nih_plug::prelude::{Editor, GuiContext, ParentWindowHandle};
use nih_plug_egui::egui::{
    self, Align, Align2, Area, Context, CursorIcon, Event, FontData, FontDefinitions, FontFamily,
    Id, Key, LayerId, Order, PointerButton, Pos2, Rect, Sense, TextEdit, Ui, UiBuilder, Vec2, emath::TSTransform,
    emath::easing, pos2, text::{CCursor, CCursorRange}, vec2,
};
use nih_plug_egui::{EguiState, create_egui_editor, resizable_window::ResizableWindow};

use crate::RollingSamplerCloneParams;
use crate::buffer_size::BufferSizeUnit;
use crate::clip::{Clip, DragPreview};
use crate::constants::{
    MAX_BUFFER_SECONDS, MIN_BUFFER_SECONDS, NOTE_VALUES, SILENCE_THRESHOLD, TRIM_POST_ROLL_SECONDS,
    TRIM_PRE_ROLL_SECONDS,
};
use crate::files;
use crate::grid_sync::{Beats, GridSync};
use crate::platform::{self, DragOutcome, DragTracker, PlatformError};
use crate::preferences::Preferences;
use crate::recorder::Recorder;
use crate::shared::SharedState;
use crate::waveform::DEFAULT_SMOOTHING;

mod keys;
#[cfg(test)]
mod preview;
mod theme;
mod waveform_view;
mod widgets;

pub(crate) use theme::ThemeType;
use keys::{KEYS, chord};
use theme::{DARK, LIGHT, Palette, lerp_color, to_rgba};
use waveform_view::{Grid, ViewEvent, ViewOptions, WaveformView, format_duration};
use widgets::{Tone, Toasts, font, hover_t, press_t};

pub(crate) const DEFAULT_SIZE: (u32, u32) = (720, 200);
const MIN_SIZE: Vec2 = vec2(600.0, 150.0);
const BAR_HEIGHT: f32 = 32.0;
/// The top bar's height while it's folded away.
const FOLDED_BAR_HEIGHT: f32 = 24.0;
/// Where the fold triangle sits, from the bar's left edge, and how much room it takes.
const FOLD_X: f32 = 19.0;
const FOLD_WIDTH: f32 = 12.0;
/// How far the triangle and everything after it move over for the close button, which is there
/// when the top bar stands in for the window's title bar.
const CLOSE_ROOM: f32 = 20.0;
const BAND_MARGIN: f32 = 7.0;
const FIELD_HEIGHT: f32 = 20.0;
/// The waveform can be drawn this many dB larger or smaller.
const MAX_WAVEFORM_GAIN: i8 = 24;
/// The grid offsets on offer, in milliseconds.
const GRID_OFFSET_RANGE: std::ops::RangeInclusive<f32> = -100.0..=500.0;

pub(crate) fn create(
    params: Arc<RollingSamplerCloneParams>,
    shared: Arc<SharedState>,
) -> Option<Box<dyn Editor>> {
    let egui_state = params.egui_state.clone();
    let state = EditorState::new(shared.clone(), Preferences::shared());
    let inner = create_egui_editor(
        egui_state.clone(),
        state,
        |ctx, _| build_fonts(ctx),
        move |ctx, _setter, state| state.update(ctx, &params, &egui_state),
    )?;
    Some(Box::new(PluginEditor { inner, shared }))
}

fn build_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "lato".to_owned(),
        Arc::new(FontData::from_static(include_bytes!("../assets/fonts/Lato-Regular.ttf"))),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "lato".to_owned());
    ctx.set_fonts(fonts);
    ctx.style_mut(|style| style.interaction.tooltip_delay = 0.6);
}

/// Wraps the egui editor to learn which host window it's embedded in. Native drag and drop and
/// keyboard routing need that window, and egui doesn't expose it.
struct PluginEditor {
    inner: Box<dyn Editor>,
    shared: Arc<SharedState>,
}

impl Editor for PluginEditor {
    fn spawn(&self, parent: ParentWindowHandle, context: Arc<dyn GuiContext>) -> Box<dyn Any + Send> {
        self.shared.parent_window.attach(parent);
        let inner = self.inner.spawn(parent, context);
        // Lets keys the editor doesn't use (like the space bar) through to the host, and makes the
        // click that focuses the window count.
        platform::hook_editor_view(&self.shared.parent_window);
        Box::new(OpenEditor {
            shared: self.shared.clone(),
            _inner: inner,
        })
    }

    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }

    fn set_scale_factor(&self, factor: f32) -> bool {
        self.inner.set_scale_factor(factor)
    }

    fn param_value_changed(&self, id: &str, normalized_value: f32) {
        self.inner.param_value_changed(id, normalized_value)
    }

    fn param_modulation_changed(&self, id: &str, modulation_offset: f32) {
        self.inner.param_modulation_changed(id, modulation_offset)
    }

    fn param_values_changed(&self) {
        self.inner.param_values_changed()
    }
}

struct OpenEditor {
    shared: Arc<SharedState>,
    /// Dropped after `drop()` runs, so the handle is forgotten before the window closes.
    _inner: Box<dyn Any + Send>,
}

impl Drop for OpenEditor {
    fn drop(&mut self) {
        platform::unhook_editor_view(&self.shared.parent_window);
        self.shared.parent_window.detach();
    }
}

/// Where the top bar put the controls that popups attach to.
struct BarLayout {
    value: Rect,
    gear: Rect,
}

/// GUI-only state. It lives as long as the plugin instance, so the selection and view position
/// survive closing and reopening the editor.
struct EditorState {
    shared: Arc<SharedState>,
    recorder: Option<Arc<Recorder>>,
    recorder_generation: u64,
    view: WaveformView,
    grid_sync: GridSync,
    /// Scrolling with Option/Alt that hasn't made up a decibel yet.
    gain_scroll: f32,
    toasts: Toasts,
    drag: DragTracker,
    /// The theme, hints, folded bar and clips folder, shared with every other instance.
    prefs: Arc<Preferences>,
    /// The answer from the folder picker, while it's open.
    folder_pick: Option<Receiver<Option<PathBuf>>>,

    settings_open: bool,
    beats_menu_open: bool,
    /// Text being typed into the seconds field, while it's being edited.
    seconds_edit: Option<String>,
    focus_seconds_edit: bool,
    /// Seconds value and accumulated pointer movement of the current drag on the value field.
    value_drag: Option<(f32, f32)>,
    scroll_accum: f32,
    last_value_text: String,
    value_changed_at: f64,

    visuals_key: Option<u32>,
}

impl EditorState {
    fn new(shared: Arc<SharedState>, prefs: Arc<Preferences>) -> Self {
        Self {
            shared,
            recorder: None,
            recorder_generation: 0,
            view: WaveformView::default(),
            grid_sync: GridSync::default(),
            gain_scroll: 0.0,
            toasts: Toasts::default(),
            drag: DragTracker::default(),
            prefs,
            folder_pick: None,
            settings_open: false,
            beats_menu_open: false,
            seconds_edit: None,
            focus_seconds_edit: false,
            value_drag: None,
            scroll_accum: 0.0,
            last_value_text: String::new(),
            value_changed_at: f64::NEG_INFINITY,
            visuals_key: None,
        }
    }

    fn update(&mut self, ctx: &Context, params: &RollingSamplerCloneParams, egui_state: &EguiState) {
        if let Some(recorder) = self.shared.recorder_if_changed(&mut self.recorder_generation) {
            self.recorder = recorder;
        }
        let now = ctx.input(|i| i.time);

        let theme = self.prefs.theme();
        let theme_t = ctx.animate_bool_with_time_and_easing(
            Id::new("theme"),
            theme == ThemeType::Light,
            0.3,
            easing::cubic_in_out,
        );
        let pal = Palette::lerp(&DARK, &LIGHT, theme_t);
        if self.visuals_key != Some(theme_t.to_bits()) {
            self.visuals_key = Some(theme_t.to_bits());
            ctx.set_visuals(pal.visuals(theme_t < 0.5));
        }

        self.poll_folder_pick(ctx);

        if let Some(outcome) = self.drag.take_outcome() {
            match outcome {
                DragOutcome::Dropped => self.view.flash(now),
                DragOutcome::Cancelled => self.view.shake(now),
            }
        }

        ResizableWindow::new("res-wind")
            .min_size(MIN_SIZE)
            .show(ctx, egui_state, |ui| {
                let full = ui.max_rect();
                let folded = self.prefs.bar_folded();
                let open_t = ctx.animate_bool_with_time_and_easing(Id::new("bar-open"), !folded, 0.2, easing::cubic_in_out);
                let bar_height = FOLDED_BAR_HEIGHT + (BAR_HEIGHT - FOLDED_BAR_HEIGHT) * open_t;
                let bar = Rect::from_min_size(full.min, vec2(full.width(), bar_height));
                let band = Rect::from_min_max(pos2(full.left(), bar.bottom()), full.max);
                ui.painter().rect_filled(full, 0.0, pal.band);

                if self.fold_control(ui, bar, folded, open_t, params, &pal) {
                    let folded = !folded;
                    self.prefs.set_bar_folded(folded);
                    if folded {
                        self.settings_open = false;
                        self.beats_menu_open = false;
                        self.seconds_edit = None;
                    }
                }
                let layout = self.top_bar(ui, bar, open_t, !folded, params, &pal);

                self.sync_grid(params);
                let panel = band.shrink(BAND_MARGIN);
                let options = ViewOptions {
                    target_len: self.target_frames(params),
                    grid: self.grid(params),
                    snap: params.snap_to_grid.load(Ordering::Relaxed),
                    // A message replaces the hint while it's up.
                    hints: self.prefs.show_hints() && !self.toasts.is_visible(),
                    smoothing: params.smoothing.load(Ordering::Relaxed).min(100) as f32 / 100.0,
                    gain: waveform_gain(params),
                    paused: self.shared.is_paused(),
                };
                let event = self.view.show(ui, panel, self.recorder.as_ref(), &options, &pal);
                match event {
                    Some(ViewEvent::StartDragOut) => self.start_drag_out(ctx, params, &pal),
                    Some(ViewEvent::AdjustGain(scroll)) => self.adjust_gain(ctx, params, scroll),
                    None => {}
                }
                self.toasts.paint(ui, panel, &pal);

                self.settings_popup(ctx, layout.gear, params, &pal);
                self.beats_menu(ctx, layout.value, params, &pal);
            });

        self.handle_shortcuts(ctx, params);
        self.update_cursor(ctx);
        if self.prefs.inline_title_bar() {
            platform::remove_title_bar(&self.shared.parent_window);
        }
        // While a text field has focus, every key goes to the editor rather than the host.
        self.shared.parent_window.set_typing(ctx.wants_keyboard_input());
    }

    /// The buffer length the settings ask for, in frames.
    fn target_frames(&self, params: &RollingSamplerCloneParams) -> u64 {
        match &self.recorder {
            Some(recorder) => params
                .buffer_size
                .frames(recorder.sample_rate(), self.shared.tempo_info())
                .min(recorder.max_window()),
            None => 1,
        }
    }

    /// Measures how late the audio arrives compared to the host's beats, and lines the grid up
    /// with it.
    fn sync_grid(&mut self, params: &RollingSamplerCloneParams) {
        if !params.grid_offset_auto.load(Ordering::Relaxed) || params.buffer_size.unit.load() != BufferSizeUnit::Beats {
            return;
        }
        let (Some(recorder), Some(steady_since)) = (&self.recorder, self.shared.steady_since()) else {
            return;
        };
        let tempo = self.shared.tempo_info();
        let sample_rate = recorder.sample_rate() as f64;
        let beats = Beats {
            origin: self.shared.bar_origin(),
            beat: sample_rate * 60.0 / tempo.tempo * 4.0 / tempo.time_sig.1.max(1) as f64,
        };
        if let Some(delay) = self.grid_sync.update(recorder, steady_since, beats) {
            let delay = (delay / sample_rate * 1000.0) as f32;
            // Not over differences too small to see, nor under the user's hands.
            let current = params.grid_offset.load(Ordering::Relaxed);
            if (delay - current).abs() > 1.5 && self.view.is_idle() {
                params.grid_offset.store((delay * 10.0).round() / 10.0, Ordering::Relaxed);
            }
        }
    }

    /// Option/Alt + scroll over the waveform.
    fn adjust_gain(&mut self, ctx: &Context, params: &RollingSamplerCloneParams, scroll: f32) {
        const POINTS_PER_DB: f32 = 8.0;
        self.gain_scroll += scroll;
        let steps = (self.gain_scroll / POINTS_PER_DB).trunc();
        if steps == 0.0 {
            return;
        }
        self.gain_scroll -= steps * POINTS_PER_DB;
        let max = MAX_WAVEFORM_GAIN as f32;
        let gain = (params.waveform_gain.load(Ordering::Relaxed) as f32 + steps).clamp(-max, max) as i8;
        params.waveform_gain.store(gain, Ordering::Relaxed);
        self.toasts.show_live(ctx, format!("Waveform gain {}", format_gain(gain)));
    }

    /// The host's bars and beats, in beats mode.
    fn grid(&self, params: &RollingSamplerCloneParams) -> Option<Grid> {
        if params.buffer_size.unit.load() != BufferSizeUnit::Beats {
            return None;
        }
        let recorder = self.recorder.as_ref()?;
        let tempo = self.shared.tempo_info();
        Some(Grid {
            origin: self.shared.bar_origin()
                + params.grid_offset.load(Ordering::Relaxed) as f64 / 1000.0 * recorder.sample_rate() as f64,
            frames_per_quarter: recorder.sample_rate() as f64 * 60.0 / tempo.tempo,
            numerator: tempo.time_sig.0,
            denominator: tempo.time_sig.1,
        })
    }

    /// Paints the top bar's background and the triangle that folds it away. While it's folded,
    /// the whole strip unfolds it. Returns whether it was clicked.
    fn fold_control(
        &mut self,
        ui: &mut Ui,
        bar: Rect,
        folded: bool,
        open_t: f32,
        params: &RollingSamplerCloneParams,
        pal: &Palette,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let id = Id::new("fold-bar");
        let in_charge = self.shared.parent_window.is_title_bar_removed();
        if in_charge {
            // Underneath the controls, so only what they leave free moves the window.
            let grip = ui.interact(bar, Id::new("window-grip"), Sense::click_and_drag());
            if grip.drag_started_by(PointerButton::Primary) {
                platform::drag_window(&self.shared.parent_window);
            }
        }
        let triangle = Rect::from_center_size(pos2(bar.left() + FOLD_X + self.close_room(), bar.center().y), Vec2::splat(FOLD_WIDTH));
        let hit = if folded { bar } else { triangle.expand(5.0) };
        let response = ui
            .interact(hit, id, Sense::click())
            .on_hover_text(if folded { "Show the controls" } else { "Hide the controls" });
        let hover = hover_t(&ctx, id, response.hovered());
        let press = press_t(&ctx, id, response.is_pointer_button_down_on());

        // The folded strip lights up as a whole; the open bar only lights up the triangle.
        let strip_hover = hover * (1.0 - open_t);
        let painter = ui.painter();
        painter.rect_filled(bar, 0.0, lerp_color(pal.bar, pal.text, 0.05 * strip_hover));
        let color = lerp_color(lerp_color(pal.text, pal.text_dim, 0.3), pal.text, hover);
        widgets::paint_fold_triangle(painter, triangle.center(), 8.0 * (1.0 - 0.12 * press), open_t, color);

        // Folded, the strip still says how long the buffer is. It only shows up once the bar's
        // own controls have mostly faded, so the two don't overlap.
        let label_t = ((0.5 - open_t) * 2.0).clamp(0.0, 1.0);
        if label_t > 0.0 {
            let text = painter.layout_no_wrap(self.value_text(params), font(11.0), pal.text_dim);
            let pos = pos2(triangle.right() + 6.0, bar.center().y - text.size().y / 2.0);
            painter.with_clip_rect(bar).galley(pos, text, pal.text_dim.gamma_multiply(label_t * label_t));
        }
        if in_charge {
            let center = pos2(bar.left() + FOLD_X - 2.0, bar.center().y);
            if widgets::close_button(ui, center, Id::new("close-window"), pal).on_hover_text("Close").clicked() {
                platform::close_window(&self.shared.parent_window);
            }
        }
        response.clicked()
    }

    /// See [`CLOSE_ROOM`].
    fn close_room(&self) -> f32 {
        if self.shared.parent_window.is_title_bar_removed() { CLOSE_ROOM } else { 0.0 }
    }

    /// The controls in the top bar. They're laid out for the open bar and slide up out of sight
    /// as it folds (`open_t` going to 0).
    fn top_bar(
        &mut self,
        ui: &mut Ui,
        bar: Rect,
        open_t: f32,
        interactive: bool,
        params: &RollingSamplerCloneParams,
        pal: &Palette,
    ) -> BarLayout {
        let content_rect = Rect::from_min_max(pos2(bar.left(), bar.bottom() - BAR_HEIGHT), bar.max);
        let mut content = ui.new_child(UiBuilder::new().max_rect(content_rect));
        content.set_clip_rect(bar.intersect(ui.clip_rect()));
        content.multiply_opacity(open_t.powi(3));
        if open_t <= 0.0 {
            content.set_invisible();
        } else if !interactive {
            content.disable();
        }
        let ui = &mut content;
        let bar = content_rect;

        let painter = ui.painter().clone();
        let cy = bar.center().y;
        let pad = 14.0;
        let gap = 22.0;
        let label_gap = 10.0;
        let check_size = 16.0;
        let gear_size = 18.0;

        let title = painter.layout_no_wrap("Rolling Sampler Clone".to_owned(), font(16.0), pal.text);
        let buffer_label = painter.layout_no_wrap("Buffer Size".to_owned(), font(13.0), pal.text);
        let play_label = painter.layout_no_wrap("Clear on Play".to_owned(), font(13.0), pal.text);
        let clear_width = painter.layout_no_wrap("Clear".to_owned(), font(13.0), pal.text).size().x + 20.0;

        let value_text = self.value_text(params);
        let value_text_width = painter.layout_no_wrap(value_text.clone(), font(13.0), pal.text).size().x;
        let value_width = ui.ctx().animate_value_with_time(
            Id::new("value-width"),
            (value_text_width + 22.0).max(52.0).round(),
            0.12,
        );
        let unit_width = 58.0;

        let gear = Rect::from_center_size(pos2(bar.right() - pad - gear_size / 2.0, cy), Vec2::splat(gear_size));
        let controls = buffer_label.size().x + label_gap + value_width + unit_width + gap
            + play_label.size().x + label_gap + check_size + gap + clear_width;
        let start = FOLD_X + self.close_room() + FOLD_WIDTH / 2.0 + 10.0;
        let show_title = start + title.size().x + gap + controls <= gear.left() - 12.0;

        let mut x = bar.left() + start;
        if show_title {
            let size = title.size();
            painter.galley(pos2(x, cy - size.y / 2.0), title, pal.text);
            x += size.x + gap;
        }

        let size = buffer_label.size();
        painter.galley(pos2(x, cy - size.y / 2.0), buffer_label, pal.text);
        x += size.x + label_gap;

        let value = Rect::from_min_size(pos2(x, cy - FIELD_HEIGHT / 2.0), vec2(value_width, FIELD_HEIGHT));
        x += value_width;
        let unit = Rect::from_min_size(pos2(x, cy - FIELD_HEIGHT / 2.0), vec2(unit_width, FIELD_HEIGHT));
        x += unit_width + gap;
        self.value_field(ui, value, params, pal, value_text);
        self.unit_field(ui, unit, params, pal);

        let clear = Rect::from_min_size(pos2(x, cy - FIELD_HEIGHT / 2.0), vec2(clear_width, FIELD_HEIGHT));
        let clear_tip = format!("Forget everything recorded so far ({})", chord(KEYS.command, KEYS.backspace));
        if widgets::text_button(ui, clear, Id::new("clear-buffer"), "Clear", pal).on_hover_text(clear_tip).clicked() {
            self.clear_buffer(ui.ctx());
        }
        x += clear_width + gap;

        let size = play_label.size();
        let label = Rect::from_min_size(pos2(x, cy - size.y / 2.0), size);
        painter.galley(label.min, play_label, pal.text);
        x += size.x + label_gap;
        let label_response = ui
            .interact(label, Id::new("clear-on-play-label"), Sense::click())
            .on_hover_text("Clear the buffer every time the transport starts playing");
        let mut clear_on_play = params.clear_on_play.load(Ordering::Relaxed);
        if label_response.clicked() {
            clear_on_play = !clear_on_play;
        }
        let check = Rect::from_center_size(pos2(x + check_size / 2.0, cy), Vec2::splat(check_size));
        widgets::checkbox(ui, check, Id::new("clear-on-play"), &mut clear_on_play, label_response.hovered(), pal)
            .on_hover_text("Clear the buffer every time the transport starts playing");
        params.clear_on_play.store(clear_on_play, Ordering::Relaxed);

        if widgets::gear_button(ui, gear, Id::new("settings"), self.settings_open, pal).clicked() {
            self.settings_open = !self.settings_open;
            self.beats_menu_open = false;
        }

        BarLayout { value, gear }
    }

    fn value_text(&self, params: &RollingSamplerCloneParams) -> String {
        match params.buffer_size.unit.load() {
            BufferSizeUnit::Seconds => format_seconds(params.buffer_size.seconds.load(Ordering::Relaxed)),
            BufferSizeUnit::Beats => params.buffer_size.notes.load().label(),
        }
    }

    /// The accent-coloured buffer size field. In time mode it's dragged, scrolled or typed into;
    /// in beats mode it steps through note values and opens a menu when clicked.
    fn value_field(&mut self, ui: &mut Ui, rect: Rect, params: &RollingSamplerCloneParams, pal: &Palette, text: String) {
        let ctx = ui.ctx().clone();
        let id = Id::new("buffer-value");
        let buffer_size = &params.buffer_size;
        let unit = buffer_size.unit.load();
        let painter = ui.painter().clone();

        if unit == BufferSizeUnit::Seconds && self.seconds_edit.is_some() {
            self.seconds_text_entry(ui, rect, params, pal);
            return;
        }

        let response = ui.interact(rect, id, Sense::click_and_drag());
        let hover = hover_t(&ctx, id, response.hovered() || response.dragged());
        let press = press_t(&ctx, id, response.is_pointer_button_down_on());
        let field = rect.shrink(press);
        painter.rect_filled(field, 0.0, lerp_color(pal.accent, pal.accent_hover, hover));

        let (shift, scroll) = ctx.input(|i| (i.modifiers.shift, i.smooth_scroll_delta.y));
        if !response.hovered() {
            self.scroll_accum = 0.0;
        }
        let mut notches: i32 = 0;
        if response.hovered() && !response.dragged() {
            self.scroll_accum += scroll;
            while self.scroll_accum >= 24.0 {
                notches += 1;
                self.scroll_accum -= 24.0;
            }
            while self.scroll_accum <= -24.0 {
                notches -= 1;
                self.scroll_accum += 24.0;
            }
        }

        match unit {
            BufferSizeUnit::Seconds => {
                let mut seconds = buffer_size.seconds.load(Ordering::Relaxed);
                if response.drag_started() {
                    self.value_drag = Some((seconds, 0.0));
                }
                if response.dragged()
                    && let Some((start, moved)) = &mut self.value_drag {
                        let delta = response.drag_delta();
                        *moved += (delta.x - delta.y) * if shift { 0.15 } else { 1.0 };
                        // Exponential: every 90 points doubles or halves the length.
                        seconds = quantize_seconds(*start * 2f32.powf(*moved / 90.0));
                    }
                if response.drag_stopped() {
                    self.value_drag = None;
                }
                for _ in 0..notches.unsigned_abs() {
                    seconds = step_seconds(seconds, notches.signum() as f32);
                }
                if response.clicked() {
                    self.seconds_edit = Some(trim_number(seconds));
                    self.focus_seconds_edit = true;
                }
                buffer_size.seconds.store(seconds, Ordering::Relaxed);
                response.on_hover_text("Drag or scroll to change, click to type");
            }
            BufferSizeUnit::Beats => {
                let current = buffer_size.notes.load();
                let mut index = NOTE_VALUES.iter().position(|n| *n == current).unwrap_or(4) as i32;
                if response.clicked() {
                    self.beats_menu_open = !self.beats_menu_open;
                    self.settings_open = false;
                }
                if response.drag_started() {
                    self.value_drag = Some((0.0, 0.0));
                }
                if response.dragged()
                    && let Some((_, moved)) = &mut self.value_drag {
                        let delta = response.drag_delta();
                        *moved += delta.x - delta.y;
                        while *moved >= 18.0 {
                            index += 1;
                            *moved -= 18.0;
                        }
                        while *moved <= -18.0 {
                            index -= 1;
                            *moved += 18.0;
                        }
                    }
                if response.drag_stopped() {
                    self.value_drag = None;
                }
                index = (index + notches).clamp(0, NOTE_VALUES.len() as i32 - 1);
                buffer_size.notes.store(NOTE_VALUES[index as usize]);
                let tempo = self.shared.tempo_info();
                let tip = if buffer_size.is_clamped(tempo) {
                    format!("Capped at {} s at this tempo", MAX_BUFFER_SECONDS)
                } else if self.shared.host_reports_tempo() {
                    "Click to pick a length, or drag or scroll to change".to_owned()
                } else {
                    "The host doesn't report a tempo, so 120 BPM is assumed".to_owned()
                };
                response.on_hover_text(tip);
            }
        }

        // The number ticks when it changes.
        let now = ctx.input(|i| i.time);
        if text != self.last_value_text {
            if !self.last_value_text.is_empty() {
                self.value_changed_at = now;
            }
            self.last_value_text = text.clone();
        }
        let tick = (1.0 - ((now - self.value_changed_at) / 0.14) as f32).clamp(0.0, 1.0);
        if tick > 0.0 {
            ctx.request_repaint();
        }
        let size = 13.0 * (1.0 + 0.08 * easing::cubic_out(tick));
        painter.text(field.center(), Align2::CENTER_CENTER, text, font(size), pal.on_accent);
        if ui.rect_contains_pointer(rect) || self.value_drag.is_some() {
            ctx.set_cursor_icon(CursorIcon::ResizeVertical);
        }
    }

    fn seconds_text_entry(&mut self, ui: &mut Ui, rect: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
        ui.painter().rect_filled(rect, 0.0, pal.accent_hover);
        let Some(text) = self.seconds_edit.as_mut() else {
            return;
        };
        let edit = TextEdit::singleline(text)
            .id(Id::new("seconds-entry"))
            .frame(false)
            .horizontal_align(Align::Center)
            .font(font(13.0))
            .text_color(pal.on_accent)
            .desired_width(rect.width() - 6.0)
            .margin(vec2(3.0, 3.0));
        let response = ui.put(rect, edit);
        if self.focus_seconds_edit {
            response.request_focus();
            self.focus_seconds_edit = false;
            // Typing replaces the old value.
            let mut state = TextEdit::load_state(ui.ctx(), response.id).unwrap_or_default();
            let all = CCursorRange::two(CCursor::new(0), CCursor::new(text.chars().count()));
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), response.id);
        }
        let (enter, escape) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        if response.lost_focus() || enter || escape {
            if !escape
                && let Some(seconds) = parse_seconds(text) {
                    params.buffer_size.seconds.store(quantize_seconds(seconds), Ordering::Relaxed);
                }
            self.seconds_edit = None;
            ui.memory_mut(|memory| memory.surrender_focus(Id::new("seconds-entry")));
        }
    }

    /// The "Time"/"Beats" toggle. The labels roll past each other when it flips.
    fn unit_field(&mut self, ui: &mut Ui, rect: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
        let ctx = ui.ctx().clone();
        let id = Id::new("buffer-unit");
        let response = ui
            .interact(rect, id, Sense::click())
            .on_hover_text("Switch between a length in seconds and a tempo-synced length");
        if response.clicked() {
            let unit = params.buffer_size.unit.load().toggled();
            params.buffer_size.unit.store(unit);
            self.beats_menu_open = false;
            self.seconds_edit = None;
        }
        if response.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }

        let unit = params.buffer_size.unit.load();
        let hover = hover_t(&ctx, id, response.hovered());
        let press = press_t(&ctx, id, response.is_pointer_button_down_on());
        let field = rect.shrink(press);
        let painter = ui.painter().with_clip_rect(field);
        painter.rect_filled(field, 0.0, lerp_color(pal.field, pal.field_hover, hover));

        let t = ctx.animate_bool_with_time_and_easing(id.with("unit"), unit == BufferSizeUnit::Beats, 0.22, easing::cubic_out);
        let travel = field.height() * 0.8;
        painter.text(
            field.center() - vec2(0.0, t * travel),
            Align2::CENTER_CENTER,
            BufferSizeUnit::Seconds.label(),
            font(13.0),
            pal.text.gamma_multiply(1.0 - t),
        );
        painter.text(
            field.center() + vec2(0.0, (1.0 - t) * travel),
            Align2::CENTER_CENTER,
            BufferSizeUnit::Beats.label(),
            font(13.0),
            pal.text.gamma_multiply(t),
        );
    }

    /// Shows a popup that fades, slides and grows out of `origin` while `t` goes from 0 to 1.
    #[allow(clippy::too_many_arguments)]
    fn popup<R>(
        ctx: &Context,
        id: Id,
        position: Pos2,
        size: Vec2,
        origin: Pos2,
        t: f32,
        pal: &Palette,
        add_contents: impl FnOnce(&mut Ui, Rect) -> R,
    ) -> (Rect, R) {
        let scale = 0.94 + 0.06 * t;
        let transform = TSTransform::new(origin.to_vec2() * (1.0 - scale), scale);
        ctx.set_transform_layer(LayerId::new(Order::Foreground, id), transform);
        let inner = Area::new(id)
            .order(Order::Foreground)
            .fixed_pos(position)
            .interactable(t > 0.5)
            .show(ctx, |ui| {
                ui.set_opacity(t);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                widgets::popup_frame(ui.painter(), rect, pal);
                add_contents(ui, rect)
            });
        (inner.response.rect, inner.inner)
    }

    /// Closes a popup when a press lands outside it and its button. That press then doesn't
    /// also reach the waveform.
    fn close_on_outside_press(&mut self, ctx: &Context, popup: Rect, anchor: Rect) -> bool {
        let pressed_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !popup.contains(p) && !anchor.expand(4.0).contains(p))
        });
        if pressed_outside {
            self.view.ignore_current_press();
        }
        pressed_outside
    }

    fn settings_popup(&mut self, ctx: &Context, gear: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
        const COLUMN: f32 = 170.0;
        const GUTTER: f32 = 22.0;
        const ROW: f32 = 29.0;

        let id = Id::new("settings-popup");
        let t = ctx.animate_bool_with_time_and_easing(id, self.settings_open, 0.16, easing::cubic_out);
        if t <= 0.0 {
            return;
        }
        // Three rows in three columns, then the clips folder across all of them.
        let size = vec2(3.0 * COLUMN + 2.0 * GUTTER + 24.0, 4.0 * ROW + 20.0);
        let position = pos2(gear.right() + 4.0 - size.x, gear.bottom() + 10.0 - (1.0 - t) * 6.0);
        let origin = pos2(gear.center().x, gear.bottom());
        let clips_dir = self.clips_dir();
        let picking = self.folder_pick.is_some();
        let in_beats = params.buffer_size.unit.load() == BufferSizeUnit::Beats;
        let prefs = self.prefs.clone();
        let mut change_folder = false;

        let (popup, ()) = Self::popup(ctx, id, position, size, origin, t, pal, |ui, rect| {
            let cell = |column: usize, row: usize| {
                Rect::from_min_size(
                    rect.min + vec2(12.0 + column as f32 * (COLUMN + GUTTER), 7.0 + row as f32 * ROW),
                    vec2(COLUMN, 28.0),
                )
            };
            let painter = ui.painter().clone();
            let folder_row = Rect::from_min_size(
                pos2(rect.left() + 12.0, cell(0, 3).top() + 6.0),
                vec2(rect.width() - 24.0, 28.0),
            );
            for column in 1..3 {
                let x = cell(column, 0).left() - GUTTER / 2.0;
                painter.line_segment(
                    [pos2(x, rect.top() + 10.0), pos2(x, folder_row.top() - 10.0)],
                    egui::Stroke::new(1.0f32, pal.popup_border),
                );
            }
            painter.line_segment(
                [pos2(rect.left() + 12.0, folder_row.top() - 4.0), pos2(rect.right() - 12.0, folder_row.top() - 4.0)],
                egui::Stroke::new(1.0f32, pal.popup_border),
            );

            let theme_row = cell(0, 0);
            painter.text(theme_row.left_center(), Align2::LEFT_CENTER, "Theme", font(13.0), pal.text);
            let mut theme = match prefs.theme() {
                ThemeType::Dark => 0,
                ThemeType::Light => 1,
            };
            let toggle = Rect::from_min_size(pos2(theme_row.right() - 104.0, theme_row.center().y - 11.0), vec2(104.0, 22.0));
            if widgets::segmented(ui, toggle, Id::new("theme-toggle"), &["Dark", "Light"], &mut theme, pal) {
                prefs.set_theme(if theme == 0 { ThemeType::Dark } else { ThemeType::Light });
            }

            let mut show_hints = prefs.show_hints();
            check_row(ui, cell(1, 0), "show-hints", "Show hints", "Show instructions while hovering the waveform", &mut show_hints, true, pal);
            prefs.set_show_hints(show_hints);
            let mut trim = params.trim_silence.load(Ordering::Relaxed);
            check_row(ui, cell(1, 1), "trim-silence", "Trim silence", "Cut leading and trailing silence from dragged and copied clips", &mut trim, true, pal);
            params.trim_silence.store(trim, Ordering::Relaxed);
            let mut pause = params.pause_when_silent.load(Ordering::Relaxed);
            check_row(ui, cell(1, 2), "pause-when-silent", "Pause when silent", "Stop recording after 2 seconds of silence (sooner for short buffers), so it doesn't replace what you've recorded", &mut pause, true, pal);
            params.pause_when_silent.store(pause, Ordering::Relaxed);
            let snap_tip = if in_beats {
                format!("Snap selections to the beat grid. Hold {} to select freely", KEYS.command)
            } else {
                "The beat grid shows when the buffer size is in beats".to_owned()
            };
            let mut snap = params.snap_to_grid.load(Ordering::Relaxed);
            check_row(ui, cell(2, 0), "snap-to-grid", "Snap to grid", &snap_tip, &mut snap, in_beats, pal);
            params.snap_to_grid.store(snap, Ordering::Relaxed);

            smoothing_row(ui, cell(0, 1), params, pal);
            gain_row(ui, cell(0, 2), params, pal);
            grid_offset_row(ui, cell(2, 1), params, in_beats, pal);
            if link_row(ui, cell(2, 2), "clips-folder", "Show clips folder", None, "Open the folder clips are saved in", pal) {
                let _ = std::fs::create_dir_all(&clips_dir);
                ui.ctx().open_url(egui::OpenUrl::new_tab(clips_dir.display().to_string()));
            }

            // Where clips are saved, with as much of the path as fits.
            let label = painter.layout_no_wrap("Save clips to".to_owned(), font(13.0), pal.text);
            let label_width = label.size().x;
            painter.galley(pos2(folder_row.left(), folder_row.center().y - label.size().y / 2.0), label, pal.text);
            let change_label = if picking { "Choosing…" } else { "Change…" };
            let change_width = painter.layout_no_wrap(change_label.to_owned(), font(12.0), pal.text).size().x + 4.0;
            let change = Rect::from_min_max(pos2(folder_row.right() - change_width, folder_row.top()), folder_row.max);
            let path_rect = Rect::from_min_max(
                pos2(folder_row.left() + label_width + 12.0, folder_row.top()),
                pos2(change.left() - 12.0, folder_row.bottom()),
            );
            let full_path = clips_dir.display().to_string();
            let shown = fit_path(&painter, &clips_dir, path_rect.width());
            painter.text(path_rect.left_center(), Align2::LEFT_CENTER, shown, font(12.0), pal.text_dim);
            ui.interact(path_rect, Id::new("clips-folder-path"), Sense::hover()).on_hover_text(&full_path);
            if link_row(ui, change, "change-clips-folder", change_label, None, "Pick the folder dragged and copied clips are saved in", pal) {
                change_folder = true;
            }
        });

        if change_folder {
            self.choose_clips_folder(ctx, &clips_dir);
        }
        if self.settings_open && self.close_on_outside_press(ctx, popup, gear) {
            self.settings_open = false;
        }
    }

    /// The tempo-synced lengths, as a grid so it fits under the top bar at any window size.
    fn beats_menu(&mut self, ctx: &Context, field: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
        const COLUMNS: usize = 3;
        const CELL: Vec2 = vec2(82.0, 34.0);
        const PAD: f32 = 4.0;

        let id = Id::new("beats-menu");
        let in_beats = params.buffer_size.unit.load() == BufferSizeUnit::Beats;
        let t = ctx.animate_bool_with_time_and_easing(id, self.beats_menu_open && in_beats, 0.14, easing::cubic_out);
        if t <= 0.0 {
            return;
        }
        let rows = NOTE_VALUES.len().div_ceil(COLUMNS);
        let size = vec2(COLUMNS as f32 * CELL.x, rows as f32 * CELL.y) + Vec2::splat(2.0 * PAD);
        let position = pos2(field.left(), field.bottom() + 4.0 - (1.0 - t) * 6.0);
        let origin = pos2(field.center().x, field.bottom());
        let current = params.buffer_size.notes.load();
        let tempo = self.shared.tempo_info();
        let mut picked = None;

        let (popup, ()) = Self::popup(ctx, id, position, size, origin, t, pal, |ui, rect| {
            let cell_at = |column: f32, row: f32| {
                Rect::from_min_size(rect.min + Vec2::splat(PAD) + vec2(column * CELL.x, row * CELL.y), CELL).shrink(1.0)
            };
            let cell = |index: usize| cell_at((index % COLUMNS) as f32, (index / COLUMNS) as f32);

            let mut hovered = None;
            for (index, note) in NOTE_VALUES.iter().enumerate() {
                let response = ui.interact(cell(index), id.with(index), Sense::click());
                if response.hovered() {
                    hovered = Some(index);
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if response.clicked() {
                    picked = Some(*note);
                }
            }

            let painter = ui.painter().clone();
            let selected = NOTE_VALUES.iter().position(|n| *n == current);
            // The hover highlight glides from cell to cell.
            let hover_on = ui.ctx().animate_bool_with_time(id.with("hover-on"), hovered.is_some_and(|h| Some(h) != selected), 0.1);
            if let Some(index) = hovered.or(selected) {
                let x = ui.ctx().animate_value_with_time(id.with("hover-x"), (index % COLUMNS) as f32, 0.08);
                let y = ui.ctx().animate_value_with_time(id.with("hover-y"), (index / COLUMNS) as f32, 0.08);
                painter.rect_filled(cell_at(x, y), 2.0, pal.field.gamma_multiply(hover_on));
            }
            if let Some(selected) = selected {
                painter.rect_filled(cell(selected), 2.0, pal.accent);
            }

            for (index, note) in NOTE_VALUES.iter().enumerate() {
                let rect = cell(index);
                let on = Some(index) == selected;
                let mut length = note.quarter_notes(tempo.time_sig) * 60.0 / tempo.tempo;
                let capped = length > MAX_BUFFER_SECONDS as f64;
                length = length.min(MAX_BUFFER_SECONDS as f64);
                let detail = if capped { format!("max {}", format_duration(length)) } else { format_duration(length) };
                let (text, dim) = if on {
                    (pal.on_accent, pal.on_accent.gamma_multiply(0.75))
                } else {
                    (pal.text, pal.text_dim)
                };
                painter.text(rect.center() - vec2(0.0, 6.0), Align2::CENTER_CENTER, note.label(), font(13.0), text);
                painter.text(rect.center() + vec2(0.0, 8.0), Align2::CENTER_CENTER, detail, font(10.5), dim);
            }
        });

        if let Some(note) = picked {
            params.buffer_size.notes.store(note);
            self.beats_menu_open = false;
        }
        if self.beats_menu_open && self.close_on_outside_press(ctx, popup, field) {
            self.beats_menu_open = false;
        }
    }

    /// Captures the selection as a clip, applying the silence settings.
    fn prepare_clip(&self, params: &RollingSamplerCloneParams) -> Result<Clip, &'static str> {
        let recorder = self.recorder.as_ref().ok_or("The audio engine isn't running")?;
        let (ranges, count) = self.view.selected_ranges().ok_or("Select some audio first")?;
        let mut clip = Clip::capture(recorder, &ranges[..count], recorder.valid_from() as i64);
        if params.trim_silence.load(Ordering::Relaxed) {
            if !clip.trim_silence(SILENCE_THRESHOLD, TRIM_PRE_ROLL_SECONDS, TRIM_POST_ROLL_SECONDS) {
                return Err("The selection is silent");
            }
        } else if clip.is_silent(0.0) {
            return Err("The selection is silent");
        }
        Ok(clip)
    }

    fn start_drag_out(&mut self, ctx: &Context, params: &RollingSamplerCloneParams, pal: &Palette) {
        let now = ctx.input(|i| i.time);
        let clip = match self.prepare_clip(params) {
            Ok(clip) => clip,
            Err(message) => {
                self.toasts.show(ctx, message, Tone::Warning);
                self.view.shake(now);
                self.view.cancel_gesture();
                return;
            }
        };
        let path = match clip.save(&self.clips_dir()) {
            Ok(path) => path,
            Err(err) => {
                self.toasts.show(ctx, format!("Couldn't save the clip: {err}"), Tone::Warning);
                self.view.cancel_gesture();
                return;
            }
        };
        let smoothing = params.smoothing.load(Ordering::Relaxed).min(100) as f32 / 100.0;
        let preview = DragPreview::render(&clip, ctx.pixels_per_point(), smoothing, waveform_gain(params), to_rgba(pal.accent), to_rgba(pal.on_accent));
        match platform::start_file_drag(&self.shared.parent_window, &path, Some(&preview), &self.drag) {
            Ok(()) => {}
            Err(PlatformError::ButtonReleased) => self.view.cancel_gesture(),
            Err(PlatformError::Unsupported) => {
                self.toasts.show(
                    ctx,
                    "Dragging isn't supported on this platform yet; the clip was saved to the clips folder",
                    Tone::Info,
                );
                self.view.cancel_gesture();
            }
            Err(err) => {
                self.toasts.show(ctx, format!("Couldn't start the drag: {err}"), Tone::Warning);
                self.view.cancel_gesture();
            }
        }
    }

    fn copy_selection(&mut self, ctx: &Context, params: &RollingSamplerCloneParams) {
        let now = ctx.input(|i| i.time);
        let clip = match self.prepare_clip(params) {
            Ok(clip) => clip,
            Err(message) => {
                self.toasts.show(ctx, message, Tone::Warning);
                self.view.shake(now);
                return;
            }
        };
        let path = match clip.save(&self.clips_dir()) {
            Ok(path) => path,
            Err(err) => {
                self.toasts.show(ctx, format!("Couldn't save the clip: {err}"), Tone::Warning);
                return;
            }
        };
        let length = format_duration(clip.duration_seconds());
        match platform::copy_file_to_clipboard(&path) {
            Ok(()) => {
                self.toasts.show(ctx, format!("Copied a {length} clip, paste it into your DAW"), Tone::Success);
                self.view.flash(now);
            }
            Err(PlatformError::Unsupported) => self.toasts.show(
                ctx,
                format!("Saved a {length} clip; copying files isn't supported on this platform yet"),
                Tone::Info,
            ),
            Err(err) => self.toasts.show(ctx, format!("Couldn't copy the clip: {err}"), Tone::Warning),
        }
    }

    /// The folder clips are saved in.
    fn clips_dir(&self) -> PathBuf {
        self.prefs.clips_folder().unwrap_or_else(files::default_clip_dir)
    }

    /// Opens a folder picker for where clips are saved. The picker runs on its own thread: on
    /// macOS it's shown on the main thread once this frame is over (a modal dialog inside the
    /// frame callback would re-enter the editor), and elsewhere it just runs there.
    fn choose_clips_folder(&mut self, ctx: &Context, current: &Path) {
        if self.folder_pick.is_some() {
            return;
        }
        let start = current
            .ancestors()
            .find(|folder| folder.is_dir())
            .map(Path::to_path_buf)
            .or_else(dirs_next::home_dir);
        let (sender, receiver) = channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("clips folder picker".to_owned())
            .spawn(move || {
                let mut dialog = rfd::FileDialog::new()
                    .set_title("Choose where clips are saved")
                    .set_can_create_directories(true);
                if let Some(start) = start {
                    dialog = dialog.set_directory(start);
                }
                let _ = sender.send(dialog.pick_folder());
            });
        match spawned {
            Ok(_) => self.folder_pick = Some(receiver),
            Err(_) => self.toasts.show(ctx, "Couldn't open the folder picker", Tone::Warning),
        }
    }

    fn poll_folder_pick(&mut self, ctx: &Context) {
        let Some(receiver) = &self.folder_pick else {
            return;
        };
        let picked = match receiver.try_recv() {
            Ok(picked) => picked,
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(TryRecvError::Disconnected) => None,
        };
        self.folder_pick = None;
        let Some(folder) = picked else {
            return;
        };
        let saved = self.prefs.set_clips_folder(folder.clone());
        let name = folder.file_name().map_or_else(|| folder.display().to_string(), |name| name.to_string_lossy().into_owned());
        match saved {
            Ok(()) => self.toasts.show(ctx, format!("Clips will be saved in “{name}”"), Tone::Success),
            Err(err) => self.toasts.show(
                ctx,
                format!("Clips will be saved in “{name}” for now, but it couldn't be remembered: {err}"),
                Tone::Warning,
            ),
        }
    }

    /// Forgets everything recorded so far. The audio thread keeps writing; only what's already
    /// recorded is marked as cleared, which is safe from any thread.
    fn clear_buffer(&mut self, ctx: &Context) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        recorder.clear();
        self.view.clear_selection(ctx.input(|i| i.time));
        self.toasts.show(ctx, "Cleared the buffer", Tone::Info);
    }

    /// Cmd (Ctrl) + C copies, + A selects everything, + Backspace clears the buffer. Backspace,
    /// Delete and Escape deselect; Escape closes menus first.
    fn handle_shortcuts(&mut self, ctx: &Context, params: &RollingSamplerCloneParams) {
        if ctx.memory(|memory| memory.focused().is_some()) {
            return; // Typing into the seconds field.
        }
        #[derive(Default)]
        struct Pressed {
            copy: bool,
            select_all: bool,
            clear_buffer: bool,
            deselect: bool,
        }
        let pressed = ctx.input(|i| {
            let mut pressed = Pressed::default();
            for event in &i.events {
                match event {
                    Event::Copy => pressed.copy = true,
                    Event::Key { key: Key::Backspace | Key::Delete, pressed: true, modifiers, .. } => {
                        if modifiers.command || modifiers.ctrl || modifiers.mac_cmd {
                            pressed.clear_buffer = true;
                        } else {
                            pressed.deselect = true;
                        }
                    }
                    Event::Key { key, pressed: true, modifiers, .. }
                        if modifiers.command || modifiers.ctrl || modifiers.mac_cmd =>
                    {
                        pressed.copy |= *key == Key::C;
                        pressed.select_all |= *key == Key::A;
                    }
                    _ => {}
                }
            }
            pressed
        });
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));

        let now = ctx.input(|i| i.time);
        if escape && (self.settings_open || self.beats_menu_open) {
            self.settings_open = false;
            self.beats_menu_open = false;
        } else if escape || pressed.deselect {
            self.view.clear_selection(now);
        }
        if pressed.select_all
            && let Some(recorder) = &self.recorder
        {
            self.view.select_all(recorder.valid_from());
        }
        if pressed.clear_buffer {
            self.clear_buffer(ctx);
        }
        if pressed.copy && !self.drag.is_active() {
            self.copy_selection(ctx, params);
        }
    }

    /// egui-baseview doesn't apply cursor icons on macOS, so the one egui asked for is passed on
    /// every frame; the platform code keeps it on screen while the pointer is over the editor.
    fn update_cursor(&mut self, ctx: &Context) {
        // The window's resize handle in the bottom-right corner doesn't ask for a cursor itself.
        let corner_id = Id::new("res-wind").with("corner");
        let screen = ctx.screen_rect();
        let corner = Rect::from_min_max(screen.max - Vec2::splat(ctx.style().visuals.resize_corner_size), screen.max);
        let resizing = ctx.dragged_id() == Some(corner_id);
        let over_corner = ctx.dragged_id().is_none()
            && ctx.input(|i| i.pointer.hover_pos()).is_some_and(|pointer| corner.contains(pointer));
        if resizing || over_corner {
            ctx.set_cursor_icon(CursorIcon::ResizeNwSe);
        }

        if cfg!(test) {
            return; // Offscreen previews run off the main thread.
        }
        // While AppKit drags a clip out, it shows its own cursors.
        let has_pointer = ctx.input(|i| i.pointer.has_pointer());
        let icon = (has_pointer && !self.view.is_dragging_out()).then(|| ctx.output(|output| output.cursor_icon));
        platform::set_cursor(&self.shared.parent_window, icon);
    }
}

/// A settings row with a label and a check box on the right. Clicking the label toggles it too.
#[allow(clippy::too_many_arguments)]
fn check_row(
    ui: &mut Ui,
    row: Rect,
    id: &str,
    label: &str,
    tooltip: &str,
    checked: &mut bool,
    enabled: bool,
    pal: &Palette,
) {
    let id = Id::new(id);
    let label_rect = Rect::from_min_size(row.min, vec2(row.width() - 30.0, row.height()));
    let color = if enabled { pal.text } else { pal.text_dim };
    ui.painter().text(row.left_center(), Align2::LEFT_CENTER, label, font(13.0), color);
    let label_response = ui.interact(label_rect, id.with("label"), Sense::click()).on_hover_text(tooltip);
    if label_response.clicked() {
        *checked = !*checked;
    }
    let check = Rect::from_center_size(pos2(row.right() - 9.0, row.center().y), Vec2::splat(18.0));
    widgets::checkbox(ui, check, id, checked, label_response.hovered(), pal).on_hover_text(tooltip);
}

/// The waveform smoothing setting: a label and a percentage slider.
fn smoothing_row(ui: &mut Ui, row: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
    const TIP: &str = "How much the waveform is smoothed. Long buffers are smoothed less, so hits stay \
        apart. Double-click to reset";
    let id = Id::new("smoothing");
    ui.painter().text(row.left_center(), Align2::LEFT_CENTER, "Smoothing", font(13.0), pal.text);
    let label = Rect::from_min_size(row.min, vec2(row.width() - 110.0, row.height()));
    ui.interact(label, id.with("label"), Sense::hover()).on_hover_text(TIP);

    let slider = Rect::from_min_size(pos2(row.right() - 104.0, row.center().y - 10.0), vec2(104.0, 20.0));
    let mut amount = params.smoothing.load(Ordering::Relaxed).min(100) as f32 / 100.0;
    let text = format!("{}%", (amount * 100.0).round());
    let default = DEFAULT_SMOOTHING as f32 / 100.0;
    let (response, changed) = widgets::slider(ui, slider, id, &mut amount, default, &text, pal);
    response.on_hover_text(TIP);
    if changed {
        params.smoothing.store((amount * 100.0).round() as u8, Ordering::Relaxed);
    }
}

/// The factor the waveform is drawn larger by.
fn waveform_gain(params: &RollingSamplerCloneParams) -> f32 {
    10f32.powf(params.waveform_gain.load(Ordering::Relaxed) as f32 / 20.0)
}

fn format_gain(db: i8) -> String {
    if db == 0 { "0 dB".to_owned() } else { format!("{db:+} dB") }
}

/// How much larger or smaller the waveform is drawn.
fn gain_row(ui: &mut Ui, row: Rect, params: &RollingSamplerCloneParams, pal: &Palette) {
    let tip = format!(
        "How large the waveform is drawn. The audio itself doesn't change. Double-click to reset, or use {} over the waveform",
        chord(KEYS.alt, "scroll"),
    );
    let id = Id::new("waveform-gain");
    ui.painter().text(row.left_center(), Align2::LEFT_CENTER, "Gain", font(13.0), pal.text);
    let label = Rect::from_min_size(row.min, vec2(row.width() - 110.0, row.height()));
    ui.interact(label, id.with("label"), Sense::hover()).on_hover_text(&tip);

    let slider = Rect::from_min_size(pos2(row.right() - 104.0, row.center().y - 10.0), vec2(104.0, 20.0));
    let db = params.waveform_gain.load(Ordering::Relaxed);
    let range = MAX_WAVEFORM_GAIN as f32;
    let mut amount = (db as f32 / range + 1.0) / 2.0;
    let text = format_gain(db);
    let (response, changed) = widgets::slider(ui, slider, id, &mut amount, 0.5, &text, pal);
    response.on_hover_text(&tip);
    if changed {
        params.waveform_gain.store(((amount * 2.0 - 1.0) * range).round() as i8, Ordering::Relaxed);
    }
}

/// Lines the beat grid up with audio that arrives late.
fn grid_offset_row(ui: &mut Ui, row: Rect, params: &RollingSamplerCloneParams, enabled: bool, pal: &Palette) {
    const TIP: &str = "Latency from other plugins makes audio arrive later than the song position your DAW \
        reports. Auto measures it from the beat of what you play. Drag to set it yourself (Shift for fine \
        steps), double-click to go back to Auto";
    let id = Id::new("grid-offset");
    let color = if enabled { pal.text } else { pal.text_dim };
    ui.painter().text(row.left_center(), Align2::LEFT_CENTER, "Grid offset", font(13.0), color);
    let label = Rect::from_min_size(row.min, vec2(row.width() - 96.0, row.height()));
    ui.interact(label, id.with("label"), Sense::hover()).on_hover_text(TIP);

    let field = Rect::from_min_size(pos2(row.right() - 90.0, row.center().y - 10.0), vec2(90.0, 20.0));
    let mut offset = params.grid_offset.load(Ordering::Relaxed);
    let auto = params.grid_offset_auto.load(Ordering::Relaxed);
    let text = if auto { format!("Auto: {offset:.0} ms") } else { format!("{offset:.1} ms") };
    let (response, changed) = widgets::drag_number(ui, field, id, &mut offset, GRID_OFFSET_RANGE, 1.0, 0.5, &text, pal);
    if response.double_clicked() {
        params.grid_offset_auto.store(true, Ordering::Relaxed);
    } else if changed {
        params.grid_offset_auto.store(false, Ordering::Relaxed);
        params.grid_offset.store((offset * 10.0).round() / 10.0, Ordering::Relaxed);
    }
    response.on_hover_text(TIP);
}

/// A settings row that acts like a link, with an optional shortcut on the right. Returns whether
/// it was clicked.
fn link_row(ui: &mut Ui, row: Rect, id: &str, label: &str, shortcut: Option<&str>, tooltip: &str, pal: &Palette) -> bool {
    let id = Id::new(id);
    let response = ui.interact(row, id, Sense::click()).on_hover_text(tooltip);
    let hover = hover_t(ui.ctx(), id, response.hovered());
    let press = press_t(ui.ctx(), id, response.is_pointer_button_down_on());
    let color = lerp_color(pal.text_dim, pal.accent, hover);
    let painter = ui.painter();
    painter.text(row.left_center() + vec2(press, 0.0), Align2::LEFT_CENTER, label, font(12.0), color);
    if let Some(shortcut) = shortcut {
        painter.text(row.right_center(), Align2::RIGHT_CENTER, shortcut, font(12.0), pal.text_dim.gamma_multiply(0.8));
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response.clicked()
}

/// `path` for display in `width` points: the home folder as `~`, and folders from the middle
/// left out (`~/Music/…/Clips`) until it fits.
fn fit_path(painter: &egui::Painter, path: &Path, width: f32) -> String {
    let home = dirs_next::home_dir();
    let shortened = home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
        .map(|rest| Path::new("~").join(rest));
    let display = shortened.as_deref().unwrap_or(path).display().to_string();
    let separator = std::path::MAIN_SEPARATOR;
    let fits = |text: &str| painter.layout_no_wrap(text.to_owned(), font(12.0), egui::Color32::WHITE).size().x <= width;
    if fits(&display) {
        return display;
    }
    let parts: Vec<&str> = display.split(separator).collect();
    for skip in 1..parts.len().saturating_sub(1) {
        let candidate = format!("{}{separator}…{separator}{}", parts[0], parts[skip + 1..].join(&separator.to_string()));
        if fits(&candidate) {
            return candidate;
        }
    }
    // Even the last folder is too long: cut its name short.
    let last: Vec<char> = parts.last().copied().unwrap_or_default().chars().collect();
    for keep in (1..last.len()).rev() {
        let candidate = format!("…{}…", last[..keep].iter().collect::<String>());
        if fits(&candidate) {
            return candidate;
        }
    }
    "…".to_owned()
}

/// `10s`, `2.5s`.
fn format_seconds(seconds: f32) -> String {
    let tenths = (seconds * 10.0).round();
    if seconds < 10.0 && tenths % 10.0 != 0.0 {
        format!("{:.1}s", tenths / 10.0)
    } else {
        format!("{:.0}s", seconds.round())
    }
}

fn trim_number(seconds: f32) -> String {
    let text = format!("{seconds:.1}");
    text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
}

/// Rounds to tenths below ten seconds and whole seconds above, within the allowed range.
fn quantize_seconds(seconds: f32) -> f32 {
    let seconds = seconds.clamp(MIN_BUFFER_SECONDS, MAX_BUFFER_SECONDS);
    if seconds < 10.0 {
        (seconds * 10.0).round() / 10.0
    } else {
        seconds.round()
    }
}

/// One scroll notch up or down, snapping to round values.
fn step_seconds(seconds: f32, direction: f32) -> f32 {
    let step = if seconds < 5.0 || (seconds == 5.0 && direction < 0.0) {
        0.5
    } else if seconds < 20.0 || (seconds == 20.0 && direction < 0.0) {
        1.0
    } else {
        5.0
    };
    quantize_seconds((seconds / step).round() * step + direction * step)
}

/// Accepts `12`, `12.5`, `12s`, `1:30` and `1m30s`.
fn parse_seconds(text: &str) -> Option<f32> {
    let text = text.trim().to_lowercase();
    if let Some((minutes, seconds)) = text.split_once(':') {
        return Some(minutes.trim().parse::<f32>().ok()? * 60.0 + seconds.trim().parse::<f32>().ok()?);
    }
    if let Some((minutes, rest)) = text.split_once('m') {
        let seconds = rest.trim().trim_end_matches('s').trim();
        let seconds = if seconds.is_empty() { 0.0 } else { seconds.parse::<f32>().ok()? };
        return Some(minutes.trim().parse::<f32>().ok()? * 60.0 + seconds);
    }
    text.trim_end_matches('s').trim().parse::<f32>().ok().filter(|s| s.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_formatting_and_parsing() {
        assert_eq!(format_seconds(10.0), "10s");
        assert_eq!(format_seconds(2.5), "2.5s");
        assert_eq!(format_seconds(3.0), "3s");
        assert_eq!(parse_seconds("1:30"), Some(90.0));
        assert_eq!(parse_seconds("1m30s"), Some(90.0));
        assert_eq!(parse_seconds(" 12.5s "), Some(12.5));
        assert_eq!(parse_seconds("abc"), None);
    }

    #[test]
    fn seconds_steps_snap_to_round_values() {
        assert_eq!(step_seconds(4.7, 1.0), 5.0);
        assert_eq!(step_seconds(5.0, -1.0), 4.5);
        assert_eq!(step_seconds(10.0, 1.0), 11.0);
        assert_eq!(step_seconds(20.0, 1.0), 25.0);
        assert_eq!(step_seconds(120.0, 1.0), 120.0);
        assert_eq!(step_seconds(1.0, -1.0), 1.0);
        assert_eq!(quantize_seconds(0.2), 1.0);
        assert_eq!(quantize_seconds(33.4), 33.0);
    }
}
