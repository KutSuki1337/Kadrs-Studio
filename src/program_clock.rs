//! Canonical clock for zero-origin, baked integer-CFR Program pictures.
//! Milliseconds are an editor/UI coordinate, not a decoded frame identity.

use anyhow::{ensure, Result};

const MS_PER_SECOND: u128 = 1000;
const MAX_PROGRAM_FPS: u32 = 240;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgramClock {
    fps: u32,
    frames: u64,
}

impl ProgramClock {
    /// Build a clock from verified Program video metadata. `frames` is the
    /// exact count of presentable video frames, not an audio/container
    /// duration or the final ordinal.
    pub fn new(fps: u32, frames: u64) -> Result<Self> {
        ensure!(
            (1..=MAX_PROGRAM_FPS).contains(&fps),
            "Program clock FPS must be in 1..={MAX_PROGRAM_FPS}"
        );
        ensure!(frames != 0, "Program clock needs at least one video frame");
        Ok(Self { fps, frames })
    }

    pub const fn fps(self) -> u32 {
        self.fps
    }

    pub const fn frames(self) -> u64 {
        self.frames
    }

    pub const fn last(self) -> u64 {
        self.frames - 1
    }

    /// Nearest zero-based visible ordinal, with equal distances going to
    /// the later frame. The raw editor time itself is not changed.
    pub fn frame_at_ms(self, ms: u64) -> u64 {
        let rounded = (u128::from(ms) * u128::from(self.fps) + MS_PER_SECOND / 2) / MS_PER_SECOND;
        rounded.min(u128::from(self.last())) as u64
    }

    /// Nearest whole millisecond representing this (clamped) ordinal.
    /// This is not the video's duration. Hypothetical clocks whose last
    /// frame is beyond the `u64` millisecond domain saturate at its limit.
    pub fn ms_for_frame(self, frame: u64) -> u64 {
        let fps = u128::from(self.fps);
        let visible = u128::from(frame.min(self.last()));
        let rounded = (visible * MS_PER_SECOND + fps / 2) / fps;
        rounded.min(u128::from(u64::MAX)) as u64
    }

    /// Move by exact ordinals from the visible clamped start. No
    /// representative millisecond is involved in stepping.
    pub fn step(self, frame: u64, delta: i64) -> u64 {
        frame
            .min(self.last())
            .saturating_add_signed(delta)
            .min(self.last())
    }

