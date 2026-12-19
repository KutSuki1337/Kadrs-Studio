//! Same-original XY follow evidence for an existing Temporal Brush stroke.
//! Temporal selection remains the ordinary Freeze/Delay prepass. This module
//! defines only the analyzed region, attachment guards, and the spatial delta
//! at a source time. It never edits brush paint or chooses a new donor frame.

use crate::model::Clip;
use crate::motion_dna::{MotionProfile, MotionQuality, MotionSourceClock};
use crate::motion_dna_decode::{MAX_MOTION_MS, MOTION_FPS, MOTION_HEIGHT, MOTION_WIDTH};
use crate::motion_transition::SourceStamp;
use crate::temporal_brush::{
    TemporalMode, TemporalStroke, MAX_TEMPORAL_DELAY_MS, MAX_TEMPORAL_TIME_MS,
};
use crate::timeline::Timeline;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

pub const MIN_TEMPORAL_FOLLOW_CONFIDENCE: f32 = 0.58;
pub const MAX_TEMPORAL_FOLLOW_GAP_MS: u32 = 125;
pub const MIN_TEMPORAL_FOLLOW_INTERVALS: usize = 4;

const SUPPORTED_FPS: [u32; 4] = [24, 30, 60, 120];
const MAX_SOURCE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const MIN_FIT_SIDE: u32 = 64;
const PADDING_MS: u64 = 500; // balanced, optional same-file context
const MAX_PARTICIPATING_ROLL_DELTA: f32 = 3.0;
const MAX_PARTICIPATING_LOG2_ZOOM_DELTA: f32 = 0.06;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "TemporalFollowWire")]
pub struct TemporalFollow {
    pub clip_id: u64,
    pub stroke_id: u64,
    pub trim_in_ms: u64,
    pub trim_out_ms: u64,
    pub stroke_start_ms: u64,
    pub stroke_end_ms: u64,
    pub mode: TemporalMode,
    /// Source millisecond at which the authored path is drawn as-is.
    pub reference_ms: u64,
    pub seek_ms: u64,
    pub window_ms: u64,
    pub fit_width: u32,
    pub fit_height: u32,
    pub profile: MotionProfile,
    pub source: SourceStamp,
    pub strength: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemporalFollowWire {
    clip_id: u64,
    stroke_id: u64,
    trim_in_ms: u64,
    trim_out_ms: u64,
    stroke_start_ms: u64,
    stroke_end_ms: u64,
    mode: TemporalMode,
    reference_ms: u64,
    seek_ms: u64,
    window_ms: u64,
    fit_width: u32,
    fit_height: u32,
    profile: MotionProfile,
    source: SourceStamp,
    strength: f32,
}

impl TryFrom<TemporalFollowWire> for TemporalFollow {
    type Error = anyhow::Error;

    fn try_from(w: TemporalFollowWire) -> Result<Self> {
        let result = Self {
            clip_id: w.clip_id,
            stroke_id: w.stroke_id,
            trim_in_ms: w.trim_in_ms,
            trim_out_ms: w.trim_out_ms,
            stroke_start_ms: w.stroke_start_ms,
            stroke_end_ms: w.stroke_end_ms,
            mode: w.mode,
            reference_ms: w.reference_ms,
            seek_ms: w.seek_ms,
            window_ms: w.window_ms,
            fit_width: w.fit_width,
            fit_height: w.fit_height,
            profile: w.profile,
            source: w.source,
            strength: w.strength,
        };
        result.validate()?;
        Ok(result)
    }
}

#[derive(Debug)]
pub struct FollowRequest<'a> {
    pub clip: &'a Clip,
    pub stroke: &'a TemporalStroke,
    pub reference_ms: u64,
    pub seek_ms: u64,
    pub window_ms: u64,
}

/// Nonnegative absolute source time, in milliseconds. The output frame grid
/// and the observed source clock can have different denominators.
#[derive(Clone, Copy)]
struct Time {
    num: u128,
    den: u128,
}

impl Time {
    fn ms(ms: u64) -> Self {
        Self {
            num: u128::from(ms),
            den: 1,
        }
    }

    fn frame(trim_in_ms: u64, fps: u32, frame: u64) -> Self {
        let den = u128::from(fps);
        Self {
            num: u128::from(trim_in_ms) * den + u128::from(frame) * 1000,
            den,
        }
    }

    fn cmp(self, other: Self) -> Ordering {
        (self.num * other.den).cmp(&(other.num * self.den))
    }

    fn floor_ms(self) -> u64 {
        (self.num / self.den) as u64
    }
}

#[derive(Clone, Copy)]
struct Coverage {
    first: Time,
    last: Time,
}

