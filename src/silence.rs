//! Pausing the recording while there's nothing to record, so that silence doesn't push useful
//! audio out of a short buffer.

/// Silence is always recorded for up to this long, so that pauses in the music survive...
const MAX_HOLD_SECONDS: f64 = 2.0;
/// ...but never for more than this much of the buffer.
const MAX_HOLD_FRACTION: f64 = 0.25;
/// The longest stretch of silence [`grid_padding`] asks for, which bounds the work in one block.
const MAX_PADDING_SECONDS: f64 = 0.5;

/// How much silence is recorded before the recording pauses, in frames.
pub(crate) fn hold_frames(buffer_frames: u64, sample_rate: f32) -> u64 {
    (buffer_frames as f64 * MAX_HOLD_FRACTION).min(MAX_HOLD_SECONDS * sample_rate as f64) as u64
}

pub(crate) fn is_silent<S: AsRef<[f32]>>(channels: &[S], threshold: f32) -> bool {
    !channels
        .iter()
        .any(|channel| channel.as_ref().iter().any(|sample| sample.abs() > threshold))
}

/// Decides block by block whether to record.
#[derive(Default)]
pub(crate) struct SilenceGate {
    silent_frames: u64,
    paused: bool,
}

impl SilenceGate {
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Takes in a block of `frames` frames and returns whether to record it.
    pub fn should_record(&mut self, silent: bool, frames: u64, hold: u64) -> bool {
        self.silent_frames = if silent { self.silent_frames.saturating_add(frames) } else { 0 };
        self.paused = self.silent_frames > hold;
        !self.paused
    }
}

/// How much silence to record when resuming, in frames, so that the audio from before the pause
/// and what follows sit on the same beat grid. `old_origin` and `new_origin` are where the song's
/// first bar falls in the recording before the pause and without any padding.
pub(crate) fn grid_padding(old_origin: f64, new_origin: f64, beat_frames: f64, sample_rate: f32) -> u64 {
    if !(beat_frames.is_finite() && beat_frames >= 1.0) {
        return 0;
    }
    // At slow tempos, line up with a subdivision instead.
    let mut step = beat_frames;
    while step > MAX_PADDING_SECONDS * sample_rate as f64 {
        step /= 2.0;
    }
    let padding = (old_origin - new_origin).rem_euclid(step);
    // Already lined up, give or take rounding.
    if !padding.is_finite() || step - padding < 1.0 { 0 } else { padding.round() as u64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_buffers_pause_sooner() {
        assert_eq!(hold_frames(48_000, 48_000.0), 12_000);
        assert_eq!(hold_frames(60 * 48_000, 48_000.0), 96_000);
    }

    #[test]
    fn pauses_after_the_hold_and_resumes_with_the_first_sound() {
        let mut gate = SilenceGate::default();
        assert!(gate.should_record(false, 512, 1000));
        assert!(gate.should_record(true, 512, 1000));
        assert!(!gate.should_record(true, 512, 1000));
        assert!(gate.is_paused());
        assert!(!gate.should_record(true, 512, 1000));
        assert!(gate.should_record(false, 512, 1000));
        assert!(!gate.is_paused());
        // The hold starts over.
        assert!(gate.should_record(true, 512, 1000));
    }

    #[test]
    fn silence_is_judged_across_channels() {
        assert!(is_silent(&[[0.0, 0.0005], [0.0, -0.0005]], 0.001));
        assert!(!is_silent(&[[0.0, 0.0], [0.0, -0.5]], 0.001));
    }

    #[test]
    fn padding_puts_both_sides_on_the_same_beats() {
        // Skipping 100_000 frames moves the origin back by as much.
        let padding = grid_padding(5_000.0, 5_000.0 - 100_000.0, 24_000.0, 48_000.0);
        assert_eq!(padding, 4_000);
        assert_eq!((100_000 - padding) % 24_000, 0);
        assert_eq!(grid_padding(5_000.0, 5_000.0 - 48_000.0, 24_000.0, 48_000.0), 0);
        assert_eq!(grid_padding(5_000.0, 5_000.3 - 48_000.0, 24_000.0, 48_000.0), 0);
        // Never more than half a second, even at 20 BPM.
        assert!(grid_padding(0.0, -140_000.0, 144_000.0, 48_000.0) <= 24_000);
        assert_eq!(grid_padding(0.0, 1.0, f64::INFINITY, 48_000.0), 0);
    }
}
