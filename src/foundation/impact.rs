//! Deterministic, presentation-neutral envelopes for authored Impact markers.
//!
//! A marker places the **peak**, not the start. Linear attack is anticipatory;
//! linear decay follows the marker. Times are integer project frames. Multiple
//! pulses take the maximum (never add); ties in returned `f32` strength go to
//! the smallest marker ID. A zero-strength sample has no winner. The envelope
//! does not apply filters, change PCM, or detect markers automatically.
//!
//! For example, a 0.8 pulse at frame 2 with 2 frames of attack and 3 of decay,
//! plus a 0.8 pulse at frame 4 with 2 frames of attack and 2 of decay, gives
//! `[0, .4, .8, ≈.5333, .8, .4, 0]` at integer frames 0 through 6.

use super::clock::{ClockError, FrameIndex, FrameRate};
use std::collections::{BTreeSet, HashSet};
use std::fmt;

pub const MAX_IMPACT_EVENTS: usize = 4_096;
pub const MAX_SIMULTANEOUS_IMPACTS: usize = 32;
const _: () = assert!(MAX_IMPACT_EVENTS <= u16::MAX as usize + 1);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpactEvent {
    /// A unique nonzero marker ID, independent of authoring order.
    pub id: u64,
    pub peak_frame: FrameIndex,
    /// Zero for an immediate step. Attack crossing frame zero is clipped, not rescaled.
    pub attack_frames: u32,
    /// At least one frame. The pulse is zero by `peak_frame + decay_frames`.
    pub decay_frames: u32,
    /// Finite, in [0, 1]. Zero is a valid, inactive marker.
    pub amplitude: f32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImpactSample {
    pub amount: f32,
    pub event_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactError {
    TooManyEvents { count: usize },
    ZeroId,
    DuplicateId { id: u64 },
    InvalidAmplitude { id: u64 },
    ZeroDecay { id: u64 },
    FrameOverflow { id: u64 },
    TooManySimultaneous { frame: FrameIndex, count: usize },
}

impl fmt::Display for ImpactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::TooManyEvents { count } => write!(
                f,
                "Impact has {count} markers; limit is {MAX_IMPACT_EVENTS}"
            ),
            Self::ZeroId => f.write_str("Impact marker ID cannot be zero"),
            Self::DuplicateId { id } => write!(f, "Impact marker ID {id} is repeated"),
            Self::InvalidAmplitude { id } => {
                write!(f, "Impact marker {id} needs a finite amplitude in [0, 1]")
            }
            Self::ZeroDecay { id } => write!(f, "Impact marker {id} needs at least one decay frame"),
            Self::FrameOverflow { id } => write!(f, "Impact marker {id} ends outside the frame clock"),
            Self::TooManySimultaneous { frame, count } => write!(
                f,
                "{count} Impact windows overlap at frame {}; limit is {MAX_SIMULTANEOUS_IMPACTS}. Shorten or move some markers",
                frame.get()
            ),
        }
    }
}

impl std::error::Error for ImpactError {}

#[derive(Debug, Clone)]
pub struct ImpactEnvelope {
    events: Vec<ImpactEvent>,
    windows: Vec<Window>,
}

#[derive(Debug, Clone)]
struct Window {
    start: FrameIndex,
    end: FrameIndex,
    active: Box<[u16]>,
}

