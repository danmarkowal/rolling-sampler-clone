use crate::buffer_size::Note;

/// Shortest buffer the user can pick in time mode, in seconds.
pub(crate) const MIN_BUFFER_SECONDS: f32 = 1.0;
/// Longest buffer in any mode, in seconds. This also sizes the recording memory, which is
/// reserved once per sample rate so that resizing never allocates.
pub(crate) const MAX_BUFFER_SECONDS: f32 = 120.0;
/// Shortest buffer a tempo-synced length may resolve to (e.g. a 1/4 note at a very fast tempo).
pub(crate) const MIN_SYNCED_SECONDS: f64 = 0.1;
/// Recording memory kept past [`MAX_BUFFER_SECONDS`]. The GUI only ever reads audio that is at
/// least this old relative to the slot the audio thread overwrites next, so a read can never race
/// with the writer in practice. Reads are still validated afterwards.
pub(crate) const HEADROOM_SECONDS: f32 = 2.0;

/// Used in beats mode when the host does not report a tempo.
pub(crate) const FALLBACK_TEMPO: f64 = 120.0;

/// Values offered in beats mode. Fractions are note lengths (`1/4` is a quarter note), whole
/// numbers are bars in the host's time signature.
pub(crate) const NOTE_VALUES: [Note; 9] = [
    Note(1, 4),
    Note(1, 2),
    Note(1, 1),
    Note(2, 1),
    Note(4, 1),
    Note(8, 1),
    Note(16, 1),
    Note(32, 1),
    Note(64, 1),
];

/// Samples at or below this level count as silence when trimming clips (-60 dBFS).
pub(crate) const SILENCE_THRESHOLD: f32 = 0.001;
/// Audio kept before the first and after the last non-silent sample when trimming.
pub(crate) const TRIM_PRE_ROLL_SECONDS: f32 = 0.001;
pub(crate) const TRIM_POST_ROLL_SECONDS: f32 = 0.010;
