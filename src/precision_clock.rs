//! Exact intersection of the project frame grid and whole milliseconds.
//! The existing project file stores milliseconds; a frame is available for
//! an edit only when both clocks name precisely the same boundary.

use crate::foundation::clock::FrameRate;
use anyhow::{ensure, Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    rate: FrameRate,
    step_frames: u64,
    step_ms: u64,
}

/// Compute the smallest positive common frame/ms boundary. For example,
/// 24/60/120 fps use a three-frame step; 30000/1001 fps uses thirty frames.
pub fn grid(rate: FrameRate) -> Result<Grid> {
    let frames = u128::from(rate.numerator());
    let milliseconds = 1_000 * u128::from(rate.denominator());
    let mut a = frames;
    let mut b = milliseconds;
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Ok(Grid {
        rate,
        step_frames: u64::try_from(frames / a).context("Exact clock frame step overflow")?,
        step_ms: u64::try_from(milliseconds / a)
            .context("Exact clock millisecond step overflow")?,
    })
}

impl Grid {
    pub const fn rate(self) -> FrameRate {
        self.rate
    }

    /// The minimum positive increment that remains exactly representable in
    /// the editor's millisecond storage, not a suggestion to round to it.
    pub const fn step_frames(self) -> u64 {
        self.step_frames
    }

    pub fn ms_to_frames(self, ms: u64) -> Result<u64> {
        ensure!(
            ms % self.step_ms == 0,
            "{ms} ms is not exactly on this frame grid (requires {} ms steps)",
            self.step_ms
        );
        let frames = u128::from(ms / self.step_ms) * u128::from(self.step_frames);
        u64::try_from(frames).context("Exact millisecond-to-frame conversion overflow")
    }

    pub fn frames_to_ms(self, frame: u64) -> Result<u64> {
        ensure!(
            frame % self.step_frames == 0,
            "Frame {frame} is not exactly a whole millisecond (requires {} frame steps)",
            self.step_frames
        );
        let ms = u128::from(frame / self.step_frames) * u128::from(self.step_ms);
        u64::try_from(ms).context("Exact frame-to-millisecond conversion overflow")
    }

    pub fn frames_delta_to_ms(self, delta: i64) -> Result<i64> {
        let abs_ms = i128::from(self.frames_to_ms(delta.unsigned_abs())?);
        i64::try_from(if delta < 0 { -abs_ms } else { abs_ms })
            .context("Exact signed frame-delta conversion overflow")
    }
}