impl ImpactEnvelope {
    /// Validate and index the events. Input order is not meaningful. Each
    /// nonzero event spans `[max(0, peak-attack), peak+decay)`; windows ending
    /// and starting on the same frame are never concurrently active. The
    /// overlap limit counts these support windows including any zero-valued
    /// attack starts, but excludes markers with zero amplitude.
    pub fn new(mut events: Vec<ImpactEvent>) -> Result<Self, ImpactError> {
        if events.len() > MAX_IMPACT_EVENTS {
            return Err(ImpactError::TooManyEvents {
                count: events.len(),
            });
        }
        let mut ids = HashSet::with_capacity(events.len());
        for event in &events {
            if event.id == 0 {
                return Err(ImpactError::ZeroId);
            }
            if !ids.insert(event.id) {
                return Err(ImpactError::DuplicateId { id: event.id });
            }
            if !event.amplitude.is_finite() || !(0.0..=1.0).contains(&event.amplitude) {
                return Err(ImpactError::InvalidAmplitude { id: event.id });
            }
            if event.decay_frames == 0 {
                return Err(ImpactError::ZeroDecay { id: event.id });
            }
            if event
                .peak_frame
                .get()
                .checked_add(u64::from(event.decay_frames))
                .is_none()
            {
                return Err(ImpactError::FrameOverflow { id: event.id });
            }
        }
        events.sort_unstable_by_key(|event| (event.peak_frame, event.id));

        let mut boundaries = Vec::with_capacity(events.len() * 2);
        for (index, event) in events.iter().enumerate() {
            if event.amplitude == 0.0 {
                continue;
            }
            let index = index as u16;
            let start = event
                .peak_frame
                .get()
                .saturating_sub(u64::from(event.attack_frames));
            let end = event.peak_frame.get() + u64::from(event.decay_frames);
            boundaries.extend([
                (FrameIndex::new(start), true, index),
                (FrameIndex::new(end), false, index),
            ]);
        }
        // False sorts before true. Batch the boundary before materializing
        // the next disjoint, increasing, half-open window.
        boundaries.sort_unstable();
        let mut windows = Vec::with_capacity(boundaries.len().saturating_sub(1));
        let mut active = BTreeSet::new();
        let mut unvisited = boundaries.as_slice();
        while let Some(&(start, _, _)) = unvisited.first() {
            let count = unvisited.partition_point(|event| event.0 == start);
            for &(_, add, index) in &unvisited[..count] {
                if add {
                    active.insert(index);
                } else {
                    active.remove(&index);
                }
            }
            if active.len() > MAX_SIMULTANEOUS_IMPACTS {
                return Err(ImpactError::TooManySimultaneous {
                    frame: start,
                    count: active.len(),
                });
            }
            unvisited = &unvisited[count..];
            if let Some(&(end, _, _)) = unvisited.first().filter(|_| !active.is_empty()) {
                windows.push(Window {
                    start,
                    end,
                    active: active.iter().copied().collect(),
                });
            }
        }
        Ok(Self { events, windows })
    }

    /// Validated events in canonical `(peak_frame, id)` order, including inactive ones.
    pub fn events(&self) -> &[ImpactEvent] {
        &self.events
    }

    /// Sample on an exact integer video frame. No interpolation of the frame index.
    pub fn at_frame(&self, frame: FrameIndex) -> ImpactSample {
        self.evaluate(frame, u128::from(frame.get()), 1)
    }

    /// Sample at an exact PCM index (sample frames, not interleaved channel
    /// indices). Use `FrameRate::first_audio_sample` to find the first sample
    /// on or after any project boundary. At nonintegral boundaries the peak
    /// may lie between two samples; this evaluates each at its actual time,
    /// not by snapping to a video frame or to a rounded PCM boundary.
    /// `ClockError` is returned for an invalid sample rate or overflowing clock.
    pub fn at_audio_sample(
        &self,
        fps: FrameRate,
        sample_rate: u32,
        sample: u64,
    ) -> Result<ImpactSample, ClockError> {
        let phase = fps.phase_at_audio_sample(sample, sample_rate)?;
        let frame = phase.frame();
        let d = u128::from(phase.fraction_denominator());
        let n = u128::from(frame.get()) * d + u128::from(phase.fraction_numerator());
        Ok(self.evaluate(frame, n, d))
    }

