//! Twin Drift analysis: estimate separate local screen drift from the
//! actual selected source pictures at an installed Graph seam. There is no
//! cross-source correspondence, subject tracking, or automatic XY phase.

use crate::{
    media::MediaTools,
    model::Clip,
    motion_dna::{MotionProfile, MotionQuality, MotionSourceClock},
    motion_dna_decode::decode_motion_similarity_pts,
    motion_dna_similarity_fit::fit_pts,
    motion_transition::{
        review_pair, MotionTransition, MotionTransitionSide, SourceStamp,
        MAX_MOTION_TRANSITION_GAP_MS, MAX_MOTION_TRANSITION_SPEED,
        MIN_MOTION_TRANSITION_CONFIDENCE, MIN_MOTION_TRANSITION_INTERVALS,
    },
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

// These tighter analysis thresholds are in actual fitted square pixels,
// not delivery canvas pixels. The persisted model stores normalized RMS.
const MAX_RMS_PX: f64 = 0.90;
const MAX_DEVIATION_PX: f64 = 1.70;
const MAX_STEP_DEVIATION_PX: f64 = 2.0;
const MAX_AXIS_VELOCITY: f64 = 0.75;
const MAX_LOG_ZOOM: f32 = 0.035;
const MAX_ROLL_DEG: f32 = 2.0;

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Twin Drift analysis canceled"
    );
    Ok(())
}

fn validate_observations(profile: &MotionProfile, window_ms: u64) -> Result<&MotionSourceClock> {
    profile
        .validate()
        .context("Invalid Twin Drift motion fit")?;
    let clock = profile
        .source_clock()
        .context("Twin Drift requires actual observed frame PTS")?;
    ensure!(
        profile.samples.len() > MIN_MOTION_TRANSITION_INTERVALS,
        "Twin Drift needs at least {MIN_MOTION_TRANSITION_INTERVALS} measured frame intervals per side"
    );
    let den = u128::from(clock.time_base_den);
    let unit = u128::from(clock.time_base_num) * 1000;
    let first = u128::try_from(clock.first_pts)? * unit;
    let elapsed = u128::from(*clock.ticks.last().expect("validated exact clock")) * unit;
    let last = first + elapsed;
    let end = u128::from(window_ms) * den;
    let edge_limit = u128::from(MAX_MOTION_TRANSITION_GAP_MS) * den;
    ensure!(
        last < end && first <= edge_limit && end - last <= edge_limit && elapsed * 5 >= end * 3,
        "Twin Drift source evidence does not reach both edges of the requested window"
    );
    for i in 1..profile.samples.len() {
        ensure!(
            profile.gap_at_most_ms(i - 1, i, MAX_MOTION_TRANSITION_GAP_MS),
            "Twin Drift observed a source PTS gap above {MAX_MOTION_TRANSITION_GAP_MS} ms"
        );
        let row = profile.samples[i];
        ensure!(
            row.quality != MotionQuality::Cut,
            "Twin Drift detected a cut in the source window"
        );
        ensure!(
            row.quality == MotionQuality::Measured && row.confidence >= MIN_MOTION_TRANSITION_CONFIDENCE,
            "Twin Drift has unreliable motion evidence (minimum confidence {MIN_MOTION_TRANSITION_CONFIDENCE:.2})"
        );
    }
    let geometry = &profile
        .similarity
        .as_ref()
        .expect("observed clock is a similarity")
        .samples;
    ensure!(
        geometry
            .iter()
            .all(|p| p.log2_zoom.abs() <= MAX_LOG_ZOOM && p.roll_deg.abs() <= MAX_ROLL_DEG),
        "Twin Drift window contains zoom or roll; only near-translation is supported"
    );
    Ok(clock)
}

#[derive(Clone, Copy)]
struct WeightedPoint {
    t: f64,
    x: f64,
    y: f64,
    weight: f64,
}

struct Velocity {
    x: f32,
    y: f32,
    residual: f32,
    confidence: f32,
}

