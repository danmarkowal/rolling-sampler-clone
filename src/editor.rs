use std::{
    fmt::Display,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crossbeam::{atomic::AtomicCell, channel::Sender};
use nih_plug::prelude::*;
use nih_plug_egui::{
    EguiState,
    egui::{self, *},
    resizable_window::ResizableWindow,
};
use serde::{Deserialize, Serialize};

use crate::{
    RollingSamplerCloneParams,
    buffer_size::{BufferSizeUnit, Note},
    constants::{ACCENT_COLOR, NOTE_VALUES, SECONDS_RANGE},
    message::PluginMessage,
    waveform_ring,
};

#[derive(Clone, Copy)]
pub(crate) struct SelectionRange {
    start: u32,
    end: u32,
}

impl SelectionRange {
    fn new(start: u32, end: u32) -> Self {
        Self {
            start: start.min(end),
            end: end.max(start),
        }
    }
}

pub(crate) struct EditorState {
    pub(crate) selection_range: AtomicCell<Option<SelectionRange>>,
    pub(crate) waveform_reader: waveform_ring::Reader,
    pub(crate) message_sender: Sender<PluginMessage>,
}

pub(crate) struct Theme {
    bg_color: Color32,
    fg_color_primary: Color32,
    fg_color_secondary: Color32,
    text_color: Color32,
    selection_color: Color32,
}

#[derive(Enum, Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum ThemeType {
    #[default]
    #[serde(rename = "dark")]
    Dark,
    #[serde(rename = "light")]
    Light,
}

impl Display for ThemeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ThemeType::Dark => write!(f, "Dark"),
            ThemeType::Light => write!(f, "Light"),
        }
    }
}

impl ThemeType {
    pub const fn theme(self) -> Theme {
        match self {
            ThemeType::Light => Theme {
                bg_color: Color32::from_rgb(224, 224, 224),
                fg_color_primary: Color32::from_rgb(240, 240, 240),
                fg_color_secondary: Color32::from_rgb(209, 209, 209),
                text_color: Color32::from_rgb(46, 46, 46),
                selection_color: Color32::from_rgba_premultiplied(255, 255, 255, 64),
            },
            ThemeType::Dark => Theme {
                bg_color: Color32::from_rgb(15, 15, 15),
                fg_color_primary: Color32::from_rgb(31, 31, 31),
                fg_color_secondary: Color32::from_rgb(46, 46, 46),
                text_color: Color32::from_rgb(209, 209, 209),
                selection_color: Color32::from_rgba_premultiplied(255, 255, 255, 64),
            },
        }
    }

    pub const fn egui_theme(self) -> egui::Theme {
        match self {
            ThemeType::Light => egui::Theme::Light,
            ThemeType::Dark => egui::Theme::Dark,
        }
    }
}

pub(crate) fn build_ui(ctx: &Context) {
    // add custom font(s)
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "lato".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "assets/fonts/Lato-Regular.ttf"
        ))),
    );

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "lato".to_owned());

    ctx.set_fonts(fonts);
}

pub(crate) fn update_ui(
    ctx: &Context,
    state: &EditorState,
    egui_state: &EguiState,
    params: &RollingSamplerCloneParams,
) {
    ResizableWindow::new("res-wind")
        .min_size(Vec2::new(600.0, 120.0))
        .show(ctx, egui_state, |ui| {
            let theme_type = params.theme_type.clone().load();
            let factory = UiFactory {
                theme: theme_type.theme(),
            };

            // We may need to change visuals later instead if we want to change the accent color
            ctx.set_theme(theme_type.egui_theme());

            Frame::new().fill(factory.theme.bg_color).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());

                ui.vertical(|ui| {
                    // We don't want an extra gap between the train and the platform
                    ui.spacing_mut().item_spacing.y = 0.0;

                    factory.top_bar(ui, params);
                    factory.waveform_view(ui, state);
                });
            });
        });
}

struct UiFactory {
    theme: Theme,
}