    fn evaluate(&self, frame: FrameIndex, n: u128, d: u128) -> ImpactSample {
        // Binary search the sorted windows; inspect only this window's bounded
        // active set. Exact u128 differences keep large clocks deterministic.
        let i = self.windows.partition_point(|window| window.start <= frame);
        let Some(window) = i.checked_sub(1).map(|i| &self.windows[i]) else {
            return ImpactSample::default();
        };
        if frame >= window.end {
            return ImpactSample::default();
        }
        let mut result = ImpactSample::default();
        for &index in &window.active {
            let event = self.events[usize::from(index)];
            let peak = u128::from(event.peak_frame.get()) * d;
            let (distance, span) = if n < peak {
                (peak - n, u128::from(event.attack_frames) * d)
            } else {
                (n - peak, u128::from(event.decay_frames) * d)
            };
            if distance >= span {
                continue;
            }
            // Convert only the final fraction to floating point. At an
            // integer peak `span - distance == span`, so the marker reaches
            // exactly its authored amplitude; true boundary tests stay integer.
            let amount =
                (f64::from(event.amplitude) * ((span - distance) as f64 / span as f64)) as f32;
            if amount > 0.0
                && (amount > result.amount
                    || (amount == result.amount && result.event_id.is_none_or(|id| event.id < id)))
            {
                result = ImpactSample {
                    amount,
                    event_id: Some(event.id),
                };
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulse(id: u64, peak: u64, attack: u32, decay: u32, amplitude: f32) -> ImpactEvent {
        ImpactEvent {
            id,
            peak_frame: FrameIndex::new(peak),
            attack_frames: attack,
            decay_frames: decay,
            amplitude,
        }
    }

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 0.000_001,
            "{actual} != {expected}"
        );
    }

    #[test]
    fn known_markers_produce_exact_window_boundaries_and_max_envelope() {
        let envelope =
            ImpactEnvelope::new(vec![pulse(10, 4, 2, 2, 0.8), pulse(20, 2, 2, 3, 0.8)]).unwrap();
        let expected = [0.0, 0.4, 0.8, 8.0 / 15.0, 0.8, 0.4, 0.0];
        for (frame, value) in expected.into_iter().enumerate() {
            approx(
                envelope.at_frame(FrameIndex::new(frame as u64)).amount,
                value,
            );
        }
        assert_eq!(envelope.events()[0].id, 20);
        assert_eq!(envelope.at_frame(FrameIndex::new(2)).event_id, Some(20));
        assert_eq!(envelope.at_frame(FrameIndex::new(4)).event_id, Some(10));
        assert_eq!(
            envelope.at_frame(FrameIndex::new(6)),
            ImpactSample::default()
        );
        assert!(envelope
            .windows
            .windows(2)
            .all(|pair| pair[0].end <= pair[1].start));
    }

    #[test]
    fn ties_are_canonical_and_an_attack_before_zero_keeps_its_original_slope() {
        let a = pulse(8, 1, 4, 1, 1.0);
        let b = pulse(7, 1, 4, 1, 1.0);
        let silent = pulse(1, 1, 0, 20, -0.0);
        let first = ImpactEnvelope::new(vec![a, b, silent]).unwrap();
        let second = ImpactEnvelope::new(vec![silent, b, a]).unwrap();
        assert_eq!(first.events(), second.events());
        assert_eq!(
            first.at_frame(FrameIndex::new(0)),
            ImpactSample {
                amount: 0.75,
                event_id: Some(7)
            }
        );
        for frame in 0..5 {
            assert_eq!(
                first.at_frame(FrameIndex::new(frame)),
                second.at_frame(FrameIndex::new(frame))
            );
        }
        let fps = FrameRate::new(29, 1).unwrap();
        for sample in [0, 500, 1655, 1656, 3310, 3311] {
            assert_eq!(
                first.at_audio_sample(fps, 48_000, sample).unwrap(),
                second.at_audio_sample(fps, 48_000, sample).unwrap()
            );
        }
    }

    #[test]
    fn pcm_boundary_uses_fractional_time_not_rounded_frames() {
        let fps = FrameRate::new(30_000, 1_001).unwrap();
        let rate = 48_000;
        let peak = fps.first_audio_sample(FrameIndex::new(1), rate).unwrap();
        let end = fps.first_audio_sample(FrameIndex::new(2), rate).unwrap();
        assert_eq!((peak, end), (1602, 3204));
        let envelope = ImpactEnvelope::new(vec![pulse(1, 1, 0, 1, 1.0)]).unwrap();
        assert_eq!(envelope.at_frame(FrameIndex::new(1)).amount, 1.0);
        // Apply the control signal only to a synthetic constant in this test.
        // In the application the library neither reads nor modifies PCM.
        let sample = |index| 0.25 * envelope.at_audio_sample(fps, rate, index).unwrap().amount;
        assert_eq!(sample(peak - 1), 0.0);
        approx(sample(peak), 0.25 * 0.999_750_26);
        let last = sample(end - 1);
        assert!(last > 0.0 && last < 0.000_1, "{last}");
        assert_eq!(sample(end), 0.0);
        assert!(envelope.at_audio_sample(fps, 0, 0).is_err());
        assert!(envelope.at_audio_sample(fps, 1, u64::MAX).is_err());
    }

    #[test]
    fn integral_clock_agrees_at_exact_video_and_pcm_positions() {
        let envelope = ImpactEnvelope::new(vec![pulse(1, 3, 2, 3, 0.8)]).unwrap();
        let fps = FrameRate::new(24, 1).unwrap();
        for frame in 0..8 {
            let frame = FrameIndex::new(frame);
            let sample = fps.first_audio_sample(frame, 48_000).unwrap();
            assert_eq!(
                envelope.at_frame(frame),
                envelope.at_audio_sample(fps, 48_000, sample).unwrap()
            );
        }
        let large = ImpactEnvelope::new(vec![pulse(2, u64::MAX - 2, 1, 2, 1.0)]).unwrap();
        let large_fps = FrameRate::new(u32::MAX, u32::MAX).unwrap();
        assert_eq!(
            large
                .at_audio_sample(large_fps, 1, u64::MAX - 2)
                .unwrap()
                .amount,
            1.0
        );
        assert_eq!(
            large
                .at_audio_sample(large_fps, 1, u64::MAX - 1)
                .unwrap()
                .amount,
            0.5
        );
        assert_eq!(
            large.at_audio_sample(large_fps, 1, u64::MAX).unwrap(),
            ImpactSample::default()
        );
    }

    #[test]
    fn rejects_invalid_markers_and_caps_overlap_without_penalizing_touching_windows() {
        for amplitude in [f32::NAN, f32::INFINITY, -0.01, 1.01] {
            assert_eq!(
                ImpactEnvelope::new(vec![pulse(1, 0, 0, 1, amplitude)]).unwrap_err(),
                ImpactError::InvalidAmplitude { id: 1 }
            );
        }
        assert_eq!(
            ImpactEnvelope::new(vec![pulse(0, 0, 0, 1, 1.0)]).unwrap_err(),
            ImpactError::ZeroId
        );
        assert_eq!(
            ImpactEnvelope::new(vec![pulse(1, 0, 0, 0, 1.0)]).unwrap_err(),
            ImpactError::ZeroDecay { id: 1 }
        );
        assert_eq!(
            ImpactEnvelope::new(vec![pulse(1, u64::MAX, 0, 1, 1.0)]).unwrap_err(),
            ImpactError::FrameOverflow { id: 1 }
        );
        assert_eq!(
            ImpactEnvelope::new(vec![pulse(1, 0, 0, 1, 1.0), pulse(1, 1, 0, 1, 1.0)]).unwrap_err(),
            ImpactError::DuplicateId { id: 1 }
        );

        let limit = MAX_SIMULTANEOUS_IMPACTS as u64;
        let touching: Vec<_> = (1..=limit * 2)
            .map(|id| pulse(id, u64::from(id > limit), 0, 1, 1.0))
            .collect();
        let envelope = ImpactEnvelope::new(touching.clone()).unwrap();
        assert_eq!(envelope.at_frame(FrameIndex::new(0)).event_id, Some(1));
        assert_eq!(
            envelope.at_frame(FrameIndex::new(1)).event_id,
            Some(limit + 1)
        );
        let mut invalid = touching;
        invalid.push(pulse(limit * 2 + 1, 0, 0, 1, 1.0));
        assert_eq!(
            ImpactEnvelope::new(invalid).unwrap_err(),
            ImpactError::TooManySimultaneous {
                frame: FrameIndex::new(0),
                count: MAX_SIMULTANEOUS_IMPACTS + 1
            }
        );
        let count = MAX_IMPACT_EVENTS + 1;
        assert_eq!(
            ImpactEnvelope::new(vec![pulse(1, 0, 0, 1, 0.0); count]).unwrap_err(),
            ImpactError::TooManyEvents { count }
        );
    }
}
