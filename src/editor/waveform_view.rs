//! The waveform panel: drawing the circular recording, selecting, panning and starting drags.
//!
//! See [`crate::timeline`] for how the recording maps onto the panel. In short: the view never
//! scrolls on its own. A write cursor sweeps across it, overwriting the oldest audio. Holding
//! Option/Alt (or the middle mouse button) and dragging, or scrolling sideways, turns the view. Option/Alt and
//! scrolling makes the waveform larger or smaller.
//!
//! A drag selects the audio between where it starts and where it ends, replacing the selection.
//! A selection itself is split in two: dragging its top half selects again, dragging its bottom
//! half drags the audio out into the DAW. With Shift held, dragging anywhere selects again.
//!
//! In beats mode a grid shows the song's bars and beats, and selections snap to it. The grid
//! stays put on the panel: when the song position jumps (the transport starting, a loop), the
//! audio and the cursor move instead, so the cursor always shows where the song is. After a pan or
//! a change of length, the panel's edges settle onto grid lines, so the cells at either end are
//! whole.

use std::sync::Arc;

use nih_plug_egui::egui::{
    Align2, Color32, CursorIcon, Mesh, Modifiers, Painter, PointerButton, Pos2, Rangef, Rect,
    Response, Sense, Shape, Stroke, Ui, emath::easing, pos2, vec2,
};

use super::keys::{KEYS, chord};
use super::theme::{Palette, lerp_color};
use super::widgets::{font, inner_corners};
use crate::platform;
use crate::recorder::Recorder;
use crate::timeline::{Ranges, Selection, Timeline};
use crate::waveform::{Bucket, LevelSelector, envelope_reach, smooth_envelope};

pub(crate) const PANEL_RADIUS: u8 = 8;
const MAX_COLUMNS: usize = 8192;
/// Time constant of the zoom animation when the buffer length changes, in seconds.
const ZOOM_SMOOTHING: f64 = 0.07;
/// Time constant of the pan momentum after a flick, in seconds.
const PAN_FRICTION: f64 = 0.25;
/// Columns quieter than this (about -50 dBFS) never count as part of a sound for double-click
/// selection.
const SOUND_THRESHOLD: f32 = 0.003;
/// A sound ends once it has decayed this far below its peak (about -30 dB).
const SOUND_TAIL: f32 = 0.03;
/// How much the level has to jump back up after falling to count as a new onset.
const ONSET_RISE: f32 = 2.5;
/// Gaps shorter than this don't split a sound for double-click selection, in seconds.
const SOUND_MAX_GAP: f64 = 0.08;
/// Grid lines closer together than this (in points) aren't drawn.
const GRID_MIN_SPACING: f32 = 6.0;
/// Grid lines this far apart are drawn at full strength; closer ones fade out.
const GRID_FULL_SPACING: f32 = 20.0;
/// Time constant of the view settling onto the grid after a pan, in seconds.
const GRID_SETTLE_SMOOTHING: f64 = 0.06;
/// How long after the last pan the view waits before settling onto the grid, in seconds.
const GRID_SETTLE_DELAY: f64 = 0.3;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Gesture {
    Idle,
    /// Selecting from the phase `origin` to the pointer.
    Selecting { origin: i64 },
    Panning,
    /// An OS drag of the selection is in progress.
    DragOut,
    /// Ignore the rest of the current press.
    Ignored,
}

/// Where the pointer is relative to the selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Outside,
    /// The top half of the selection, which selects again.
    Reselect,
    /// The bottom half of the selection, which drags the audio out.
    Resample,
}

pub(crate) enum ViewEvent {
    /// The user started dragging the selection out of the plugin.
    StartDragOut,
    /// The user scrolled this far, in points, to make the waveform larger or smaller.
    AdjustGain(f32),
}

/// The host's beat grid, mapped onto the recording.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Grid {
    /// Recorder position (in frames) of the song's first bar line.
    pub origin: f64,
    pub frames_per_quarter: f64,
    pub numerator: u32,
    pub denominator: u32,
}

impl Grid {
    fn is_usable(&self) -> bool {
        self.frames_per_quarter.is_finite() && self.frames_per_quarter > 0.0 && self.origin.is_finite()
    }

    /// The song's first bar line, rounded to a frame.
    fn origin_frame(&self) -> i64 {
        self.origin.round() as i64
    }

    /// How far apart lines `quarters` apart are on screen when `len` frames fill `width` points.
    fn spacing(&self, quarters: f64, len: i64, width: f32) -> f32 {
        (quarters * self.frames_per_quarter / len.max(1) as f64 * width as f64) as f32
    }

    /// How strongly lines `quarters` apart are drawn: 0 if they're closer than
    /// [`GRID_MIN_SPACING`], 1 from [`GRID_FULL_SPACING`]. Lines drawn at half strength or more
    /// are the ones selections snap to.
    fn visibility(&self, quarters: f64, len: i64, width: f32) -> f32 {
        let t = (self.spacing(quarters, len, width) - GRID_MIN_SPACING) / (GRID_FULL_SPACING - GRID_MIN_SPACING);
        easing::cubic_in_out(t.clamp(0.0, 1.0))
    }

    /// The spacing of the finest lines selections snap to, in frames.
    fn snap_step(&self, len: i64, width: f32) -> Option<f64> {
        let (levels, count) = self.levels();
        levels[..count]
            .iter()
            .rev()
            .find(|(quarters, _)| self.visibility(*quarters, len, width) >= 0.5)
            .map(|(quarters, _)| quarters * self.frames_per_quarter)
    }

    fn bar_quarters(&self) -> f64 {
        self.numerator.max(1) as f64 * 4.0 / self.denominator.max(1) as f64
    }

    fn beat_quarters(&self) -> f64 {
        4.0 / self.denominator.max(1) as f64
    }

    /// Line spacings in quarter notes, coarsest first: groups of bars, bars, half bars, beats and
    /// their subdivisions. Each one divides the one before it.
    fn levels(&self) -> ([(f64, Tier); 13], usize) {
        let mut levels = [(0.0, Tier::Bar); 13];
        let mut count = 0;
        let mut push = |spacing: f64, tier: Tier| {
            levels[count] = (spacing, tier);
            count += 1;
        };
        let bar = self.bar_quarters();
        let beat = self.beat_quarters();
        for groups in (1..=6).rev() {
            push(bar * (1 << groups) as f64, Tier::Bar);
        }
        push(bar, Tier::Bar);
        if self.numerator > 2 && self.numerator.is_multiple_of(2) {
            push(bar / 2.0, Tier::Beat);
        }
        push(beat, Tier::Beat);
        for halvings in 1..=4 {
            push(beat / (1 << halvings) as f64, Tier::Subdivision);
        }
        (levels, count)
    }

