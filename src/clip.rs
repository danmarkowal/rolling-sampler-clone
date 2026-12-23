//! Turning a selection into an audio file the DAW can import.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::recorder::Recorder;
use crate::waveform::{envelope_reach, min_max, smooth_envelope};

pub(crate) struct Clip {
    pub sample_rate: f32,
    /// One buffer per channel, all the same length.
    pub channels: Vec<Vec<f32>>,
}

impl Clip {
    /// Copies the given absolute frame ranges out of the recorder, in order. Frames before
    /// `valid_from` or not recorded yet come out silent, matching what the view shows.
    pub fn capture(recorder: &Recorder, ranges: &[(i64, i64)], valid_from: i64) -> Self {
        let total: usize = ranges.iter().map(|(s, e)| (e - s).max(0) as usize).sum();
        let mut channels = vec![Vec::with_capacity(total); recorder.num_channels()];
        let valid = (valid_from.max(0) as u64, recorder.committed());
        for &(start, end) in ranges {
            if end <= start {
                continue;
            }
            // Negative positions are "before the recording started": silence.
            let lead = (0i64.saturating_sub(start)).clamp(0, end - start) as usize;
            for channel in channels.iter_mut() {
                channel.extend(std::iter::repeat_n(0.0, lead));
            }
            let start = start.max(0) as u64;
            let end = end.max(0) as u64;
            recorder.append_frames(start, end, valid, &mut channels);
        }
        Self {
            sample_rate: recorder.sample_rate(),
            channels,
        }
    }

    pub fn frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    pub fn duration_seconds(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }

    fn is_loud(&self, frame: usize, threshold: f32) -> bool {
        self.channels
            .iter()
            .any(|channel| channel[frame].abs() > threshold)
    }

    pub fn is_silent(&self, threshold: f32) -> bool {
        !(0..self.frames()).any(|frame| self.is_loud(frame, threshold))
    }

    /// Cuts leading and trailing frames at or below `threshold`, keeping a little audio either
    /// side so soft attacks and tails aren't clipped. Returns `false` (and empties the clip) when
    /// nothing is louder than the threshold.
    pub fn trim_silence(&mut self, threshold: f32, pre_roll: f32, post_roll: f32) -> bool {
        let frames = self.frames();
        let Some(first) = (0..frames).find(|&f| self.is_loud(f, threshold)) else {
            for channel in &mut self.channels {
                channel.clear();
            }
            return false;
        };
        let last = (0..frames)
            .rev()
            .find(|&f| self.is_loud(f, threshold))
            .unwrap_or(first);

        let pre = (pre_roll * self.sample_rate) as usize;
        let post = (post_roll * self.sample_rate) as usize;
        let start = first.saturating_sub(pre);
        let end = (last + 1 + post).min(frames);
        for channel in &mut self.channels {
            channel.truncate(end);
            channel.drain(..start);
        }
        true
    }

    /// Encodes the clip as a 32-bit float WAV file, which every DAW reads without losing headroom.
    pub fn encode_wav(&self) -> Vec<u8> {
        const FMT_LEN: u32 = 18;
        let channels = self.channels.len().max(1) as u16;
        let frames = self.frames() as u32;
        let block_align = channels as u32 * 4;
        let data_len = frames * block_align;
        let sample_rate = self.sample_rate.round() as u32;
        let riff_len = 4 + (8 + FMT_LEN) + (8 + 4) + (8 + data_len);

        let mut out = Vec::with_capacity(8 + riff_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");

        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&FMT_LEN.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * block_align).to_le_bytes());
        out.extend_from_slice(&(block_align as u16).to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // No extension.

        out.extend_from_slice(b"fact");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&frames.to_le_bytes());

        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames as usize {
            for channel in &self.channels {
                out.extend_from_slice(&channel[frame].to_le_bytes());
            }
        }
        out
    }

    /// Writes the clip into `dir` under a new, timestamped name and returns its path.
    pub fn save(&self, dir: &Path) -> io::Result<PathBuf> {
        fs::create_dir_all(dir)?;
        let stem = format!("Rolling Sampler {}", timestamp());
        let bytes = self.encode_wav();
        for attempt in 1..1000 {
            let name = if attempt == 1 {
                format!("{stem}.wav")
            } else {
                format!("{stem} {attempt}.wav")
            };
            let path = dir.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    file.sync_data()?;
                    return Ok(path);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "ran out of clip file names",
        ))
    }
}

/// A small picture of the clip that follows the mouse while it's being dragged.
pub(crate) struct DragPreview {
    pub width: usize,
    pub height: usize,
    /// Physical pixels per logical point.
    pub scale: f32,
    /// Premultiplied RGBA, row by row from the top.
    pub rgba: Vec<u8>,
}

