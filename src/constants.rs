use std::ops::RangeInclusive;

use nih_plug_egui::egui::Color32;

use crate::buffer_size::Note;

// Waveform data is of a lower resolution than the audio
pub(crate) const WAVEFORM_SAMPLES: u32 = 1000;

// Editor constants
pub(crate) const ACCENT_COLOR: Color32 = Color32::from_rgb(0, 157, 255);

pub(crate) const SECONDS_RANGE: RangeInclusive<f32> = 0.0..=60.0;
pub(crate) const NOTE_VALUES: [Note; 6] = [
    Note(1, 4),
    Note(1, 2),
    Note(1, 1),
    Note(2, 1),
    Note(4, 1),
    Note(8, 1),
];