/// Weighted regression of the actual selected-frame positions against exact
/// observed time deltas. Fit an intercept instead of forcing the anchor,
/// but keep the first measured interval's confidence for its weight. Test
/// all observations (including the largest and per-interval residual) after
/// fitting rather than throwing out inconvenient samples to pass the gate.
fn fit_velocity(
    profile: &MotionProfile,
    clock: &MotionSourceClock,
    width: u32,
    height: u32,
) -> Result<Velocity> {
    let seconds_per_tick = f64::from(clock.time_base_num) / f64::from(clock.time_base_den);
    let points: Vec<_> = profile
        .samples
        .iter()
        .zip(&clock.ticks)
        .enumerate()
        .map(|(i, (row, &tick))| WeightedPoint {
            t: tick as f64 * seconds_per_tick,
            x: f64::from(row.x),
            y: f64::from(row.y),
            weight: f64::from(if i == 0 {
                profile.samples[1].confidence
            } else {
                row.confidence
            }),
        })
        .collect();
    let (weight, mt, mx, my) = points.iter().fold((0.0, 0.0, 0.0, 0.0), |(w, t, x, y), p| {
        (
            w + p.weight,
            t + p.t * p.weight,
            x + p.x * p.weight,
            y + p.y * p.weight,
        )
    });
    let (mt, mx, my) = (mt / weight, mx / weight, my / weight);
    let (den, sx, sy) = points.iter().fold((0.0, 0.0, 0.0), |(n, x, y), p| {
        let a = p.weight * (p.t - mt);
        (n + a * (p.t - mt), x + a * (p.x - mx), y + a * (p.y - my))
    });
    ensure!(
        den > 0.0,
        "Twin Drift has no usable elapsed observation time"
    );
    let (vx, vy) = (sx / den, sy / den);
    ensure!(
        vx.abs() <= MAX_AXIS_VELOCITY
            && vy.abs() <= MAX_AXIS_VELOCITY
            && vx.hypot(vy) <= f64::from(MAX_MOTION_TRANSITION_SPEED),
        "Twin Drift source drift is too fast for this transition"
    );
    let (w, h) = (f64::from(width), f64::from(height));
    let mut total_px2 = 0.0;
    let mut total_norm2 = 0.0;
    let mut max_px: f64 = 0.0;
    for p in &points {
        let dt = p.t - mt;
        let (ex, ey) = (p.x - (mx + vx * dt), p.y - (my + vy * dt));
        let px = (ex * w).hypot(ey * h);
        total_norm2 += ex * ex + ey * ey;
        total_px2 += px * px;
        max_px = max_px.max(px);
    }
    let rms_px = (total_px2 / points.len() as f64).sqrt();
    ensure!(
        rms_px <= MAX_RMS_PX && max_px <= MAX_DEVIATION_PX,
        "Twin Drift source drift is nonlinear or jittery (fit residual {rms_px:.2} px RMS, {max_px:.2} px peak)"
    );
    let mut max_step: f64 = 0.0;
    for p in points.windows(2) {
        let dt = p[1].t - p[0].t;
        let ex = ((p[1].x - p[0].x) - vx * dt) * w;
        let ey = ((p[1].y - p[0].y) - vy * dt) * h;
        max_step = max_step.max(ex.hypot(ey));
    }
    ensure!(
        max_step <= MAX_STEP_DEVIATION_PX,
        "Twin Drift source drift is jittery between observed frames ({max_step:.2} px)"
    );
    let confidence = profile.samples[1..]
        .iter()
        .map(|p| p.confidence)
        .fold(1.0_f32, f32::min);
    Ok(Velocity {
        x: vx as f32,
        y: vy as f32,
        residual: (total_norm2 / points.len() as f64).sqrt() as f32,
        confidence,
    })
}

fn analyze_side(
    tools: &MediaTools,
    clip: &Clip,
    seek_ms: u64,
    window_ms: u64,
    stamp: SourceStamp,
    cancel: &AtomicBool,
) -> Result<MotionTransitionSide> {
    check_cancel(cancel)?;
    let decoded = decode_motion_similarity_pts(tools, &clip.media, seek_ms, window_ms, cancel)?;
    let (fit_width, fit_height) = (decoded.decoded.width, decoded.decoded.height);
    let profile = fit_pts(&decoded, cancel)?;
    let observed = validate_observations(&profile, window_ms)?;
    check_cancel(cancel)?;
    let velocity = fit_velocity(&profile, observed, fit_width, fit_height)?;
    Ok(MotionTransitionSide {
        clip_id: clip.id,
        in_ms: clip.in_ms,
        out_ms: clip.out_ms,
        seek_ms,
        window_ms,
        fit_width,
        fit_height,
        vx: velocity.x,
        vy: velocity.y,
        confidence: velocity.confidence,
        residual: velocity.residual,
        observed: observed.clone(),
        stamp,
    })
}

/// Analyze only the final A and first B windows of a legal original-media
/// Graph seam. The timeline and source files are read only, and settings
/// default to zero manual phase. Source stamps sample bounded byte ranges;
/// they catch changes to those ranges, not arbitrary unsampled mutations.
pub fn analyze_motion_transition(
    tools: &MediaTools,
    t: &Timeline,
    after_id: u64,
    cancel: &AtomicBool,
) -> Result<MotionTransition> {
    check_cancel(cancel)?;
    let pair = review_pair(t, after_id)?;
    let overlap = pair.overlap_ms;
    let seek_a = pair
        .a
        .out_ms
        .checked_sub(overlap)
        .context("Twin Drift left analysis window starts before source")?;
    let seek_b = pair.b.in_ms;
    let stamp_a =
        SourceStamp::read(&pair.a.media.path).context("Cannot stamp Twin Drift left source")?;
    check_cancel(cancel)?;
    let stamp_b =
        SourceStamp::read(&pair.b.media.path).context("Cannot stamp Twin Drift right source")?;
    let a = analyze_side(tools, pair.a, seek_a, overlap, stamp_a, cancel)
        .context("Twin Drift A tail analysis refused")?;
    let b = analyze_side(tools, pair.b, seek_b, overlap, stamp_b, cancel)
        .context("Twin Drift B head analysis refused")?;
    check_cancel(cancel)?;
    ensure!(
        SourceStamp::read(&pair.a.media.path).context("Cannot recheck Twin Drift left source")?
            == a.stamp,
        "Twin Drift left source changed during analysis"
    );
    check_cancel(cancel)?;
    ensure!(
        SourceStamp::read(&pair.b.media.path).context("Cannot recheck Twin Drift right source")?
            == b.stamp,
        "Twin Drift right source changed during analysis"
    );
    let result = MotionTransition {
        fps: t.base.fps,
        overlap_ms: overlap,
        a,
        b,
        strength: 1.0,
        phase_x: 0.0,
        phase_y: 0.0,
    };
    result
        .validate()
        .context("Invalid Twin Drift analysis result")?;
    check_cancel(cancel)?;
    Ok(result)
}