impl DragPreview {
    /// Draws the clip's waveform on a rounded tile, like a clip in a DAW, smoothed like the
    /// editor's by `smoothing` (0 to 1) and scaled by `gain`.
    pub fn render(clip: &Clip, scale: f32, smoothing: f32, gain: f32, fill: [u8; 4], wave: [u8; 4]) -> Self {
        const WIDTH: f32 = 168.0;
        let scale = scale.clamp(1.0, 4.0);
        let width = (WIDTH * scale).round() as usize;
        let height = (44.0 * scale).round() as usize;
        let radius = 5.0 * scale;
        let padding = 5.0 * scale;
        let mut rgba = vec![0u8; width * height * 4];

        // Waveform envelope, one span per pixel column: smoothed and mirrored like in the editor.
        let frames = clip.frames();
        let half = (height as f32 - 2.0 * padding) / 2.0;
        let center = height as f32 / 2.0;
        let mut levels = vec![0.0f32; width];
        if frames > 0 {
            let peaks: Vec<f32> = (0..width)
                .map(|x| {
                    let start = x * frames / width;
                    let end = ((x + 1) * frames / width).max(start + 1).min(frames);
                    clip.channels
                        .iter()
                        .map(|channel| min_max(&channel[start..end]).peak())
                        .fold(0.0, f32::max)
                })
                .collect();
            let reach = envelope_reach(smoothing, clip.duration_seconds() as f32 / WIDTH) * scale;
            smooth_envelope(&peaks, reach, &mut levels, &mut Vec::new());
        }
        let spans: Vec<(f32, f32)> = levels
            .iter()
            .map(|level| {
                let extent = ((level * gain).min(1.0) * half).max(0.5 * scale);
                (center - extent, center + extent)
            })
            .collect();

        let premultiply = |color: [u8; 4], coverage: f32| -> [f32; 4] {
            let a = color[3] as f32 / 255.0 * coverage;
            [
                color[0] as f32 / 255.0 * a,
                color[1] as f32 / 255.0 * a,
                color[2] as f32 / 255.0 * a,
                a,
            ]
        };

        for y in 0..height {
            for (x, &(top, bottom)) in spans.iter().enumerate().take(width) {
                let coverage = rounded_rect_coverage(x as f32 + 0.5, y as f32 + 0.5, width as f32, height as f32, radius);
                if coverage <= 0.0 {
                    continue;
                }
                let mut pixel = premultiply(fill, coverage);
                let py = y as f32 + 0.5;
                let wave_coverage = ((py - top + 0.5).clamp(0.0, 1.0) * (bottom - py + 0.5).clamp(0.0, 1.0)) * coverage;
                if wave_coverage > 0.0 {
                    let w = premultiply(wave, wave_coverage);
                    for c in 0..4 {
                        pixel[c] = w[c] + pixel[c] * (1.0 - w[3]);
                    }
                }
                let offset = (y * width + x) * 4;
                for c in 0..4 {
                    rgba[offset + c] = (pixel[c] * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }

        Self {
            width,
            height,
            scale,
            rgba,
        }
    }
}

/// Anti-aliased coverage of a pixel centre by a rounded rectangle at the origin.
fn rounded_rect_coverage(x: f32, y: f32, width: f32, height: f32, radius: f32) -> f32 {
    let dx = (radius - x).max(x - (width - radius)).max(0.0);
    let dy = (radius - y).max(y - (height - radius)).max(0.0);
    let distance = (dx * dx + dy * dy).sqrt() - radius;
    (0.5 - distance).clamp(0.0, 1.0)
}

/// Local time as `YYYY-MM-DD HH.MM.SS`, for clip names.
fn timestamp() -> String {
    let (year, month, day, hour, minute, second) = local_time();
    format!("{year:04}-{month:02}-{day:02} {hour:02}.{minute:02}.{second:02}")
}

fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(unix)]
fn local_time() -> (i64, u32, u32, u32, u32, u32) {
    let now = unix_seconds() as libc::time_t;
    // SAFETY: `tm` is plain old data and `localtime_r` only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return utc_time();
    }
    (
        tm.tm_year as i64 + 1900,
        tm.tm_mon as u32 + 1,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

#[cfg(not(unix))]
fn local_time() -> (i64, u32, u32, u32, u32, u32) {
    utc_time()
}

/// UTC civil time, using Howard Hinnant's days-to-civil algorithm.
fn utc_time() -> (i64, u32, u32, u32, u32, u32) {
    let seconds = unix_seconds();
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400) as u32;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, of_day / 3600, of_day / 60 % 60, of_day % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(samples: Vec<f32>) -> Clip {
        Clip {
            sample_rate: 1000.0,
            channels: vec![samples.clone(), samples],
        }
    }

    #[test]
    fn trims_leading_and_trailing_silence() {
        let mut samples = vec![0.0; 100];
        samples[30] = 0.5;
        samples[60] = -0.5;
        let mut clip = clip(samples);
        // 1 ms pre-roll and 10 ms post-roll at 1 kHz: one and ten frames.
        assert!(clip.trim_silence(0.001, 0.001, 0.010));
        assert_eq!(clip.frames(), 60 + 1 + 10 - 29);
        assert_eq!(clip.channels[0][1], 0.5);
    }

    #[test]
    fn silent_clips_are_rejected() {
        let mut clip = clip(vec![0.0005; 100]);
        assert!(clip.is_silent(0.001));
        assert!(!clip.trim_silence(0.001, 0.0, 0.0));
        assert_eq!(clip.frames(), 0);
    }

    #[test]
    fn wav_header_is_well_formed() {
        let clip = clip(vec![0.25, -0.5, 1.0]);
        let bytes = clip.encode_wav();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize, bytes.len() - 8);
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 3); // IEEE float
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 2); // Stereo
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 1000);
        let data = bytes.windows(4).position(|w| w == b"data").unwrap();
        assert_eq!(u32::from_le_bytes(bytes[data + 4..data + 8].try_into().unwrap()), 3 * 2 * 4);
        // Interleaved: L0 R0 L1 R1 ...
        let first = f32::from_le_bytes(bytes[data + 8..data + 12].try_into().unwrap());
        let third = f32::from_le_bytes(bytes[data + 16..data + 20].try_into().unwrap());
        assert_eq!((first, third), (0.25, -0.5));
    }

    #[test]
    fn utc_dates_are_plausible() {
        let (year, month, day, hour, minute, second) = utc_time();
        assert!(year >= 2024);
        assert!((1..=12).contains(&month) && (1..=31).contains(&day));
        assert!(hour < 24 && minute < 60 && second < 60);
    }
}
