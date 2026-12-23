//! The always-on recording: one lock-free ring of samples per channel plus a waveform pyramid.
//!
//! # Concurrency
//!
//! The audio thread is the only writer ([`RecorderWriter`]); the GUI reads concurrently through a
//! shared [`Recorder`]. Nothing locks and nothing allocates after construction.
//!
//! Positions are absolute frame counts since the recorder was created, so they only ever grow.
//! Position `p` lives in slot `p % capacity`. Samples are stored as relaxed `AtomicU32`s (plain
//! loads and stores on every supported CPU), which keeps concurrent access free of data races.
//!
//! The writer publishes two counters around every block, like a sequence lock:
//!
//! * `claimed` is raised *before* any slot is overwritten. Positions below
//!   `claimed - capacity` may already hold newer audio.
//! * `committed` is raised *after* the block is written. Positions below it are readable.
//!
//! A reader loads `committed` (acquire), copies what it needs, then issues an acquire fence and
//! loads `claimed`. Anything it copied from below `claimed - capacity` may be torn and is treated
//! as missing. The GUI never shows more than [`MAX_BUFFER_SECONDS`] of audio while the ring holds
//! [`HEADROOM_SECONDS`] more, so in practice that check never fires; it's there so a stalled GUI
//! thread can't show garbage.
//!
//! # Resizing
//!
//! The ring is sized for the longest buffer the user can pick, once per sample rate, in
//! `initialize()`. The buffer size the user picks only decides how much of the ring is shown and
//! exported. Changing it is therefore instant and allocation free, and growing the buffer never
//! loses audio: anything still in the ring simply comes back into view. The memory is allocated
//! zeroed, so the OS only commits pages as audio is actually recorded.
//!
//! [`MAX_BUFFER_SECONDS`]: crate::constants::MAX_BUFFER_SECONDS
//! [`HEADROOM_SECONDS`]: crate::constants::HEADROOM_SECONDS

use std::alloc::{Layout, alloc_zeroed, handle_alloc_error};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use crate::constants::{HEADROOM_SECONDS, MAX_BUFFER_SECONDS};
use crate::waveform::{Bucket, Pyramid, PyramidWriter, min_max};

/// Atomic integers for which an all-zero bit pattern is a valid value.
///
/// # Safety
///
/// Implementors must have the same size and alignment as their integer type and be valid when
/// zeroed.
pub(crate) unsafe trait ZeroableAtomic {}
// SAFETY: atomic integers have the same in-memory representation as the integer types.
unsafe impl ZeroableAtomic for AtomicU32 {}
unsafe impl ZeroableAtomic for AtomicU64 {}

/// Allocates `len` zeroed atomics. Large allocations come straight from the OS as untouched pages,
/// so memory is only committed once it's written to.
pub(crate) fn zeroed_atomics<T: ZeroableAtomic>(len: usize) -> Box<[T]> {
    if len == 0 || std::mem::size_of::<T>() == 0 {
        return Box::new([]);
    }
    let layout = Layout::array::<T>(len).expect("recording buffer size overflows");
    // SAFETY: the layout has a non-zero size. All-zero bytes are a valid `T` (see
    // `ZeroableAtomic`), and the allocation uses the same layout `Box<[T]>` frees it with.
    unsafe {
        let ptr = alloc_zeroed(layout).cast::<T>();
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len))
    }
}

/// The largest number of frames written between two counter updates.
const MAX_CHUNK: usize = 4096;

pub(crate) struct Recorder {
    sample_rate: f32,
    capacity: u64,
    /// The longest window the GUI may show; `capacity` minus the headroom.
    max_window: u64,
    channels: Box<[Box<[AtomicU32]>]>,
    pyramid: Pyramid,
    claimed: AtomicU64,
    committed: AtomicU64,
    /// Everything before this position has been cleared and reads as silence.
    valid_from: AtomicU64,
}

impl Recorder {
    /// Allocates a recorder that can hold the longest supported buffer plus headroom at
    /// `sample_rate`. Not real-time safe.
    pub fn for_sample_rate(sample_rate: f32, num_channels: usize) -> Self {
        let sample_rate = sample_rate.max(1.0);
        let max_window = (MAX_BUFFER_SECONDS as f64 * sample_rate as f64).ceil() as u64;
        let headroom = (HEADROOM_SECONDS as f64 * sample_rate as f64).ceil() as u64;
        Self::new(sample_rate, num_channels, max_window, headroom)
    }

