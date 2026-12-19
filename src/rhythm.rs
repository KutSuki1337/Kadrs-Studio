//! Local Rhythm V1: transient candidates and an optional constant-tempo grid.
//!
//! Stereo channel energies are accumulated independently, then combined without
//! a phase-cancelling mono downmix. A band-limited attack novelty function finds
//! onsets. Repeated intervals propose continuous tempos; a recentered robust
//! phase fit must explain both real attacks and the predicted grid. Uncertain
//! tempi (including unresolved half/double alternatives) stay as onsets only.
//! No meter/downbeat, tempo-change, silence-filling or automatic edits.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
};

pub const RHYTHM_SAMPLE_RATE: u32 = 48_000;
pub const MAX_RHYTHM_ANALYSIS_MS: u64 = 120_000;
pub const MAX_BEAT_MARKERS: usize = 1_024;
pub const MAX_BEAT_MARKER_SAMPLE: u64 = 24 * 60 * 60 * RHYTHM_SAMPLE_RATE as u64;
pub const MIN_RHYTHM_BPM: u32 = 45;
pub const MAX_RHYTHM_BPM: u32 = 240;
const RATE: f64 = RHYTHM_SAMPLE_RATE as f64;
const MAX_ANALYSIS_SAMPLES: usize = (MAX_RHYTHM_ANALYSIS_MS as usize) * 48;
const MIN_PERIOD: f64 = 60.0 * RATE / MAX_RHYTHM_BPM as f64;
const MAX_PERIOD: f64 = 60.0 * RATE / MIN_RHYTHM_BPM as f64;
const HOP: usize = 240; // 5 ms, exact at 48 kHz
const ONSET_SPACING: usize = 13; // 65 ms non-maximum suppression
const FIT_TOLERANCE: f64 = 0.055 * RATE;
const FINAL_TOLERANCE: f64 = 0.043 * RATE;
const PERIOD_BIN: f64 = 240.0;
const TEMPO_PEAKS: usize = 19;
const PHASE_BINS: usize = 48;
const QUIET_PCM_LIMIT: f32 = 1.0 / 32_768.0;
const QUIET_SCAN_CHUNK: usize = 4_096; // stereo frames

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeatMarker {
    pub id: u64,
    /// Absolute authored project sample, not a frame number.
    pub sample: u64,
}