impl Coverage {
    fn insert(&mut self, time: Time) {
        if time.cmp(self.first).is_lt() {
            self.first = time;
        }
        if time.cmp(self.last).is_gt() {
            self.last = time;
        }
    }
}

/// Model-side half-open recipients and same-clip donors for every supported
/// output grid, plus the exact source millisecond of the author reference.
/// Absolute program rounding can differ from the ideal clip extent; the
/// renderer still requires every actual scheduled sample on its final grid.
fn required_coverage(
    trim_in: u64,
    trim_out: u64,
    stroke_start: u64,
    stroke_end: u64,
    mode: TemporalMode,
    reference: u64,
) -> Result<Coverage> {
    ensure!(
        trim_in < trim_out
            && trim_out <= MAX_SOURCE_MS
            && stroke_start < stroke_end
            && stroke_end <= MAX_TEMPORAL_TIME_MS,
        "Temporal Follow requires a valid original trim and stroke time range"
    );
    let active_in = trim_in.max(stroke_start);
    let active_out = trim_out.min(stroke_end);
    ensure!(
        active_in <= reference && reference < active_out,
        "Temporal Follow reference must lie inside the visible half-open brush interval"
    );
    match mode {
        TemporalMode::Freeze { anchor_ms } => ensure!(
            anchor_ms <= MAX_TEMPORAL_TIME_MS,
            "Temporal Follow Freeze anchor is out of bounds"
        ),
        TemporalMode::Delay { delay_ms } => ensure!(
            (1..=MAX_TEMPORAL_DELAY_MS).contains(&delay_ms),
            "Temporal Follow Delay must be 1–1000 ms"
        ),
        TemporalMode::ReverseFrames { .. } => bail!("Реверс кисти пока не поддерживает Follow XY"),
        TemporalMode::HalfSpeedFrames { .. } => {
            bail!("Локальная полускорость кисти пока не поддерживает Follow XY")
        }
        TemporalMode::DoubleSpeedFrames { .. } => {
            bail!("Локальная двойная скорость кисти пока не поддерживает Follow XY")
        }
        TemporalMode::FrameEcho { .. } => {
            bail!("Эхо кадра пока не поддерживает Follow XY")
        }
    }
    let origin = Time::ms(reference);
    let mut hull = Coverage {
        first: origin,
        last: origin,
    };
    let mut displayable = false;
    for fps in SUPPORTED_FPS {
        let rate = u64::from(fps);
        let ceil = |ms: u64| (ms * rate).div_ceil(1000);
        let floor = |ms: u64| ms * rate / 1000;
        let full = ceil(trim_out - trim_in);
        let short = floor(trim_out - trim_in).max(1);
        let first = ceil(active_in - trim_in).min(full);
        let end = ceil(active_out - trim_in).min(full);
        if first >= end {
            continue;
        }
        displayable = true;
        hull.insert(Time::frame(trim_in, fps, first));
        hull.insert(Time::frame(trim_in, fps, end - 1));
        match mode {
            TemporalMode::Freeze { anchor_ms } => {
                let donor = floor(anchor_ms.clamp(trim_in, trim_out - 1) - trim_in);
                // Normal rounded span length is floor/ceil of source duration.
                // Include both possible end clamps without borrowing a frame.
                for length in [short, full] {
                    hull.insert(Time::frame(trim_in, fps, donor.min(length - 1)));
                }
            }
            TemporalMode::Delay { delay_ms } => {
                let delay = ceil(delay_ms).max(1);
                hull.insert(Time::frame(trim_in, fps, first.saturating_sub(delay)));
                hull.insert(Time::frame(trim_in, fps, (end - 1).saturating_sub(delay)));
            }
            TemporalMode::ReverseFrames { .. } => {
                bail!("Реверс кисти пока не поддерживает Follow XY")
            }
            TemporalMode::HalfSpeedFrames { .. } => {
                bail!("Локальная полускорость кисти пока не поддерживает Follow XY")
            }
            TemporalMode::DoubleSpeedFrames { .. } => {
                bail!("Локальная двойная скорость кисти пока не поддерживает Follow XY")
            }
            TemporalMode::FrameEcho { .. } => {
                bail!("Эхо кадра пока не поддерживает Follow XY")
            }
        }
    }
    ensure!(
        displayable,
        "Temporal Follow brush has no whole displayed frames"
    );
    Ok(hull)
}

