//! Finding out how late the audio arrives compared to the song position the host reports.
//!
//! Hosts delay tracks to make up for the latency of plugins, but Live reports the song position
//! without that delay, and VST3 has no way to ask for it. On the main track of a set with a few
//! mastering plugins that easily adds up to 60 ms. So the delay is measured: hits in the recording
//! are compared with the beat grid, and the delay that puts most of them on beats (and then on
//! eighths and sixteenths) wins. It's only trusted if it clearly beats the alternatives and
//! several measurements in a row agree.

use std::collections::VecDeque;

use crate::recorder::Recorder;

/// How finely the audio is looked at.
const HOP_SECONDS: f64 = 0.000_75;
/// How much of the latest audio is compared with the grid.
const WINDOW_SECONDS: f64 = 16.0;
/// The least audio needed for a measurement.
const MIN_SECONDS: f64 = 2.5;
/// How much new audio there has to be between measurements.
const INTERVAL_SECONDS: f64 = 0.5;
/// The longest delay looked for.
const MAX_DELAY_SECONDS: f64 = 0.35;
/// How many measurements in a row have to agree, and how closely.
const AGREEING: u32 = 3;
const AGREEMENT_SECONDS: f64 = 0.003;
/// How far from a grid line a hit still counts as being on it (one standard deviation).
const TIGHTNESS_SECONDS: f64 = 0.003;
const MIN_HITS: usize = 6;
/// The level has to jump this much for a hit, in dB. Bigger jumps count for more, up to a limit.
const MIN_JUMP: f32 = 4.0;
const MAX_JUMP: f32 = 15.0;

/// The beat grid as the host reports it, in frames of the recording.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Beats {
    pub origin: f64,
    pub beat: f64,
}

/// Measures the delay from the recording as it grows. Runs on the GUI thread.
#[derive(Default)]
pub(crate) struct GridSync {
    recorder_id: usize,
    run_start: u64,
    hop: u64,
    /// Energy of the signal and of its slope (which brings out the highs), per hop.
    energy: VecDeque<[f32; 2]>,
    /// The hop after the last one in `energy`.
    next_hop: u64,
    measured_at: u64,
    /// The last measurement in frames, and how many in a row agreed with it.
    candidate: Option<(f64, u32)>,
    scratch: Vec<Vec<f32>>,
}

impl GridSync {
    /// Takes in what was recorded since the last call. `run_start` is where the current stretch of
    /// steady playback began. Returns the delay in frames whenever a new measurement confirms it.
    pub fn update(&mut self, recorder: &Recorder, run_start: u64, beats: Beats) -> Option<f64> {
        let sample_rate = recorder.sample_rate() as f64;
        let committed = recorder.committed();
        let run_start = run_start.max(recorder.valid_from());
        let recorder_id = recorder as *const Recorder as usize;
        if run_start != self.run_start || recorder_id != self.recorder_id {
            *self = Self {
                recorder_id,
                run_start,
                hop: ((sample_rate * HOP_SECONDS).round() as u64).max(1),
                next_hop: 0,
                scratch: vec![Vec::new(); recorder.num_channels()],
                ..Self::default()
            };
        }
        if run_start >= committed || !(beats.beat.is_finite() && beats.beat >= 1.0 && beats.origin.is_finite()) {
            return None;
        }

        let window = (WINDOW_SECONDS * sample_rate) as u64;
        let oldest = run_start.max(committed.saturating_sub(window)).div_ceil(self.hop);
        if self.next_hop < oldest {
            // Just started, or the editor was closed for a while.
            self.energy.clear();
            self.next_hop = oldest;
            self.measured_at = run_start;
        }
        self.read(recorder, committed / self.hop);
        let excess = self.energy.len().saturating_sub((window / self.hop) as usize);
        self.energy.drain(..excess);

        let enough = self.energy.len() as f64 * self.hop as f64 >= MIN_SECONDS * sample_rate;
        if !enough || ((committed - self.measured_at) as f64) < INTERVAL_SECONDS * sample_rate {
            return None;
        }
        self.measured_at = committed;
        let first = (self.next_hop - self.energy.len() as u64) as f64 * self.hop as f64;
        let hits = find_hits(self.energy.make_contiguous(), first, self.hop as f64);
        let Some(delay) = measure(&hits, beats, sample_rate) else {
            self.candidate = None;
            return None;
        };
        let agreeing = match self.candidate {
            Some((last, count)) if (last - delay).abs() <= AGREEMENT_SECONDS * sample_rate => count + 1,
            _ => 1,
        };
        self.candidate = Some((delay, agreeing));
        (agreeing >= AGREEING).then_some(delay)
    }

