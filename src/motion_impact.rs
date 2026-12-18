//! Candidate Impact accents from a confirmed, editable Motion DNA XY curve.
//! Values are programme-normalized canvas-axis fractions per second squared,
//! not camera telemetry. The source evidence labels qualify a seven-row window;
//! they do not certify that an editor did not subsequently change its values.

use crate::motion_dna::{MotionBinding, MotionProfile, MotionQuality, MotionSample};
use anyhow::{ensure, Context, Result};

const RATE: u128 = 48_000;
pub const DEFAULT_ACCELERATION_THRESHOLD: f64 = 1.0;
pub const DEFAULT_SEPARATION_SAMPLES: u64 = 14_400;
pub const MAX_MOTION_PEAKS: usize = 8;
const MIN_CONFIDENCE: f32 = 0.65;
const MAX_SOURCE_GAP_MS: u32 = 125;
const COMPARE_EPSILON: f64 = 1.0e-6;
const MIN_BROAD_FRACTION: f64 = 0.20;
const MIN_BROAD_DIRECTION_COSINE: f64 = 0.50;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionPeak {
    pub sample: u64,
    pub acceleration: f64,
    pub min_confidence: f32,
    pub source_at_ms: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MotionPeakScan {
    pub peaks: Vec<MotionPeak>,
    /// Number of actual seven-row windows with inadequate source evidence.
    /// An input shorter than seven rows has no such windows. Threshold,
    /// plateaus, failure to corroborate and NMS do not increase this count.
    pub insufficient_windows: usize,
}

fn frame(ms: u64, fps: u32) -> Result<u64> {
    // Match compose::frame: nearest output frame, exact half up.
    let f = (u128::from(ms) * u128::from(fps) + 500) / 1_000;
    u64::try_from(f).context("Motion overlay frame clock overflows")
}

/// The compositor's output span, including its one-frame minimum.
pub(crate) fn visible_motion_span(start_ms: u64, duration_ms: u64, fps: u32) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 30 | 60 | 120),
        "Motion accents support project FPS 24, 30, 60 or 120"
    );
    ensure!(
        duration_ms > 0,
        "Motion accents need a nonempty overlay interval"
    );
    let end_ms = start_ms
        .checked_add(duration_ms)
        .context("Motion overlay millisecond interval overflows")?;
    let start = frame(start_ms, fps)?;
    let end = frame(end_ms, fps)?.max(
        start
            .checked_add(1)
            .context("Motion overlay frame clock overflows")?,
    );
    // Prove both boundaries are representable before scanning the curve.
    phase_sample(start, end, fps, 0, 1)?;
    phase_sample(start, end, fps, 1, 1)?;
    Ok((start, end))
}

fn phase_sample(start: u64, end: u64, fps: u32, tick: u64, last_tick: u64) -> Result<u64> {
    // Relative source time base cancels in tick/last_tick. Keep programme
    // origin and subframe phase in one numerator, then round only once.
    // Valid profile ticks (<= 8 * i32::MAX), frame ordinals and rate fit u128.
    let phase_frames = u128::from(end - 1 - start);
    let denominator = u128::from(fps) * u128::from(last_tick);
    let numerator = (u128::from(start) * u128::from(last_tick) + phase_frames * u128::from(tick))
        .checked_mul(RATE)
        .context("Motion programme sample clock overflows")?;
    let rounded = numerator
        .checked_add(denominator / 2)
        .context("Motion programme sample rounding overflows")?
        / denominator;
    u64::try_from(rounded).context("Motion programme sample clock overflows")
}

#[derive(Clone, Copy)]
struct Acceleration {
    x: f64,
    y: f64,
    magnitude: f64,
    uncertainty: f64,
}

impl Acceleration {
    fn comparison_tolerance(self, other: Self) -> f64 {
        COMPARE_EPSILON * self.magnitude.max(other.magnitude).max(1.0)
            + self.uncertainty
            + other.uncertainty
    }

    fn strictly_above(self, other: Self) -> bool {
        self.magnitude - other.magnitude > self.comparison_tolerance(other)
    }

    fn corroborated_by(self, broad: Self) -> bool {
        // A symmetric three-interval secant cancels 2/3/1 source-frame
        // sampling cadence error on a constant-speed 24→12 reference.
        // A genuine isolated velocity change survives this broader window
        // at roughly 1/3 of the narrow magnitude. Do not promote a broad
        // estimate that is itself noise-level or that points the other way.
        broad.magnitude
            >= broad.uncertainty + COMPARE_EPSILON.max(MIN_BROAD_FRACTION * self.magnitude)
            && self.x * broad.x + self.y * broad.y
                >= MIN_BROAD_DIRECTION_COSINE * self.magnitude * broad.magnitude
    }
}

fn acceleration(
    profile: &MotionProfile,
    nodes: [usize; 3],
    seconds_per_tick: f64,
    strength: f64,
) -> Acceleration {
    let rows = nodes.map(|i| &profile.samples[i]);
    let ticks = nodes.map(|i| profile.curve_tick(i));
    // Subtract integers before converting to f64, for both local and
    // broad derivatives. Legacy empty-clock profiles still return ms.
    let before = (ticks[1] - ticks[0]) as f64 * seconds_per_tick;
    let after = (ticks[2] - ticks[1]) as f64 * seconds_per_tick;
    let normalized = 2.0 * strength / (before + after);
    let component = |axis: fn(&MotionSample) -> f32| {
        let [p, c, n] = [axis(&rows[0]), axis(&rows[1]), axis(&rows[2])].map(f64::from);
        let value = normalized * ((n - c) / after - (c - p) / before);
        // A conservative upper bound on scalar f32 input roundoff after
        // the nonuniform difference. Prevent exact constant velocities and
        // acceleration plateaus from reading as spikes on short programmes.
        let error = normalized
            * f64::from(f32::EPSILON)
            * 0.5
            * ((n.abs() + c.abs()) / after + (c.abs() + p.abs()) / before);
        (value, error)
    };
    let (x, ex) = component(|p| p.x);
    let (y, ey) = component(|p| p.y);
    Acceleration {
        x,
        y,
        magnitude: x.hypot(y),
        uncertainty: ex.hypot(ey),
    }
}