/// Check selection and compute an exact, deterministic source seek window.
/// This does not read files, create work, or check V1 edit locks (which
/// govern Apply, not playback). Context outside trim is used for analysis
/// only, never as a donor. The original local asset is checked by analysis.
pub fn request_for(
    t: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    reference_ms: u64,
) -> Result<FollowRequest<'_>> {
    ensure!(
        SUPPORTED_FPS.contains(&t.base.fps),
        "Temporal Follow supports project FPS 24, 30, 60 or 120"
    );
    let clip = t
        .base
        .clips
        .iter()
        .find(|clip| clip.id == clip_id)
        .context("Temporal Follow needs an existing original V1 clip")?;
    ensure!(
        t.temporal_enabled(clip_id),
        "Temporal Follow needs an ordinary forward 1× V1 clip on the legacy clock"
    );
    ensure!(
        clip.id != 0 && clip.media.path.is_absolute() && clip.out_ms <= clip.media.duration_ms,
        "Temporal Follow needs a valid trim of an absolute local original"
    );
    let stroke = t
        .temporal_strokes_for(clip_id)
        .iter()
        .find(|stroke| stroke.id == stroke_id)
        .context("Temporal Follow needs an already-saved brush on the selected clip")?;
    stroke.validate()?;
    ensure!(
        stroke.strength > 0.0,
        "Temporal Follow needs a visible nonzero brush"
    );
    let hull = required_coverage(
        clip.in_ms,
        clip.out_ms,
        stroke.start_ms,
        stroke.end_ms,
        stroke.mode,
        reference_ms,
    )?;
    let frame_edge = |ms: u64| ((ms - clip.in_ms) * u64::from(t.base.fps)).div_ceil(1000);
    ensure!(
        frame_edge(stroke.start_ms.max(clip.in_ms)) < frame_edge(stroke.end_ms.min(clip.out_ms)),
        "Temporal Follow brush has no whole displayed frames at the current FPS"
    );
    let start = hull.first.floor_ms();
    let end = hull.last.floor_ms() + 1; // selected windows are half-open
    let source_cap = clip.media.duration_ms.min(MAX_SOURCE_MS);
    ensure!(
        end <= source_cap && end - start <= MAX_MOTION_MS,
        "Temporal Follow active/ref/donor coverage exceeds the eight-second source window"
    );
    let padding = PADDING_MS.min(MAX_MOTION_MS - (end - start));
    let available_right = source_cap - end;
    let left = (padding / 2).min(start);
    let right = (padding - left).min(available_right);
    let left = (padding - right).min(start);
    let seek_ms = start - left;
    let window_ms = (end + right) - seek_ms;
    Ok(FollowRequest {
        clip,
        stroke,
        reference_ms,
        seek_ms,
        window_ms,
    })
}

#[derive(Clone, Copy)]
struct Bracket {
    left: usize,
    right: usize,
}