impl UiFactory {
    fn top_bar(&self, ui: &mut Ui, params: &RollingSamplerCloneParams) {
        Frame::new()
            .fill(self.theme.fg_color_primary)
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(16.0);

                ui.horizontal(|ui| {
                    ui.label(self.text("Rolling Sampler Clone").strong());

                    ui.separator();

                    self.buffer_size_picker(ui, params);

                    ui.add(Button::new("Clear Buffer"));

                    ui.separator();

                    // This is kinda hacky but nothing else worked
                    // Also for some reason it causes the waveform view to change size???
                    ui.add_space(ui.available_width() - 20.0);

                    ui.menu_button("⚙", |ui| {
                        self.theme_picker(ui, params.theme_type.clone());
                        self.checkbox(ui, "Reset on Play", params.clear_on_play.clone());
                        self.checkbox(ui, "Trim Silence", params.trim_silence.clone());
                    });
                });
            });
    }

    fn buffer_size_picker(&self, ui: &mut Ui, params: &RollingSamplerCloneParams) {
        ui.horizontal(|ui| {
            ui.label(self.text("Buffer Size"));

            let buffer_size = params.buffer_size.clone();

            match buffer_size.unit.clone().load() {
                BufferSizeUnit::Seconds => self.seconds_picker(ui, buffer_size.seconds.clone()),
                BufferSizeUnit::Notes => self.notes_picker(ui, buffer_size.notes.clone()),
            }

            self.buffer_size_unit_picker(ui, buffer_size.unit.clone());
        });
    }

    fn notes_picker(&self, ui: &mut Ui, cell: Arc<AtomicCell<Note>>) {
        let mut notes = cell.load();

        ComboBox::from_id_salt("notes")
            .selected_text(self.text(notes.to_string().as_str()))
            .show_ui(ui, |ui| {
                for value in NOTE_VALUES.iter() {
                    ui.selectable_value(&mut notes, *value, self.text(value.to_string().as_str()));
                }
            });

        cell.store(notes);
    }

    fn seconds_picker(&self, ui: &mut Ui, cell: Arc<AtomicF32>) {
        let mut seconds = cell.load(Ordering::Acquire);
        ui.add(
            DragValue::new(&mut seconds)
                .range(SECONDS_RANGE)
                .fixed_decimals(1)
                .speed(0.01),
        );
        cell.store(seconds, Ordering::Release);
    }

    fn buffer_size_unit_picker(&self, ui: &mut Ui, cell: Arc<AtomicCell<BufferSizeUnit>>) {
        let mut selected = cell.load();

        ComboBox::from_id_salt("buffer-size-unit")
            .selected_text(self.text(selected.to_string().as_str()))
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut selected,
                    BufferSizeUnit::Seconds,
                    self.text(BufferSizeUnit::Seconds.to_string().as_str()),
                );
                ui.selectable_value(
                    &mut selected,
                    BufferSizeUnit::Notes,
                    self.text(BufferSizeUnit::Notes.to_string().as_str()),
                );
            });

        cell.store(selected);
    }

    fn theme_picker(&self, ui: &mut Ui, cell: Arc<AtomicCell<ThemeType>>) {
        ui.horizontal(|ui| {
            ui.label(self.text("Theme"));

            // Cache this instead of cloning multiple times
            let mut selected = cell.load();

            ComboBox::from_id_salt("theme")
                .selected_text(self.text(selected.to_string().as_str()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut selected,
                        ThemeType::Dark,
                        self.text(ThemeType::Dark.to_string().as_str()),
                    );
                    ui.selectable_value(
                        &mut selected,
                        ThemeType::Light,
                        self.text(ThemeType::Light.to_string().as_str()),
                    );
                });

            cell.store(selected);
        });
    }

    fn checkbox(&self, ui: &mut Ui, label_text: &str, cell: Arc<AtomicBool>) {
        ui.horizontal(|ui| {
            ui.add(Label::new(self.text(label_text)));

            let mut selected = cell.load(Ordering::Acquire);
            ui.add(Checkbox::without_text(&mut selected));
            cell.store(selected, Ordering::Release);
        });
    }

    fn waveform_view(&self, ui: &mut Ui, state: &EditorState) {
        Frame::new()
            .fill(self.theme.fg_color_primary)
            .outer_margin(Margin::same(8))
            .corner_radius(4.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());

                let (response, painter) =
                    ui.allocate_painter(ui.available_size(), Sense::click_and_drag());

                let rect_pos = response.rect.min;
                let rect_size = response.rect.size();

                let start_pos = Vec2::new(rect_pos.x, rect_pos.y + rect_size.y / 2.0);
                let max_amplitude = rect_size.y / 2.0 - 8.0;

                let waveform_size = state.waveform_reader.capacity();
                let mut buffer = vec![0.0f32; waveform_size];
                state.waveform_reader.snapshot(&mut buffer);
                let cursor_pos = state.waveform_reader.cursor_pos();

                self.draw_waveform(
                    &painter,
                    start_pos,
                    Vec2::new(rect_size.x, max_amplitude),
                    &buffer,
                    Stroke::new(1.0f32, ACCENT_COLOR),
                );

                self.draw_cursor(
                    &painter,
                    response.rect,
                    (cursor_pos as f32) / (waveform_size as f32),
                    Stroke::new(1.0f32, self.theme.text_color),
                );

                if let Some(selection_range) = state.selection_range.load() {
                    self.draw_selection(
                        &painter,
                        response.rect,
                        selection_range,
                        waveform_size,
                        self.theme.text_color,
                    );
                }

                let Some(pointer_pos) = ui.ctx().pointer_latest_pos() else {
                    return;
                };

                let t = (pointer_pos.x - rect_pos.x) / rect_size.x;
                let sample_at_cursor = (t * (waveform_size as f32)).round() as u32;

                if response.drag_started() {
                    // state.selection_range.store(Some(SelectionRange::new(sam, end)));
                } else if response.drag_stopped() {
                    // let current_selected_range = state.selection_range.load();
                    // state.selection_range.store();
                }
            });
    }

    /// Draws a waveform from a collection of samples
    /// Start pos refers to the left-hand position of the equilibrium line
    /// Size refers to (width, amplitude)
    fn draw_waveform(
        &self,
        painter: &Painter,
        start_pos: Vec2,
        size: Vec2,
        samples: &[f32],
        stroke: Stroke,
    ) {
        // First and last elements are equal to the equilibrium position at their respective x coordinates
        let mut vertices: Vec<Pos2> = Vec::new();
        // Start pos
        vertices.push(start_pos.to_pos2());

        // Sample positions
        for (i, sample) in samples.iter().enumerate() {
            let t = (i as f32) / ((samples.len() - 1) as f32);
            let x = emath::lerp(start_pos.x..=(start_pos.x + size.x), t);
            let y = sample.min(1.0) * size.y;
            vertices.push(Vec2::new(x, start_pos.y + y).to_pos2());
        }

        // End pos
        vertices.push((start_pos + Vec2::new(size.x, 0.0)).to_pos2());

        painter.line(vertices, stroke);
    }

    fn draw_cursor(&self, painter: &Painter, rect: Rect, progress: f32, stroke: Stroke) {
        let start_pos = rect.min + Vec2::new(rect.width() * progress, 0.0);
        let end_pos = start_pos + Vec2::new(0.0, rect.height());
        painter.line_segment([start_pos, end_pos], stroke);
    }

    fn draw_selection(
        &self,
        painter: &Painter,
        rect: Rect,
        range: SelectionRange,
        buffer_size: usize,
        color: Color32,
    ) {
        let t0 = (range.start as f32) / (buffer_size as f32);
        let t1 = (range.end as f32) / (buffer_size as f32);

        let selection_rect = Rect::from_min_max(
            rect.min + Vec2::new(rect.width() * t0, 0.0),
            rect.min + Vec2::new(rect.width() * t1, rect.height()),
        );
        painter.rect_filled(selection_rect, CornerRadius::ZERO, color);
    }

    fn text(&self, text: &str) -> RichText {
        RichText::new(text).size(12.0).color(self.theme.text_color)
    }
}
