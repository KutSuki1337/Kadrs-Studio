//! Independent ground truth for the 48 kHz stereo rhythm analyzer.
//! These are original synthesized percussion performances, not commercial
//! recordings. The authored score supplies the checked tempo/phase; no test
//! uses the analyzer's internal gate, bins, or fit logic to make its oracle.

use anyhow::{ensure, Context, Result};
use kadrs::rhythm::{analyze_rhythm, RhythmAnalysis, RhythmGrid};
use std::f64::consts::TAU;
use std::sync::atomic::AtomicBool;

const RATE: u64 = 48_000;
const SAMPLES_PER_MS: u64 = RATE / 1_000;
const PHASE_120: u64 = 8_304;
const PERIOD_120: u64 = 24_000;
const PHASE_90: u64 = 10_513;
const PERIOD_90: u64 = 32_000;
const OMITTED: [usize; 3] = [5, 12, 18];
const SWING_MS: [i64; 24] = [
    0, 22, -31, 15, -24, 0, 31, -22, 13, -16, 23, -28, 0, 18, -27, 32, -15, 27, 0, -23, 20, -30,
    12, -8,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Voice {
    Kick,
    Snare,
    Hat,
    Tom,
}

#[derive(Clone, Copy)]
struct Strike {
    sample: u64,
    voice: Voice,
    amp: f64,
    pan: f64,
    main: bool,
}

impl Strike {
    fn new(sample: u64, voice: Voice, amp: f64, pan: f64, main: bool) -> Self {
        Self {
            sample,
            voice,
            amp,
            pan,
            main,
        }
    }
}

fn synth(out_len: u64, hits: &[Strike]) -> Vec<[f32; 2]> {
    let mut out = vec![[0.0; 2]; out_len as usize];
    for hit in hits {
        let duration_ms = match hit.voice {
            Voice::Kick => 103,
            Voice::Snare => 89,
            Voice::Hat => 41,
            Voice::Tom => 97,
        };
        let mut rand = match hit.voice {
            Voice::Kick => 0xc829_71b3_u32,
            Voice::Snare => 0x729e_a017_u32,
            Voice::Hat => 0x7f93_e73c_u32,
            Voice::Tom => 0x811a_2d41_u32,
        };
        let mut previous = 0.0;
        for i in 0..(duration_ms * SAMPLES_PER_MS).min(out_len - hit.sample) {
            let time = i as f64 / RATE as f64;
            let unit = (time * 1_000.0) / duration_ms as f64;
            let fade = (time * 1_100.0).min(1.0) * (1.0 - unit).min(0.10) * 10.0;
            rand ^= rand << 13;
            rand ^= rand >> 17;
            rand ^= rand << 5;
            let noise = rand as f64 * (2.0 / u32::MAX as f64) - 1.0;
            let high = (noise - previous) * 0.5;
            previous = noise;
            let osc = |hz: f64| (TAU * hz * time).sin();
            let x = match hit.voice {
                Voice::Kick => {
                    let bend = 49.0 * time + (88.0 / 46.0) * (1.0 - (-46.0 * time).exp());
                    0.86 * (TAU * bend).sin() * (-32.0 * time).exp()
                        + 0.14 * high * (-155.0 * time).exp()
                }
                Voice::Snare => {
                    0.69 * noise * (-62.0 * time).exp()
                        + 0.22 * osc(179.0) * (-54.0 * time).exp()
                        + 0.08 * osc(404.0) * (-155.0 * time).exp()
                }
                Voice::Hat => (0.73 * high + 0.24 * osc(5_953.0)) * (-116.0 * time).exp(),
                Voice::Tom => {
                    (0.67 * osc(231.0) + 0.21 * osc(503.0) + 0.10 * noise) * (-45.0 * time).exp()
                }
            };
            let x = x * hit.amp * fade;
            let frame = &mut out[(hit.sample + i) as usize];
            frame[0] += (x * (0.78 - 0.22 * hit.pan)) as f32;
            frame[1] += (x * (0.78 + 0.22 * hit.pan)) as f32;
        }
    }
    out
}

fn steady_120() -> Vec<Strike> {
    let mut hits = Vec::new();
    for i in 0..24 {
        let sample = PHASE_120 + PERIOD_120 * i;
        // Alternating bar accents make a supported half-time alternative;
        // weaker eighth-note hats supply periodic double-time evidence.
        hits.push(Strike::new(
            sample,
            Voice::Kick,
            if i % 2 == 0 { 0.88 } else { 0.76 },
            if i % 2 == 0 { -0.15 } else { 0.19 },
            true,
        ));
        hits.push(Strike::new(
            sample + PERIOD_120 / 2,
            Voice::Hat,
            0.25,
            0.68,
            false,
        ));
    }
    hits
}

fn performed_90() -> Vec<Strike> {
    let mut hits = Vec::new();
    for (i, jitter) in SWING_MS.into_iter().enumerate() {
        let at = PHASE_90 + PERIOD_90 * i as u64;
        if !OMITTED.contains(&i) {
            let played = at
                .checked_add_signed(jitter * SAMPLES_PER_MS as i64)
                .unwrap();
            let (sound, amp, pan) = match i % 4 {
                0 => (Voice::Kick, 0.94, -0.29),
                1 => (Voice::Snare, 0.83, 0.50),
                2 => (Voice::Kick, 0.87, 0.13),
                _ => (Voice::Snare, 0.79, -0.40),
            };
            hits.push(Strike::new(played, sound, amp, pan, true));
        }
        if [0, 2, 3, 6, 8, 11, 13, 16, 19, 21].contains(&i) {
            let tap = at + PERIOD_90 / 2 + i as u64 % 3 * 120;
            hits.push(Strike::new(tap, Voice::Hat, 0.31, 0.72, false));
        }
    }
    for (i, offset) in [(3, 7_000), (9, 23_000), (15, 7_500), (20, 23_600)] {
        hits.push(Strike::new(
            PHASE_90 + PERIOD_90 * i + offset,
            Voice::Tom,
            0.43,
            -0.72,
            false,
        ));
    }
    hits.sort_unstable_by_key(|hit| hit.sample);
    hits
}

// Independently seeded, fixed irregular times. Every item has the exact
// same waveform, level, pan and waveform count as the 90 BPM performance.
const IRREGULAR_MS: [u64; 35] = [
    83, 252, 410, 955, 1441, 1752, 2240, 2491, 2987, 3414, 3822, 4441, 4621, 4930, 5222, 5739,
    5945, 6524, 6762, 7289, 7711, 8382, 8618, 8831, 9269, 9866, 10524, 11267, 11463, 11740, 11870,
    12551, 13007, 13696, 14176,
];

fn samples(ms: u64) -> u64 {
    ms * SAMPLES_PER_MS
}

fn closest(stamps: &[u64], expected: u64) -> u64 {
    stamps
        .iter()
        .map(|sample| sample.abs_diff(expected))
        .min()
        .unwrap_or(u64::MAX)
}

fn quantile(stats: &mut [u64], numerator: usize, denominator: usize) -> u64 {
    assert!(!stats.is_empty());
    stats.sort_unstable();
    stats[((stats.len() - 1) * numerator).div_ceil(denominator)]
}

fn truth(phase: u64, period: u64, len: usize) -> Vec<u64> {
    (0..len).map(|i| phase + (i as u64) * period).collect()
}

fn run(pcm: &[[f32; 2]]) -> Result<RhythmAnalysis> {
    let analyzed = analyze_rhythm(pcm, &AtomicBool::new(false))?;
    ensure!(
        analyzed.onsets.iter().all(|onset| {
            onset.sample < pcm.len() as u64 && onset.strength.is_finite() && onset.strength >= 0.0
        }) && analyzed
            .onsets
            .windows(2)
            .all(|onset| onset[0].sample < onset[1].sample),
        "invalid/unsorted onset coordinates"
    );
    if let Some(grid) = &analyzed.grid {
        ensure!(
            grid.bpm.is_finite()
                && grid.bpm > 0.0
                && grid.period_samples.is_finite()
                && grid.period_samples > 0.0
                && (0.0..=1.0).contains(&grid.confidence)
                && grid.beats.iter().all(|sample| *sample < pcm.len() as u64)
                && grid.beats.windows(2).all(|pair| pair[0] < pair[1]),
            "invalid/unsorted grid coordinates"
        );
    }
    Ok(analyzed)
}

fn require_grid(
    analyzed: &RhythmAnalysis,
    expected: &[u64],
    bpm: f64,
    tempo_tol: f64,
    median_ms: u64,
    p90_ms: u64,
) -> Result<()> {
    let grid = analyzed
        .grid
        .as_ref()
        .with_context(|| format!("no grid at {bpm} BPM; {} onsets", analyzed.onsets.len()))?;
    ensure!(
        (grid.bpm - bpm).abs() <= tempo_tol,
        "expected {bpm}±{tempo_tol} BPM rather than octave aliases, got {:.3} BPM at phase {} ({} onsets)",
        grid.bpm, grid.phase_sample, analyzed.onsets.len()
    );
    ensure!(
        (grid.period_samples * grid.bpm - RATE as f64 * 60.0).abs() <= 100.0,
        "tempo and period disagree"
    );
    ensure!(
        closest(expected, grid.phase_sample) <= samples(p90_ms),
        "reported phase {} inconsistent with authored score around {}",
        grid.phase_sample,
        expected[0]
    );
    let interior = &expected[1..expected.len() - 1];
    let mut errors: Vec<u64> = interior.iter().map(|&s| closest(&grid.beats, s)).collect();
    let median = quantile(&mut errors, 1, 2);
    let p90 = quantile(&mut errors, 9, 10);
    ensure!(
        median <= samples(median_ms) && p90 <= samples(p90_ms),
        "{bpm} expected grid residual median {:.2} ms, p90 {:.2} ms; measured tempo {:.3}, phase {}, beats {:?}",
        median as f64 / SAMPLES_PER_MS as f64, p90 as f64 / SAMPLES_PER_MS as f64,
        grid.bpm, grid.phase_sample, grid.beats
    );
    let wrong = grid
        .beats
        .iter()
        .filter(|&&s| closest(expected, s) > samples(p90_ms))
        .count();
    ensure!(
        wrong <= 1,
        "{bpm} found {wrong} off-grid beat suggestions; probable subdivision confusion"
    );
    eprintln!(
        "authored {bpm} BPM: estimated {:.4} BPM, phase {} samples, beat residual median/p90 {:.2}/{:.2} ms, {} onsets / {} beat suggestions, confidence {:.3}",
        grid.bpm, grid.phase_sample, median as f64 / SAMPLES_PER_MS as f64,
        p90 as f64 / SAMPLES_PER_MS as f64, analyzed.onsets.len(), grid.beats.len(), grid.confidence
    );
    Ok(())
}

fn onset_samples(analyzed: &RhythmAnalysis) -> Vec<u64> {
    analyzed.onsets.iter().map(|event| event.sample).collect()
}

fn nearest_performance_hits(
    detections: &[u64],
    score: &[Strike],
    radius_ms: u64,
    main: bool,
) -> usize {
    score
        .iter()
        .filter(|hit| hit.main == main && closest(detections, hit.sample) <= samples(radius_ms))
        .count()
}

#[test]
fn selects_authored_120_phase_over_60_and_240_subdivision_aliases() -> Result<()> {
    let score = steady_120();
    let analyzed = run(&synth(12 * RATE, &score))?;
    let expected = truth(PHASE_120, PERIOD_120, 24);
    require_grid(&analyzed, &expected, 120.0, 0.8, 15, 24)?;
    let detections = onset_samples(&analyzed);
    ensure!(
        nearest_performance_hits(&detections, &score, 25, true) >= 21,
        "failed to detect main strikes independently of predicted grid"
    );
    ensure!(
        nearest_performance_hits(&detections, &score, 25, false) >= 12,
        "must recognize weaker eighth notes while selecting the quarter-note grid"
    );
    Ok(())
}

#[test]
fn tracks_90_bpm_with_performance_jitter_missing_beats_and_offbeat_onsets() -> Result<()> {
    let score = performed_90();
    let analyzed = run(&synth(samples(16_250), &score))?;
    let expected = truth(PHASE_90, PERIOD_90, SWING_MS.len());
    require_grid(&analyzed, &expected, 90.0, 2.0, 25, 45)?;
    let detections = onset_samples(&analyzed);
    ensure!(
        nearest_performance_hits(&detections, &score, 29, true) >= 16,
        "missed jittered primary strikes"
    );
    let RhythmGrid { beats, .. } = analyzed.grid.context("expected performed grid")?;
    let captured_offbeats = score
        .iter()
        .filter(|hit| {
            !hit.main
                && closest(&detections, hit.sample) <= samples(27)
                && closest(&beats, hit.sample) > samples(63)
        })
        .count();
    ensure!(
        captured_offbeats >= 3,
        "offbeat transients did not stay distinct from beat suggestions: {captured_offbeats}"
    );
    for i in OMITTED {
        ensure!(
            closest(&beats, expected[i]) <= samples(45),
            "no beat through omitted strike {i}"
        );
        ensure!(
            closest(&detections, expected[i]) > samples(49),
            "interpolated beat {i} was counted as a real onset"
        );
    }
    Ok(())
}

#[test]
fn same_percussion_without_recurrence_and_silence_do_not_sell_a_grid() -> Result<()> {
    let mut shuffled = performed_90();
    ensure!(
        shuffled.len() == IRREGULAR_MS.len(),
        "control must preserve all source impulses"
    );
    for (hit, time) in shuffled.iter_mut().zip(IRREGULAR_MS) {
        hit.sample = samples(time);
    }
    let irregular = run(&synth(samples(16_250), &shuffled))?;
    ensure!(
        irregular.onsets.len() >= 14,
        "irregular performance must still produce onsets"
    );
    ensure!(
        irregular.grid.is_none(),
        "guessing a beat grid from unrelated timings: {:?}",
        irregular.grid.as_ref().map(|g| (g.bpm, g.confidence))
    );
    let silence = run(&vec![[0.0; 2]; (12 * RATE) as usize])?;
    ensure!(
        silence.onsets.is_empty() && silence.grid.is_none(),
        "silence cannot support onsets or a beat grid"
    );
    eprintln!(
        "matched irregular percussion: {} onsets, no grid; absolute silence: no onsets/grid",
        irregular.onsets.len()
    );
    Ok(())
}