impl TemporalFollow {
    /// Validate stored evidence, independently from current placement or source
    /// path. Old or legitimately stale data remain intelligible to the editor.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.clip_id != 0 && self.stroke_id != 0 && (0.0..=1.0).contains(&self.strength),
            "Temporal Follow needs valid clip/brush IDs and strength 0–1"
        );
        ensure!(
            (MIN_FIT_SIDE..=MOTION_WIDTH).contains(&self.fit_width)
                && (MIN_FIT_SIDE..=MOTION_HEIGHT).contains(&self.fit_height)
                && (self.fit_width == MOTION_WIDTH || self.fit_height == MOTION_HEIGHT),
            "Temporal Follow needs the actual fitted square-pixel analysis raster"
        );
        let hull = required_coverage(
            self.trim_in_ms,
            self.trim_out_ms,
            self.stroke_start_ms,
            self.stroke_end_ms,
            self.mode,
            self.reference_ms,
        )?;
        ensure!(
            (1..=MAX_MOTION_MS).contains(&self.window_ms)
                && self.seek_ms.checked_add(self.window_ms).is_some_and(|end| {
                    end <= MAX_SOURCE_MS && Time::ms(end).cmp(hull.last).is_gt()
                })
                && !Time::ms(self.seek_ms).cmp(hull.first).is_gt(),
            "Temporal Follow seek window does not contain the required active/ref/donor range"
        );
        self.source.validate()?;
        self.profile
            .validate()
            .context("Invalid Temporal Follow Motion DNA profile")?;
        let clock = self
            .clock()
            .context("Temporal Follow needs original observed integer source PTS and XY")?;
        let max = (self.window_ms * u64::from(MOTION_FPS)).div_ceil(1000) as usize;
        let n = clock.ticks.len();
        ensure!(
            (MIN_TEMPORAL_FOLLOW_INTERVALS + 1..=max).contains(&n),
            "Temporal Follow needs at least four genuine measured intervals within the bounded source window"
        );
        let end = Time::ms(self.seek_ms + self.window_ms);
        ensure!(
            self.observed_time(clock, n - 1)
                .is_some_and(|last| last.cmp(end).is_lt()),
            "Temporal Follow observed source PTS exceed the half-open seek window"
        );
        let den = u128::from(clock.time_base_den);
        let num = u128::from(clock.time_base_num);
        let first = u128::try_from(clock.first_pts)?;
        for pair in clock.ticks.windows(2) {
            let bucket = |tick| (first + u128::from(tick)) * num * u128::from(MOTION_FPS) / den;
            ensure!(
                u128::from(pair[1] - pair[0]) * num * 24 >= den
                    && bucket(pair[0]) < bucket(pair[1]),
                "Temporal Follow observed pictures repeat a 12 Hz bucket or are too close"
            );
        }
        let lo = self.bracket(clock, hull.first).context(
            "Temporal Follow observations do not reach the earliest active/ref/donor time",
        )?;
        let hi = self.bracket(clock, hull.last).context(
            "Temporal Follow observations do not reach the latest active/ref/donor time",
        )?;
        ensure!(
            (lo.left + 1..=hi.right).all(|right| self.trusted(clock, right)),
            "Temporal Follow active/ref/donor range crosses a cut, weak evidence or a source gap above 125 ms"
        );
        let mut left = lo.left;
        let mut right = hi.right;
        // Count enough actual measured intervals, but do not reject an
        // unrelated cut elsewhere in the padded analysis window.
        while right - left < MIN_TEMPORAL_FOLLOW_INTERVALS {
            if left > 0 && self.trusted(clock, left) {
                left -= 1;
            } else if right + 1 < n && self.trusted(clock, right + 1) {
                right += 1;
            } else {
                break;
            }
        }
        ensure!(
            right - left >= MIN_TEMPORAL_FOLLOW_INTERVALS,
            "Temporal Follow needs four contiguous reliably measured source intervals near the brush"
        );
        ensure!(
            self.shape_stable(left, right),
            "Temporal Follow only translates; the participating source span has too much zoom or roll"
        );
        Ok(())
    }

    /// Pure geometry/attachment match. Path-independent source identity is
    /// checked separately with sources_match at Apply/render.
    pub fn matches_timeline(&self, t: &Timeline, clip_id: u64, stroke_id: u64) -> bool {
        self.clip_id == clip_id
            && self.stroke_id == stroke_id
            && self.validate().is_ok()
            && request_for(t, clip_id, stroke_id, self.reference_ms).is_ok_and(|r| {
                self.trim_in_ms == r.clip.in_ms
                    && self.trim_out_ms == r.clip.out_ms
                    && self.stroke_start_ms == r.stroke.start_ms
                    && self.stroke_end_ms == r.stroke.end_ms
                    && self.mode == r.stroke.mode
                    && self.seek_ms == r.seek_ms
                    && self.window_ms == r.window_ms
            })
    }

    /// Read one bounded sample fingerprint; no FFmpeg, source or project writes.
    pub fn sources_match(&self, clip: &Clip) -> bool {
        self.clip_id == clip.id
            && self.trim_in_ms == clip.in_ms
            && self.trim_out_ms == clip.out_ms
            && SourceStamp::read(&clip.media.path).is_ok_and(|stamp| stamp == self.source)
    }

    /// Exact ordinal of the existing normalized clip. May be an active
    /// recipient or a same-clip donor outside the brush's active interval.
    pub fn source_offset_at_frame(&self, fps: u32, clip_local_frame: u64) -> Option<[f64; 2]> {
        if !SUPPORTED_FPS.contains(&fps) {
            return None;
        }
        self.offset(Time::frame(self.trim_in_ms, fps, clip_local_frame))
    }

    /// Exact source millisecond, useful for a guide. The same temporal
    /// interpolation/no-extrapolation rule applies as for rendered frames.
    pub fn source_offset_at_ms(&self, source_ms: u64) -> Option<[f64; 2]> {
        self.offset(Time::ms(source_ms))
    }

    fn clock(&self) -> Option<&MotionSourceClock> {
        let similarity = self.profile.similarity.as_ref()?;
        let c = similarity.source_clock.as_ref()?;
        (similarity.translation_enabled
            && c.ticks.len() == self.profile.samples.len()
            && c.ticks.len() >= 2
            && c.first_pts >= 0
            && (1..=i32::MAX as u32).contains(&c.time_base_num)
            && (1..=i32::MAX as u32).contains(&c.time_base_den))
        .then_some(c)
    }

    fn observed_time(&self, c: &MotionSourceClock, index: usize) -> Option<Time> {
        let den = u128::from(c.time_base_den);
        let pts = u128::try_from(c.first_pts).ok()? + u128::from(*c.ticks.get(index)?);
        let num = u128::from(self.seek_ms) * den + pts * u128::from(c.time_base_num) * 1000;
        Some(Time { num, den })
    }

    fn bracket(&self, c: &MotionSourceClock, time: Time) -> Option<Bracket> {
        let first = self.observed_time(c, 0)?;
        let last = self.observed_time(c, c.ticks.len().checked_sub(1)?)?;
        if time.cmp(first).is_lt() || time.cmp(last).is_gt() {
            return None;
        }
        // The clock layout has already been checked on attach. Keep the
        // comparator exact in rational millisecond units.
        let next = c.ticks.partition_point(|&tick| {
            let den = u128::from(c.time_base_den);
            let pts = (c.first_pts as u128) + u128::from(tick);
            let num = u128::from(self.seek_ms) * den + pts * u128::from(c.time_base_num) * 1000;
            Time { num, den }.cmp(time).is_lt()
        });
        let observed = self.observed_time(c, next)?;
        if observed.cmp(time).is_eq() {
            Some(Bracket {
                left: next,
                right: next,
            })
        } else {
            Some(Bracket {
                left: next.checked_sub(1)?,
                right: next,
            })
        }
    }

    #[inline]
    fn trusted(&self, c: &MotionSourceClock, right: usize) -> bool {
        if right == 0 {
            return false;
        }
        self.profile.samples.get(right).is_some_and(|sample| {
            sample.quality == MotionQuality::Measured
                && (MIN_TEMPORAL_FOLLOW_CONFIDENCE..=1.0).contains(&sample.confidence)
        }) && c.gap_at_most_ms(right - 1, right, MAX_TEMPORAL_FOLLOW_GAP_MS)
    }

    // Similarity is used only to decline excessive shape change. It is never
    // applied to the paint or donor. Independent irrelevant padding may
    // contain motion that doesn't participate in the spatial relationship.
    fn shape_stable(&self, from: usize, to: usize) -> bool {
        let Some(samples) = self
            .profile
            .similarity
            .as_ref()
            .and_then(|s| s.samples.get(from..=to))
        else {
            return false;
        };
        let (mut roll_min, mut roll_max) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut zoom_min, mut zoom_max) = (f32::INFINITY, f32::NEG_INFINITY);
        for sample in samples {
            if !sample.roll_deg.is_finite() || !sample.log2_zoom.is_finite() {
                return false;
            }
            roll_min = roll_min.min(sample.roll_deg);
            roll_max = roll_max.max(sample.roll_deg);
            zoom_min = zoom_min.min(sample.log2_zoom);
            zoom_max = zoom_max.max(sample.log2_zoom);
        }
        roll_max - roll_min <= MAX_PARTICIPATING_ROLL_DELTA
            && zoom_max - zoom_min <= MAX_PARTICIPATING_LOG2_ZOOM_DELTA
    }

    fn pose(&self, c: &MotionSourceClock, bracket: Bracket, time: Time) -> Option<[f64; 2]> {
        let left = self.profile.samples.get(bracket.left)?;
        let (x, y) = (f64::from(left.x), f64::from(left.y));
        if bracket.left == bracket.right {
            return (x.is_finite() && y.is_finite()).then_some([x, y]);
        }
        let right = self.profile.samples.get(bracket.right)?;
        let low = self.observed_time(c, bracket.left)?;
        let high = self.observed_time(c, bracket.right)?;
        let numerator = (time.num * low.den).checked_sub(low.num * time.den)?;
        let denominator = high.num.checked_sub(low.num)?.checked_mul(time.den)?;
        if denominator == 0 || numerator > denominator {
            return None;
        }
        let f = numerator as f64 / denominator as f64;
        let xy = [
            x + (f64::from(right.x) - x) * f,
            y + (f64::from(right.y) - y) * f,
        ];
        xy.iter().all(|c| c.is_finite()).then_some(xy)
    }

    fn offset(&self, time: Time) -> Option<[f64; 2]> {
        let reference = Time::ms(self.reference_ms);
        let inside_trim = |p: Time| {
            !p.cmp(Time::ms(self.trim_in_ms)).is_lt() && p.cmp(Time::ms(self.trim_out_ms)).is_lt()
        };
        if !(0.0..=1.0).contains(&self.strength) || !inside_trim(time) || !inside_trim(reference) {
            return None;
        }
        let c = self.clock()?;
        let ref_indices = self.bracket(c, reference)?;
        let indices = self.bracket(c, time)?;
        // Guides may request a time beyond the required validation hull.
        // Do not connect positions across an unmeasured interval or cut.
        let from = indices.left.min(ref_indices.left);
        let to = indices.right.max(ref_indices.right);
        if !(from + 1..=to).all(|right| self.trusted(c, right)) || !self.shape_stable(from, to) {
            return None;
        }
        let anchor = self.pose(c, ref_indices, reference)?;
        let at = self.pose(c, indices, time)?;
        let strength = f64::from(self.strength);
        Some([
            (at[0] - anchor[0]) * strength,
            (at[1] - anchor[1]) * strength,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Media;
    use crate::motion_dna::{MotionSample, MotionSimilarity, SimilaritySample};
    use crate::retime::Retime;
    use crate::temporal_brush::BrushPoint;
    use serde_json::json;
    use std::{fs, path::Path};

    const ID: u64 = 13;

    fn fixture(root: &Path, mode: TemporalMode) -> Result<(Timeline, u64)> {
        let mut t = Timeline::default();
        t.base.fps = 24;
        let id = t.append_video(Media {
            path: root.join("local same original #a.mp4"),
            duration_ms: 12_000,
            has_audio: true,
        })?;
        t.trim_video(0, 313, 2713)?;
        t.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                id: ID,
                start_ms: 801,
                end_ms: 1701,
                mode,
                points: vec![BrushPoint { x: 0.3, y: 0.2 }],
                radius: 0.07,
                feather: 0.5,
                strength: 0.9,
            }],
        )?;
        Ok((t, id))
    }

    fn binding(t: &Timeline, clip_id: u64) -> Result<TemporalFollow> {
        let r = request_for(t, clip_id, ID, 801)?;
        let ticks: Vec<u64> = (0..20).map(|i| i * 2000 + i % 2 * 120).collect();
        let samples = ticks
            .iter()
            .enumerate()
            .map(|(i, &tick)| {
                let time = tick as f64 / 24000.0;
                MotionSample {
                    at_ms: ((tick * 1000 + 12000) / 24000) as u32,
                    x: (time * 0.42) as f32,
                    y: (time * -0.17) as f32,
                    confidence: if i == 0 { 1.0 } else { 0.8 },
                    quality: if i == 0 {
                        MotionQuality::Anchor
                    } else {
                        MotionQuality::Measured
                    },
                }
            })
            .collect::<Vec<_>>();
        Ok(TemporalFollow {
            clip_id,
            stroke_id: ID,
            trim_in_ms: r.clip.in_ms,
            trim_out_ms: r.clip.out_ms,
            stroke_start_ms: r.stroke.start_ms,
            stroke_end_ms: r.stroke.end_ms,
            mode: r.stroke.mode,
            reference_ms: r.reference_ms,
            seek_ms: r.seek_ms,
            window_ms: r.window_ms,
            fit_width: 320,
            fit_height: 180,
            profile: MotionProfile {
                similarity: Some(MotionSimilarity {
                    translation_enabled: true,
                    zoom_enabled: false,
                    roll_enabled: false,
                    samples: vec![
                        SimilaritySample {
                            log2_zoom: 0.0,
                            roll_deg: 0.0
                        };
                        samples.len()
                    ],
                    source_clock: Some(MotionSourceClock {
                        first_pts: 400,
                        time_base_num: 1,
                        time_base_den: 24_000,
                        ticks,
                    }),
                }),
                samples,
            },
            source: SourceStamp::read(&r.clip.media.path)?,
            strength: 0.65,
        })
    }

    #[test]
    fn follow_refuses_frame_echo_before_deriving_coverage() {
        let mode = TemporalMode::FrameEcho {
            fps: 120,
            start_frame: 119,
            end_frame: 124,
            delay_frames: 4,
            mix_permille: 700,
            mix_end_permille: None,
        };
        let (left, right) =
            crate::temporal_brush::frame_echo_frame_shadow(120, 119, 124, 4, 700).unwrap();
        let issue = required_coverage(0, 2_000, left, right, mode, 1_000)
            .err()
            .expect("Frame Echo cannot derive Follow coverage");
        assert!(issue.to_string().contains("Эхо кадра"));
        assert!(required_coverage(
            0,
            2_000,
            left,
            right,
            TemporalMode::Freeze { anchor_ms: 1_000 },
            1_000
        )
        .is_ok());
    }

    #[test]
    fn follow_refuses_double_speed_before_deriving_donor_coverage() {
        let mode = TemporalMode::DoubleSpeedFrames {
            fps: 120,
            start_frame: 119,
            end_frame: 124,
        };
        let (left, right) =
            crate::temporal_brush::double_speed_frame_shadow(120, 119, 124).unwrap();
        let issue = required_coverage(0, 2_000, left, right, mode, 1_000)
            .err()
            .expect("double speed cannot derive Follow coverage");
        assert!(issue.to_string().contains("двойная скорость"));
        // Same otherwise valid input with the old supported mode.
        assert!(required_coverage(
            0,
            2_000,
            left,
            right,
            TemporalMode::Delay { delay_ms: 90 },
            1_000
        )
        .is_ok());
    }

    #[test]
    fn pure_request_contains_real_freeze_and_delay_donors_on_all_supported_grids() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut t, id) = fixture(temp.path(), TemporalMode::Freeze { anchor_ms: 490 })?;
        assert!(!t.base.clips[0].media.path.exists());
        for fps in [24, 30, 60, 120] {
            t.base.fps = fps;
            let r = request_for(&t, id, ID, 801)?;
            // Minimum 479⅔ms from floor donor frame 4 at 24p.
            // Maximum 1696⅓ms from half-open brush current frame 166 at 120p.
            assert_eq!((r.reference_ms, r.seek_ms, r.window_ms), (801, 229, 1718));
            assert_eq!(r.stroke.mode, TemporalMode::Freeze { anchor_ms: 490 });
        }
        let mut delayed = t.temporal_strokes_for(id).to_vec();
        delayed[0].mode = TemporalMode::Delay { delay_ms: 1000 };
        t.set_temporal_strokes(id, delayed)?;
        let r = request_for(&t, id, ID, 801)?;
        assert_eq!((r.seek_ms, r.window_ms), (63, 1884)); // saturating donor is source trim 313
        assert!(request_for(&t, id, ID, 1701).is_err());
        assert!(request_for(&t, id, ID, 800).is_err());
        assert!(request_for(&t, id, ID + 1, 801).is_err());
        let mut wide = t.clone();
        wide.trim_video(0, 313, 11_000)?;
        let mut brush = wide.temporal_strokes_for(id).to_vec();
        brush[0].end_ms = 10_000;
        brush[0].mode = TemporalMode::Freeze { anchor_ms: 313 };
        wide.set_temporal_strokes(id, brush)?;
        assert!(
            format!("{:#}", request_for(&wide, id, ID, 801).unwrap_err()).contains("eight-second")
        );
        t.base.fps = 25;
        assert!(request_for(&t, id, ID, 801).is_err());
        Ok(())
    }

    #[test]
    fn exact_nonzero_origin_and_irregular_ticks_give_same_analytic_xy_on_output_grids() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let (t, id) = fixture(temp.path(), TemporalMode::Freeze { anchor_ms: 490 })?;
        fs::write(
            &t.base.clips[0].media.path,
            b"stamp original, no test decoder",
        )?;
        let follow = binding(&t, id)?;
        follow.validate()?;
        for (fps, frame) in [(24_u32, 4_u32), (24, 22), (30, 27), (60, 83), (120, 166)] {
            let time = 313.0 + f64::from(frame) * 1000.0 / f64::from(fps);
            let xy = follow
                .source_offset_at_frame(fps, u64::from(frame))
                .unwrap();
            let scale = (time - 801.0) / 1000.0 * f64::from(follow.strength);
            assert!((xy[0] - scale * 0.42).abs() < 1e-7, "{fps} {frame} {xy:?}");
            assert!((xy[1] - scale * -0.17).abs() < 1e-7, "{fps} {frame} {xy:?}");
        }
        assert_eq!(
            follow.source_offset_at_frame(24, 22),
            follow.source_offset_at_frame(120, 110)
        );
        assert_eq!(follow.source_offset_at_ms(801), Some([0.0, 0.0]));
        assert!(follow.source_offset_at_frame(25, 22).is_none());
        assert!(follow.source_offset_at_frame(120, u64::MAX).is_none());
        assert!(follow.source_offset_at_ms(312).is_none());
        assert!(follow.source_offset_at_ms(1950).is_none());
        assert!(follow.source_offset_at_ms(2713).is_none());
        let mut zero = follow;
        zero.strength = 0.0;
        assert_eq!(zero.source_offset_at_ms(1700), Some([0.0, -0.0]));
        assert!(zero.source_offset_at_ms(2000).is_none());
        Ok(())
    }

    #[test]
    fn original_relocation_and_brush_geometry_edits_retain_evidence_but_trim_mode_and_source_edit_stale(
    ) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut t, id) = fixture(temp.path(), TemporalMode::Freeze { anchor_ms: 490 })?;
        let old = t.base.clips[0].media.path.clone();
        fs::write(&old, b"original content")?;
        let follow = binding(&t, id)?;
        assert!(follow.matches_timeline(&t, id, ID));
        let copied = temp.path().join("relative portable file moved here.mp4");
        fs::copy(&old, &copied)?;
        t.base.clips[0].media.path = copied.clone();
        assert!(follow.sources_match(&t.base.clips[0]));
        t.base.fps = 120;
        t.base.width = 1080;
        t.base.height = 1920;
        let mut brush = t.temporal_strokes_for(id).to_vec();
        brush[0].points[0].x = 0.53;
        t.set_temporal_strokes(id, brush.clone())?;
        assert!(follow.matches_timeline(&t, id, ID));
        fs::write(&copied, b"changed content!")?;
        assert!(follow.matches_timeline(&t, id, ID));
        assert!(!follow.sources_match(&t.base.clips[0]));

        let mut changed = t.clone();
        changed.trim_video(0, 319, 2713)?;
        assert!(!follow.matches_timeline(&changed, id, ID));
        changed = t.clone();
        brush[0].mode = TemporalMode::Delay { delay_ms: 120 };
        changed.set_temporal_strokes(id, brush)?;
        assert!(!follow.matches_timeline(&changed, id, ID));
        changed = t;
        changed
            .primary_retimes
            .insert(id, Retime::Forward { speed: 2.0 });
        assert!(!follow.matches_timeline(&changed, id, ID));
        Ok(())
    }

    #[test]
    fn strict_wire_rejects_forgery_and_interruption_but_allows_irrelevant_padded_cut() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let (t, id) = fixture(temp.path(), TemporalMode::Freeze { anchor_ms: 490 })?;
        fs::write(&t.base.clips[0].media.path, b"original content")?;
        let follow = binding(&t, id)?;
        let bytes = serde_json::to_vec(&follow)?;
        assert_eq!(serde_json::from_slice::<TemporalFollow>(&bytes)?, follow);
        let mut irrelevant = follow.clone();
        let last = irrelevant.profile.samples.last_mut().unwrap();
        last.quality = MotionQuality::Cut;
        last.confidence = 0.0;
        irrelevant.validate()?;
        assert!(irrelevant.source_offset_at_ms(1810).is_none());
        let mut cut = follow.clone();
        cut.profile.samples[9].quality = MotionQuality::Cut;
        cut.profile.samples[9].confidence = 0.0;
        assert!(cut.validate().is_err());
        let mut weak = follow.clone();
        weak.profile.samples[9].confidence = 0.57;
        assert!(weak.validate().is_err());
        let mut gap = follow.clone();
        gap.profile.samples.remove(9);
        let sim = gap.profile.similarity.as_mut().unwrap();
        sim.samples.remove(9);
        sim.source_clock.as_mut().unwrap().ticks.remove(9);
        assert!(gap.validate().is_err());

        let mut rotating = follow.clone();
        let geometry = &mut rotating.profile.similarity.as_mut().unwrap().samples;
        geometry[8].roll_deg = -1.8;
        geometry[10].roll_deg = 1.8; // individually moderate; range is excessive.
        assert!(format!("{:#}", rotating.validate().unwrap_err()).contains("zoom or roll"));
        let mut zooming = follow.clone();
        zooming.profile.similarity.as_mut().unwrap().samples[10].log2_zoom = 0.07;
        assert!(format!("{:#}", zooming.validate().unwrap_err()).contains("zoom or roll"));
        let mut padding_only = follow.clone();
        padding_only.profile.similarity.as_mut().unwrap().samples[19].roll_deg = 12.0;
        padding_only.validate()?;

        for (key, value) in [
            ("/clip_id", json!(0)),
            ("/reference_ms", json!(1701)),
            ("/fit_width", json!(280)),
            ("/fit_height", json!(179)),
            ("/window_ms", json!(8_001)),
            ("/seek_ms", json!(498)),
            ("/source/bytes", json!(0)),
            ("/strength", json!(1.1)),
            ("/profile/similarity/source_clock", serde_json::Value::Null),
            ("/profile/similarity/translation_enabled", json!(false)),
        ] {
            let mut wire = serde_json::to_value(&follow)?;
            // A width below max can be valid at full height, so change both.
            if key == "/fit_width" {
                wire["fit_height"] = json!(179);
            }
            if key == "/fit_height" {
                wire["fit_width"] = json!(319);
            }
            *wire.pointer_mut(key).unwrap() = value;
            assert!(
                serde_json::from_value::<TemporalFollow>(wire).is_err(),
                "{key}"
            );
        }
        let unknown = serde_json::to_string(&follow)?.replacen("{", "{\"path\":\"wrong\",", 1);
        assert!(serde_json::from_str::<TemporalFollow>(&unknown).is_err());
        Ok(())
    }
}