    /// Works out the energy of the hops up to `end`.
    fn read(&mut self, recorder: &Recorder, end: u64) {
        if self.next_hop >= end {
            return;
        }
        // One frame more, for the slope at the start.
        let lead = u64::from(self.next_hop > 0);
        for channel in &mut self.scratch {
            channel.clear();
            channel.extend((lead == 0).then_some(0.0));
        }
        let valid = (recorder.valid_from(), recorder.committed());
        recorder.append_frames(self.next_hop * self.hop - lead, end * self.hop, valid, &mut self.scratch);
        let hop = self.hop as usize;
        for index in 0..(end - self.next_hop) as usize {
            let mut energy = [0.0f32; 2];
            for channel in &self.scratch {
                for pair in channel[index * hop..(index + 1) * hop + 1].windows(2) {
                    let slope = pair[1] - pair[0];
                    energy[0] += pair[1] * pair[1];
                    energy[1] += slope * slope;
                }
            }
            // A stray NaN mustn't spoil the whole window.
            let scale = 1.0 / (hop * self.scratch.len()) as f32;
            self.energy.push_back(energy.map(|e| if e.is_finite() { e * scale } else { 0.0 }));
        }
        self.next_hop = end;
    }
}

/// Where the level jumps up (in frames), and how strongly. `first` is the position of the first
/// hop.
fn find_hits(energy: &[[f32; 2]], first: f64, hop: f64) -> Vec<(f64, f32)> {
    const BEFORE: usize = 14;
    const AFTER: usize = 6;
    const APART: usize = 40;
    let mut hits = Vec::new();
    for band in 0..2 {
        let loudest = energy.iter().map(|e| e[band]).fold(0.0, f32::max);
        if loudest < 1e-8 {
            continue;
        }
        // Anything 30 dB below the loudest moment counts as silence.
        let levels: Vec<f32> = energy.iter().map(|e| 10.0 * (e[band] + loudest * 1e-3).log10()).collect();
        let mean = |range: &[f32]| range.iter().sum::<f32>() / range.len() as f32;
        let jumps: Vec<f32> = (0..levels.len())
            .map(|i| {
                if i < BEFORE || i + AFTER > levels.len() {
                    0.0
                } else {
                    mean(&levels[i..i + AFTER]) - mean(&levels[i - BEFORE..i])
                }
            })
            .collect();
        for (i, &jump) in jumps.iter().enumerate().filter(|(_, jump)| **jump >= MIN_JUMP) {
            let around = &jumps[i.saturating_sub(APART)..(i + APART).min(jumps.len())];
            if around.iter().all(|&other| other <= jump) {
                hits.push((first + i as f64 * hop, jump.min(MAX_JUMP)));
            }
        }
    }
    hits
}

