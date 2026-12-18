//! State shared between the audio thread, the plugin's main thread and the editor.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nih_plug::prelude::Transport;

use crate::buffer_size::TempoInfo;
use crate::platform::ParentWindow;
use crate::recorder::Recorder;

#[derive(Default)]
pub(crate) struct SharedState {
    /// The current recorder. Only replaced in `initialize()` and only read when
    /// `recorder_generation` changes, so the lock is never contended. The audio thread never
    /// touches it: it owns its own handle.
    recorder: Mutex<Option<Arc<Recorder>>>,
    recorder_generation: AtomicU64,

    /// Last tempo reported by the host as `f64` bits, or 0 if none was reported.
    tempo_bits: AtomicU64,
    /// Last time signature reported by the host, packed as `numerator << 32 | denominator`.
    time_sig: AtomicU64,
    /// Where the song's first bar line falls in the recording, as a recorder position in frames
    /// (`f64` bits), extrapolated at the current tempo. Updated while the transport plays, so the
    /// beat grid lines up with the host's bars.
    bar_origin_bits: AtomicU64,

    /// The host window the editor is embedded in, while it is open.
    pub parent_window: ParentWindow,
}

impl SharedState {
    /// Called from `initialize()`.
    pub fn publish_recorder(&self, recorder: Arc<Recorder>) {
        *self.recorder.lock().unwrap_or_else(|e| e.into_inner()) = Some(recorder);
        // Positions in the old recording mean nothing in the new one.
        self.bar_origin_bits.store(0, Ordering::Relaxed);
        self.recorder_generation.fetch_add(1, Ordering::Release);
    }

    /// Returns the current recorder if it changed since `seen_generation`, updating it.
    pub fn recorder_if_changed(&self, seen_generation: &mut u64) -> Option<Option<Arc<Recorder>>> {
        let generation = self.recorder_generation.load(Ordering::Acquire);
        if generation == *seen_generation {
            return None;
        }
        *seen_generation = generation;
        Some(self.recorder.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Called from the audio thread once per block. Allocation and lock free.
    pub fn publish_transport(&self, transport: &Transport) {
        if let Some(tempo) = transport.tempo.filter(|t| t.is_finite() && *t > 0.0) {
            self.tempo_bits.store(tempo.to_bits(), Ordering::Relaxed);
        }
        if let (Some(numerator), Some(denominator)) =
            (transport.time_sig_numerator, transport.time_sig_denominator)
            && numerator > 0 && denominator > 0 {
                let packed = ((numerator as u64) << 32) | denominator as u64;
                self.time_sig.store(packed, Ordering::Relaxed);
            }
    }

    /// Called from the audio thread once per block, before the block is recorded at `block_start`.
    /// Allocation and lock free.
    pub fn publish_song_position(&self, transport: &Transport, block_start: u64, sample_rate: f32) {
        if !transport.playing {
            return;
        }
        let (Some(position), Some(tempo)) = (transport.pos_beats(), transport.tempo) else {
            return;
        };
        let time_sig = (
            transport.time_sig_numerator.unwrap_or(4),
            transport.time_sig_denominator.unwrap_or(4),
        );
        let bar = transport.bar_start_pos_beats().zip(transport.bar_number());
        if let Some(origin) = bar_origin(block_start, sample_rate, position, tempo, time_sig, bar) {
            self.bar_origin_bits.store(origin.to_bits(), Ordering::Relaxed);
        }
    }

    /// See [`Self::publish_song_position`]. 0 until the transport has played.
    pub fn bar_origin(&self) -> f64 {
        f64::from_bits(self.bar_origin_bits.load(Ordering::Relaxed))
    }

    /// The host's tempo and time signature, with defaults for anything the host didn't report.
    pub fn tempo_info(&self) -> TempoInfo {
        let mut info = TempoInfo::default();
        let tempo_bits = self.tempo_bits.load(Ordering::Relaxed);
        if tempo_bits != 0 {
            info.tempo = f64::from_bits(tempo_bits);
        }
        let time_sig = self.time_sig.load(Ordering::Relaxed);
        if time_sig != 0 {
            info.time_sig = ((time_sig >> 32) as u32, time_sig as u32);
        }
        info
    }

    pub fn host_reports_tempo(&self) -> bool {
        self.tempo_bits.load(Ordering::Relaxed) != 0
    }
}

/// The recorder position of the song's first bar line, given that the song was at `position`
/// quarter notes when the frame at `block_start` was recorded. `bar` is the start (in quarter
/// notes) and number of the current bar, if known: counting from it keeps time signature changes
/// earlier in the song from shifting the bar lines.
fn bar_origin(
    block_start: u64,
    sample_rate: f32,
    position: f64,
    tempo: f64,
    (numerator, denominator): (i32, i32),
    bar: Option<(f64, i32)>,
) -> Option<f64> {
    if !(tempo.is_finite() && tempo > 0.0) {
        return None;
    }
    let bar_quarters = numerator.max(1) as f64 * 4.0 / denominator.max(1) as f64;
    let quarters = match bar {
        Some((bar_start, bar_number)) => position - bar_start + bar_number as f64 * bar_quarters,
        None => position,
    };
    let origin = block_start as f64 - quarters * sample_rate as f64 * 60.0 / tempo;
    origin.is_finite().then_some(origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_origin_lines_up_with_the_current_bar() {
        // 120 BPM at 48 kHz: a quarter note is 24000 frames, a 4/4 bar 96000.
        assert_no_alloc::assert_no_alloc(|| {
            // Two beats into bar 3 (bars counted from 0) when frame 1_000_000 was recorded.
            let origin = bar_origin(1_000_000, 48_000.0, 14.0, 120.0, (4, 4), Some((12.0, 3))).unwrap();
            // Bar 3 started two beats before that frame, and bar 0 three bars before it.
            assert_eq!(origin, 1_000_000.0 - 2.0 * 24_000.0 - 3.0 * 96_000.0);
            // A 3/4 section earlier in the song: the current bar still decides where lines go.
            let origin = bar_origin(1_000_000, 48_000.0, 13.0, 120.0, (4, 4), Some((12.0, 4))).unwrap();
            assert_eq!((1_000_000.0 - origin - 24_000.0) % 96_000.0, 0.0);
            // Without bar information, counted from the start of the song.
            let origin = bar_origin(1_000_000, 48_000.0, 14.0, 120.0, (4, 4), None).unwrap();
            assert_eq!(origin, 1_000_000.0 - 14.0 * 24_000.0);
            assert_eq!(bar_origin(0, 48_000.0, 1.0, 0.0, (4, 4), None), None);
        });
    }
}
