//! Clip-local V1 playback timing. Project positions are half-open milliseconds.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

pub const MIN_RETIME_SPEED: f32 = 0.25;
pub const MAX_RETIME_SPEED: f32 = 4.0;
pub const MAX_FREEZE_MS: u64 = 60_000;

// Every accepted f32 speed is exactly a multiple of 2^-25. Working with
// integer ratios keeps source clocks and rounding correct even above 2^53 ms.
const SPEED_DENOMINATOR: u128 = 1 << 25;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Retime {
    Forward { speed: f32 },
    Reverse { speed: f32 },
    Freeze { source_ms: u64, duration_ms: u64 },
}

impl Default for Retime {
    fn default() -> Self {
        Self::Forward { speed: 1.0 }
    }
}

impl Retime {
    pub fn is_identity(self) -> bool {
        matches!(self, Self::Forward { speed } if speed == 1.0)
    }

    /// Safe duration for previews of a possibly unfinished edit. Validate
    /// before persisting or exporting; invalid requests are never saved.
    pub fn duration_ms(self, source_duration_ms: u64) -> u64 {
        match self.wide_duration_ms(source_duration_ms) {
            Ok(ms) => u64::try_from(ms).unwrap_or(u64::MAX),
            Err(_) => source_duration_ms,
        }
    }

    pub fn checked_duration_ms(self, source_duration_ms: u64) -> Result<u64> {
        u64::try_from(self.wide_duration_ms(source_duration_ms)?)
            .context("Retimed clip duration exceeds u64 milliseconds")
    }

    pub fn validate(self, in_ms: u64, out_ms: u64) -> Result<()> {
        self.checked_duration_ms(source_duration(in_ms, out_ms)?)?;
        if let Self::Freeze { source_ms, .. } = self {
            ensure!(
                (in_ms..out_ms).contains(&source_ms),
                "Freeze sample {source_ms} ms is outside the clip trim {in_ms}..{out_ms} ms; choose a different sample or clear Freeze before trimming"
            );
        }
        Ok(())
    }

    /// Map an output offset within this clip to an absolute source timestamp.
    /// Source offsets round down. Reverse begins at the last included source
    /// millisecond and Freeze always returns its explicit source sample.
    pub fn source_ms(self, in_ms: u64, out_ms: u64, output_offset_ms: u64) -> Option<u64> {
        let input_ms = source_duration(in_ms, out_ms).ok()?;
        if output_offset_ms >= self.checked_duration_ms(input_ms).ok()? {
            return None;
        }
        match self {
            Self::Forward { speed } | Self::Reverse { speed } => {
                let elapsed =
                    u128::from(output_offset_ms) * speed_units(speed).ok()? / SPEED_DENOMINATOR;
                let displacement = u64::try_from(elapsed.min(u128::from(input_ms - 1))).ok()?;
                if matches!(self, Self::Reverse { .. }) {
                    Some(out_ms - 1 - displacement)
                } else {
                    Some(in_ms + displacement)
                }
            }
            Self::Freeze { source_ms, .. } => {
                (in_ms..out_ms).contains(&source_ms).then_some(source_ms)
            }
        }
    }

    fn wide_duration_ms(self, source_duration_ms: u64) -> Result<u128> {
        ensure!(
            source_duration_ms > 0,
            "Retime needs a nonempty source range"
        );
        match self {
            Self::Forward { speed } | Self::Reverse { speed } => {
                let divisor = speed_units(speed)?;
                let numerator = u128::from(source_duration_ms) * SPEED_DENOMINATOR;
                Ok(((numerator + divisor / 2) / divisor).max(1))
            }
            Self::Freeze { duration_ms, .. } => {
                ensure!(
                    (1..=MAX_FREEZE_MS).contains(&duration_ms),
                    "Freeze duration must be 1–{MAX_FREEZE_MS} ms"
                );
                Ok(u128::from(duration_ms))
            }
        }
    }
}

fn speed_units(speed: f32) -> Result<u128> {
    ensure!(
        (MIN_RETIME_SPEED..=MAX_RETIME_SPEED).contains(&speed),
        "Retime speed must be {MIN_RETIME_SPEED}–{MAX_RETIME_SPEED}×"
    );
    Ok((f64::from(speed) * SPEED_DENOMINATOR as f64) as u128)
}

fn source_duration(in_ms: u64, out_ms: u64) -> Result<u64> {
    out_ms
        .checked_sub(in_ms)
        .filter(|&value| value != 0)
        .context("Retime needs a nonempty source range")
}