    pub fn new(sample_rate: f32, num_channels: usize, max_window: u64, headroom: u64) -> Self {
        let capacity = max_window + headroom.max(MAX_CHUNK as u64);
        let pyramid = Pyramid::new(capacity);
        // Pyramid slots outlive raw samples, so validating reads against the raw ring's horizon
        // also covers buckets.
        debug_assert!((0..pyramid.num_levels()).all(|level| pyramid.span(level) > capacity));
        Self {
            sample_rate,
            capacity,
            max_window,
            channels: (0..num_channels.max(1))
                .map(|_| zeroed_atomics::<AtomicU32>(capacity as usize))
                .collect(),
            pyramid,
            claimed: AtomicU64::new(0),
            committed: AtomicU64::new(0),
            valid_from: AtomicU64::new(0),
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    pub fn max_window(&self) -> u64 {
        self.max_window
    }

    pub fn pyramid(&self) -> &Pyramid {
        &self.pyramid
    }

    /// Frames recorded so far. Everything below this position has been fully written.
    pub fn committed(&self) -> u64 {
        self.committed.load(Ordering::Acquire)
    }

    pub fn valid_from(&self) -> u64 {
        self.valid_from.load(Ordering::Acquire)
    }

    /// Positions below the returned value may have been overwritten by now. Call this *after*
    /// reading to validate what was read.
    pub fn overwrite_horizon(&self) -> u64 {
        fence(Ordering::Acquire);
        self.claimed
            .load(Ordering::Relaxed)
            .saturating_sub(self.capacity)
    }

    /// Marks everything recorded so far as cleared. Callable from any thread, allocation free.
    pub fn clear(&self) {
        self.valid_from
            .fetch_max(self.committed.load(Ordering::Acquire), Ordering::AcqRel);
    }

    /// Visits the ring slots for positions `[start, end)` as at most two contiguous runs.
    #[inline]
    fn for_each_run(&self, start: u64, end: u64, mut f: impl FnMut(usize, usize, usize)) {
        if start >= end {
            return;
        }
        debug_assert!(end - start <= self.capacity, "read longer than the ring");
        let len = ((end - start).min(self.capacity)) as usize;
        let slot = (start % self.capacity) as usize;
        let first = len.min(self.capacity as usize - slot);
        f(0, slot, first);
        if first < len {
            f(first, 0, len - first);
        }
    }

    /// Min/max over all channels of the raw samples in `[start, end)`.
    pub fn raw_min_max(&self, start: u64, end: u64) -> Bucket {
        let mut acc = Bucket::EMPTY;
        let mut scratch = [0.0f32; 256];
        for channel in self.channels.iter() {
            self.for_each_run(start, end, |_, slot, len| {
                for chunk_start in (0..len).step_by(scratch.len()) {
                    let n = (len - chunk_start).min(scratch.len());
                    let src = &channel[slot + chunk_start..slot + chunk_start + n];
                    for (dst, sample) in scratch.iter_mut().zip(src) {
                        *dst = f32::from_bits(sample.load(Ordering::Relaxed));
                    }
                    acc = acc.merge(min_max(&scratch[..n]));
                }
            });
        }
        acc
    }

    /// Summarises the frames `[start, end)` for drawing.
    ///
    /// `valid` is the half-open range of positions that may be shown; frames outside it are left
    /// out. With `level == None` raw samples are read, otherwise pyramid buckets of that level are
    /// merged. Buckets that straddle the edge of `valid` are read from raw samples so that cleared
    /// or not-yet-summarised audio never leaks into the picture.
    pub fn summarize(&self, level: Option<usize>, start: u64, end: u64, valid: (u64, u64)) -> Bucket {
        let start = start.max(valid.0);
        let end = end.min(valid.1);
        if start >= end {
            return Bucket::EMPTY;
        }
        let Some(level) = level else {
            return self.raw_min_max(start, end);
        };

        let shift = self.pyramid.shift(level);
        let mut acc = Bucket::EMPTY;
        for index in (start >> shift)..=((end - 1) >> shift) {
            let bucket_start = index << shift;
            let bucket_end = (index + 1) << shift;
            if bucket_start >= valid.0 && bucket_end <= valid.1 {
                acc = acc.merge(self.pyramid.load(level, index));
            } else {
                acc = acc.merge(self.raw_min_max(bucket_start.max(start), bucket_end.min(end)));
            }
        }
        acc
    }

    /// Appends the frames `[start, end)` of every channel to `out` (one `Vec` per channel).
    /// Frames outside `valid`, or overwritten while they were being copied, come out silent.
    pub fn append_frames(&self, start: u64, end: u64, valid: (u64, u64), out: &mut [Vec<f32>]) {
        if start >= end {
            return;
        }
        // The part of the range to read. It's clamped to `[start, end)`, not to `valid`, so that a
        // range entirely outside `valid` (e.g. from before the last clear) comes out empty here
        // and `lead` and `tail` can't underflow.
        let read_start = valid.0.clamp(start, end);
        let read_end = valid.1.clamp(read_start, end);
        let lead = (read_start - start) as usize;
        let tail = (end - read_end) as usize;

        for (index, channel) in out.iter_mut().enumerate() {
            channel.extend(std::iter::repeat_n(0.0, lead));
            match self.channels.get(index) {
                Some(ring) => self.for_each_run(read_start, read_end, |_, slot, len| {
                    channel.extend(
                        ring[slot..slot + len]
                            .iter()
                            .map(|sample| f32::from_bits(sample.load(Ordering::Relaxed))),
                    );
                }),
                None => channel.extend(std::iter::repeat_n(0.0, (read_end - read_start) as usize)),
            }
            channel.extend(std::iter::repeat_n(0.0, tail));
        }

        // Anything the writer may have overwritten during the copy is dropped.
        let horizon = self.overwrite_horizon();
        if horizon > read_start {
            let torn = (horizon.min(read_end) - read_start) as usize;
            for channel in out.iter_mut() {
                let base = channel.len() - (end - start) as usize + lead;
                channel[base..base + torn].fill(0.0);
            }
        }
    }
}

/// The audio thread's handle on a [`Recorder`].
pub(crate) struct RecorderWriter {
    recorder: Arc<Recorder>,
    position: u64,
    pyramid: PyramidWriter,
}

impl RecorderWriter {
    /// Not real-time safe (allocates the pyramid bookkeeping).
    pub fn new(recorder: Arc<Recorder>) -> Self {
        let pyramid = PyramidWriter::new(recorder.pyramid());
        Self {
            position: recorder.committed(),
            recorder,
            pyramid,
        }
    }

    pub fn recorder(&self) -> &Arc<Recorder> {
        &self.recorder
    }

    /// The position the next block will be recorded at.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Appends one block of audio. `channels` holds one equally long slice per channel. Missing
    /// channels are recorded as silence and extra ones are ignored. Real-time safe.
    pub fn write<S: AsRef<[f32]>>(&mut self, channels: &[S]) {
        let frames = channels
            .iter()
            .map(|channel| channel.as_ref().len())
            .min()
            .unwrap_or(0);
        let recorder = &*self.recorder;
        let used = channels.len().min(recorder.channels.len());

        let mut offset = 0;
        while offset < frames {
            let len = (frames - offset).min(MAX_CHUNK);
            let end = self.position + len as u64;

            recorder.claimed.store(end, Ordering::Relaxed);
            fence(Ordering::Release);

            for (index, ring) in recorder.channels.iter().enumerate() {
                let source = channels.get(index).map(|channel| &channel.as_ref()[offset..offset + len]);
                recorder.for_each_run(self.position, end, |from, slot, run| {
                    let slots = &ring[slot..slot + run];
                    match source {
                        Some(source) => {
                            for (dst, sample) in slots.iter().zip(&source[from..from + run]) {
                                dst.store(sample.to_bits(), Ordering::Relaxed);
                            }
                        }
                        None => {
                            for dst in slots {
                                dst.store(0, Ordering::Relaxed);
                            }
                        }
                    }
                });
            }

            let mut slices: [&[f32]; 8] = [&[]; 8];
            let sliced = used.min(slices.len());
            for (slot, channel) in slices.iter_mut().zip(&channels[..sliced]) {
                *slot = &channel.as_ref()[offset..offset + len];
            }
            self.pyramid.feed(recorder.pyramid(), &slices[..sliced], len);

            recorder.committed.store(end, Ordering::Release);
            self.position = end;
            offset += len;
        }
    }

    /// Appends `frames` frames of silence. Real-time safe.
    pub fn write_silence(&mut self, mut frames: u64) {
        static SILENCE: [f32; MAX_CHUNK] = [0.0; MAX_CHUNK];
        while frames > 0 {
            let len = frames.min(MAX_CHUNK as u64);
            // The channels that aren't given are recorded as silence too.
            self.write(&[&SILENCE[..len as usize]]);
            frames -= len;
        }
    }

    /// Clears the recording. Real-time safe.
    pub fn clear(&self) {
        self.recorder.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(start: usize, len: usize, channel: usize) -> Vec<f32> {
        (start..start + len)
            .map(|i| i as f32 * 0.001 + channel as f32)
            .collect()
    }

    #[test]
    fn wraps_around_and_reads_back() {
        let recorder = Arc::new(Recorder::new(1000.0, 2, 10_000, 0));
        let mut writer = RecorderWriter::new(recorder.clone());
        let mut written = 0;
        // Write well past one full lap in odd block sizes.
        for block in [700usize, 1, 4096, 5000, 333].iter().cycle().take(40) {
            writer.write(&[ramp(written, *block, 0), ramp(written, *block, 1)]);
            written += block;
        }
        assert_eq!(recorder.committed(), written as u64);

        let start = written as u64 - 9_000;
        let mut out = vec![Vec::new(), Vec::new()];
        recorder.append_frames(start, written as u64, (0, written as u64), &mut out);
        assert_eq!(out[0], ramp(start as usize, 9_000, 0));
        assert_eq!(out[1], ramp(start as usize, 9_000, 1));
    }

    #[test]
    fn cleared_and_unrecorded_frames_read_as_silence() {
        let recorder = Arc::new(Recorder::new(1000.0, 1, 10_000, 0));
        let mut writer = RecorderWriter::new(recorder.clone());
        writer.write(&[vec![0.5f32; 100]]);
        writer.clear();
        writer.write(&[vec![0.25f32; 100]]);

        let valid = (recorder.valid_from(), recorder.committed());
        assert_eq!(valid, (100, 200));
        let mut out = vec![Vec::new()];
        recorder.append_frames(50, 250, valid, &mut out);
        assert_eq!(out[0].len(), 200);
        assert!(out[0][..50].iter().all(|&s| s == 0.0));
        assert!(out[0][50..150].iter().all(|&s| s == 0.25));
        assert!(out[0][150..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn ranges_entirely_outside_the_valid_range_read_as_silence() {
        let recorder = Arc::new(Recorder::new(1000.0, 1, 10_000, 0));
        let mut writer = RecorderWriter::new(recorder.clone());
        writer.write(&[vec![0.5f32; 300]]);

        // Before, touching, inside, around and after the valid range, and with nothing valid.
        let valid = (100, 200);
        for (start, end) in [(0, 50), (0, 100), (50, 150), (120, 180), (50, 250), (150, 250), (200, 250), (220, 250)] {
            for valid in [valid, (300, 300)] {
                let mut out = vec![vec![1.0]];
                recorder.append_frames(start, end, valid, &mut out);
                let expected: Vec<f32> = std::iter::once(1.0)
                    .chain((start..end).map(|p| if (valid.0..valid.1).contains(&p) { 0.5 } else { 0.0 }))
                    .collect();
                assert_eq!(out[0], expected, "{start}..{end} of {valid:?}");
            }
        }
    }

    #[test]
    fn summaries_respect_the_valid_range() {
        let recorder = Arc::new(Recorder::new(1000.0, 1, 100_000, 0));
        let mut writer = RecorderWriter::new(recorder.clone());
        let mut signal = vec![0.1f32; 10_000];
        signal[1_000] = 0.9; // Before the valid range.
        signal[5_000] = -0.7;
        writer.write(&[signal]);

        let valid = (1_001, recorder.committed());
        for level in [None, Some(0), Some(2)] {
            let bucket = recorder.summarize(level, 0, 10_000, valid);
            assert_eq!(bucket, Bucket { min: -0.7, max: 0.1 }, "level {level:?}");
        }
    }

    /// Runs the audio thread's side under the guard nih-plug wraps `process()` in. In debug builds
    /// any allocation in there aborts the test binary.
    #[test]
    fn writing_and_clearing_do_not_allocate() {
        let recorder = Arc::new(Recorder::new(48_000.0, 2, 48_000, 4_800));
        let mut writer = RecorderWriter::new(recorder.clone());
        // Longer than one internal chunk, and written often enough to wrap the ring repeatedly.
        let mut block = vec![vec![0.25f32; 10_000]; 2];
        let slices: Vec<&mut [f32]> = block.iter_mut().map(|channel| channel.as_mut_slice()).collect();
        assert_no_alloc::assert_no_alloc(|| {
            for _ in 0..20 {
                writer.write(&slices);
            }
            writer.clear();
            writer.write(&slices);
            writer.write_silence(5_000);
        });
        assert_eq!(recorder.committed(), 21 * 10_000 + 5_000);
        assert_eq!(recorder.valid_from(), 20 * 10_000);
    }
}
