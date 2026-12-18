//! A multi-resolution min/max summary of the recording, used to draw the waveform quickly at any
//! zoom level.
//!
//! Level 0 holds one [`Bucket`] per [`BASE_FRAMES`] frames and every further level halves the
//! resolution. Buckets are aligned to the recorder's absolute timeline, so bucket `k` of a level
//! with shift `s` always covers frames `[k << s, (k + 1) << s)`. Every level keeps enough buckets
//! to cover the whole recording memory, which means any part of the buffer can be summarised at
//! any zoom level without reading the raw audio.
//!
//! The audio thread is the only writer. A bucket is a single `AtomicU64`, so readers never see a
//! torn bucket. Whether a slot has since been reused for a newer bucket is checked against the
//! recorder's write counters (see [`crate::recorder::Recorder`]).

use std::sync::atomic::{AtomicU64, Ordering};

use crate::recorder::zeroed_atomics;

pub(crate) const BASE_SHIFT: u32 = 6;
pub(crate) const BASE_FRAMES: u64 = 1 << BASE_SHIFT;

/// A level is only switched once the zoom has moved this far past a level boundary, so the
/// waveform doesn't flicker between two resolutions while the buffer size is being dragged.
const HYSTERESIS: f64 = 1.15;

/// The coarsest level still has at least this many buckets across the whole recording.
const MIN_BUCKETS_PER_LEVEL: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Bucket {
    pub min: f32,
    pub max: f32,
}

impl Bucket {
    pub const EMPTY: Bucket = Bucket {
        min: f32::INFINITY,
        max: f32::NEG_INFINITY,
    };

    #[inline]
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    pub fn is_empty(&self) -> bool {
        // Also true for NaN.
        !(self.min <= self.max)
    }