    /// Ableton-style `bars.beats.sixteenths`, if `frames` is a whole number of sixteenths.
    fn format_length(&self, frames: i64) -> Option<String> {
        let sixteenths = frames as f64 / self.frames_per_quarter * 4.0;
        let whole = sixteenths.round();
        if !sixteenths.is_finite() || (sixteenths - whole).abs() > 0.02 || whole < 1.0 {
            return None;
        }
        let whole = whole as u64;
        let per_bar = (self.bar_quarters() * 4.0).round().max(1.0) as u64;
        let per_beat = (self.beat_quarters() * 4.0).round().max(1.0) as u64;
        let (bars, rest) = (whole / per_bar, whole % per_bar);
        Some(format!("{}.{}.{}", bars, rest / per_beat, rest % per_beat))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Bar,
    Beat,
    Subdivision,
}

impl Tier {
    fn weight(self) -> f32 {
        match self {
            Tier::Bar => 1.0,
            Tier::Beat => 0.6,
            Tier::Subdivision => 0.35,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GridLine {
    /// Phase of the line, between the timeline's anchor and one length past it.
    phase: i64,
    x: f32,
    /// How strongly it's drawn, 0..1.
    strength: f32,
    bar: bool,
    /// Whether selections snap to it.
    snaps: bool,
}

/// What the editor tells the view every frame.
pub(crate) struct ViewOptions {
    /// The buffer length the settings ask for, in frames.
    pub target_len: u64,
    /// The beat grid, in beats mode.
    pub grid: Option<Grid>,
    pub snap: bool,
    pub hints: bool,
    /// How much the waveform is smoothed, from 0 to 1.
    pub smoothing: f32,
    /// How much larger the waveform is drawn, as a factor.
    pub gain: f32,
    /// The recording is paused because there's no sound.
    pub paused: bool,
}

pub(crate) struct WaveformView {
    timeline: Timeline,
    initialized: bool,
    selection: Option<Selection>,
    /// A selection that was just cleared and is fading out, with the time it was cleared.
    fading: Option<(Selection, f64)>,
    gesture: Gesture,
    /// Ignore presses until every button is released (the press closed a popup).
    ignore_press: bool,
    pan_velocity: f64,
    pan_remainder: f64,
    levels: LevelSelector,
    columns: Vec<Bucket>,
    /// The drawn envelope, one level per column, and scratch space for working it out.
    envelope: Vec<f32>,
    envelope_scratch: (Vec<f32>, Vec<f32>),
    grid: Option<Grid>,
    grid_lines: Vec<GridLine>,
    /// The grid origin the view was last lined up with, in frames.
    grid_origin: Option<i64>,
    last_pan_at: f64,
    sample_rate: f32,
    last_valid_from: u64,
    recorder_id: usize,
    flash_at: Option<f64>,
    shake_at: Option<f64>,
    hint: String,
    hint_changed_at: f64,
}

impl Default for WaveformView {
    fn default() -> Self {
        Self {
            timeline: Timeline {
                anchor: 0,
                len: 1,
                write_pos: 0,
            },
            initialized: false,
            selection: None,
            fading: None,
            gesture: Gesture::Idle,
            ignore_press: false,
            pan_velocity: 0.0,
            pan_remainder: 0.0,
            levels: LevelSelector::default(),
            columns: Vec::new(),
            envelope: Vec::new(),
            envelope_scratch: (Vec::new(), Vec::new()),
            grid: None,
            grid_lines: Vec::new(),
            grid_origin: None,
            last_pan_at: f64::NEG_INFINITY,
            sample_rate: 48_000.0,
            last_valid_from: 0,
            recorder_id: 0,
            flash_at: None,
            shake_at: None,
            hint: String::new(),
            hint_changed_at: f64::NEG_INFINITY,
        }
    }
}

impl WaveformView {
    /// The absolute frames under the selection, in the order they're shown.
    pub fn selected_ranges(&self) -> Option<Ranges> {
        self.selection
            .map(|selection| self.timeline.ranges(selection.start, selection.len))
    }

    pub fn clear_selection(&mut self, now: f64) {
        if let Some(selection) = self.selection.take() {
            self.fading = Some((selection, now));
        }
    }

    /// Selects everything recorded in view since the last clear, oldest audio first.
    pub fn select_all(&mut self, valid_from: u64) {
        let timeline = self.timeline;
        let start = (valid_from as i64).max(timeline.write_pos - timeline.len);
        let len = timeline.write_pos - start;
        self.selection = (len > 0).then_some(Selection { start, len });
    }

    /// Feedback for a successful drop or copy.
    pub fn flash(&mut self, now: f64) {
        self.flash_at = Some(now);
    }

    /// Feedback for a drag or copy that didn't happen.
    pub fn shake(&mut self, now: f64) {
        self.shake_at = Some(now);
    }

    /// Abandons the current gesture; the rest of the press is ignored.
    pub fn cancel_gesture(&mut self) {
        self.gesture = Gesture::Ignored;
    }

    /// Makes the view ignore the press that is happening now, e.g. because it closed a popup.
    pub fn ignore_current_press(&mut self) {
        self.ignore_press = true;
    }

    pub fn is_idle(&self) -> bool {
        self.gesture == Gesture::Idle
    }

    pub fn is_dragging_out(&self) -> bool {
        self.gesture == Gesture::DragOut
    }

    #[cfg(test)]
    pub fn selection_for_tests(&self) -> Option<Selection> {
        self.selection
    }

    /// How many columns each onset is drawn from the nearest line `beat` frames apart.
    #[cfg(test)]
    pub fn onset_errors_for_tests(&self, beat: i64) -> Vec<f64> {
        let origin = self.grid.expect("beats mode").origin;
        let frames_per_column = self.timeline.len as f64 / self.columns.len() as f64;
        (1..self.columns.len())
            .filter(|&c| self.columns[c].peak() > 0.4 && self.columns[c - 1].peak() < 0.4)
            .map(|c| {
                let from_line = self.timeline.column(c, self.columns.len()).0 as f64 - origin;
                (from_line - (from_line / beat as f64).round() * beat as f64) / frames_per_column
            })
            .collect()
    }

    fn reset(&mut self) {
        *self = Self {
            columns: std::mem::take(&mut self.columns),
            envelope: std::mem::take(&mut self.envelope),
            envelope_scratch: std::mem::take(&mut self.envelope_scratch),
            grid_lines: std::mem::take(&mut self.grid_lines),
            ..Self::default()
        };
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        recorder: Option<&Arc<Recorder>>,
        options: &ViewOptions,
        pal: &Palette,
    ) -> Option<ViewEvent> {
        let ctx = ui.ctx().clone();
        let (now, dt) = ctx.input(|i| (i.time, (i.stable_dt as f64).min(0.1)));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, PANEL_RADIUS, pal.panel);

        let Some(recorder) = recorder else {
            painter.text(rect.center(), Align2::CENTER_CENTER, "Audio engine not running", font(12.0), pal.text_dim);
            return None;
        };

        // A new recorder (e.g. after a sample rate change) starts a fresh timeline.
        let recorder_id = Arc::as_ptr(recorder) as usize;
        if recorder_id != self.recorder_id {
            self.reset();
            self.recorder_id = recorder_id;
        }
        self.sample_rate = recorder.sample_rate();
        let write_pos = recorder.committed();
        let valid_from = recorder.valid_from();
        self.timeline.write_pos = write_pos as i64;
        self.grid = options.grid.filter(Grid::is_usable);
        self.follow_song();

        // After a reset (e.g. Clear on Play), the sweep restarts at the left edge. In beats mode it
        // restarts wherever the song position puts it, with the song's first bar on the left edge.
        if valid_from > self.last_valid_from {
            let anchor = self.grid.map_or(valid_from as i64, |grid| self.song_aligned_anchor(grid));
            self.timeline.realign(anchor, &mut self.selection);
            self.last_valid_from = valid_from;
        }

        let target_len = options.target_len.clamp(1, recorder.max_window()) as i64;
        self.follow_length(target_len, dt);
        if self.timeline.len != target_len {
            ctx.request_repaint();
        }

        if self.settle_on_grid(rect.width(), now, dt, target_len, options) {
            ctx.request_repaint();
        }
        self.layout_grid(rect);

        let response = ui.interact(rect, ui.id().with("waveform"), Sense::click_and_drag());
        let event = self.handle_input(ui, &response, rect, now, dt, options);
        self.build_columns(recorder, rect, ctx.pixels_per_point());

        let hovered_hit = response
            .hover_pos()
            .filter(|_| self.gesture == Gesture::Idle)
            .map(|p| match self.hit_test(p, rect) {
                // Shift ignores the half that drags out.
                Hit::Resample if platform::live_modifiers(ctx.input(|i| i.modifiers)).shift => Hit::Reselect,
                hit => hit,
            });
        self.paint(ui, &response, rect, pal, now, hovered_hit, write_pos == valid_from, options);
        event
    }

    /// Moves the view's length towards the buffer size from the settings. The change is animated
    /// on a log scale, and since [`Timeline::resize`] keeps the write cursor in place it reads as
    /// a zoom around the cursor.
    fn follow_length(&mut self, target: i64, dt: f64) {
        if !self.initialized {
            self.timeline.len = target;
            self.initialized = true;
            return;
        }
        let current = self.timeline.len;
        if current == target {
            return;
        }
        let k = 1.0 - (-dt / ZOOM_SMOOTHING).exp();
        let log_next = (current as f64).ln() + ((target as f64).ln() - (current as f64).ln()) * k;
        let mut next = log_next.exp().round() as i64;
        if (target - next).abs() as f64 <= (target as f64 * 0.002).max(1.0) || next == current {
            next = target;
        }
        self.timeline.resize(next, &mut self.selection);
    }

    /// Keeps the grid where it is on the panel when the song position jumps, e.g. when the
    /// transport starts: the view turns by as much as the grid's origin moved, so the audio and
    /// the cursor move instead. The cursor then shows the song position, as Live's playhead would.
    fn follow_song(&mut self) {
        let origin = self.grid.map(|grid| grid.origin_frame());
        if let (Some(new), Some(old)) = (origin, self.grid_origin) {
            self.timeline.pan(old - new);
        }
        self.grid_origin = origin;
    }

    /// The anchor that puts the song's first bar (and every whole buffer length after it) on the
    /// left edge.
    fn song_aligned_anchor(&self, grid: Grid) -> i64 {
        let origin = grid.origin_frame();
        let len = self.timeline.len;
        origin + (self.timeline.anchor - origin).div_euclid(len) * len
    }

    /// Once the view is at rest after a pan or a change of length, turns it a little at a time
    /// until its edges are on the lines selections snap to. Returns whether it moved.
    fn settle_on_grid(&mut self, width: f32, now: f64, dt: f64, target_len: i64, options: &ViewOptions) -> bool {
        let Some(grid) = self.grid else {
            return false;
        };
        let at_rest = self.gesture == Gesture::Idle
            && self.pan_velocity == 0.0
            && self.timeline.len == target_len
            && now - self.last_pan_at >= GRID_SETTLE_DELAY;
        if !options.snap || !at_rest {
            return false;
        }
        let Some(step) = grid.snap_step(self.timeline.len, width) else {
            return false;
        };
        let anchor = self.timeline.anchor;
        let line = ((anchor as f64 - grid.origin) / step).round();
        let remaining = (grid.origin + line * step).round() as i64 - anchor;
        if remaining == 0 {
            return false;
        }
        let k = 1.0 - (-dt / GRID_SETTLE_SMOOTHING).exp();
        let mut turn = (remaining as f64 * k).round() as i64;
        if remaining.abs() <= 2 || turn == 0 {
            turn = if remaining.abs() <= 2 { remaining } else { remaining.signum() };
        }
        self.timeline.pan(-turn);
        true
    }

    /// Works out where the grid lines fall on screen. Only levels whose lines are at least
    /// [`GRID_MIN_SPACING`] apart are shown, so zooming out thins the grid from beats to bars to
    /// groups of bars.
    fn layout_grid(&mut self, rect: Rect) {
        self.grid_lines.clear();
        let Some(grid) = self.grid else {
            return;
        };
        let timeline = self.timeline;
        let len = timeline.len as f64;
        let width = rect.width();
        let (levels, count) = grid.levels();
        let Some(finest) = (0..count)
            .rev()
            .find(|&l| grid.spacing(levels[l].0, timeline.len, width) >= GRID_MIN_SPACING)
        else {
            return;
        };
        let step = levels[finest].0 * grid.frames_per_quarter;
        let ratios = levels.map(|(quarters, _)| (quarters / levels[finest].0).round().max(1.0) as i64);
        let fade = |quarters: f64| grid.visibility(quarters, timeline.len, width);

        // Every line in the stretch of audio on screen, i.e. the last `len` frames.
        let oldest = (timeline.write_pos as f64 - len - grid.origin) / step;
        let newest = (timeline.write_pos as f64 - grid.origin) / step;
        for index in oldest.ceil() as i64..newest.ceil() as i64 {
            let rank = (0..=finest).find(|&l| index.rem_euclid(ratios[l]) == 0).unwrap_or(finest);
            let (quarters, tier) = levels[rank];
            let frame = (grid.origin + index as f64 * step).round() as i64;
            let phase = timeline.anchor + (frame - timeline.anchor).rem_euclid(timeline.len);
            let shown = fade(quarters);
            self.grid_lines.push(GridLine {
                phase,
                x: rect.left() + timeline.fraction_of(phase) as f32 * rect.width(),
                strength: tier.weight() * shown,
                bar: tier == Tier::Bar,
                snaps: shown >= 0.5,
            });
        }
    }

    /// The grid line nearest to `phase` (between the anchor and one length past it), or `phase`
    /// itself if there's nothing to snap to. The panel's edges count as lines too, so the cells at
    /// either end can always be selected, whole or not.
    fn snap(&self, phase: i64) -> i64 {
        let timeline = self.timeline;
        let mut lines = self.grid_lines.iter().filter(|line| line.snaps).map(|line| line.phase).peekable();
        if lines.peek().is_none() {
            return phase;
        }
        [timeline.anchor, timeline.anchor + timeline.len]
            .into_iter()
            .chain(lines)
            .min_by_key(|candidate| (candidate - phase).abs())
            .unwrap_or(phase)
    }

    fn handle_input(
        &mut self,
        ui: &Ui,
        response: &Response,
        rect: Rect,
        now: f64,
        dt: f64,
        options: &ViewOptions,
    ) -> Option<ViewEvent> {
        let ctx = ui.ctx();
        let width = rect.width().max(1.0);
        let (modifiers, scroll, any_down, press_origin) =
            ctx.input(|i| (i.modifiers, i.smooth_scroll_delta, i.pointer.any_down(), i.pointer.press_origin()));
        let modifiers = platform::live_modifiers(modifiers);
        let snapping = self.snapping(options, modifiers);
        let pointer = response.interact_pointer_pos().or(response.hover_pos());
        let len = self.timeline.len;
        let raw_phase = |view: &Self, x: f32| view.timeline.phase_at(((x - rect.left()) / width) as f64);
        let phase_at = |view: &Self, x: f32| {
            let phase = raw_phase(view, x);
            if snapping { view.snap(phase) } else { phase }
        };
        let mut event = None;

        if self.ignore_press && !any_down {
            self.ignore_press = false;
        }
        let ignore = self.ignore_press;

        if response.drag_started() && !ignore {
            let origin = press_origin.or(pointer).unwrap_or(rect.center());
            self.pan_velocity = 0.0;
            self.gesture = if modifiers.alt || response.dragged_by(PointerButton::Middle) {
                Gesture::Panning
            } else if !response.dragged_by(PointerButton::Primary) {
                Gesture::Ignored
            } else if !modifiers.shift && self.hit_test(origin, rect) == Hit::Resample {
                event = Some(ViewEvent::StartDragOut);
                Gesture::DragOut
            } else {
                // A new selection replaces the old one, even when it starts inside it.
                self.clear_selection(now);
                Gesture::Selecting {
                    origin: phase_at(self, origin.x),
                }
            };
        }

        if response.dragged()
            && let Some(pointer) = pointer
        {
            match self.gesture {
                Gesture::Selecting { origin } => {
                    let current = phase_at(self, pointer.x).clamp(origin - len, origin + len);
                    self.selection = Selection::between(origin, current);
                }
                Gesture::Panning => {
                    let frames = response.drag_delta().x as f64 / width as f64 * len as f64;
                    self.pan(frames, now);
                    self.pan_velocity = self.pan_velocity * 0.6 + frames / dt.max(1e-3) * 0.4;
                }
                _ => {}
            }
        }

        if response.drag_stopped() {
            if self.gesture != Gesture::Panning {
                self.pan_velocity = 0.0;
            }
            self.gesture = Gesture::Idle;
        }

        if response.clicked()
            && !ignore
            && let Some(pointer) = pointer
        {
            // Like a click in an empty spot, a click in the top half deselects.
            if modifiers.shift || self.hit_test(pointer, rect) != Hit::Resample {
                self.clear_selection(now);
            }
        }
        if response.double_clicked()
            && !ignore
            && let Some(pointer) = pointer
        {
            self.select_sound_at(pointer.x, rect);
        }

        // Momentum after a flick.
        if self.gesture != Gesture::Panning && self.pan_velocity != 0.0 {
            self.pan(self.pan_velocity * dt, now);
            self.pan_velocity *= (-dt / PAN_FRICTION).exp();
            if self.pan_velocity.abs() < len as f64 * 0.02 {
                self.pan_velocity = 0.0;
            }
            ctx.request_repaint();
        }

        // Option/Alt + scroll changes the gain. Scrolling sideways (or Shift + scroll) turns the
        // view too.
        if response.hovered() && modifiers.alt {
            if scroll.y != 0.0 && event.is_none() {
                event = Some(ViewEvent::AdjustGain(scroll.y));
            }
        } else if response.hovered() && matches!(self.gesture, Gesture::Idle) {
            let dx = scroll.x + if modifiers.shift { scroll.y } else { 0.0 };
            if dx != 0.0 {
                self.pan_velocity = 0.0;
                self.pan(dx as f64 / width as f64 * len as f64, now);
            }
        }

        let icon = match self.gesture {
            Gesture::Panning => Some(CursorIcon::ResizeHorizontal),
            Gesture::DragOut => Some(CursorIcon::Grabbing),
            Gesture::Selecting { .. } => Some(CursorIcon::Text),
            Gesture::Ignored => None,
            Gesture::Idle => response.hover_pos().map(|p| {
                if modifiers.alt {
                    CursorIcon::ResizeHorizontal
                } else if modifiers.shift {
                    CursorIcon::Text
                } else {
                    match self.hit_test(p, rect) {
                        Hit::Resample => CursorIcon::Grab,
                        Hit::Reselect | Hit::Outside => CursorIcon::Text,
                    }
                }
            }),
        };
        if let Some(icon) = icon {
            ctx.set_cursor_icon(icon);
        }

        event
    }

    /// Whether selections snap to the grid right now. Holding Command (Control elsewhere) selects
    /// freely, like in Live.
    fn snapping(&self, options: &ViewOptions, modifiers: Modifiers) -> bool {
        options.snap && self.grid.is_some() && !(modifiers.command || modifiers.mac_cmd || modifiers.ctrl)
    }

    fn pan(&mut self, frames: f64, now: f64) {
        self.last_pan_at = now;
        let total = frames + self.pan_remainder;
        let whole = total.round();
        self.pan_remainder = total - whole;
        self.timeline.pan(whole as i64);
    }

    /// Screen spans covered by `selection`: one, or two when it wraps around the right edge.
    fn spans(&self, selection: Selection, rect: Rect) -> ([(f32, f32); 2], usize) {
        let width = rect.width();
        let x0 = rect.left() + self.timeline.fraction_of(selection.start) as f32 * width;
        let span = selection.len as f32 / self.timeline.len as f32 * width;
        if x0 + span <= rect.right() + 0.01 {
            ([(x0, x0 + span), (0.0, 0.0)], 1)
        } else {
            ([(x0, rect.right()), (rect.left(), rect.left() + x0 + span - rect.right())], 2)
        }
    }

    fn hit_test(&self, pointer: Pos2, rect: Rect) -> Hit {
        let Some(selection) = self.selection else {
            return Hit::Outside;
        };
        let (spans, count) = self.spans(selection, rect);
        if !spans[..count].iter().any(|&(a, b)| pointer.x >= a && pointer.x <= b) {
            Hit::Outside
        } else if pointer.y < rect.center().y {
            Hit::Reselect
        } else {
            Hit::Resample
        }
    }

    /// Selects the sound under the pointer. A sound starts at an onset and lasts until it decays
    /// well below its peak, the next onset, or the write cursor (where the newest audio meets the
    /// oldest). Short dips don't split it. Sounds can wrap around the right edge.
    fn select_sound_at(&mut self, x: f32, rect: Rect) {
        let count = self.columns.len();
        if count == 0 {
            return;
        }
        let n = count as isize;
        let clicked = (((x - rect.left()) / rect.width()) * count as f32).floor().clamp(0.0, (n - 1) as f32) as isize;
        let cursor = ((self.timeline.cursor_fraction() * count as f64) as isize).min(n - 1);
        let frames_per_column = self.timeline.len as f64 / count as f64;
        let max_gap = (SOUND_MAX_GAP * self.sample_rate as f64 / frames_per_column).ceil().max(2.0) as usize;

        // Column peaks, smoothed so that ripple in them doesn't look like onsets. Indices are
        // "virtual": they continue past either edge, which is where wrapped audio continues.
        let peaks: Vec<f32> = self.columns.iter().map(|bucket| bucket.peak()).collect();
        let envelope = |v: isize| (v - 2..=v + 2).map(|w| peaks[w.rem_euclid(n) as usize]).fold(0.0, f32::max);
        let crosses_cursor = |v: isize, step: isize| {
            if step > 0 { (v + 1).rem_euclid(n) == cursor } else { v.rem_euclid(n) == cursor }
        };

        // Start from the nearest sound on the same side of the cursor.
        let same_side = |v: isize| v.min(clicked) >= cursor || v.max(clicked) < cursor;
        let Some(seed) = (0..=max_gap as isize).find_map(|distance| {
            [clicked - distance, clicked + distance]
                .into_iter()
                .find(|&v| (0..n).contains(&v) && same_side(v) && peaks[v as usize] > SOUND_THRESHOLD)
        }) else {
            return;
        };

        let walk = |step: isize, peak: &mut f32| -> isize {
            let mut edge = seed;
            let mut valley = (envelope(seed), seed);
            let mut gap = 0;
            let mut v = seed;
            loop {
                if crosses_cursor(v, step) || (v + step - seed).abs() >= n {
                    return edge;
                }
                v += step;
                let level = envelope(v);
                // A new sound starts where the level jumps back up after having fallen.
                if level > valley.0 * ONSET_RISE && level > *peak * 0.1 && valley.0 < *peak * 0.5 {
                    return if (valley.1 - edge) * step > 0 { edge } else { valley.1 };
                }
                if level > *peak {
                    *peak = level;
                    valley = (level, v);
                } else if level < valley.0 {
                    valley = (level, v);
                }
                if level >= (*peak * SOUND_TAIL).max(SOUND_THRESHOLD) {
                    edge = v;
                    gap = 0;
                } else {
                    gap += 1;
                    if gap > max_gap {
                        return edge;
                    }
                }
            }
        };
        // Walking back first finds the attack, so the tail is measured against the real peak.
        let mut peak = envelope(seed);
        let mut first = walk(-1, &mut peak);
        let mut last = walk(1, &mut peak);

        // Smoothing widens a sound; give back the columns that are actually quiet.
        let floor = (peak * SOUND_TAIL).max(SOUND_THRESHOLD);
        let quiet = |v: isize| peaks[v.rem_euclid(n) as usize] < floor;
        while first < seed && quiet(first) {
            first += 1;
        }
        while last > seed && quiet(last) {
            last -= 1;
        }

        let phases = |v: isize| {
            let (start, end) = self.timeline.column(v.rem_euclid(n) as usize, count);
            let shift = v.div_euclid(n) as i64 * self.timeline.len;
            (start + shift, end + shift)
        };
        self.selection = Selection::between(phases(first).0, phases(last).1);
    }

    /// Summarises the recording into one min/max bucket per physical pixel column.
    fn build_columns(&mut self, recorder: &Recorder, rect: Rect, pixels_per_point: f32) {
        let count = ((rect.width() * pixels_per_point).round() as usize).clamp(16, MAX_COLUMNS);
        self.columns.resize(count, Bucket::EMPTY);
        let timeline = self.timeline;
        let level = self
            .levels
            .select(timeline.len as f64 / count as f64, recorder.pyramid().num_levels());

        // Only the latest pass is shown, and nothing from before the last clear.
        let oldest_shown = (timeline.write_pos - timeline.len).max(0) as u64;
        let mut valid = (recorder.valid_from().max(oldest_shown), timeline.write_pos.max(0) as u64);

        // Two attempts: if the writer lapped part of what was read (only possible if this thread
        // stalled for seconds), redo it without the overwritten part.
        for _ in 0..2 {
            for (index, column) in self.columns.iter_mut().enumerate() {
                let (start, end) = timeline.column(index, count);
                let (ranges, used) = timeline.ranges(start, end - start);
                *column = ranges[..used]
                    .iter()
                    .filter(|(_, e)| *e > 0)
                    .fold(Bucket::EMPTY, |acc, &(s, e)| {
                        acc.merge(recorder.summarize(level, s.max(0) as u64, e as u64, valid))
                    });
            }
            let horizon = recorder.overwrite_horizon();
            if horizon <= valid.0 {
                break;
            }
            valid.0 = horizon;
        }
    }

    /// Works out [`Self::envelope`] from the columns: their peaks, smoothed within each stretch
    /// of recorded audio by an amount from 0 to 1 that's scaled to the zoom ([`envelope_reach`]).
    fn update_envelope(&mut self, width: f32, amount: f32) {
        let count = self.columns.len();
        let width = width.max(1.0);
        let seconds_per_point = self.timeline.len as f32 / self.sample_rate / width;
        let reach = envelope_reach(amount, seconds_per_point) * count as f32 / width;
        let runs = self.envelope_runs();
        let (peaks, scratch) = &mut self.envelope_scratch;
        peaks.clear();
        peaks.extend(self.columns.iter().map(Bucket::peak));
        self.envelope.clear();
        self.envelope.resize(count, 0.0);
        for (first, last) in runs {
            smooth_envelope(&peaks[first..=last], reach, &mut self.envelope[first..=last], scratch);
        }
    }

    /// The stretches of columns (first and last index) that are drawn as one piece: recorded audio,
    /// split where the newest audio meets the oldest so neither smears into the other.
    fn envelope_runs(&self) -> impl Iterator<Item = (usize, usize)> + use<> {
        let count = self.columns.len();
        let seam = (self.timeline.cursor_fraction() * count as f64) as usize;
        let filled: Vec<bool> = self.columns.iter().map(|bucket| !bucket.is_empty()).collect();
        let mut index = 0;
        std::iter::from_fn(move || {
            while index < count && !filled[index] {
                index += 1;
            }
            if index >= count {
                return None;
            }
            let first = index;
            index += 1;
            while index < count && filled[index] && index != seam {
                index += 1;
            }
            Some((first, index - 1))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        ui: &Ui,
        response: &Response,
        rect: Rect,
        pal: &Palette,
        now: f64,
        hovered_hit: Option<Hit>,
        empty: bool,
        options: &ViewOptions,
    ) {
        let ctx = ui.ctx();
        let painter = ui.painter_at(rect);
        let id = response.id;
        let center_y = rect.center().y;
        let amplitude = rect.height() * 0.5 - 6.0;
        let pixels_per_point = ctx.pixels_per_point();

        // Selection, underneath the waveform.
        let shake = self.shake_at.map_or(0.0, |at| {
            let t = ((now - at) / 0.36) as f32;
            if t >= 1.0 {
                self.shake_at = None;
                0.0
            } else {
                ctx.request_repaint();
                (t * 34.0).sin() * 5.0 * (1.0 - t)
            }
        });
        let flash = self.flash_at.map_or(0.0, |at| {
            let t = ((now - at) / 0.55) as f32;
            if t >= 1.0 {
                self.flash_at = None;
                0.0
            } else {
                ctx.request_repaint();
                1.0 - easing::cubic_out(t)
            }
        });
        if let Some((selection, at)) = self.fading {
            let t = ((now - at) / 0.18) as f32;
            if t >= 1.0 || self.selection == Some(selection) {
                self.fading = None;
            } else {
                self.paint_selection_fill(&painter, rect, selection, pal.selection.gamma_multiply(1.0 - t), 0.0, None);
                ctx.request_repaint();
            }
        }
        let appear = ctx.animate_bool_with_time(id.with("selection"), self.selection.is_some(), 0.12);
        // The half under the pointer lights up: a lighter grey for "select again" on top, blue for
        // "drag me out" underneath.
        let reselect_on = ctx.animate_bool_with_time(id.with("top-half"), hovered_hit == Some(Hit::Reselect), 0.12);
        let resample_on = ctx.animate_bool_with_time(
            id.with("bottom-half"),
            hovered_hit == Some(Hit::Resample) || self.gesture == Gesture::DragOut,
            0.12,
        );
        if let Some(selection) = self.selection {
            let fill = lerp_color(pal.selection, pal.accent, flash * 0.65).gamma_multiply(appear.max(0.35));
            self.paint_selection_fill(&painter, rect, selection, fill, shake, None);
        }

        // Beat grid.
        for line in &self.grid_lines {
            if line.strength <= 0.01 {
                continue;
            }
            // Bar lines are two physical pixels wide, the rest one, aligned to the pixel grid.
            let pixels = if line.bar { 2.0 } else { 1.0 };
            let x = ((line.x * pixels_per_point - pixels * 0.5).round() + pixels * 0.5) / pixels_per_point;
            let (top, bottom) = panel_span(rect, x);
            painter.line_segment(
                [pos2(x, top), pos2(x, bottom)],
                Stroke::new(pixels / pixels_per_point, pal.text.gamma_multiply(0.32 * line.strength)),
            );
        }

        // Baseline: unrecorded stretches show only this.
        painter.line_segment(
            [pos2(rect.left(), center_y), pos2(rect.right(), center_y)],
            Stroke::new(1.0f32, pal.wave.gamma_multiply(0.45)),
        );

        // Waveform: a smoothed envelope, mirrored around the centre line so that lopsided audio
        // (or a DC offset) doesn't push it off-centre.
        self.update_envelope(rect.width(), options.smoothing);
        let count = self.columns.len();
        let column_width = rect.width() / count as f32;
        let feather = 1.0 / pixels_per_point;
        let min_half = 0.625;
        let mut mesh = Mesh::default();
        mesh.reserve_vertices((count + 2) * 4);
        mesh.reserve_triangles((count + 1) * 6);
        // Four vertices across: a feathered edge above, the body, a feathered edge below.
        let add_point = |mesh: &mut Mesh, x: f32, level: f32, joined: bool| {
            let (top, bottom) = panel_span(rect, x);
            let half = ((level * options.gain).min(1.0) * amplitude)
                .max(min_half)
                .min(center_y - top - feather)
                .min(bottom - center_y - feather);
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(pos2(x, center_y - half - feather), Color32::TRANSPARENT);
            mesh.colored_vertex(pos2(x, center_y - half), pal.wave);
            mesh.colored_vertex(pos2(x, center_y + half), pal.wave);
            mesh.colored_vertex(pos2(x, center_y + half + feather), Color32::TRANSPARENT);
            if joined {
                let previous = base - 4;
                for k in 0..3 {
                    mesh.add_triangle(previous + k, previous + k + 1, base + k);
                    mesh.add_triangle(previous + k + 1, base + k + 1, base + k);
                }
            }
        };
        for (first, last) in self.envelope_runs() {
            let left = rect.left() + first as f32 * column_width;
            add_point(&mut mesh, left, self.envelope[first], false);
            for index in first..=last {
                let x = rect.left() + (index as f32 + 0.5) * column_width;
                add_point(&mut mesh, x, self.envelope[index], true);
            }
            let right = rect.left() + (last + 1) as f32 * column_width;
            add_point(&mut mesh, right, self.envelope[last], true);
        }
        // The selected part again on top in its own colour, so the selection stands out even when
        // the waveform covers its fill.
        let selected_wave = self.selection.map(|_| {
            let color = lerp_color(pal.wave, pal.wave_selected, appear);
            let mut selected = mesh.clone();
            for vertex in selected.vertices.iter_mut().filter(|vertex| vertex.color == pal.wave) {
                vertex.color = color;
            }
            Arc::new(selected)
        });
        painter.add(Shape::mesh(mesh));

        if let Some(selection) = self.selection {
            let (spans, count) = self.spans(selection, rect);
            for &(x0, x1) in &spans[..count] {
                let span = Rect::from_x_y_ranges((x0 + shake)..=(x1 + shake), rect.y_range());
                if let Some(wave) = &selected_wave {
                    painter.with_clip_rect(span.intersect(painter.clip_rect())).add(Shape::Mesh(wave.clone()));
                }
            }
            // The half under the pointer.
            if reselect_on > 0.0 {
                let tint = pal.text.gamma_multiply(0.07 * reselect_on);
                self.paint_selection_fill(&painter, rect, selection, tint, shake, Some(true));
            }
            if resample_on > 0.0 {
                let tint = pal.accent.gamma_multiply(0.28 * resample_on);
                self.paint_selection_fill(&painter, rect, selection, tint, shake, Some(false));
            }

            // Length of the selection, in its top-left corner. In beats mode, also in bars.
            let seconds = format_duration(selection.len as f64 / self.sample_rate as f64);
            let text = match self.grid.and_then(|grid| grid.format_length(selection.len)) {
                Some(bars) => format!("{bars}  ·  {seconds}"),
                None => seconds,
            };
            let galley = painter.layout_no_wrap(text, font(11.0), pal.text);
            let (x0, x1) = spans[0];
            if x1 - x0 > galley.size().x + 12.0 {
                let pos = pos2(x0 + 6.0 + shake, rect.top() + 6.0);
                let pill = Rect::from_min_size(pos, galley.size()).expand2(vec2(4.0, 2.0));
                painter.rect_filled(pill, 3.0, pal.panel.gamma_multiply(0.8 * appear));
                painter.galley(pos, galley, pal.text.gamma_multiply(0.9 * appear));
            }

            // What each half does, while the selection is hovered.
            let icons_on = reselect_on.max(resample_on);
            let (x0, x1) = spans[..count]
                .iter()
                .copied()
                .max_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))
                .unwrap_or(spans[0]);
            if icons_on > 0.0 && x1 - x0 >= 30.0 && rect.height() >= 70.0 {
                let x = (x0 + x1) * 0.5 + shake;
                let quarter = rect.height() * 0.25;
                let idle = 0.45;
                let reselect_alpha = icons_on * (idle + (1.0 - idle) * reselect_on);
                let resample_alpha = icons_on * (idle + (1.0 - idle) * resample_on);
                // The drag-out icon lifts a little, as if it's about to be picked up.
                let lift = 2.0 * easing::cubic_out(resample_on);
                for (center, alpha, resample) in [
                    (pos2(x, center_y - quarter), reselect_alpha, false),
                    (pos2(x, center_y + quarter - lift), resample_alpha, true),
                ] {
                    let backdrop = Rect::from_center_size(center, vec2(26.0, 22.0));
                    painter.rect_filled(backdrop, 4.0, pal.panel.gamma_multiply(0.85 * icons_on));
                    if resample {
                        let color = lerp_color(pal.text, pal.accent, resample_on);
                        paint_drag_out_icon(&painter, center, color.gamma_multiply(alpha));
                    } else {
                        paint_select_icon(&painter, center, pal.text.gamma_multiply(alpha));
                    }
                }
            }
        }

        // Write cursor, with a soft glow over the audio it just wrote. The glow wraps around to
        // the right edge, and follows the panel's rounded corners on both sides.
        let cursor_x = rect.left() + self.timeline.cursor_fraction() as f32 * rect.width();
        let glow_width = 28.0f32.min(rect.width() * 0.1);
        let mut glow = Mesh::default();
        for offset in [0.0, rect.width()] {
            let x = cursor_x + offset;
            add_panel_gradient(&mut glow, rect, x - glow_width, x, Color32::TRANSPARENT, pal.wave.gamma_multiply(0.16));
        }
        painter.add(Shape::mesh(glow));
        let (top, bottom) = panel_span(rect, cursor_x);
        painter.line_segment(
            [pos2(cursor_x, (top + 2.0).max(rect.top() + 6.0)), pos2(cursor_x, (bottom - 2.0).min(rect.bottom() - 6.0))],
            Stroke::new(1.5f32, pal.text.gamma_multiply(0.75)),
        );

        if empty {
            painter.text(rect.center() - vec2(0.0, 16.0), Align2::CENTER_CENTER, "Waiting for audio…", font(12.0), pal.text_dim);
        }

        let paused = ctx.animate_bool_with_time(id.with("paused"), options.paused && !empty, 0.2);
        if paused > 0.0 {
            paint_paused(&painter, rect, pal, paused);
        }

        self.paint_hint(ui, response, rect, pal, now, hovered_hit, options);
    }

    /// Instructions for whatever the pointer is over, in the bottom-left corner.
    #[allow(clippy::too_many_arguments)]
    fn paint_hint(
        &mut self,
        ui: &Ui,
        response: &Response,
        rect: Rect,
        pal: &Palette,
        now: f64,
        hovered_hit: Option<Hit>,
        options: &ViewOptions,
    ) {
        let ctx = ui.ctx();
        let selecting = matches!(self.gesture, Gesture::Selecting { .. });
        let segments = match (self.gesture, hovered_hit) {
            (Gesture::Selecting { .. }, _) if options.snap && self.grid.is_some() => {
                vec!["Snapping to the grid".to_owned(), format!("Hold {} to select freely", KEYS.command)]
            }
            (Gesture::Idle, Some(Hit::Reselect)) => vec!["Drag to select again".to_owned()],
            (Gesture::Idle, Some(Hit::Resample)) => vec![
                "Drag into your DAW to resample".to_owned(),
                format!("{} to copy", chord(KEYS.command, "C")),
                format!("{} to select again", chord(KEYS.shift, "drag")),
            ],
            (Gesture::Idle, Some(Hit::Outside)) => {
                let mut segments = vec!["Drag to select".to_owned(), "Double-click a sound".to_owned()];
                segments.push(format!("{} to pan", chord(KEYS.alt, "drag")));
                segments.push(format!("{} for gain", chord(KEYS.alt, "scroll")));
                segments.push(format!("{} clears the buffer", chord(KEYS.command, KEYS.backspace)));
                segments
            }
            _ => Vec::new(),
        };
        let wanted = options.hints
            && !segments.is_empty()
            && (response.hovered() || selecting)
            && rect.height() > 90.0;
        let shown = ctx.animate_bool_with_time(response.id.with("hint"), wanted, 0.25);
        if shown <= 0.0 {
            return;
        }

        // As many segments as fit.
        let painter = ui.painter_at(rect);
        let mut galley = None;
        for count in (1..=segments.len()).rev() {
            let candidate = painter.layout_no_wrap(segments[..count].join("  ·  "), font(11.0), pal.text);
            if candidate.size().x < rect.width() - 28.0 {
                galley = Some(candidate);
                break;
            }
        }
        let Some(galley) = galley.filter(|_| wanted) else {
            if !wanted && !self.hint.is_empty() {
                // Fading out: keep drawing the last text.
                let galley = painter.layout_no_wrap(self.hint.clone(), font(11.0), pal.text);
                paint_hint_pill(&painter, rect, galley, pal, shown);
            }
            return;
        };
        if galley.text() != self.hint {
            self.hint = galley.text().to_owned();
            self.hint_changed_at = now;
        }
        // A new hint fades in quickly over the old one's place.
        let fresh = (((now - self.hint_changed_at) / 0.12) as f32).clamp(0.0, 1.0);
        if fresh < 1.0 {
            ctx.request_repaint();
        }
        paint_hint_pill(&painter, rect, galley, pal, shown * (0.4 + 0.6 * fresh));
    }

    /// Fills the selection, or with `half` only its top (`true`) or bottom (`false`) half.
    fn paint_selection_fill(
        &self,
        painter: &Painter,
        rect: Rect,
        selection: Selection,
        color: Color32,
        shake: f32,
        half: Option<bool>,
    ) {
        let (spans, count) = self.spans(selection, rect);
        let y_range = match half {
            None => rect.y_range(),
            Some(true) => Rangef::new(rect.top(), rect.center().y),
            Some(false) => Rangef::new(rect.center().y, rect.bottom()),
        };
        for &(x0, x1) in &spans[..count] {
            let fill = Rect::from_x_y_ranges((x0 + shake)..=(x1 + shake), y_range);
            let mut corners = inner_corners(fill, rect, PANEL_RADIUS);
            match half {
                Some(true) => {
                    corners.sw = 0;
                    corners.se = 0;
                }
                Some(false) => {
                    corners.nw = 0;
                    corners.ne = 0;
                }
                None => {}
            }
            painter.rect_filled(fill, corners, color);
        }
    }
}

fn paint_hint_pill(painter: &Painter, rect: Rect, galley: Arc<nih_plug_egui::egui::Galley>, pal: &Palette, alpha: f32) {
    let text_pos = pos2(rect.left() + 14.0, rect.bottom() - 10.0 - galley.size().y);
    let pill = Rect::from_min_size(text_pos, galley.size()).expand2(vec2(6.0, 3.0));
    painter.rect_filled(pill, 3.0, pal.panel.gamma_multiply(0.85 * alpha));
    painter.galley(text_pos, galley, pal.text.gamma_multiply(0.7 * alpha));
}

/// Says that the recording is paused, in the top-right corner.
fn paint_paused(painter: &Painter, rect: Rect, pal: &Palette, alpha: f32) {
    let galley = painter.layout_no_wrap("Paused until there's sound".to_owned(), font(11.0), pal.text);
    let text_pos = pos2(rect.right() - 14.0 - galley.size().x, rect.top() + 7.0);
    let icon = Rect::from_min_size(pos2(text_pos.x - 12.0, text_pos.y + galley.size().y / 2.0 - 4.0), vec2(7.0, 8.0));
    let pill = Rect::from_min_max(icon.min, text_pos + galley.size()).expand2(vec2(6.0, 4.0));
    painter.rect_filled(pill, 3.0, pal.panel.gamma_multiply(0.85 * alpha));
    for x in [icon.left(), icon.right() - 2.5] {
        let bar = Rect::from_min_size(pos2(x, icon.top()), vec2(2.5, icon.height()));
        painter.rect_filled(bar, 0.0, pal.warning.gamma_multiply(alpha));
    }
    painter.galley(text_pos, galley, pal.text.gamma_multiply(0.85 * alpha));
}

/// An arrow rising out of a tray: drag this out.
fn paint_drag_out_icon(painter: &Painter, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.5f32, color);
    let at = |x: f32, y: f32| center + vec2(x, y);
    painter.add(Shape::line(vec![at(-6.0, -0.5), at(-6.0, 6.0), at(6.0, 6.0), at(6.0, -0.5)], stroke));
    painter.line_segment([at(0.0, 2.5), at(0.0, -7.0)], stroke);
    painter.add(Shape::line(vec![at(-3.5, -3.5), at(0.0, -7.0), at(3.5, -3.5)], stroke));
}

/// A double arrow between two bars: pick a new range.
fn paint_select_icon(painter: &Painter, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.5f32, color);
    let at = |x: f32, y: f32| center + vec2(x, y);
    painter.line_segment([at(-7.5, -5.5), at(-7.5, 5.5)], stroke);
    painter.line_segment([at(7.5, -5.5), at(7.5, 5.5)], stroke);
    painter.line_segment([at(-5.0, 0.0), at(5.0, 0.0)], stroke);
    painter.add(Shape::line(vec![at(-2.0, -3.0), at(-5.0, 0.0), at(-2.0, 3.0)], stroke));
    painter.add(Shape::line(vec![at(2.0, -3.0), at(5.0, 0.0), at(2.0, 3.0)], stroke));
}

/// The top and bottom of the rounded panel at `x`.
fn panel_span(rect: Rect, x: f32) -> (f32, f32) {
    let radius = PANEL_RADIUS as f32;
    let dx = (rect.left() + radius - x).max(x - (rect.right() - radius)).clamp(0.0, radius);
    let inset = radius - (radius * radius - dx * dx).sqrt();
    (rect.top() + inset, rect.bottom() - inset)
}

/// A horizontal gradient from `x0` to `x1`, cut to the panel and its rounded corners.
fn add_panel_gradient(mesh: &mut Mesh, panel: Rect, x0: f32, x1: f32, left: Color32, right: Color32) {
    let (start, end) = (x0.max(panel.left()), x1.min(panel.right()));
    if end <= start || x1 <= x0 {
        return;
    }
    let radius = PANEL_RADIUS as f32;
    let mut x = start;
    let mut first = true;
    loop {
        let (top, bottom) = panel_span(panel, x);
        let color = mix(left, right, (x - x0) / (x1 - x0));
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(pos2(x, top), color);
        mesh.colored_vertex(pos2(x, bottom), color);
        if !first {
            mesh.add_triangle(base - 2, base - 1, base);
            mesh.add_triangle(base - 1, base + 1, base);
        }
        first = false;
        if x >= end {
            break;
        }
        // One point at a time across the corners, where the edges curve; straight across between.
        let next = if x < panel.left() + radius {
            (x + 1.0).min(panel.left() + radius)
        } else if x < panel.right() - radius {
            panel.right() - radius
        } else {
            x + 1.0
        };
        x = next.min(end);
    }
}

/// Linear interpolation of premultiplied colours, which is how vertex colours blend.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
        channel(a.a(), b.a()),
    )
}