pub fn validate_beat_markers(markers: &[BeatMarker]) -> Result<()> {
    ensure!(
        markers.len() <= MAX_BEAT_MARKERS,
        "Rhythm supports at most {MAX_BEAT_MARKERS} beat markers"
    );
    let mut ids = HashSet::with_capacity(markers.len());
    let mut samples = HashSet::with_capacity(markers.len());
    for &BeatMarker { id, sample } in markers {
        ensure!(
            id != 0 && ids.insert(id),
            "Beat marker ID {id} is zero or repeated"
        );
        ensure!(
            sample <= MAX_BEAT_MARKER_SAMPLE,
            "Beat marker {id} is beyond 24 hours"
        );
        ensure!(
            samples.insert(sample),
            "More than one beat marker at project sample {sample}"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RhythmOnset {
    /// Sample position relative to the first supplied PCM sample.
    pub sample: u64,
    /// Relative attack salience in [0, 1], not probability of a beat.
    pub strength: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RhythmGrid {
    pub bpm: f64,
    /// First retained grid point, at the beginning of supported material.
    pub phase_sample: u64,
    /// Period of the refined continuous fit, in 48 kHz samples.
    pub period_samples: f64,
    /// Strictly increasing relative samples; missing individual accents inside
    /// well-supported material may be inferred, but no intro/outro is added.
    pub beats: Vec<u64>,
    /// Heuristic fit confidence in [0, 1], not a probability.
    pub confidence: f32,
}

/// Why one otherwise accepted legacy grid was withheld. These two positions
/// are relative to the analyzed PCM buffer, not authorable beat markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RhythmSilentGap {
    pub first_missing_sample: u64,
    pub second_missing_sample: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RhythmAnalysis {
    pub onsets: Vec<RhythmOnset>,
    pub grid: Option<RhythmGrid>,
    /// Earliest complete near-digital-silent two-slot break, if a fitted
    /// grid would otherwise have inferred both positions across it.
    pub silent_gap: Option<RhythmSilentGap>,
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Rhythm analysis canceled");
    Ok(())
}

fn validate_length(samples: usize) -> Result<()> {
    ensure!(
        samples <= MAX_ANALYSIS_SAMPLES,
        "Rhythm analysis is limited to 120 seconds"
    );
    Ok(())
}

/// Analyze 48 kHz stereo frames from one contiguous local selection. Empty,
/// short, silent and irregular selections can yield no grid. All suggestions
/// remain relative to this buffer; callers choose whether and where to apply.
pub fn analyze_rhythm(frames: &[[f32; 2]], cancel: &AtomicBool) -> Result<RhythmAnalysis> {
    check_cancel(cancel)?;
    validate_length(frames.len())?;
    let onsets = extract_onsets(frames, cancel)?;
    let (grid, silent_gap) = infer_grid(&onsets, frames, cancel)?;
    check_cancel(cancel)?;
    Ok(RhythmAnalysis {
        onsets,
        grid,
        silent_gap,
    })
}

fn extract_onsets(frames: &[[f32; 2]], cancel: &AtomicBool) -> Result<Vec<RhythmOnset>> {
    let mut energy = Vec::with_capacity(frames.len().div_ceil(HOP));
    let mut bass = [0.0; 2];
    let mut upper_lowpass = [0.0; 2];
    let mut peaks = [0.0_f64; 3];
    for (bin, samples) in frames.chunks(HOP).enumerate() {
        check_cancel(cancel)?;
        let mut sums = [0.0_f64; 3];
        for (i, &stereo) in samples.iter().enumerate() {
            ensure!(
                stereo[0].is_finite() && stereo[1].is_finite(),
                "Nonfinite Rhythm PCM at sample {}",
                bin * HOP + i
            );
            for ch in 0..2 {
                let value = f64::from(stereo[ch]);
                // Complementary first-order bands, enough to hear both low
                // kick attacks and high percussion without a spectral FFT.
                bass[ch] += 0.025 * (value - bass[ch]);
                upper_lowpass[ch] += 0.22 * (value - upper_lowpass[ch]);
                for (band, part) in [
                    bass[ch],
                    upper_lowpass[ch] - bass[ch],
                    value - upper_lowpass[ch],
                ]
                .into_iter()
                .enumerate()
                {
                    sums[band] += part * part;
                }
            }
        }
        for band in 0..3 {
            sums[band] = (sums[band] / (2 * samples.len()) as f64).sqrt();
            peaks[band] = peaks[band].max(sums[band]);
        }
        energy.push(sums);
    }
    if peaks.iter().all(|&a| a < 0.000_03) {
        return Ok(Vec::new());
    }

    let global_peak = peaks.into_iter().fold(0.0, f64::max);
    let limits = peaks.map(|a| a.max(global_peak * 0.16).max(0.000_03));
    let mut smooth = [0.0; 3];
    let mut previous = [0.0; 3];
    let mut novelty = Vec::with_capacity(energy.len());
    let mut prefix = vec![0.0_f64];
    let mut peak = 0.0_f64;
    for levels in energy {
        let mut score = 0.0;
        for (band, weight) in [0.45, 0.34, 0.21].into_iter().enumerate() {
            let level = levels[band];
            let background = (0.90_f64 * previous[band]).max(0.83 * smooth[band]);
            score += weight * (level - background).max(0.0) / limits[band];
            previous[band] = level;
            smooth[band] += 0.26 * (level - smooth[band]);
        }
        novelty.push(score);
        peak = peak.max(score);
        prefix.push(prefix.last().copied().unwrap_or(0.0) + score);
    }
    if peak < 0.000_01 {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for (i, &score) in novelty.iter().enumerate() {
        let lo = i.saturating_sub(15);
        let hi = (i + 16).min(novelty.len());
        let neighbor_mean = (prefix[hi] - prefix[lo] - score) / (hi - lo - 1).max(1) as f64;
        if score >= (peak * 0.074).max(neighbor_mean * 2.25)
            && i.checked_sub(1).is_none_or(|j| score > novelty[j])
            && novelty.get(i + 1).is_none_or(|&after| score >= after)
        {
            candidates.push(i);
        }
    }
    // Strongest first; earliest index settles exact equal salience.
    candidates.sort_unstable_by(|&a, &b| novelty[b].total_cmp(&novelty[a]).then(a.cmp(&b)));
    let mut used = vec![false; novelty.len()];
    let mut onsets = Vec::new();
    for i in candidates {
        check_cancel(cancel)?;
        if used[i] {
            continue;
        }
        used[i.saturating_sub(ONSET_SPACING - 1)..(i + ONSET_SPACING).min(novelty.len())]
            .fill(true);
        let mut attack = i;
        while attack > i.saturating_sub(3) && novelty[attack - 1] > novelty[i] * 0.17 {
            attack -= 1;
        }
        let first = attack * HOP;
        let end = (first + HOP).min(frames.len());
        let front = &frames[first..end];
        let prev = &frames[first.saturating_sub(2 * HOP)..first];
        let before = (prev
            .iter()
            .map(|p| {
                let [l, r] = p.map(f64::from);
                (l * l + r * r) / 2.0
            })
            .sum::<f64>()
            / prev.len().max(1) as f64)
            .sqrt();
        let local_peak = front
            .iter()
            .map(|p| f64::from(p[0].abs().max(p[1].abs())))
            .fold(0.0, f64::max);
        let crossing = (local_peak * 0.15).max(before * 2.5).max(0.000_025);
        let sample = first
            + front
                .iter()
                .position(|p| f64::from(p[0].abs().max(p[1].abs())) >= crossing)
                .unwrap_or(front.len() / 2);
        onsets.push(RhythmOnset {
            sample: sample as u64,
            strength: (novelty[i] / peak).clamp(0.0, 1.0) as f32,
        });
    }
    onsets.sort_unstable_by_key(|onset| onset.sample);
    Ok(onsets)
}

#[derive(Clone, Copy)]
struct Attack {
    sample: f64,
    salience: f64,
}

fn tempo_seeds(attacks: &[Attack], cancel: &AtomicBool) -> Result<Vec<f64>> {
    let bins = ((MAX_PERIOD - MIN_PERIOD) / PERIOD_BIN).ceil() as usize + 1;
    let mut weight = vec![0.0_f64; bins];
    let mut weighted_period = vec![0.0_f64; bins];
    for (i, a) in attacks.iter().enumerate() {
        if i % 16 == 0 {
            check_cancel(cancel)?;
        }
        for b in &attacks[i + 1..] {
            let distance = b.sample - a.sample;
            if distance > 12.0 * MAX_PERIOD {
                break;
            }
            let first = ((distance / MAX_PERIOD).ceil() as usize).max(1);
            let last = ((distance / MIN_PERIOD).floor() as usize).min(12);
            let pair = (a.salience * b.salience).sqrt();
            for spans in first..=last {
                let period = distance / spans as f64;
                let bin = ((period - MIN_PERIOD) / PERIOD_BIN).round() as usize;
                let evidence = pair * (0.50 + 0.50 / (spans as f64).sqrt());
                weight[bin] += evidence;
                weighted_period[bin] += period * evidence;
            }
        }
    }
    let neighborhood = |i: usize| i.saturating_sub(1)..(i + 2).min(bins);
    let smoothed: Vec<_> = (0..bins)
        .map(|i| weight[neighborhood(i)].iter().sum::<f64>())
        .collect();
    let mut order: Vec<_> = (0..bins).collect();
    order.sort_unstable_by(|&a, &b| smoothed[b].total_cmp(&smoothed[a]).then(a.cmp(&b)));
    let mut used = vec![false; bins];
    let mut candidates = Vec::new();
    for i in order {
        if smoothed[i] == 0.0 || candidates.len() == TEMPO_PEAKS {
            break;
        }
        if used[i] {
            continue;
        }
        used[i.saturating_sub(2)..(i + 3).min(bins)].fill(true);
        candidates.push(weighted_period[neighborhood(i)].iter().sum::<f64>() / smoothed[i]);
    }
    // Explicitly test plausible octaves even if their coarse histogram peaks
    // are weaker. The actual choice is based on timestamp and accent evidence.
    let seeds = candidates.clone();
    for p in seeds {
        for octave in [p * 0.5, p * 2.0] {
            if (MIN_PERIOD..=MAX_PERIOD).contains(&octave)
                && candidates
                    .iter()
                    .all(|&existing| (existing - octave).abs() > 0.008 * RATE)
            {
                candidates.push(octave);
            }
        }
    }
    Ok(candidates)
}

fn residual(sample: f64, anchor: f64, period: f64) -> f64 {
    let beats = ((sample - anchor) / period).round();
    sample - (anchor + beats * period)
}

fn phase_seeds(attacks: &[Attack], period: f64) -> Vec<f64> {
    let origin = attacks[attacks.len() / 2].sample;
    let step = period / PHASE_BINS as f64;
    let mut histogram = [0.0; PHASE_BINS];
    for attack in attacks {
        let phase = (attack.sample - origin).rem_euclid(period);
        histogram[((phase / step) as usize).min(PHASE_BINS - 1)] += attack.salience;
    }
    let mut evidence: [f64; PHASE_BINS] = std::array::from_fn(|i| {
        (0..5)
            .map(|j| histogram[(i + PHASE_BINS + j - 2) % PHASE_BINS])
            .sum()
    });
    let mut phases = Vec::new();
    for _ in 0..4 {
        let (i, &vote) = evidence
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(&a.0)))
            .unwrap();
        if vote <= 0.0 {
            break;
        }
        let center = origin + (i as f64 + 0.5) * step;
        let (shift, total) = attacks.iter().fold((0.0, 0.0), |(sum, weight), attack| {
            let error = residual(attack.sample, center, period);
            if error.abs() <= 2.5 * step {
                (sum + error * attack.salience, weight + attack.salience)
            } else {
                (sum, weight)
            }
        });
        phases.push(center + if total > 0.0 { shift / total } else { 0.0 });
        for j in 0..9 {
            evidence[(i + PHASE_BINS + j - 4) % PHASE_BINS] = 0.0;
        }
    }
    // Strong anchors across the selection rescue a valid local phase when a
    // coarse period drifts at the far end of a long recording.
    for chunk in attacks.chunks(attacks.len().div_ceil(3)) {
        if let Some(strong) = chunk.iter().max_by(|a, b| {
            a.salience
                .total_cmp(&b.salience)
                .then(b.sample.total_cmp(&a.sample))
        }) {
            if phases
                .iter()
                .all(|&phase| residual(strong.sample, phase, period).abs() > 0.015 * RATE)
            {
                phases.push(strong.sample);
            }
        }
    }
    phases
}

#[derive(Clone, Copy)]
struct Matched {
    index: i64,
    onset: Attack,
    error: f64,
}

fn assigned_attack(onset: Attack, period: f64, anchor: f64, tolerance: f64) -> Option<Matched> {
    let index = ((onset.sample - anchor) / period).round() as i64;
    let error = onset.sample - (anchor + index as f64 * period);
    if error.abs() > tolerance {
        return None;
    }
    Some(Matched {
        index,
        onset,
        error,
    })
}

fn assign(attacks: &[Attack], period: f64, anchor: f64, tolerance: f64) -> Vec<Matched> {
    let tolerance = tolerance.min(0.17 * period);
    let mut matched: Vec<Matched> = Vec::new();
    let quality = |m: &Matched| m.onset.salience * (1.0 - 0.40 * m.error.abs() / tolerance);
    for &onset in attacks {
        let Some(current) = assigned_attack(onset, period, anchor, tolerance) else {
            continue;
        };
        if let Some(previous) = matched
            .last_mut()
            .filter(|previous| previous.index == current.index)
        {
            if quality(&current) > quality(previous) {
                *previous = current;
            }
        } else {
            matched.push(current);
        }
    }
    matched
}

fn recenter(matched: &[Matched], tolerance: f64) -> Option<(f64, f64)> {
    if matched.len() < 3 {
        return None;
    }
    let weight =
        |m: &Matched| m.onset.salience * (1.0 - 0.65 * (m.error.abs() / tolerance).min(1.0));
    let (total, x, y) = matched.iter().fold((0.0, 0.0, 0.0), |(total, x, y), m| {
        let w = weight(m);
        (total + w, x + w * m.index as f64, y + w * m.onset.sample)
    });
    let (x, y) = (x / total, y / total);
    let (numerator, denominator) = matched.iter().fold((0.0, 0.0), |(n, d), m| {
        let dx = m.index as f64 - x;
        let w = weight(m);
        (n + w * dx * (m.onset.sample - y), d + w * dx * dx)
    });
    if denominator <= 0.0 {
        return None;
    }
    let period = numerator / denominator;
    (MIN_PERIOD * 0.985..=MAX_PERIOD * 1.015)
        .contains(&period)
        .then(|| {
            let p = period.clamp(MIN_PERIOD, MAX_PERIOD);
            (p, y - x * p)
        })
}

#[derive(Clone)]
struct Fit {
    period: f64,
    anchor: f64,
    first: i64,
    last: i64,
    score: f64,
    parity: [f64; 2],
}

fn fit(attacks: &[Attack], initial: f64, seed: f64, total_salience: f64) -> Option<Fit> {
    let (mut period, mut anchor) = (initial, seed);
    for tolerance in [FIT_TOLERANCE, FIT_TOLERANCE, FINAL_TOLERANCE] {
        let matches = assign(attacks, period, anchor, tolerance);
        let (next_period, next_anchor) = recenter(&matches, tolerance)?;
        if (next_period - initial).abs() > initial * 0.08 {
            return None;
        }
        (period, anchor) = (next_period, next_anchor);
    }
    let matches = assign(attacks, period, anchor, FINAL_TOLERANCE);
    let (first, last) = (matches.first()?, matches.last()?);
    if matches.len() < 6
        || last.onset.sample - first.onset.sample < 3.0 * RATE
        || matches
            .windows(2)
            .any(|pair| pair[1].index - pair[0].index > 3)
    {
        return None;
    }
    let slots = (last.index - first.index + 1) as usize;
    let precision = matches.len() as f64 / slots as f64;
    let matched_weight: f64 = matches.iter().map(|m| m.onset.salience).sum();
    let coverage = matched_weight / total_salience;
    if precision < 0.66 || coverage < 0.555 {
        return None;
    }
    let middle = (first.index + last.index) / 2;
    let left = matches.iter().filter(|m| m.index <= middle).count();
    if left < 3 || matches.len() - left < 3 {
        return None;
    }
    let mut distances: Vec<_> = matches.iter().map(|m| m.error.abs()).collect();
    distances.sort_unstable_by(f64::total_cmp);
    if distances[distances.len() * 9 / 10] > 0.037 * RATE {
        return None;
    }
    let mean_residual = matches
        .iter()
        .map(|m| m.error.abs() * m.onset.salience)
        .sum::<f64>()
        / matched_weight;
    let agreement = (1.0 - mean_residual / FINAL_TOLERANCE).clamp(0.0, 1.0);
    let mut parity = [0.0; 2];
    let mut parity_count = [0; 2];
    for m in &matches {
        parity[m.index.rem_euclid(2) as usize] += m.onset.salience;
    }
    for k in first.index..=last.index {
        parity_count[k.rem_euclid(2) as usize] += 1;
    }
    for i in 0..2 {
        parity[i] /= f64::from(parity_count[i].max(1));
    }
    Some(Fit {
        period,
        anchor,
        first: first.index,
        last: last.index,
        score: 0.46 * coverage + 0.34 * precision + 0.20 * agreement,
        parity,
    })
}

fn grid_point_near(reference: f64, fit: &Fit) -> f64 {
    reference - residual(reference, fit.anchor, fit.period)
}

fn equivalent(a: &Fit, b: &Fit, middle: f64) -> bool {
    (a.period - b.period).abs() <= a.period.min(b.period) * 0.009
        && residual(grid_point_near(middle, a), b.anchor, b.period).abs() <= 0.035 * RATE
}

fn octave_penalty(fast: &Fit, half: &Fit, middle: f64) -> f64 {
    if !(1.96..=2.04).contains(&(half.period / fast.period)) {
        return 0.0;
    }
    let slow_point = grid_point_near(middle, half);
    let k = ((slow_point - fast.anchor) / fast.period).round() as i64;
    if (slow_point - (fast.anchor + k as f64 * fast.period)).abs() > 0.042 * RATE {
        return 0.0;
    }
    let parity = k.rem_euclid(2) as usize;
    let strong = fast.parity[parity];
    let weak = fast.parity[1 - parity];
    // Only clearly weak subdivisions support halving. Two recurring and
    // substantially audible parities (e.g. kick and snare) are both evidence
    // for the faster grid, even when their timbres/novelty levels differ.
    // Ramp the penalty continuously from the weak-subdivision threshold;
    // slight accent imbalance cannot erase half the supported attacks.
    if strong <= 0.0 {
        0.0
    } else {
        let ratio = weak / strong;
        0.40 * (1.0 - ratio / 0.42).clamp(0.0, 1.0)
    }
}

fn rounded_grid_sample(fit: &Fit, index: i64) -> f64 {
    (fit.anchor + index as f64 * fit.period).round()
}

fn whole_quiet_window(
    frames: &[[f32; 2]],
    first: u64,
    second: u64,
    margin: u64,
    cancel: &AtomicBool,
) -> Result<bool> {
    if first >= second {
        return Ok(false);
    }
    let window = (|| {
        let start = usize::try_from(first.checked_sub(margin)?).ok()?;
        let end = usize::try_from(second.checked_add(margin)?.checked_add(1)?).ok()?;
        frames.get(start..end)
    })();
    let Some(window) = window else {
        // Never clip or pad a partially observed window to claim silence.
        return Ok(false);
    };
    for chunk in window.chunks(QUIET_SCAN_CHUNK) {
        check_cancel(cancel)?;
        if !chunk
            .iter()
            .all(|&[left, right]| left.abs() <= QUIET_PCM_LIMIT && right.abs() <= QUIET_PCM_LIMIT)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn earliest_silent_gap(
    attacks: &[Attack],
    fit: &Fit,
    frames: &[[f32; 2]],
    cancel: &AtomicBool,
) -> Result<Option<RhythmSilentGap>> {
    let tolerance = FINAL_TOLERANCE.min(0.17 * fit.period);
    let margin = (fit.period / 5.0).ceil() as u64;
    let mut previous = None;
    for (i, &onset) in attacks.iter().enumerate() {
        if i % QUIET_SCAN_CHUNK == 0 {
            check_cancel(cancel)?;
        }
        let Some(matched) = assigned_attack(onset, fit.period, fit.anchor, tolerance) else {
            continue;
        };
        let Some(left) = previous.replace(matched.index) else {
            continue;
        };
        // Attacks are chronological, and assign() keeps one per slot.
        // Which of several attacks wins inside a slot cannot change its
        // occupancy, so reuse the exact classifier with no extra buffer.
        if matched.index.checked_sub(left) != Some(3) {
            continue;
        }
        // The +1/+2 are strictly inside this checked three-slot span.
        // These are the same rounded, unshifted samples emitted by the grid.
        let first = rounded_grid_sample(fit, left + 1);
        let second = rounded_grid_sample(fit, left + 2);
        if first < 0.0 || second >= frames.len() as f64 || first >= second {
            continue;
        }
        let (first_missing_sample, second_missing_sample) = (first as u64, second as u64);
        // Two distinct gaps are separated by a matched beat; with p/5
        // margins these windows cannot overlap. At worst scan one PCM pass.
        if whole_quiet_window(
            frames,
            first_missing_sample,
            second_missing_sample,
            margin,
            cancel,
        )? {
            return Ok(Some(RhythmSilentGap {
                first_missing_sample,
                second_missing_sample,
            }));
        }
    }
    Ok(None)
}

fn infer_grid(
    onsets: &[RhythmOnset],
    frames: &[[f32; 2]],
    cancel: &AtomicBool,
) -> Result<(Option<RhythmGrid>, Option<RhythmSilentGap>)> {
    let length = frames.len();
    if onsets.len() < 6 || (length as f64) < 3.0 * RATE {
        return Ok((None, None));
    }
    let attacks: Vec<_> = onsets
        .iter()
        .map(|onset| Attack {
            sample: onset.sample as f64,
            salience: f64::from(onset.strength).powf(1.55),
        })
        .collect();
    let middle = (attacks[0].sample + attacks.last().unwrap().sample) / 2.0;
    let total_salience = attacks.iter().map(|a| a.salience).sum::<f64>();
    let mut fits: Vec<Fit> = Vec::new();
    for period in tempo_seeds(&attacks, cancel)? {
        check_cancel(cancel)?;
        for phase in phase_seeds(&attacks, period) {
            if let Some(candidate) = fit(&attacks, period, phase, total_salience) {
                if let Some(existing) = fits.iter_mut().find(|f| equivalent(f, &candidate, middle))
                {
                    if candidate.score > existing.score {
                        *existing = candidate;
                    }
                } else {
                    fits.push(candidate);
                }
            }
        }
    }
    let mut ranked: Vec<_> = fits
        .iter()
        .map(|f| {
            let penalty = fits
                .iter()
                .map(|other| octave_penalty(f, other, middle))
                .fold(0.0_f64, f64::max);
            (f.score - penalty, f)
        })
        .collect();
    ranked.sort_unstable_by(|(a, ap), (b, bp)| {
        b.total_cmp(a)
            .then(ap.period.total_cmp(&bp.period))
            .then(ap.anchor.total_cmp(&bp.anchor))
    });
    let Some(&(score, fit)) = ranked.first() else {
        return Ok((None, None));
    };
    let margin = ranked.get(1).map_or(0.20, |&(second, _)| score - second);
    if score < 0.68 || margin < 0.042 {
        return Ok((None, None));
    }
    let beats: Vec<_> = (fit.first..=fit.last)
        .map(|k| rounded_grid_sample(fit, k))
        .filter(|&sample| sample >= 0.0 && sample < length as f64)
        .map(|sample| sample as u64)
        .collect();
    let Some(&phase_sample) = beats.first() else {
        return Ok((None, None));
    };
    // Only the already accepted legacy winner can produce this reason.
    // Never refit, choose a runner-up, or emit a partial grid around a break.
    if let Some(gap) = earliest_silent_gap(&attacks, fit, frames, cancel)? {
        return Ok((None, Some(gap)));
    }
    Ok((
        Some(RhythmGrid {
            bpm: 60.0 * RATE / fit.period,
            phase_sample,
            period_samples: fit.period,
            beats,
            confidence: (score * 0.82 + (margin / 0.20).clamp(0.0, 1.0) * 0.18).clamp(0.0, 1.0)
                as f32,
        }),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(seconds: f64, hits: &[(f64, f32, bool)]) -> Vec<[f32; 2]> {
        let mut data = vec![[0.0; 2]; (seconds * RATE).round() as usize];
        let mut random = 0x4297_6f18_u32;
        for &(at, gain, hat) in hits {
            let start = (at * RATE).round() as usize;
            for i in 0..if hat { 1_800 } else { 3_900 } {
                let Some(out) = data.get_mut(start + i) else {
                    break;
                };
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                let noise = f64::from(random >> 16) / 32768.0 - 1.0;
                let t = i as f64 / RATE;
                let sound = if hat {
                    (noise * (-t * 94.0).exp()) as f32 * gain
                } else {
                    ((0.93 * (std::f64::consts::TAU * 88.0 * t).sin() * (-t * 48.0).exp())
                        + 0.19 * noise * (-t * 210.0).exp()) as f32
                        * gain
                };
                if hat {
                    out[1] += sound;
                } else {
                    // Exact opposite phase: a waveform downmix would erase it.
                    out[0] += sound;
                    out[1] -= sound;
                }
            }
        }
        data
    }

    #[test]
    fn metronome_picks_real_period_over_half_and_double_and_keeps_phase() {
        let phase = 0.173;
        let hits: Vec<_> = (0..18)
            .map(|i| (phase + i as f64 * 0.5, 0.8, false))
            .collect();
        let pcm = pcm(9.4, &hits);
        let cancel = AtomicBool::new(false);
        let result = analyze_rhythm(&pcm, &cancel).unwrap();
        let grid = result
            .grid
            .as_ref()
            .unwrap_or_else(|| panic!("no metronome grid: {:?}", result.onsets));
        assert!((grid.bpm - 120.0).abs() < 0.55, "{grid:?}");
        assert!(
            (grid.phase_sample as f64 / RATE - phase).abs() < 0.012,
            "{grid:?}"
        );
        assert_eq!(grid.beats.len(), 18);
        assert!((0.0..=1.0).contains(&grid.confidence));
        assert_eq!(result, analyze_rhythm(&pcm, &cancel).unwrap());
    }

    #[test]
    fn repeated_percussion_retains_grid_despite_jitter_missing_and_offbeat_attacks() {
        let beat = 60.0 / 90.0;
        let origin = 0.293;
        let jitter = [0.0, -0.024, 0.016, 0.031, -0.016, 0.021, -0.012, 0.0];
        let mut hits = Vec::new();
        for i in 0..18 {
            let at = origin + i as f64 * beat;
            if ![4, 12].contains(&i) {
                hits.push((at + jitter[i % jitter.len()], 0.82, false));
            }
            if i % 3 != 1 {
                hits.push((at + beat * 0.5, 0.31, true));
            }
        }
        hits.extend([(2.597, 0.35, true), (8.141, 0.30, true)]);
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let result = analyze_rhythm(&pcm(12.4, &hits), &AtomicBool::new(false)).unwrap();
        let grid = result
            .grid
            .as_ref()
            .unwrap_or_else(|| panic!("no complex grid: {:?}", result.onsets));
        assert!((grid.bpm - 90.0).abs() < 1.6, "{grid:?}");
        assert!(
            (grid.phase_sample as f64 / RATE - origin).abs() < 0.028,
            "{grid:?}"
        );
        assert_eq!(grid.beats.len(), 18);
        assert!(result.onsets.len() > grid.beats.len());
        for (i, &sample) in grid.beats.iter().enumerate() {
            assert!((sample as f64 / RATE - (origin + i as f64 * beat)).abs() < 0.033);
        }
    }

    #[test]
    fn octave_evidence_distinguishes_alternating_accents_from_weak_subdivisions() {
        let base = Fit {
            period: 0.5 * RATE,
            anchor: 5_000.0,
            first: 0,
            last: 20,
            score: 0.88,
            parity: [0.85, 0.40],
        };
        let half = Fit {
            period: RATE,
            ..base.clone()
        };
        assert_eq!(octave_penalty(&base, &half, 5_000.0), 0.0);
        let medium = Fit {
            parity: [0.65, 0.26],
            ..base.clone()
        };
        assert!(octave_penalty(&medium, &half, 5_000.0) < 0.025);
        let subdivision = Fit {
            parity: [0.85, 0.10],
            ..base
        };
        assert!(octave_penalty(&subdivision, &half, 5_000.0) > 0.26);
    }

    #[test]
    fn irregular_silence_and_short_hits_do_not_become_a_beat_grid() {
        let cancel = AtomicBool::new(false);
        let silent = analyze_rhythm(&pcm(4.0, &[]), &cancel).unwrap();
        assert!(silent.onsets.is_empty() && silent.grid.is_none());
        let uneven = [
            0.193, 0.51, 1.08, 1.975, 2.29, 3.41, 3.77, 4.32, 5.56, 6.14, 6.987, 7.19, 7.86, 8.52,
            9.95, 10.43, 11.31, 11.59,
        ];
        let hits: Vec<_> = uneven.iter().map(|&at| (at, 0.8, false)).collect();
        let result = analyze_rhythm(&pcm(12.1, &hits), &cancel).unwrap();
        assert!(result.onsets.len() >= 16, "{:?}", result.onsets);
        assert!(result.grid.is_none(), "false grid: {:?}", result.grid);
        let short: Vec<_> = (0..7).map(|i| (i as f64 * 0.36, 0.8, false)).collect();
        let result = analyze_rhythm(&pcm(2.7, &short), &cancel).unwrap();
        assert!(result.onsets.len() >= 6);
        assert!(result.grid.is_none());
    }

    fn test_fit(period: f64, anchor: f64, first: i64, last: i64) -> Fit {
        Fit {
            period,
            anchor,
            first,
            last,
            score: 0.9,
            parity: [1.0; 2],
        }
    }

    fn test_attack(sample: f64) -> Attack {
        Attack {
            sample,
            salience: 0.8,
        }
    }

    #[test]
    fn silent_gap_uses_rounded_positions_and_both_inclusive_stereo_edges() -> Result<()> {
        let stop = AtomicBool::new(false);
        let fit = test_fit(24_001.25, 48_000.35, -1, 2);
        let attacks = [test_attack(23_999.10), test_attack(96_002.85)];
        // Independent expected missing ordinals 0/1: 48,000.35→48,000,
        // 72,001.60→72,002; ceil(24,001.25 / 5)=4,801. Thus 76,803
        // is the last required pair, 76,804 is already outside.
        let expected = Some(RhythmSilentGap {
            first_missing_sample: 48_000,
            second_missing_sample: 72_002,
        });
        let quiet = 1.0_f32 / 32768.0;
        let above = f32::from_bits(quiet.to_bits() + 1);
        let mut frames = vec![[0.2, -0.2]; 100_000];
        frames[43_199..76_804].fill([-quiet, quiet]);
        assert_eq!(
            earliest_silent_gap(&attacks, &fit, &frames, &stop)?,
            expected
        );
        assert_eq!(
            earliest_silent_gap(&attacks, &fit, &frames[..76_804], &stop)?,
            expected
        );
        assert!(earliest_silent_gap(&attacks, &fit, &frames[..76_803], &stop)?.is_none());
        for (index, channel) in [(43_199, 0), (43_199, 1), (76_803, 0), (76_803, 1)] {
            frames[index][channel] = if channel == 0 { -above } else { above };
            assert!(earliest_silent_gap(&attacks, &fit, &frames, &stop)?.is_none());
            frames[index] = [-quiet, quiet];
        }
        assert!(!whole_quiet_window(&frames, 1, 2, 4_801, &stop)?);
        assert!(!whole_quiet_window(
            &frames,
            48_000,
            u64::MAX,
            4_801,
            &stop
        )?);
        assert!(!whole_quiet_window(&frames, 72_002, 48_000, 4_801, &stop)?);
        assert!(
            whole_quiet_window(&frames, 48_000, 72_002, 4_801, &AtomicBool::new(true)).is_err()
        );
        Ok(())
    }

    #[test]
    fn only_adjacent_final_assigned_slots_and_only_the_earliest_quiet_break() -> Result<()> {
        let stop = AtomicBool::new(false);
        let fit = test_fit(12_000.0, 12_000.0, 0, 6);
        // Duplicate slot 0 plus two possible two-slot gaps; the duplicate
        // cannot add or erase occupancy regardless of its fit salience.
        let attacks = [12_000.0, 12_100.0, 48_000.0, 84_000.0].map(test_attack);
        let mut frames = vec![[0.0, 0.0]; 90_000];
        assert_eq!(
            earliest_silent_gap(&attacks, &fit, &frames, &stop)?,
            Some(RhythmSilentGap {
                first_missing_sample: 24_000,
                second_missing_sample: 36_000,
            })
        );
        // A single above-threshold channel at the first included frame
        // rules out that window; the second remains eligible.
        frames[21_600][1] = -0.000_1;
        assert_eq!(
            earliest_silent_gap(&attacks, &fit, &frames, &stop)?,
            Some(RhythmSilentGap {
                first_missing_sample: 60_000,
                second_missing_sample: 72_000,
            })
        );
        let one_gap = [12_000.0, 36_000.0, 48_000.0].map(test_attack);
        let three_gap = [12_000.0, 60_000.0].map(test_attack);
        assert!(earliest_silent_gap(&one_gap, &fit, &frames, &stop)?.is_none());
        assert!(earliest_silent_gap(&three_gap, &fit, &frames, &stop)?.is_none());
        Ok(())
    }

    #[test]
    fn accepted_public_fit_yields_only_its_original_onsets_when_a_complete_gap_is_quiet(
    ) -> Result<()> {
        let stop = AtomicBool::new(false);
        let phase = 0.173;
        let hits: Vec<_> = (0..18)
            .filter(|&i| i != 7 && i != 8)
            .map(|i| (phase + i as f64 * 0.5, 0.8, false))
            .collect();
        let source = pcm(9.4, &hits);
        // A subaudible-ish single-channel bed above the specified exact
        // threshold cannot suppress the legacy winner or create evidence by
        // cancellation with the opposite (silent) channel.
        let mut control = source.clone();
        for pair in &mut control[170_000..207_000] {
            pair[1] = -2.0 / 32768.0;
        }
        let unmuted = analyze_rhythm(&control, &stop)?;
        assert!(unmuted.silent_gap.is_none());
        let grid = unmuted
            .grid
            .expect("legacy fit with two interior misses and a bed");
        assert_eq!(grid.beats.len(), 18);
        let original_onsets = extract_onsets(&source, &stop)?;
        let refused = analyze_rhythm(&source, &stop)?;
        assert!(refused.grid.is_none());
        let gap = refused
            .silent_gap
            .expect("no inferred markers across this quiet break");
        assert!(gap.first_missing_sample.abs_diff(176_304) < 720, "{gap:?}");
        assert!(gap.second_missing_sample.abs_diff(200_304) < 720, "{gap:?}");
        let bits = |onsets: &[RhythmOnset]| {
            onsets
                .iter()
                .map(|onset| (onset.sample, onset.strength.to_bits()))
                .collect::<Vec<_>>()
        };
        assert_eq!(bits(&refused.onsets), bits(&original_onsets));
        let silence = analyze_rhythm(&vec![[0.0; 2]; 3 * RHYTHM_SAMPLE_RATE as usize], &stop)?;
        assert!(silence.grid.is_none() && silence.silent_gap.is_none());
        Ok(())
    }

    #[test]
    fn finite_size_cancel_and_marker_validation() {
        assert!(analyze_rhythm(&[[0.0, f32::NAN]], &AtomicBool::new(false)).is_err());
        assert!(analyze_rhythm(&[], &AtomicBool::new(true)).is_err());
        assert!(analyze_rhythm(&[], &AtomicBool::new(false))
            .unwrap()
            .onsets
            .is_empty());
        assert!(validate_length(MAX_ANALYSIS_SAMPLES).is_ok());
        assert!(validate_length(MAX_ANALYSIS_SAMPLES + 1).is_err());
        let a = BeatMarker {
            id: 1,
            sample: MAX_BEAT_MARKER_SAMPLE,
        };
        let b = BeatMarker { id: 2, sample: 0 };
        validate_beat_markers(&[a, b]).unwrap();
        assert!(validate_beat_markers(&[a, a]).is_err());
        assert!(validate_beat_markers(&[a, BeatMarker { id: 2, ..a }]).is_err());
        assert!(validate_beat_markers(&[BeatMarker {
            sample: a.sample + 1,
            ..a
        }])
        .is_err());
        assert!(validate_beat_markers(&[BeatMarker { id: 0, ..a }]).is_err());
        assert!(validate_beat_markers(&vec![a; MAX_BEAT_MARKERS + 1]).is_err());
    }
}
