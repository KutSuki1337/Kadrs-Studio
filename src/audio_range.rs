//! Exact frame selection and constant-memory sample levels for the baked
//! Program's decoded 48 kHz stereo. No audio decoding or gain lives here.

use crate::program_clock::ProgramClock;
use anyhow::{bail, ensure, Context, Result};

pub const AUDIO_SAMPLE_RATE: u64 = 48_000;
pub const MAX_RANGE_SAMPLES: u64 = 120 * AUDIO_SAMPLE_RATE;
pub const MAX_SOURCE_END_SAMPLES: u64 = 15 * 60 * AUDIO_SAMPLE_RATE;

/// Half-open programme interval, both as picture ordinals and as integer
/// stereo PCM frame offsets. `end_frame == clock.frames()` is the true EOF,
/// not the ordinal of a picture that can be presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFrameRange {
    start_frame: u64,
    end_frame: u64,
    start_sample: u64,
    end_sample: u64,
}

impl AudioFrameRange {
    pub fn new(clock: ProgramClock, start_frame: u64, end_frame: u64) -> Result<Self> {
        ensure!(
            start_frame < end_frame,
            "Начало диапазона должно быть раньше его конца"
        );
        ensure!(
            end_frame <= clock.frames(),
            "Конец диапазона находится за концом программы"
        );
        let fps = u64::from(clock.fps());
        ensure!(
            AUDIO_SAMPLE_RATE % fps == 0,
            "Для {fps} кадров/с нет точной целочисленной сетки аудио 48 кГц"
        );
        let per_frame = AUDIO_SAMPLE_RATE / fps;
        let sample_at = |frame: u64| {
            frame
                .checked_mul(per_frame)
                .context("Граница диапазона не помещается в отсчёты аудио")
        };
        let start_sample = sample_at(start_frame)?;
        let end_sample = sample_at(end_frame)?;
        ensure!(
            end_sample - start_sample <= MAX_RANGE_SAMPLES,
            "Диапазон уровней не может длиться больше 120 секунд"
        );
        ensure!(
            end_sample <= MAX_SOURCE_END_SAMPLES,
            "Конец диапазона уровней должен быть не позже 15 минут от начала программы"
        );

        Ok(Self {
            start_frame,
            end_frame,
            start_sample,
            end_sample,
        })
    }

    /// Check the exact conversion again against the clock of the current
    /// verified bake. File/revision identity must be checked separately.
    pub fn validate_for(self, clock: ProgramClock) -> Result<()> {
        ensure!(
            Self::new(clock, self.start_frame, self.end_frame)? == self,
            "Диапазон уровней не совпадает с кадровой сеткой текущей программы"
        );
        Ok(())
    }

    pub const fn start_frame(self) -> u64 {
        self.start_frame
    }

    pub const fn end_frame(self) -> u64 {
        self.end_frame
    }

    pub const fn start_sample(self) -> u64 {
        self.start_sample
    }

    pub const fn end_sample(self) -> u64 {
        self.end_sample
    }

