//! Maps the circular recording onto the waveform view.
//!
//! Positions are absolute frame counts (see [`crate::recorder`]). The view shows the last `len`
//! frames laid out by `position mod len`, starting at `anchor`: frame `p` is drawn at the fraction
//! `((p - anchor) mod len) / len` of the width. New audio therefore overwrites old audio in place
//! behind a sweeping write cursor instead of scrolling the view, and panning only moves `anchor`.
//!
//! A position used as a *phase* stands for every frame congruent to it modulo `len`. The one shown
//! on screen is the most recent such frame that has been recorded ([`Timeline::latest`]).
//! Selections are stored as phases too, so they stay put on screen while new audio sweeps through
//! them, and move with the audio when the view is panned.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub start: i64,
    /// Length in frames, between 1 and the timeline length.
    pub len: i64,
}

impl Selection {
    pub fn between(a: i64, b: i64) -> Option<Self> {
        let len = (b - a).abs();
        (len > 0).then(|| Self {
            start: a.min(b),
            len,
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn end(&self) -> i64 {
        self.start + self.len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timeline {
    /// Phase drawn at the left edge.
    pub anchor: i64,
    /// Frames shown across the full width. Always at least 1.
    pub len: i64,
    /// Number of frames recorded so far, i.e. the position the write cursor is about to fill.
    pub write_pos: i64,
}

/// Up to two absolute frame ranges, in display order.
pub(crate) type Ranges = ([(i64, i64); 2], usize);

impl Timeline {
    /// The most recently recorded frame with the same phase as `phase`. Negative if nothing with
    /// that phase has been recorded yet.
    pub fn latest(&self, phase: i64) -> i64 {
        phase + (self.write_pos - 1 - phase).div_euclid(self.len) * self.len
    }

    /// Fraction of the width (0..1) at which `phase` is drawn.
    pub fn fraction_of(&self, phase: i64) -> f64 {
        (phase - self.anchor).rem_euclid(self.len) as f64 / self.len as f64
    }

    /// The phase under a fraction of the width.
    pub fn phase_at(&self, fraction: f64) -> i64 {
        self.anchor + (fraction.clamp(0.0, 1.0) * self.len as f64).round() as i64
    }

    pub fn cursor_fraction(&self) -> f64 {
        self.fraction_of(self.write_pos)
    }

    /// The absolute frames shown for the phases `[start, start + len)`, in display order.
    ///
    /// Usually that's a single range. When the write cursor falls inside, the part before it is
    /// audio from the current pass and the part after it is from the previous pass, so there are
    /// two.
    pub fn ranges(&self, start: i64, len: i64) -> Ranges {
        let len = len.clamp(0, self.len);
        let first = self.latest(start);
        if first + len <= self.write_pos {
            ([(first, first + len), (0, 0)], 1)
        } else {
            (
                [
                    (first, self.write_pos),
                    (self.write_pos - self.len, first + len - self.len),
                ],
                2,
            )
        }
    }

    /// Phase boundaries of column `column` when the width is split into `columns` columns. Never
    /// empty, even when there are more columns than frames.
    pub fn column(&self, column: usize, columns: usize) -> (i64, i64) {
        let columns = columns.max(1) as i128;
        let edge = |c: i128| self.anchor + (c * self.len as i128 / columns) as i64;
        let start = edge(column as i128);
        let end = edge(column as i128 + 1);
        (start, end.max(start + 1))
    }

    /// Re-lays the view out for a new length. The write cursor keeps its place on screen, which
    /// makes a length change look like a zoom around the cursor. The selection keeps covering the
    /// same audio where it can; audio that no longer fits is dropped from it.
    pub fn resize(&mut self, new_len: i64, selection: &mut Option<Selection>) {
        let new_len = new_len.max(1);
        if new_len == self.len {
            return;
        }
        let old = *self;
        self.len = new_len;
        self.anchor = self.write_pos - (old.cursor_fraction() * new_len as f64).round() as i64;

        let Some(sel) = *selection else {
            return;
        };
        let (ranges, count) = old.ranges(sel.start, sel.len);
        *selection = if count == 1 {
            let (first, last) = ranges[0];
            let start = first.max(self.write_pos - new_len);
            Selection::between(start, last.max(start)).map(|s| Selection {
                start: s.start,
                len: s.len.min(new_len),
            })
        } else {
            // The selection spans the write cursor, so it doesn't cover one stretch of audio.
            // Keep its place on screen instead.
            let start = self.anchor + (old.fraction_of(sel.start) * new_len as f64).round() as i64;
            let len = (sel.len as f64 / old.len as f64 * new_len as f64).round() as i64;
            Some(Selection {
                start,
                len: len.clamp(1, new_len),
            })
        };
    }

    /// Moves the left edge of the view to `new_anchor` while the selection keeps its place on
    /// screen.
    pub fn realign(&mut self, new_anchor: i64, selection: &mut Option<Selection>) {
        let shift = new_anchor - self.anchor;
        self.anchor = new_anchor;
        if let Some(sel) = selection {
            sel.start += shift;
        }
    }

    /// Pans the view by `frames`. Positive values move the audio to the right.
    pub fn pan(&mut self, frames: i64) {
        self.anchor -= frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timeline(anchor: i64, len: i64, write_pos: i64) -> Timeline {
        Timeline {
            anchor,
            len,
            write_pos,
        }
    }

    #[test]
    fn latest_instance_is_most_recent_recorded_frame() {
        let t = timeline(0, 100, 250);
        assert_eq!(t.latest(10), 210);
        assert_eq!(t.latest(49), 249);
        assert_eq!(t.latest(50), 150);
        assert_eq!(t.latest(-50), 150);
        // Nothing recorded yet.
        assert!(timeline(0, 100, 0).latest(10) < 0);
    }

    #[test]
    fn cursor_sweeps_instead_of_scrolling() {
        let mut t = timeline(0, 100, 0);
        assert_eq!(t.cursor_fraction(), 0.0);
        t.write_pos = 25;
        assert_eq!(t.cursor_fraction(), 0.25);
        t.write_pos = 125;
        assert_eq!(t.cursor_fraction(), 0.25);
        // Audio recorded at 110 stays where it was drawn when it was recorded.
        assert_eq!(t.fraction_of(110), 0.10);
    }

    #[test]
    fn selection_ranges_split_at_the_cursor() {
        let t = timeline(0, 100, 250);
        // Entirely before the cursor: one stretch from the current pass.
        assert_eq!(t.ranges(10, 20), ([(210, 230), (0, 0)], 1));
        // Entirely after the cursor: one stretch from the previous pass.
        assert_eq!(t.ranges(60, 20), ([(160, 180), (0, 0)], 1));
        // Across the cursor at phase 50: current pass first, then the previous pass.
        assert_eq!(t.ranges(40, 20), ([(240, 250), (150, 160)], 2));
    }

    #[test]
    fn resize_keeps_cursor_and_selected_audio() {
        let mut t = timeline(0, 100, 250);
        let mut selection = Selection::between(10, 30);
        let cursor_x = t.cursor_fraction();

        t.resize(200, &mut selection);
        assert!((t.cursor_fraction() - cursor_x).abs() < 1e-9);
        // Same audio as before (frames 210..230), now drawn closer to the cursor.
        let sel = selection.unwrap();
        assert_eq!(t.ranges(sel.start, sel.len), ([(210, 230), (0, 0)], 1));

        // Growing never drops audio: shrinking back and forth leaves the selection intact.
        t.resize(100, &mut selection);
        let sel = selection.unwrap();
        assert_eq!(t.ranges(sel.start, sel.len), ([(210, 230), (0, 0)], 1));

        // Shrinking past the selection trims the part that no longer fits.
        t.resize(30, &mut selection);
        let sel = selection.unwrap();
        assert_eq!(t.ranges(sel.start, sel.len), ([(220, 230), (0, 0)], 1));

        // And drops it once none of it fits.
        t.resize(10, &mut selection);
        assert_eq!(selection, None);
    }

    #[test]
    fn realign_keeps_selection_on_screen() {
        let mut t = timeline(0, 100, 250);
        let mut selection = Selection::between(10, 30);
        let before = t.fraction_of(selection.unwrap().start);
        t.realign(437, &mut selection);
        assert_eq!(t.fraction_of(selection.unwrap().start), before);
        assert_eq!(t.anchor, 437);
    }

    #[test]
    fn columns_cover_the_view_without_gaps() {
        let t = timeline(7, 1000, 0);
        let mut expected_start = 7;
        for c in 0..300 {
            let (start, end) = t.column(c, 300);
            assert_eq!(start, expected_start);
            assert!(end > start);
            expected_start = end;
        }
        assert_eq!(expected_start, 1007);
    }
}