/// `0.42 s`, `12.3 s`, `1:05.2`.
pub(crate) fn format_duration(seconds: f64) -> String {
    if seconds < 10.0 {
        format!("{seconds:.2} s")
    } else if seconds < 60.0 {
        format!("{seconds:.1} s")
    } else {
        let minutes = (seconds / 60.0).floor();
        format!("{}:{:04.1}", minutes as u64, seconds - minutes * 60.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 100 columns of 1000 frames each, the write cursor at column 80.
    fn view_with(levels: &[(usize, f32)]) -> (WaveformView, Rect) {
        let mut view = WaveformView {
            timeline: Timeline {
                anchor: 0,
                len: 100_000,
                write_pos: 80_000,
            },
            sample_rate: 48_000.0,
            columns: vec![Bucket::EMPTY; 100],
            ..WaveformView::default()
        };
        for &(column, level) in levels {
            view.columns[column] = Bucket {
                min: -level,
                max: level,
            };
        }
        (view, Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0)))
    }

    /// A hit at `start` that decays by `factor` per column for `columns` columns.
    fn hit(start: usize, peak: f32, factor: f32, columns: usize) -> Vec<(usize, f32)> {
        (0..columns).map(|i| ((start + i) % 100, peak * factor.powi(i as i32))).collect()
    }

    fn mix(parts: &[Vec<(usize, f32)>]) -> Vec<(usize, f32)> {
        let mut levels = [0.0f32; 100];
        for &(column, level) in parts.iter().flatten() {
            levels[column] += level;
        }
        levels.iter().enumerate().filter(|(_, l)| **l > 0.0).map(|(c, l)| (c, *l)).collect()
    }

    #[test]
    fn double_click_separates_overlapping_hits() {
        // The first hit's tail is still well above silence when the second one starts.
        let levels = mix(&[hit(10, 0.9, 0.93, 20), hit(30, 0.8, 0.85, 40)]);
        let (mut view, rect) = view_with(&levels);

        view.select_sound_at(20.5, rect);
        let first = view.selection.expect("first hit selected");
        assert!((7_000..=10_000).contains(&first.start), "{first:?}");
        assert!((26_000..=30_000).contains(&first.end()), "{first:?}");

        view.select_sound_at(45.5, rect);
        let second = view.selection.expect("second hit selected");
        assert!((26_000..=30_000).contains(&second.start), "{second:?}");
        assert!((45_000..=62_000).contains(&second.end()), "{second:?}");
    }

    #[test]
    fn double_click_stops_at_the_write_cursor() {
        // Loud audio on both sides of the cursor: the newest and the oldest audio.
        let levels: Vec<_> = (70..90).map(|c| (c, 0.5)).collect();
        let (mut view, rect) = view_with(&levels);

        view.select_sound_at(75.5, rect);
        let newest = view.selection.unwrap();
        assert_eq!((newest.start, newest.end()), (70_000, 80_000));

        view.select_sound_at(85.5, rect);
        let oldest = view.selection.unwrap();
        assert_eq!((oldest.start, oldest.end()), (80_000, 90_000));
    }

    #[test]
    fn double_click_follows_a_sound_around_the_right_edge() {
        let levels: Vec<_> = (95..100).chain(0..5).map(|c| (c, 0.5)).collect();
        let (mut view, rect) = view_with(&levels);

        view.select_sound_at(97.5, rect);
        let selection = view.selection.unwrap();
        assert_eq!((selection.start, selection.end()), (95_000, 105_000));
        // ...and the frames it covers are contiguous in time.
        let (ranges, used) = view.selected_ranges().unwrap();
        assert_eq!(used, 1);
        assert_eq!(ranges[0].1 - ranges[0].0, 10_000);
    }

    #[test]
    fn double_click_in_silence_selects_nothing() {
        let (mut view, rect) = view_with(&[(10, 0.5)]);
        view.select_sound_at(60.5, rect);
        assert!(view.selection.is_none());
    }

    /// 2 s on 400 points at 120 BPM in 4/4: a bar is the whole width, a beat 100 points.
    fn view_with_grid(origin: f64) -> (WaveformView, Rect) {
        let mut view = WaveformView {
            timeline: Timeline {
                anchor: 0,
                len: 96_000,
                write_pos: 150_000,
            },
            grid: Some(Grid {
                origin,
                frames_per_quarter: 24_000.0,
                numerator: 4,
                denominator: 4,
            }),
            ..WaveformView::default()
        };
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 100.0));
        view.layout_grid(rect);
        (view, rect)
    }

    #[test]
    fn grid_lines_land_on_bars_and_beats() {
        let (view, _) = view_with_grid(12_345.0);
        let line_at = |phase: i64| view.grid_lines.iter().find(|line| line.phase == phase).copied();
        // The bar line one bar after the origin, at its phase, at full strength.
        let bar = line_at(12_345).expect("bar line");
        assert_eq!(bar.strength, 1.0);
        assert!((bar.x - 12_345.0 / 96_000.0 * 400.0).abs() < 1e-3);
        // A beat later: a beat line.
        assert_eq!(line_at(12_345 + 24_000).expect("beat line").strength, Tier::Beat.weight());
        // Sixteenths (25 points apart) snap; 32nds (12.5 points apart) are too close to.
        assert!(line_at(12_345 + 6_000).expect("16th line").snaps);
        assert!(!line_at(12_345 + 3_000).expect("32nd line").snaps);
        // Never more lines than fit.
        assert!(view.grid_lines.len() <= (400.0 / GRID_MIN_SPACING) as usize + 1);
    }

    #[test]
    fn selections_snap_to_the_nearest_visible_line() {
        let (view, _) = view_with_grid(0.0);
        assert_eq!(view.snap(6_100), 6_000);
        assert_eq!(view.snap(8_999), 6_000);
        assert_eq!(view.snap(9_001), 12_000);
        // The bar line at the left edge also stands for the right edge.
        assert_eq!(view.snap(95_000), 96_000);
        assert_eq!(view.snap(400), 0);
        // Without a grid nothing moves.
        let (mut plain, rect) = view_with(&[]);
        plain.layout_grid(rect);
        assert_eq!(plain.snap(1_234), 1_234);
    }

    #[test]
    fn the_cells_at_either_end_can_be_selected() {
        // The edges fall between lines: the nearest sixteenths are 1_000 frames in from the left
        // and 5_000 in from the right.
        let (view, _) = view_with_grid(1_000.0);
        assert_eq!(view.snap(300), 0, "the left edge");
        assert_eq!(view.snap(95_800), 96_000, "the right edge");
        assert_eq!(view.snap(800), 1_000);
        assert_eq!(view.snap(90_500), 91_000);
    }

    #[test]
    fn the_grid_stays_put_when_the_song_position_jumps() {
        let (mut view, rect) = view_with_grid(0.0);
        view.follow_song();
        let positions = |view: &WaveformView| {
            let mut xs: Vec<f32> = view.grid_lines.iter().map(|line| line.x).collect();
            xs.sort_by(f32::total_cmp);
            xs
        };
        let before = positions(&view);
        let cursor = view.timeline.cursor_fraction();
        // The transport starts again from the same spot 1.3 s later, so the song's first bar is
        // now 62_400 frames later in the recording.
        view.grid = Some(Grid { origin: 62_400.0, ..view.grid.unwrap() });
        view.follow_song();
        view.layout_grid(rect);
        let after = positions(&view);
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(&after) {
            assert!((a - b).abs() < 1e-3, "{before:?} vs {after:?}");
        }
        // The cursor moved instead, to where the song is.
        assert!((view.timeline.cursor_fraction() - cursor).abs() > 0.1);
        assert_eq!((view.timeline.write_pos - 62_400).rem_euclid(96_000), 87_600);
        assert!((view.timeline.cursor_fraction() - 87_600.0 / 96_000.0).abs() < 1e-9);
    }

    #[test]
    fn the_view_settles_onto_the_grid_after_a_pan() {
        let (mut view, rect) = view_with_grid(0.0);
        let mut options = ViewOptions {
            target_len: 96_000,
            grid: view.grid,
            snap: true,
            hints: false,
            smoothing: 0.4,
            gain: 1.0,
            paused: false,
        };
        let frame = 1.0 / 60.0;
        view.pan(3_500.0, 0.0);
        assert_eq!(view.timeline.anchor, -3_500);
        // Not while the pan might carry on.
        assert!(!view.settle_on_grid(rect.width(), 0.1, frame, 96_000, &options));
        // Nor while the length is still changing.
        assert!(!view.settle_on_grid(rect.width(), 1.0, frame, 120_000, &options));
        // Then gradually, onto the nearest sixteenth.
        let mut now = 0.5;
        let mut frames = 0;
        while view.settle_on_grid(rect.width(), now, frame, 96_000, &options) {
            now += frame;
            frames += 1;
            assert!(frames < 120, "never settled");
        }
        assert!(frames > 3, "jumped instead of easing");
        assert_eq!(view.timeline.anchor, -6_000);
        // With snapping off, the view stays wherever it's put.
        options.snap = false;
        view.pan(1_000.0, 0.0);
        assert!(!view.settle_on_grid(rect.width(), 5.0, frame, 96_000, &options));
        assert_eq!(view.timeline.anchor, -7_000);
    }

    #[test]
    fn after_a_reset_the_songs_first_bar_is_on_the_left_edge() {
        let (mut view, _) = view_with_grid(1_000.0);
        view.timeline.anchor = 50_123;
        let anchor = view.song_aligned_anchor(view.grid.unwrap());
        assert_eq!((anchor - 1_000).rem_euclid(96_000), 0);
        assert!((anchor - 50_123).abs() < 96_000);
    }

    #[test]
    fn grid_lengths_read_as_bars_beats_and_sixteenths() {
        let (view, _) = view_with_grid(0.0);
        let grid = view.grid.unwrap();
        assert_eq!(grid.format_length(96_000).as_deref(), Some("1.0.0"));
        assert_eq!(grid.format_length(24_000).as_deref(), Some("0.1.0"));
        assert_eq!(grid.format_length(96_000 + 2 * 24_000 + 3 * 6_000).as_deref(), Some("1.2.3"));
        assert_eq!(grid.format_length(1_000), None);
        // In 6/8 a bar is six eighths, and the middle number counts eighths.
        let six_eight = Grid { numerator: 6, denominator: 8, ..grid };
        assert_eq!(six_eight.format_length(72_000).as_deref(), Some("1.0.0"));
        assert_eq!(six_eight.format_length(12_000 + 6_000).as_deref(), Some("0.1.1"));
    }

    #[test]
    fn select_all_covers_only_recorded_audio() {
        let (mut view, _) = view_with(&[]);
        view.select_all(0);
        assert_eq!(view.selection, Some(Selection { start: 0, len: 80_000 }));
        view.select_all(60_000);
        assert_eq!(view.selection, Some(Selection { start: 60_000, len: 20_000 }));
        view.timeline.write_pos = 250_000;
        view.select_all(0);
        assert_eq!(view.selection, Some(Selection { start: 150_000, len: 100_000 }));
        view.select_all(250_000);
        assert_eq!(view.selection, None);
    }

    #[test]
    fn glow_stays_inside_the_rounded_corners() {
        let panel = Rect::from_min_size(pos2(10.0, 20.0), vec2(300.0, 80.0));
        assert_eq!(panel_span(panel, 10.0), (28.0, 92.0));
        assert_eq!(panel_span(panel, 160.0), (20.0, 100.0));
        let mut mesh = Mesh::default();
        add_panel_gradient(&mut mesh, panel, -20.0, 40.0, Color32::TRANSPARENT, Color32::WHITE);
        add_panel_gradient(&mut mesh, panel, 290.0, 330.0, Color32::TRANSPARENT, Color32::WHITE);
        assert!(!mesh.vertices.is_empty());
        for vertex in &mesh.vertices {
            let (top, bottom) = panel_span(panel, vertex.pos.x);
            assert!(vertex.pos.x >= panel.left() && vertex.pos.x <= panel.right(), "{:?}", vertex.pos);
            assert!(vertex.pos.y >= top - 1e-4 && vertex.pos.y <= bottom + 1e-4, "{:?}", vertex.pos);
        }
    }
}
