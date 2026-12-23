use std::sync::{Arc, atomic::Ordering};

use crossbeam::atomic::AtomicCell;
use nih_plug::prelude::*;
use serde::{Deserialize, Serialize};

use crate::constants::{
    FALLBACK_TEMPO, MAX_BUFFER_SECONDS, MIN_BUFFER_SECONDS, MIN_SYNCED_SECONDS,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum BufferSizeUnit {
    #[default]
    #[serde(rename = "seconds")]
    Seconds,
    /// Serialized as "notes" so that sessions saved by earlier builds still load.
    #[serde(rename = "notes")]
    Beats,
}

impl BufferSizeUnit {
    pub fn label(self) -> &'static str {
        match self {
            BufferSizeUnit::Seconds => "Time",
            BufferSizeUnit::Beats => "Beats",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            BufferSizeUnit::Seconds => BufferSizeUnit::Beats,
            BufferSizeUnit::Beats => BufferSizeUnit::Seconds,
        }
    }
}

/// A tempo-synced length.
///
/// Fractions (`Note(n, d)` with `d > 1`) are note lengths relative to a whole note, so `1/4` is a
/// quarter note regardless of the time signature. Whole numbers (`d == 1`) count bars in the
/// host's time signature, so `Note(1, 1)` is three quarter notes long in 3/4.
///
/// Aligned like a `u64` so that an `AtomicCell` of it is lock-free: the audio thread reads it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[repr(align(8))]
pub(crate) struct Note(pub u32, pub u32);

impl Note {
    /// Length in quarter notes, which is the unit hosts report the tempo in.
    pub fn quarter_notes(self, time_sig: (u32, u32)) -> f64 {
        let Note(n, d) = self;
        if d <= 1 {
            let (numerator, denominator) = time_sig;
            n as f64 * numerator.max(1) as f64 * 4.0 / denominator.max(1) as f64
        } else {
            n as f64 * 4.0 / d as f64
        }
    }

    pub fn label(self) -> String {
        match self {
            Note(1, 1) => "1 bar".to_owned(),
            Note(n, 1) => format!("{n} bars"),
            Note(n, d) => format!("{n}/{d}"),
        }
    }
}

/// The parts of the host transport that affect the buffer length.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TempoInfo {
    /// Quarter notes per minute.
    pub tempo: f64,
    pub time_sig: (u32, u32),
}

impl Default for TempoInfo {
    fn default() -> Self {
        Self {
            tempo: FALLBACK_TEMPO,
            time_sig: (4, 4),
        }
    }
}

#[derive(Params)]
pub(crate) struct BufferSize {
    #[persist = "unit"]
    pub unit: Arc<AtomicCell<BufferSizeUnit>>,

    #[persist = "seconds"]
    pub seconds: Arc<AtomicF32>,

    #[persist = "notes"]
    pub notes: Arc<AtomicCell<Note>>,
}

impl Default for BufferSize {
    fn default() -> Self {
        Self {
            unit: Arc::new(AtomicCell::new(BufferSizeUnit::Seconds)),
            seconds: Arc::new(AtomicF32::new(10.0)),
            notes: Arc::new(AtomicCell::new(Note(4, 1))),
        }
    }
}

impl BufferSize {
    /// The buffer length the current settings ask for, clamped to the supported range.
    pub fn duration_seconds(&self, tempo: TempoInfo) -> f64 {
        let max = MAX_BUFFER_SECONDS as f64;
        match self.unit.load() {
            BufferSizeUnit::Seconds => {
                let seconds = self.seconds.load(Ordering::Relaxed) as f64;
                if seconds.is_finite() {
                    seconds.clamp(MIN_BUFFER_SECONDS as f64, max)
                } else {
                    10.0
                }
            }
            BufferSizeUnit::Beats => {
                let tempo_bpm = if tempo.tempo.is_finite() && tempo.tempo > 0.0 {
                    tempo.tempo
                } else {
                    FALLBACK_TEMPO
                };
                let quarter_notes = self.notes.load().quarter_notes(tempo.time_sig);
                (quarter_notes * 60.0 / tempo_bpm).clamp(MIN_SYNCED_SECONDS, max)
            }
        }
    }

    /// The buffer length in frames at the given sample rate. Never zero.
    pub fn frames(&self, sample_rate: f32, tempo: TempoInfo) -> u64 {
        (self.duration_seconds(tempo) * sample_rate as f64)
            .round()
            .max(1.0) as u64
    }

    /// Whether the selected beat value had to be shortened to fit [`MAX_BUFFER_SECONDS`].
    pub fn is_clamped(&self, tempo: TempoInfo) -> bool {
        if self.unit.load() != BufferSizeUnit::Beats {
            return false;
        }
        let tempo_bpm = if tempo.tempo > 0.0 { tempo.tempo } else { FALLBACK_TEMPO };
        self.notes.load().quarter_notes(tempo.time_sig) * 60.0 / tempo_bpm
            > MAX_BUFFER_SECONDS as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(unit: BufferSizeUnit, seconds: f32, note: Note) -> BufferSize {
        BufferSize {
            unit: Arc::new(AtomicCell::new(unit)),
            seconds: Arc::new(AtomicF32::new(seconds)),
            notes: Arc::new(AtomicCell::new(note)),
        }
    }

    #[test]
    fn the_audio_thread_reads_settings_without_locks() {
        assert!(AtomicCell::<Note>::is_lock_free());
        assert!(AtomicCell::<BufferSizeUnit>::is_lock_free());
    }

    #[test]
    fn seconds_are_clamped_to_range() {
        let tempo = TempoInfo::default();
        assert_eq!(settings(BufferSizeUnit::Seconds, 0.2, Note(1, 1)).duration_seconds(tempo), 1.0);
        assert_eq!(settings(BufferSizeUnit::Seconds, 500.0, Note(1, 1)).duration_seconds(tempo), 120.0);
        assert_eq!(settings(BufferSizeUnit::Seconds, 10.0, Note(1, 1)).frames(48_000.0, tempo), 480_000);
    }

    #[test]
    fn beats_follow_tempo_and_time_signature() {
        let at_120 = TempoInfo { tempo: 120.0, time_sig: (4, 4) };
        // A quarter note at 120 BPM is half a second.
        assert_eq!(settings(BufferSizeUnit::Beats, 10.0, Note(1, 4)).duration_seconds(at_120), 0.5);
        // One bar of 4/4 at 120 BPM is two seconds.
        assert_eq!(settings(BufferSizeUnit::Beats, 10.0, Note(1, 1)).duration_seconds(at_120), 2.0);
        // One bar of 6/8 is three quarter notes.
        let six_eight = TempoInfo { tempo: 120.0, time_sig: (6, 8) };
        assert_eq!(settings(BufferSizeUnit::Beats, 10.0, Note(1, 1)).duration_seconds(six_eight), 1.5);
        // 64 bars at 120 BPM would be 128 s, which is past the cap.
        let long = settings(BufferSizeUnit::Beats, 10.0, Note(64, 1));
        assert_eq!(long.duration_seconds(at_120), 120.0);
        assert!(long.is_clamped(at_120));
    }
}