/// The delay in frames that lines the hits up with the grid best, if one stands out.
fn measure(hits: &[(f64, f32)], beats: Beats, sample_rate: f64) -> Option<f64> {
    if hits.len() < MIN_HITS {
        return None;
    }
    let step = beats.beat / 4.0;
    let tightness = TIGHTNESS_SECONDS * sample_rate;
    // How far a hit is from the nearest sixteenth, and how much that sixteenth counts.
    let nearest = |position: f64, delay: f64| {
        let steps = (position - beats.origin - delay) / step;
        let line = steps.round();
        let weight = match (line as i64).rem_euclid(4) {
            0 => 1.0,
            2 => 0.7,
            _ => 0.4,
        };
        ((steps - line) * step, weight)
    };
    let total: f64 = hits.iter().map(|hit| hit.1 as f64).sum();
    let fit = |delay: f64| {
        let sum: f64 = hits
            .iter()
            .map(|&(position, strength)| {
                let (distance, weight) = nearest(position, delay);
                strength as f64 * weight * (-0.5 * (distance / tightness).powi(2)).exp()
            })
            .sum();
        sum / total
    };

    let resolution = sample_rate * 0.001;
    let longest = (MAX_DELAY_SECONDS * sample_rate).min(beats.beat * 0.95);
    let mut fits: Vec<(f64, f64)> = (-2..=(longest / resolution) as i64)
        .map(|i| i as f64 * resolution)
        .map(|delay| (delay, fit(delay)))
        .collect();
    // Repeating patterns fit in several places. Shorter delays are likelier.
    let (delay, best) = fits
        .iter()
        .copied()
        .max_by(|a, b| {
            let likely = |(delay, fit): (f64, f64)| fit * (1.0 - 0.6 * delay.max(0.0) / sample_rate);
            likely(*a).total_cmp(&likely(*b))
        })?;
    let middle = fits.len() / 2;
    let typical = fits.select_nth_unstable_by(middle, |a, b| a.1.total_cmp(&b.1)).1.1;
    if best < 0.25 || best < typical * 2.5 {
        return None;
    }

    // Finer than the search: the median of the hits that fit.
    let mut distances: Vec<f64> = hits
        .iter()
        .map(|&(position, _)| nearest(position, delay).0)
        .filter(|distance| distance.abs() <= 2.0 * tightness)
        .collect();
    if distances.is_empty() {
        return None;
    }
    let middle = distances.len() / 2;
    let correction = *distances.select_nth_unstable_by(middle, f64::total_cmp).1;
    Some((delay + correction).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::RecorderWriter;
    use std::sync::Arc;

    /// Plays `audio` into a recorder like a host would, and returns the last delay reported, in ms.
    fn detect(sample_rate: f32, audio: &[Vec<f32>], beats: Beats) -> Option<f64> {
        let recorder = Arc::new(Recorder::new(sample_rate, 2, 30 * sample_rate as u64, 0));
        let mut writer = RecorderWriter::new(recorder.clone());
        let mut sync = GridSync::default();
        let mut delay = None;
        for start in (0..audio[0].len()).step_by(735) {
            let end = (start + 735).min(audio[0].len());
            writer.write(&[&audio[0][start..end], &audio[1][start..end]]);
            delay = sync.update(&recorder, 0, beats).or(delay);
        }
        delay.map(|frames| frames / sample_rate as f64 * 1000.0)
    }

    fn noise() -> impl FnMut() -> f32 {
        let mut seed = 0x9e37_79b9_u32;
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32 * 2.0 - 1.0
        }
    }

    /// Kicks on the beat, noisy snares on two and four, hats on the eighths, over a pad.
    fn drums(bpm: f64, delay_ms: f64, seconds: f64) -> (Vec<Vec<f32>>, Beats) {
        let sr = 48_000.0;
        let beat = 60.0 / bpm;
        let mut noise = noise();
        let mono: Vec<f32> = (0..(seconds * sr) as usize)
            .map(|frame| {
                let t = frame as f64 / sr - delay_ms / 1000.0;
                let pad = 0.08 * (t * 220.0 * std::f64::consts::TAU).sin();
                if t < 0.0 {
                    return 0.0;
                }
                let since = |every: f64, from: f64| (t - from).rem_euclid(every);
                let kick = since(beat, 0.0);
                let snare = since(beat * 2.0, beat);
                let hat = since(beat / 2.0, 0.0);
                let n = noise() as f64;
                (pad + 0.8 * (-kick / 0.08).exp() * (kick * 60.0 * std::f64::consts::TAU).cos()
                    + 0.5 * (-snare / 0.05).exp() * n
                    + 0.15 * (-hat / 0.02).exp() * n) as f32
            })
            .collect();
        (vec![mono.clone(), mono], Beats { origin: 0.0, beat: beat * sr })
    }

    #[test]
    fn measures_the_delay_of_a_drum_loop() {
        for bpm in [90.0, 120.0, 174.0, 190.0] {
            for delay in [0.0, 12.0, 64.5, 110.0] {
                let (audio, beats) = drums(bpm, delay, 10.0);
                let found = detect(48_000.0, &audio, beats).unwrap_or(f64::NAN);
                assert!((found - delay).abs() < 2.0, "{bpm} BPM, {delay} ms: found {found}");
            }
        }
    }

    #[test]
    fn leaves_audio_without_a_beat_alone() {
        let mut noise = noise();
        let hiss: Vec<f32> = (0..10 * 48_000).map(|_| 0.2 * noise()).collect();
        // Hits at random times.
        let mut loose = vec![0.0f32; 20 * 48_000];
        let mut at = 0;
        while at + 8_000 < loose.len() {
            for i in 0..4_000 {
                loose[at + i] = noise() * (-(i as f32) / 900.0).exp();
            }
            at += 8_000 + ((noise() + 1.0) * 9_000.0) as usize;
        }
        let beats = Beats { origin: 0.0, beat: 24_000.0 };
        for mono in [vec![0.0; 480_000], hiss, loose] {
            assert_eq!(detect(48_000.0, &[mono.clone(), mono], beats), None);
        }
    }

    /// Real material: `SYNC_CLIPS` lists `path|bpm|beats from a beat to the clip's start`, one per
    /// line.
    #[test]
    #[ignore = "needs clips saved by the plugin"]
    fn real_clips() {
        for line in std::env::var("SYNC_CLIPS").unwrap().lines() {
            let parts: Vec<&str> = line.split('|').collect();
            let bytes = std::fs::read(parts[0]).unwrap();
            let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as f32;
            let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
            let samples: Vec<f32> = bytes[data..].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let beat = rate as f64 * 60.0 / parts[1].parse::<f64>().unwrap();
            let beats = Beats { origin: -parts[2].parse::<f64>().unwrap() * beat, beat };
            let channels = [0, 1].map(|c| samples.iter().skip(c).step_by(2).copied().collect::<Vec<f32>>());
            // One measurement: the clips are too short for several to agree.
            let recorder = Arc::new(Recorder::new(rate, 2, channels[0].len() as u64, 0));
            RecorderWriter::new(recorder.clone()).write(&channels);
            let mut sync = GridSync { hop: 33, scratch: vec![Vec::new(); 2], ..Default::default() };
            sync.read(&recorder, recorder.committed() / 33);
            let hits = find_hits(sync.energy.make_contiguous(), 0.0, 33.0);
            let found = measure(&hits, beats, rate as f64).map(|frames| frames / rate as f64 * 1000.0);
            eprintln!("REAL {} hits, delay {found:?} ms  {}", hits.len(), parts[0].rsplit('/').next().unwrap());
        }
    }
}