    #[inline]
    pub fn merge(self, other: Bucket) -> Bucket {
        Bucket {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// The largest absolute sample value in the bucket.
    #[inline]
    pub fn peak(&self) -> f32 {
        if self.is_empty() {
            0.0
        } else {
            self.min.abs().max(self.max.abs())
        }
    }

    #[inline]
    fn to_bits(self) -> u64 {
        self.min.to_bits() as u64 | ((self.max.to_bits() as u64) << 32)
    }

    #[inline]
    fn from_bits(bits: u64) -> Self {
        Bucket {
            min: f32::from_bits(bits as u32),
            max: f32::from_bits((bits >> 32) as u32),
        }
    }
}

/// Min/max of a slice, written so that it vectorises. NaNs are ignored.
#[inline]
pub(crate) fn min_max(samples: &[f32]) -> Bucket {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for &sample in samples {
        min = min.min(sample);
        max = max.max(sample);
    }
    Bucket { min, max }
}

struct Level {
    slots: Box<[AtomicU64]>,
    mask: u64,
    shift: u32,
}

pub(crate) struct Pyramid {
    levels: Box<[Level]>,
}

impl Pyramid {
    /// Allocates every level so it can cover `capacity_frames` frames. Not real-time safe.
    pub fn new(capacity_frames: u64) -> Self {
        let mut levels = Vec::new();
        let mut shift = BASE_SHIFT;
        loop {
            let bucket_frames = 1u64 << shift;
            // Two extra buckets for the partially covered ones at either end of the window.
            let slots = (capacity_frames.div_ceil(bucket_frames) + 2).next_power_of_two();
            levels.push(Level {
                slots: zeroed_atomics(slots as usize),
                mask: slots - 1,
                shift,
            });

            if capacity_frames / (bucket_frames * 2) < MIN_BUCKETS_PER_LEVEL {
                break;
            }
            shift += 1;
        }

        Self {
            levels: levels.into_boxed_slice(),
        }
    }

    pub fn num_levels(&self) -> usize {
        self.levels.len()
    }

    /// log2 of the number of frames covered by one bucket of `level`.
    pub fn shift(&self, level: usize) -> u32 {
        self.levels[level].shift
    }

    /// Frames between a bucket being written and its slot being reused.
    pub fn span(&self, level: usize) -> u64 {
        let level = &self.levels[level];
        (level.slots.len() as u64) << level.shift
    }

    /// Reads bucket `index` of `level`. The caller checks that the bucket is complete and that its
    /// slot hasn't been reused (see [`Self::span`]).
    #[inline]
    pub fn load(&self, level: usize, index: u64) -> Bucket {
        let level = &self.levels[level];
        Bucket::from_bits(level.slots[(index & level.mask) as usize].load(Ordering::Relaxed))
    }

    #[inline]
    fn store(&self, level: usize, index: u64, bucket: Bucket) {
        let level = &self.levels[level];
        level.slots[(index & level.mask) as usize].store(bucket.to_bits(), Ordering::Relaxed);
    }
}

/// The audio thread's half of the pyramid. Real-time safe after construction.
pub(crate) struct PyramidWriter {
    acc: Bucket,
    acc_frames: u64,
    /// First bucket of a pair at each level, waiting for its sibling.
    pending: Box<[Option<Bucket>]>,
    /// Buckets written so far at each level.
    written: Box<[u64]>,
}

impl PyramidWriter {
    pub fn new(pyramid: &Pyramid) -> Self {
        Self {
            acc: Bucket::EMPTY,
            acc_frames: 0,
            pending: vec![None; pyramid.num_levels()].into_boxed_slice(),
            written: vec![0; pyramid.num_levels()].into_boxed_slice(),
        }
    }

    /// Feeds the next `frames` frames. `channels` holds one slice per channel, each at least
    /// `frames` long. The envelope covers all channels, so hard-panned material still shows up.
    pub fn feed<S: AsRef<[f32]>>(&mut self, pyramid: &Pyramid, channels: &[S], frames: usize) {
        let mut offset = 0;
        while offset < frames {
            let take = ((BASE_FRAMES - self.acc_frames) as usize).min(frames - offset);
            for channel in channels {
                self.acc = self
                    .acc
                    .merge(min_max(&channel.as_ref()[offset..offset + take]));
            }
            self.acc_frames += take as u64;
            offset += take;

            if self.acc_frames == BASE_FRAMES {
                let bucket = std::mem::replace(&mut self.acc, Bucket::EMPTY);
                self.acc_frames = 0;
                self.push_up(pyramid, bucket);
            }
        }
    }

    fn push_up(&mut self, pyramid: &Pyramid, mut bucket: Bucket) {
        for level in 0..pyramid.num_levels() {
            pyramid.store(level, self.written[level], bucket);
            self.written[level] += 1;
            match self.pending[level].take() {
                // Pair complete: carry the merged bucket up a level.
                Some(first) => bucket = first.merge(bucket),
                None => {
                    self.pending[level] = Some(bucket);
                    return;
                }
            }
        }
    }
}

/// The waveform smoothing new instances start with, in percent.
pub(crate) const DEFAULT_SMOOTHING: u8 = 40;
/// The most the drawn waveform is smoothed, in points, at 100%.
const MAX_SMOOTHING_POINTS: f32 = 3.0;
/// The most audio the smoothing reaches across, in seconds, at 100%.
const MAX_SMOOTHING_SECONDS: f32 = 0.03;

/// How far to smooth the drawn envelope, in points, for a smoothing `amount` from 0 to 1 when
/// every point covers `seconds_per_point` of audio (see [`smooth_envelope`]).
///
/// Besides a limit on screen, the smoothing never reaches across more than a few milliseconds of
/// audio. Zoomed out to a long buffer, hits are only a point or two wide and would otherwise melt
/// together, so the smoothing fades away there.
pub(crate) fn envelope_reach(amount: f32, seconds_per_point: f32) -> f32 {
    let amount = amount.clamp(0.0, 1.0);
    amount * MAX_SMOOTHING_POINTS.min(MAX_SMOOTHING_SECONDS / seconds_per_point.max(1e-9))
}

/// Turns the peak levels of a run of neighbouring columns into a smooth envelope for drawing.
///
/// Raw peaks jump about from one column to the next, which reads as noise. Each column first takes
/// the loudest peak within `reach` columns, so short hits keep most of their height, and the
/// result is blurred over about `reach` columns. `scratch` is reused between calls.
pub(crate) fn smooth_envelope(peaks: &[f32], reach: f32, out: &mut [f32], scratch: &mut Vec<f32>) {
    const MAX_TAPS: usize = 24;
    debug_assert_eq!(peaks.len(), out.len());
    let n = peaks.len();
    let radius = reach.round().max(0.0) as usize;
    scratch.clear();
    scratch.extend((0..n).map(|i| {
        peaks[i.saturating_sub(radius)..(i + radius + 1).min(n)]
            .iter()
            .copied()
            .fold(0.0, f32::max)
    }));

    let sigma = reach.max(1e-3);
    let taps = ((sigma * 2.5).ceil() as usize).min(MAX_TAPS);
    let mut kernel = [0.0f32; MAX_TAPS + 1];
    for (offset, weight) in kernel.iter_mut().enumerate().take(taps + 1) {
        *weight = (-0.5 * (offset as f32 / sigma).powi(2)).exp();
    }
    for (i, out) in out.iter_mut().enumerate() {
        let first = i.saturating_sub(taps);
        let last = (i + taps).min(n - 1);
        let (mut sum, mut total) = (0.0, 0.0);
        for (j, &level) in scratch.iter().enumerate().take(last + 1).skip(first) {
            let weight = kernel[i.abs_diff(j)];
            sum += weight * level;
            total += weight;
        }
        *out = sum / total;
    }
}

/// Picks the resolution to draw at for a given zoom, keeping it stable with hysteresis.
///
/// Returns `None` when the view is zoomed in far enough that raw samples should be read, or
/// `Some(level)` for a pyramid level whose buckets are about one column wide.
#[derive(Default)]
pub(crate) struct LevelSelector {
    /// 0 means raw samples, `n` means pyramid level `n - 1`.
    current: usize,
}

impl LevelSelector {
    pub fn select(&mut self, frames_per_column: f64, pyramid_levels: usize) -> Option<usize> {
        let width = |choice: usize| -> f64 {
            if choice == 0 {
                1.0
            } else {
                (BASE_FRAMES << (choice - 1)) as f64
            }
        };
        let choices = pyramid_levels + 1;
        self.current = self.current.min(choices - 1);
        while self.current + 1 < choices && frames_per_column >= width(self.current + 1) * HYSTERESIS
        {
            self.current += 1;
        }
        while self.current > 0 && frames_per_column < width(self.current) / HYSTERESIS {
            self.current -= 1;
        }
        self.current.checked_sub(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(frames: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..frames)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn levels_match_brute_force() {
        let frames = 50_000;
        let left = signal(frames, 1);
        let right = signal(frames, 2);
        let pyramid = Pyramid::new(frames as u64);
        let mut writer = PyramidWriter::new(&pyramid);

        // Feed in awkward block sizes to exercise the accumulator.
        let mut offset = 0;
        for block in [1usize, 63, 64, 65, 500, 1024, 7].iter().cycle() {
            if offset >= frames {
                break;
            }
            let end = (offset + block).min(frames);
            writer.feed(&pyramid, &[&left[offset..end], &right[offset..end]], end - offset);
            offset = end;
        }

        for level in 0..pyramid.num_levels() {
            let shift = pyramid.shift(level);
            let complete = frames as u64 >> shift;
            for index in 0..complete {
                let start = (index << shift) as usize;
                let end = ((index + 1) << shift) as usize;
                let expected = min_max(&left[start..end]).merge(min_max(&right[start..end]));
                assert_eq!(pyramid.load(level, index), expected, "level {level} bucket {index}");
            }
        }
    }

    #[test]
    fn smoothing_fades_away_for_long_buffers() {
        // A 700-point-wide view.
        let reach = |amount: f32, seconds: f32| envelope_reach(amount, seconds / 700.0);
        assert_eq!(reach(0.0, 8.0), 0.0);
        assert!(reach(1.0, 1.0) <= MAX_SMOOTHING_POINTS);
        assert!(reach(0.4, 2.0) > reach(0.4, 16.0));
        assert!(reach(0.4, 16.0) > reach(0.4, 120.0));
        assert!(reach(1.0, 120.0) < 0.2, "{}", reach(1.0, 120.0));
        assert!(reach(0.8, 8.0) > reach(0.4, 8.0));
    }

    #[test]
    fn the_envelope_is_smooth_but_keeps_hits_tall() {
        let mut scratch = Vec::new();

        // A steady level stays where it is.
        let steady = [0.5f32; 40];
        let mut out = [0.0; 40];
        smooth_envelope(&steady, 3.0, &mut out, &mut scratch);
        assert!(out.iter().all(|&level| (level - 0.5).abs() < 1e-6));

        // A single loud column is still the loudest point and keeps most of its height.
        let mut hit = [0.1f32; 40];
        hit[20] = 1.0;
        smooth_envelope(&hit, 3.0, &mut out, &mut scratch);
        let loudest = out.iter().copied().fold(0.0, f32::max);
        assert_eq!(out[20], loudest);
        assert!(loudest > 0.7, "{loudest}");

        // Noise comes out much calmer.
        let noise: Vec<f32> = signal(400, 3).iter().map(|sample| sample.abs()).collect();
        let mut smooth = vec![0.0; 400];
        smooth_envelope(&noise, 3.0, &mut smooth, &mut scratch);
        let roughness = |levels: &[f32]| levels.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>();
        assert!(roughness(&smooth) < roughness(&noise) * 0.2);

        // No smoothing leaves the levels alone, and an empty run is fine.
        smooth_envelope(&hit, 0.0, &mut out, &mut scratch);
        assert_eq!(out, hit);
        smooth_envelope(&[], 3.0, &mut [], &mut scratch);
    }

    #[test]
    fn level_selection_has_hysteresis() {
        let mut selector = LevelSelector::default();
        assert_eq!(selector.select(10.0, 8), None);
        assert_eq!(selector.select(64.0 * 1.2, 8), Some(0));
        // Just below the boundary: stays on level 0 instead of flipping back to raw samples.
        assert_eq!(selector.select(63.0, 8), Some(0));
        assert_eq!(selector.select(40.0, 8), None);
        assert_eq!(selector.select(10_000.0, 8), Some(7));
    }
}