fn has_trusted_support(profile: &MotionProfile, first: usize, rows: &[MotionSample]) -> bool {
    // Input profile was validated and times are strictly increasing.
    rows.iter()
        .all(|r| r.quality == MotionQuality::Measured && r.confidence >= MIN_CONFIDENCE)
        && (first..first + rows.len() - 1)
            .all(|i| profile.gap_at_most_ms(i, i + 1, MAX_SOURCE_GAP_MS))
}

struct Candidate {
    peak: MotionPeak,
    score: Acceleration,
}

fn suppress(mut candidates: Vec<Candidate>, separation: u64) -> Vec<MotionPeak> {
    let mut picked = Vec::with_capacity(MAX_MOTION_PEAKS.min(candidates.len()));
    while !candidates.is_empty() && picked.len() < MAX_MOTION_PEAKS {
        let best_score = candidates
            .iter()
            .map(|c| c.score)
            .max_by(|a, b| a.magnitude.total_cmp(&b.magnitude))
            .expect("nonempty");
        // Compare only with the true numeric max, not a fuzzy sort
        // comparator (a chain of approximate ties need not be transitive).
        let index = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| !best_score.strictly_above(c.score))
            .min_by_key(|(_, c)| (c.peak.sample, c.peak.source_at_ms))
            .expect("maximum is a candidate")
            .0;
        let pick = candidates.swap_remove(index).peak;
        candidates.retain(|candidate| candidate.peak.sample.abs_diff(pick.sample) >= separation);
        picked.push(pick);
    }
    picked.sort_unstable_by_key(|peak| (peak.sample, peak.source_at_ms));
    picked
}

/// Extract separated local maxima from the current validated XY curve only.
/// Each maximum compares three nonuniform centered accelerations and needs
/// compatible vector evidence over three original intervals to each side.
/// All seven rows need measured confidence and no evidence gap.
/// Time spans from the overlay's first displayed frame to its last; the
/// curve's source times matter as relative phase, not absolute clip times.
pub fn motion_acceleration_peaks(
    binding: &MotionBinding,
    start_ms: u64,
    duration_ms: u64,
    fps: u32,
    min_acceleration: f64,
    min_separation_samples: u64,
) -> Result<MotionPeakScan> {
    ensure!(
        (0.1..=30.0).contains(&min_acceleration),
        "Motion acceleration threshold must be finite and between 0.1 and 30"
    );
    ensure!(
        (4_800..=48_000).contains(&min_separation_samples),
        "Motion peak separation must be 4800 to 48000 programme samples"
    );
    let (start, end) = visible_motion_span(start_ms, duration_ms, fps)?;
    binding
        .validate()
        .context("Invalid Motion DNA binding for Impact motion review")?;
    ensure!(binding.profile.similarity.as_ref().is_some_and(|s| s.translation_enabled)
        && binding.strength > 0.0,
        "Motion accents require a Motion DNA similarity binding with XY enabled and positive strength");
    let rows = &binding.profile.samples;
    if rows.len() < 7 || end - start == 1 {
        return Ok(MotionPeakScan {
            peaks: Vec::new(),
            insufficient_windows: 0,
        });
    }
    let profile = &binding.profile;
    let last_tick = profile.curve_tick(rows.len() - 1);
    let strength = f64::from(binding.strength);
    let second_span = (end - 1 - start) as f64 / f64::from(fps);
    let seconds_per_tick = second_span / last_tick as f64;
    let mut candidates = Vec::with_capacity(rows.len() - 6);
    let mut insufficient_windows = 0;
    for (first, window) in rows.windows(7).enumerate() {
        if !has_trusted_support(profile, first, window) {
            insufficient_windows += 1;
            continue;
        }
        let local = |i: usize| {
            acceleration(
                profile,
                [first + i - 1, first + i, first + i + 1],
                seconds_per_tick,
                strength,
            )
        };
        let (left, peak, right) = (local(2), local(3), local(4));
        if peak.magnitude < min_acceleration
            || peak.magnitude <= peak.uncertainty
            || !peak.strictly_above(left)
            || !peak.strictly_above(right)
        {
            continue;
        }
        let broad = acceleration(
            profile,
            [first, first + 3, first + 6],
            seconds_per_tick,
            strength,
        );
        if !peak.corroborated_by(broad) {
            continue;
        }
        let source_at_ms = window[3].at_ms;
        let min_confidence = window.iter().map(|p| p.confidence).fold(1.0_f32, f32::min);
        candidates.push(Candidate {
            peak: MotionPeak {
                sample: phase_sample(start, end, fps, profile.curve_tick(first + 3), last_tick)?,
                acceleration: peak.magnitude,
                min_confidence,
                source_at_ms,
            },
            score: peak,
        });
    }
    Ok(MotionPeakScan {
        peaks: suppress(candidates, min_separation_samples),
        insufficient_windows,
    })
}
