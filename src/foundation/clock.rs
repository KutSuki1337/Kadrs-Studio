//! Exact time coordinates for foundation modules. A time axis is explicit at every conversion.
use std::{error::Error, fmt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockError {
    ZeroClockComponent,
    Overflow,
}
impl fmt::Display for ClockError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::ZeroClockComponent => "clock components must be nonzero",
            Self::Overflow => "clock conversion exceeds the output range",
        })
    }
}
impl Error for ClockError {}

/// Whole project-frame index; frame n owns [n, n+1) on its frame axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameIndex(u64);
impl FrameIndex {
    pub const fn new(frame: u64) -> Self {
        Self(frame)
    }
    pub const fn get(self) -> u64 {
        self.0
    }
}

fn reduced(mut a: u32, mut b: u32) -> Result<(u32, u32), ClockError> {
    if a == 0 || b == 0 {
        return Err(ClockError::ZeroClockComponent);
    }
    let raw = (a, b);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Ok((raw.0 / a, raw.1 / a))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameRate(u32, u32);
impl FrameRate {
    pub fn new(numerator: u32, denominator: u32) -> Result<Self, ClockError> {
        let (num, den) = reduced(numerator, denominator)?;
        Ok(Self(num, den))
    }
    pub const fn numerator(self) -> u32 {
        self.0
    }
    pub const fn denominator(self) -> u32 {
        self.1
    }
    pub fn first_audio_sample(
        self,
        frame: FrameIndex,
        sample_rate: u32,
    ) -> Result<u64, ClockError> {
        if sample_rate == 0 {
            return Err(ClockError::ZeroClockComponent);
        }
        let numerator = u128::from(frame.0) * u128::from(sample_rate) * u128::from(self.1);
        let sample = numerator.div_ceil(u128::from(self.0));
        u64::try_from(sample).map_err(|_| ClockError::Overflow)
    }
    pub fn frame_at_audio_sample(
        self,
        sample: u64,
        sample_rate: u32,
    ) -> Result<FrameIndex, ClockError> {
        self.phase_at_audio_sample(sample, sample_rate)
            .map(FramePhase::frame)
    }
    pub fn phase_at_audio_sample(
        self,
        sample: u64,
        sample_rate: u32,
    ) -> Result<FramePhase, ClockError> {
        if sample_rate == 0 {
            return Err(ClockError::ZeroClockComponent);
        }
        let numerator = u128::from(sample) * u128::from(self.0);
        let denominator = u64::from(sample_rate) * u64::from(self.1);
        let divisor = u128::from(denominator);
        let whole = u64::try_from(numerator / divisor).map_err(|_| ClockError::Overflow)?;
        Ok(FramePhase {
            whole: FrameIndex::new(whole),
            numerator: (numerator % divisor) as u64,
            denominator,
        })
    }
}

/// Exact fractional project-frame position at an audio sample start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePhase {
    whole: FrameIndex,
    numerator: u64,
    denominator: u64,
}
impl FramePhase {
    pub const fn frame(self) -> FrameIndex {
        self.whole
    }
    pub const fn fraction_numerator(self) -> u64 {
        self.numerator
    }
    pub const fn fraction_denominator(self) -> u64 {
        self.denominator
    }
}

/// Duration of a single source timestamp tick in seconds, not frames per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeBase(u32, u32);
impl TimeBase {
    pub fn new(numerator: u32, denominator: u32) -> Result<Self, ClockError> {
        let (num, den) = reduced(numerator, denominator)?;
        Ok(Self(num, den))
    }
    pub const fn numerator(self) -> u32 {
        self.0
    }
    pub const fn denominator(self) -> u32 {
        self.1
    }
}

/// Exact signed media presentation timestamp. Clock identity (clip/stream) is caller input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourcePts {
    ticks: i64,
    time_base: TimeBase,
}
impl SourcePts {
    pub const fn new(ticks: i64, time_base: TimeBase) -> Self {
        Self { ticks, time_base }
    }
    pub const fn ticks(self) -> i64 {
        self.ticks
    }
    pub const fn time_base(self) -> TimeBase {
        self.time_base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rational_frame_rate_and_sample_boundary_are_exact() {
        let fps = FrameRate::new(60_000, 2_002).unwrap();
        assert_eq!(fps, FrameRate::new(30_000, 1_001).unwrap());
        for frame in 1..1_002 {
            let frame = FrameIndex::new(frame);
            let audio = fps.first_audio_sample(frame, 48_000).unwrap();
            assert_eq!(fps.frame_at_audio_sample(audio, 48_000).unwrap(), frame);
            assert_eq!(
                fps.frame_at_audio_sample(audio - 1, 48_000).unwrap().get(),
                frame.get() - 1
            );
        }
        let phase = fps.phase_at_audio_sample(1, 48_000).unwrap();
        assert_eq!(phase.frame().get(), 0);
        assert_eq!((phase.numerator, phase.denominator), (30_000, 48_048_000));
        assert_eq!(
            fps.first_audio_sample(FrameIndex::new(1), 48_000).unwrap(),
            1_602
        );
    }

    #[test]
    fn rejects_zero_rates_and_checked_conversions() {
        assert_eq!(FrameRate::new(0, 1), Err(ClockError::ZeroClockComponent));
        assert_eq!(TimeBase::new(1, 0), Err(ClockError::ZeroClockComponent));
        let frame = FrameIndex::new(u64::MAX);
        assert_eq!(
            FrameRate::new(1, u32::MAX)
                .unwrap()
                .first_audio_sample(frame, u32::MAX),
            Err(ClockError::Overflow)
        );
        let fps = FrameRate::new(u32::MAX, 1).unwrap();
        assert_eq!(
            fps.frame_at_audio_sample(u64::MAX, 1),
            Err(ClockError::Overflow)
        );
        assert_eq!(
            fps.phase_at_audio_sample(0, 0),
            Err(ClockError::ZeroClockComponent)
        );
        assert_eq!(
            fps.first_audio_sample(frame, 0),
            Err(ClockError::ZeroClockComponent)
        );
        let base = TimeBase::new(2, 180_000).unwrap();
        assert_eq!(SourcePts::new(-900, base).ticks(), -900);
        assert_eq!(base.denominator(), 90_000);
    }
}