    /// Exact whole-second seek time and ordinal within that second.
    /// Unlike UI navigation, a decoder request outside the proved
    /// half-open range is invalid rather than clamped.
    pub fn whole_second_offset(self, frame: u64) -> Option<(u64, u64)> {
        if frame >= self.frames {
            return None;
        }
        let fps = u64::from(self.fps);
        Some((frame / fps, frame % fps))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATES: [u32; 7] = [1, 24, 29, 30, 60, 120, 240];

    #[test]
    fn constructor_and_single_frame_have_no_phantom_end_ordinal() {
        for fps in [0, 241, u32::MAX] {
            assert!(ProgramClock::new(fps, 1).is_err());
        }
        assert!(ProgramClock::new(60, 0).is_err());
        for fps in RATES {
            let one = ProgramClock::new(fps, 1).unwrap();
            assert_eq!(one.fps(), fps);
            assert_eq!(one.frames(), 1);
            assert_eq!(one.last(), 0);
            for ms in [0, 1, 999, 1000, u64::MAX] {
                assert_eq!(one.frame_at_ms(ms), 0);
                assert_eq!(one.ms_for_frame(ms), 0);
            }
            assert_eq!(one.step(u64::MAX, i64::MIN), 0);
            assert_eq!(one.step(u64::MAX, i64::MAX), 0);
            assert_eq!(one.whole_second_offset(0), Some((0, 0)));
            assert_eq!(one.whole_second_offset(1), None);
        }
    }

    #[test]
    fn nearest_visible_frame_uses_exact_distance_and_later_ties() {
        for fps in RATES {
            let clock = ProgramClock::new(fps, 97).unwrap();
            for ms in 0..=5100 {
                // Exhaustive test oracle: compare distances of actual frame
                // times with a common denominator; late ties win.
                let at = ms * u64::from(fps);
                let mut best = 0;
                let mut best_dist = u64::MAX;
                for i in 0..clock.frames() {
                    let dist = at.abs_diff(i * 1000);
                    if dist <= best_dist {
                        best = i;
                        best_dist = dist;
                    }
                }
                assert_eq!(clock.frame_at_ms(ms), best, "{fps} fps at {ms}ms");
            }
        }
        let odd = ProgramClock::new(29, 87).unwrap();
        assert_eq!(odd.frame_at_ms(499), 14);
        assert_eq!(odd.frame_at_ms(500), 15);
        assert_eq!(odd.frame_at_ms(501), 15);
        let even = ProgramClock::new(60, 180).unwrap();
        assert_eq!(even.frame_at_ms(24), 1);
        assert_eq!(even.frame_at_ms(25), 2);
        assert_eq!(even.frame_at_ms(26), 2);
    }

    #[test]
    fn frame_step_and_representative_ms_round_trip_without_accumulated_drift() {
        for fps in RATES {
            let clock = ProgramClock::new(fps, 3 * u64::from(fps) + 7).unwrap();
            let mut shown = 0;
            let mut preceding_ms = None;
            for expected in 0..clock.frames() {
                let ms = clock.ms_for_frame(shown);
                if let Some(previous) = preceding_ms {
                    assert!(ms > previous);
                }
                assert_eq!(shown, expected);
                assert_eq!(clock.frame_at_ms(ms), shown, "{fps} fps frame {shown}");
                // Confirm the representative is the nearest integer ms,
                // using exact distances without assuming the implementation.
                let center = expected * 1000;
                let left_distance = center.abs_diff(ms.saturating_sub(1) * u64::from(fps));
                let dist = center.abs_diff(ms * u64::from(fps));
                let right_distance = center.abs_diff((ms + 1) * u64::from(fps));
                assert!(dist <= left_distance && dist < right_distance);
                preceding_ms = Some(ms);
                shown = clock.step(shown, 1);
            }
            assert_eq!(shown, clock.last());
            assert_eq!(clock.ms_for_frame(u64::MAX), clock.ms_for_frame(shown));
            let exact_duration_floor_ms = clock.frames() * 1000 / u64::from(fps);
            assert!(clock.ms_for_frame(shown) < exact_duration_floor_ms);
            assert_eq!(clock.frame_at_ms(exact_duration_floor_ms), clock.last());
            for expected in (0..clock.frames()).rev() {
                assert_eq!(shown, expected);
                assert_eq!(clock.frame_at_ms(clock.ms_for_frame(shown)), shown);
                shown = clock.step(shown, -1);
            }
            assert_eq!(shown, 0);
        }
        // 3 / 240 seconds is exactly 12.5ms; nearest whole ms ties upward.
        assert_eq!(ProgramClock::new(240, 240).unwrap().ms_for_frame(3), 13);
    }

    #[test]
    fn exact_seek_split_crosses_second_boundaries_without_a_new_frame_grid() {
        for fps in RATES {
            let clock = ProgramClock::new(fps, 2 * u64::from(fps) + 1).unwrap();
            let fps = u64::from(fps);
            assert_eq!(clock.whole_second_offset(fps - 1), Some((0, fps - 1)));
            assert_eq!(clock.whole_second_offset(fps), Some((1, 0)));
            assert_eq!(clock.whole_second_offset(clock.last()), Some((2, 0)));
            for i in 0..clock.frames() {
                let (seconds, offset) = clock.whole_second_offset(i).unwrap();
                assert!(offset < fps);
                assert_eq!(seconds * fps + offset, i);
            }
            assert_eq!(clock.whole_second_offset(clock.frames()), None);
            assert_eq!(clock.whole_second_offset(u64::MAX), None);
        }
    }

    #[test]
    fn widened_calculation_handles_u64_limits_and_signed_step_edges() {
        let clock = ProgramClock::new(240, u64::MAX).unwrap();
        let max_ms = u64::MAX;
        // Split once at the whole second rather than multiplying the raw ms
        // by FPS, to independently check the extreme widened calculation.
        let seconds = max_ms / 1000;
        let subsecond = max_ms % 1000;
        let expected = 240 * seconds + (240 * subsecond + 500) / 1000;
        assert_eq!(clock.frame_at_ms(max_ms), expected);
        assert_eq!(clock.ms_for_frame(clock.last()), u64::MAX);
        assert_eq!(clock.ms_for_frame(u64::MAX), u64::MAX);
        assert_eq!(
            clock.whole_second_offset(clock.last()),
            Some((clock.last() / 240, clock.last() % 240))
        );
        assert_eq!(clock.whole_second_offset(u64::MAX), None);
        assert_eq!(clock.step(0, i64::MIN), 0);
        assert_eq!(clock.step(u64::MAX, -1), u64::MAX - 2);
        assert_eq!(clock.step(u64::MAX, i64::MIN), u64::MAX - 1 - (1_u64 << 63));
        assert_eq!(clock.step(u64::MAX - 37, i64::MAX), clock.last());
        assert_eq!(clock.step(0, i64::MAX), i64::MAX as u64);
    }
}