    /// Number of stereo frames, also the denominator for each channel's RMS.
    pub const fn sample_count(self) -> u64 {
        self.end_sample - self.start_sample
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelLevels {
    pub sample_peak: f64,
    pub rms: f64,
    /// Count of individual samples whose magnitude is at least 1.0. These
    /// are samples at or above 0 dBFS, not a count of clipping events.
    pub full_scale_or_over: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioLevels {
    pub range: AudioFrameRange,
    /// Independently measured left, then right.
    pub channels: [ChannelLevels; 2],
}

/// Convert a finite positive linear amplitude to sample dBFS. Exact silence
/// has no finite logarithm; the caller can display it as −∞.
pub fn dbfs(amplitude: f64) -> Option<f64> {
    (amplitude.is_finite() && amplitude > 0.0).then(|| 20.0 * amplitude.log10())
}

#[derive(Default)]
struct ChannelAccumulator {
    peak: f64,
    energy: f64,
    correction: f64,
    full_scale_or_over: u64,
}

impl ChannelAccumulator {
    fn push(&mut self, magnitude: f64) {
        self.peak = self.peak.max(magnitude);
        self.full_scale_or_over += u64::from(magnitude >= 1.0);
        // Positive terms, accumulated in f64 with Neumaier compensation:
        // a quiet tail remains counted after a much louder sample. With
        // <=5,760,000 f32 magnitudes the squared sum fits comfortably in f64.
        let square = magnitude * magnitude;
        let next = self.energy + square;
        self.correction += if self.energy >= square {
            (self.energy - next) + square
        } else {
            (square - next) + self.energy
        };
        self.energy = next;
    }

    fn finish(self, samples: u64) -> ChannelLevels {
        ChannelLevels {
            sample_peak: self.peak,
            rms: ((self.energy + self.correction) / samples as f64).sqrt(),
            full_scale_or_over: self.full_scale_or_over,
        }
    }
}

#[derive(Clone, Copy)]
enum InputError {
    NonFinite,
    Overrun,
}

impl InputError {
    fn message(self) -> &'static str {
        match self {
            Self::NonFinite => "В диапазоне получен неконечный отсчёт PCM",
            Self::Overrun => "Декодер вернул больше стереокадров PCM, чем запрошено",
        }
    }
}

/// A strict streaming reducer. Each call consumes one stereo sample frame.
/// The first malformed input poisons the measurement; even if a caller
/// ignores a push error, finish() will never return a partial result.
pub struct AudioAccumulator {
    range: AudioFrameRange,
    consumed: u64,
    failure: Option<InputError>,
    channels: [ChannelAccumulator; 2],
}

impl AudioAccumulator {
    pub fn new(range: AudioFrameRange) -> Self {
        Self {
            range,
            consumed: 0,
            failure: None,
            channels: std::array::from_fn(|_| ChannelAccumulator::default()),
        }
    }

    pub fn push(&mut self, left: f32, right: f32) -> Result<()> {
        let problem = self.failure.or_else(|| {
            if self.consumed >= self.range.sample_count() {
                Some(InputError::Overrun)
            } else if !left.is_finite() || !right.is_finite() {
                Some(InputError::NonFinite)
            } else {
                None
            }
        });
        if let Some(problem) = problem {
            self.failure = Some(problem);
            bail!("{}", problem.message());
        }

        for (acc, sample) in self.channels.iter_mut().zip([left, right]) {
            acc.push(f64::from(sample).abs());
        }
        self.consumed += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<AudioLevels> {
        if let Some(problem) = self.failure {
            bail!("{}", problem.message());
        }
        ensure!(
            self.consumed == self.range.sample_count(),
            "Декодер вернул {} стереокадров PCM, ожидалось {}",
            self.consumed,
            self.range.sample_count()
        );
        Ok(AudioLevels {
            range: self.range,
            channels: self.channels.map(|acc| acc.finish(self.consumed)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_frame() -> AudioFrameRange {
        AudioFrameRange::new(ProgramClock::new(120, 21).unwrap(), 20, 21).unwrap()
    }

    #[test]
    fn exact_half_open_frame_clock_matches_rational_oracle_and_accepts_eof() -> Result<()> {
        for fps in [24, 25, 30, 48, 50, 60, 120, 240] {
            let frame_count = 73 * u64::from(fps) + 1;
            let clock = ProgramClock::new(fps, frame_count)?;
            for (lo, hi) in [
                (0, 1),
                (1, 2),
                (u64::from(fps) - 1, u64::from(fps) + 1),
                (13, frame_count),
                (frame_count - 1, frame_count),
            ] {
                let r = AudioFrameRange::new(clock, lo, hi)?;
                assert_eq!((r.start_frame(), r.end_frame()), (lo, hi));
                // Compare exact rational times on a common denominator,
                // without the production calculation's divided frame step.
                let on_audio_grid = |ordinal: u64, pcm: u64| {
                    u128::from(ordinal) * 48_000 == u128::from(pcm) * u128::from(fps)
                };
                assert!(on_audio_grid(lo, r.start_sample()), "{fps} fps IN");
                assert!(on_audio_grid(hi, r.end_sample()), "{fps} fps OUT");
                assert!(on_audio_grid(hi - lo, r.sample_count()), "{fps} fps length");
                r.validate_for(clock)?;
            }
        }
        let adjacent = AudioFrameRange::new(ProgramClock::new(120, 30)?, 1, 3)?;
        assert_eq!(
            (adjacent.start_sample(), adjacent.end_sample()),
            (400, 1_200)
        );
        assert!(adjacent.validate_for(ProgramClock::new(60, 30)?).is_err());
        assert!(adjacent.validate_for(ProgramClock::new(120, 2)?).is_err());
        Ok(())
    }

    #[test]
    fn both_limits_are_inclusive_without_clamping_or_overflow() -> Result<()> {
        for fps in [24, 30, 60, 120] {
            let span = 120 * u64::from(fps);
            let edge = 900 * u64::from(fps);
            let clock = ProgramClock::new(fps, edge + 1)?;
            let exact = AudioFrameRange::new(clock, edge - span, edge)?;
            assert_eq!(exact.sample_count(), 5_760_000);
            assert_eq!(exact.end_sample(), 43_200_000);
            assert!(AudioFrameRange::new(clock, edge - span - 1, edge).is_err());
            assert!(AudioFrameRange::new(clock, edge, edge + 1).is_err());
            assert!(AudioFrameRange::new(clock, 1, clock.frames() + 1).is_err());
            assert!(AudioFrameRange::new(clock, 5, 5).is_err());
            assert!(AudioFrameRange::new(clock, 5, 4).is_err());
        }
        for fps in [7, 29, 59, 119, 239] {
            assert!(AudioFrameRange::new(ProgramClock::new(fps, 1)?, 0, 1).is_err());
        }
        let wide = ProgramClock::new(24, u64::MAX)?;
        assert!(AudioFrameRange::new(wide, u64::MAX - 1, u64::MAX).is_err());
        assert_eq!(AudioFrameRange::new(wide, 2, 3)?.sample_count(), 2_000);
        Ok(())
    }

    #[test]
    fn stereo_peaks_rms_and_full_scale_counts_are_independent() -> Result<()> {
        let range = single_frame();
        let mut acc = AudioAccumulator::new(range);
        for (l, r) in [(1.25, 0.125), (-1.0, -0.75), (0.5, 0.5), (-0.5, -0.0)] {
            acc.push(l, r)?;
        }
        for _ in 4..range.sample_count() {
            acc.push(-0.0, 0.0)?;
        }
        let levels = acc.finish()?;
        assert_eq!(levels.range, range);
        assert_eq!(
            levels.channels[0],
            ChannelLevels {
                sample_peak: 1.25,
                rms: (3.0625_f64 / 400.0).sqrt(),
                full_scale_or_over: 2,
            }
        );
        assert_eq!(
            levels.channels[1],
            ChannelLevels {
                sample_peak: 0.75,
                rms: (0.828125_f64 / 400.0).sqrt(),
                full_scale_or_over: 0,
            }
        );
        Ok(())
    }

    #[test]
    fn finite_extremes_and_quiet_tail_are_not_clamped_or_lost() -> Result<()> {
        let range = single_frame();
        let tiny = f32::from_bits(1);
        let mut acc = AudioAccumulator::new(range);
        acc.push(f32::MAX, tiny)?;
        for _ in 1..range.sample_count() {
            acc.push(0.0, -tiny)?;
        }
        let values = acc.finish()?;
        assert_eq!(values.channels[0].sample_peak, f64::from(f32::MAX));
        assert_eq!(values.channels[0].rms, f64::from(f32::MAX) / 20.0);
        assert_eq!(values.channels[0].full_scale_or_over, 1);
        assert_eq!(values.channels[1].sample_peak, f64::from(tiny));
        assert_eq!(values.channels[1].rms, f64::from(tiny));

        // Individually these quiet energies round away if added straight
        // into the initial loud energy in f64; collectively they are visible.
        let large = 1_048_576.0_f32;
        let quiet = 1.0_f32 / 256.0;
        let mut acc = AudioAccumulator::new(range);
        acc.push(large, -quiet)?;
        for _ in 1..range.sample_count() {
            acc.push(quiet, quiet)?;
        }
        let values = acc.finish()?;
        let expected =
            ((f64::from(large).powi(2) + 399.0 * f64::from(quiet).powi(2)) / 400.0).sqrt();
        assert_eq!(values.channels[0].rms, expected);
        assert!(values.channels[0].rms > f64::from(large) / 20.0);
        assert_eq!(values.channels[1].rms, f64::from(quiet));
        assert!(std::mem::size_of::<AudioAccumulator>() <= 128);
        Ok(())
    }

    #[test]
    fn silence_has_exact_zero_and_decibel_conversion_is_unclamped() -> Result<()> {
        let range = single_frame();
        let mut acc = AudioAccumulator::new(range);
        for _ in 0..range.sample_count() {
            acc.push(0.0, -0.0)?;
        }
        for channel in acc.finish()?.channels {
            assert_eq!(channel.sample_peak.to_bits(), 0);
            assert_eq!(channel.rms.to_bits(), 0);
            assert_eq!(channel.full_scale_or_over, 0);
            assert_eq!(dbfs(channel.sample_peak), None);
        }
        for invalid in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(dbfs(invalid), None);
        }
        assert_eq!(dbfs(1.0), Some(0.0));
        assert!((dbfs(0.1).unwrap() + 20.0).abs() < 1e-12);
        assert!((dbfs(2.0).unwrap() - 6.020_599_913_279_624).abs() < 1e-12);
        assert!(dbfs(f64::from_bits(1)).unwrap().is_finite());
        Ok(())
    }

    #[test]
    fn missing_extra_and_nonfinite_stereo_frames_never_give_partial_results() -> Result<()> {
        let range = single_frame();
        assert!(AudioAccumulator::new(range).finish().is_err());

        let mut short = AudioAccumulator::new(range);
        let mut long = AudioAccumulator::new(range);
        for _ in 1..range.sample_count() {
            short.push(0.0, 0.0)?;
            long.push(0.0, 0.0)?;
        }
        assert!(short.finish().is_err());
        long.push(0.0, 0.0)?;
        assert!(long.push(0.0, 0.0).is_err());
        assert!(long.finish().is_err());

        for (l, r) in [
            (f32::NAN, 1.0),
            (1.0, f32::NAN),
            (f32::INFINITY, 0.0),
            (0.0, f32::NEG_INFINITY),
        ] {
            let mut acc = AudioAccumulator::new(range);
            acc.push(1.0, 1.0)?;
            assert!(acc.push(l, r).is_err());
            assert!(acc.push(0.0, 0.0).is_err());
            assert!(acc.finish().is_err());
        }
        Ok(())
    }
}
