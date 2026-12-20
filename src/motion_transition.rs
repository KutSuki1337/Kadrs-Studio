//! Reviewed Twin Drift data for one already-authored Graph overlap.
//! Typed provenance is path-independent. Structural matching is pure and
//! separate from bounded local content checks, so neither opening an older
//! project nor drawing the editor starts a decoder or reads its sources.

use crate::catalog_assets::Sha256;
use crate::foundation::graph::{
    PublishedField, TransitionPreset, ANIMATED_CONSTANT_PRESET_VERSION,
};
use crate::media::local_file;
use crate::model::Clip;
use crate::motion_dna::MotionSourceClock;
use crate::motion_dna_decode::{MOTION_FPS, MOTION_HEIGHT, MOTION_WIDTH};
use crate::timeline::{Timeline, TransitionKind};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

pub const MIN_MOTION_TRANSITION_MS: u64 = 500;
pub const MAX_MOTION_TRANSITION_MS: u64 = 1_000;
pub const MIN_MOTION_TRANSITION_CONFIDENCE: f32 = 0.58;
pub const MAX_MOTION_TRANSITION_GAP_MS: u32 = 125;
pub const MIN_MOTION_TRANSITION_INTERVALS: usize = 4;
pub const MAX_MOTION_TRANSITION_SPEED: f32 = 1.0;
pub const MAX_MOTION_TRANSITION_RESIDUAL: f32 = 0.025;
pub const MAX_MOTION_TRANSITION_PHASE: f32 = 0.05;

const MAX_SOURCE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const MIN_FIT_SIDE: u32 = 64;
const STAMP_STRIP_BYTES: u64 = 64 * 1024;
const STAMP_PAYLOAD_BYTES: u64 = 3 * STAMP_STRIP_BYTES;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceStamp {
    bytes: u64,
    fingerprint: [u8; 32],
}

impl SourceStamp {
    /// SHA-256 of source length and fixed first/middle/last strips (or the
    /// entire file when it is at most 192 KiB). The same bytes after a
    /// portable copy produce the same stamp. This bounded local check is
    /// not proof of missing bytes outside those strips, authenticity, or
    /// that the object remains unchanged after this call returns.
    pub fn read(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "Twin Drift needs an absolute local source"
        );
        let (canonical, info) = local_file(path)?;
        let expected = FileVersion::of(&info)?;
        // Reject a final symlink, including a late swap when opened on Linux.
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "Twin Drift needs an ordinary original file, not a symlink"
        );
        let mut file = open_regular(&canonical)?;
        let opened = FileVersion::of(&file.metadata()?)?;
        ensure!(
            opened == expected,
            "Twin Drift source changed before reading"
        );
        let identity = Handle::from_file(file.try_clone()?)?;
        let mut sha = Sha256::new();
        sha.update(b"kadrs.twin-drift.stamp.v1\0");
        sha.update(&opened.bytes.to_le_bytes());
        let mut append = |offset: u64, count: u64| -> Result<()> {
            file.seek(SeekFrom::Start(offset))?;
            let mut remaining = count as usize;
            let mut buf = [0_u8; 8192];
            while remaining > 0 {
                let n = remaining.min(buf.len());
                file.read_exact(&mut buf[..n])?;
                sha.update(&buf[..n]);
                remaining -= n;
            }
            Ok(())
        };
        if opened.bytes <= STAMP_PAYLOAD_BYTES {
            append(0, opened.bytes)?;
        } else {
            let tail = opened.bytes - STAMP_STRIP_BYTES;
            for offset in [0, tail / 2, tail] {
                append(offset, STAMP_STRIP_BYTES)?;
            }
        }
        let (after_path, after_path_info) = local_file(path)?;
        ensure!(
            after_path == canonical
                && fs::symlink_metadata(path)?.is_file()
                && FileVersion::of(&after_path_info)? == opened
                && FileVersion::of(&file.metadata()?)? == opened,
            "Twin Drift source changed while reading"
        );
        let current = open_regular(&canonical)?;
        ensure!(
            FileVersion::of(&current.metadata()?)? == opened
                && Handle::from_file(current)? == identity,
            "Twin Drift source was replaced while reading"
        );
        // Reuse the already-shipped SHA implementation; only the canonical
        // 32-byte digest enters the bounded typed wire, never a free string.
        let hex = sha.finish_hex();
        let mut fingerprint = [0_u8; 32];
        for (i, byte) in fingerprint.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
        }
        Ok(Self {
            bytes: opened.bytes,
            fingerprint,
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.bytes > 0,
            "Twin Drift source stamp must describe a nonempty file"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileVersion {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileVersion {
    fn of(info: &Metadata) -> Result<Self> {
        ensure!(
            info.is_file() && info.len() > 0,
            "Twin Drift needs a nonempty regular original file"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            bytes: info.len(),
            modified: info.modified()?,
            #[cfg(unix)]
            changed: (info.ctime(), info.ctime_nsec()),
        })
    }
}

fn open_regular(path: &Path) -> Result<File> {
    FileVersion::of(&fs::symlink_metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    // Same Linux safeguards as the session proxy cache: never block on a
    // swapped FIFO or follow a swapped final symlink. Every build also
    // checks metadata after open and checks the live path/handle at the end.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    let file = options.open(path)?;
    FileVersion::of(&file.metadata()?)?;
    Ok(file)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionTransitionSide {
    pub clip_id: u64,
    pub in_ms: u64,
    pub out_ms: u64,
    pub seek_ms: u64,
    pub window_ms: u64,
    /// Actual square-pixel analysis extent, before mapping axes to canvas.
    pub fit_width: u32,
    pub fit_height: u32,
    /// Source-raster fractions per second, X right and Y down.
    pub vx: f32,
    pub vy: f32,
    pub confidence: f32,
    pub residual: f32,
    pub observed: MotionSourceClock,
    pub stamp: SourceStamp,
}

impl MotionTransitionSide {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.clip_id != 0
                && self.in_ms < self.out_ms
                && self.out_ms <= MAX_SOURCE_MS
                && self.in_ms <= self.seek_ms
                && self
                    .seek_ms
                    .checked_add(self.window_ms)
                    .is_some_and(|end| end <= self.out_ms),
            "Twin Drift fit window is outside its original source trim"
        );
        ensure!(
            (MIN_MOTION_TRANSITION_MS..=MAX_MOTION_TRANSITION_MS).contains(&self.window_ms),
            "Twin Drift fit window must be 500–1000 ms"
        );
        ensure!(
            (MIN_FIT_SIDE..=MOTION_WIDTH).contains(&self.fit_width)
                && (MIN_FIT_SIDE..=MOTION_HEIGHT).contains(&self.fit_height)
                && (self.fit_width == MOTION_WIDTH || self.fit_height == MOTION_HEIGHT),
            "Twin Drift needs the actual fitted square-pixel analysis raster"
        );
        ensure!(
            f64::from(self.vx).hypot(f64::from(self.vy)) <= f64::from(MAX_MOTION_TRANSITION_SPEED),
            "Twin Drift velocity is nonfinite or exceeds one source fraction per second"
        );
        ensure!(
            (MIN_MOTION_TRANSITION_CONFIDENCE..=1.0).contains(&self.confidence)
                && (0.0..=MAX_MOTION_TRANSITION_RESIDUAL).contains(&self.residual),
            "Twin Drift confidence or residual is outside the supported fit range"
        );
        validate_observed(&self.observed, self.window_ms)?;
        self.stamp.validate()?;
        Ok(())
    }

    fn matches_clip(&self, clip: &Clip) -> bool {
        self.clip_id == clip.id && self.in_ms == clip.in_ms && self.out_ms == clip.out_ms
    }
}

/// Validate the observed clock independently of the saved confidence and
/// fitted velocity. Tick layout/spacing, bounded exact coverage and valid
/// raw PTS are required even for a zero-strength measurement.
fn validate_observed(clock: &MotionSourceClock, window_ms: u64) -> Result<()> {
    let n = clock.ticks.len();
    let max = (window_ms * u64::from(MOTION_FPS)).div_ceil(1000) as usize;
    ensure!(
        (MIN_MOTION_TRANSITION_INTERVALS + 1..=max).contains(&n)
            && clock.ticks[0] == 0
            && clock.ticks.windows(2).all(|p| p[0] < p[1])
            && clock.first_pts >= 0
            && (1..=i32::MAX as u32).contains(&clock.time_base_num)
            && (1..=i32::MAX as u32).contains(&clock.time_base_den),
        "Twin Drift needs a bounded ordered integer source PTS clock with at least four intervals"
    );
    let den = u128::from(clock.time_base_den);
    let num = u128::from(clock.time_base_num);
    let last = clock.ticks[n - 1];
    let first = clock.first_pts as u64;
    let absolute_last = first
        .checked_add(last)
        .filter(|end| i64::try_from(*end).is_ok())
        .context("Twin Drift observed source clock overflows")?;
    let first_scaled = u128::from(first) * num * 1_000;
    let last_scaled = u128::from(absolute_last) * num * 1_000;
    let end_scaled = u128::from(window_ms) * den;
    let max_gap = u128::from(MAX_MOTION_TRANSITION_GAP_MS) * den;
    ensure!(
        first_scaled <= max_gap
            && last_scaled < end_scaled
            && end_scaled - last_scaled <= max_gap
            && (last_scaled - first_scaled) * 5 >= end_scaled * 3,
        "Twin Drift observed PTS do not cover the selected source window"
    );
    for pair in clock.ticks.windows(2) {
        let dt_num = u128::from(pair[1] - pair[0]) * num;
        ensure!(
            dt_num * 24 >= den && dt_num * 1000 <= max_gap,
            "Twin Drift measured intervals must be at least 1/24 s with no source gap over 125 ms"
        );
        let bucket =
            |tick: u64| (u128::from(first) + u128::from(tick)) * num * u128::from(MOTION_FPS) / den;
        ensure!(
            bucket(pair[0]) < bucket(pair[1]),
            "Twin Drift observed source clock repeats a 12 Hz bucket"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "MotionTransitionWire")]
pub struct MotionTransition {
    pub fps: u32,
    pub overlap_ms: u64,
    pub a: MotionTransitionSide,
    pub b: MotionTransitionSide,
    pub strength: f32,
    pub phase_x: f32,
    pub phase_y: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MotionTransitionWire {
    fps: u32,
    overlap_ms: u64,
    a: MotionTransitionSide,
    b: MotionTransitionSide,
    strength: f32,
    phase_x: f32,
    phase_y: f32,
}

impl TryFrom<MotionTransitionWire> for MotionTransition {
    type Error = anyhow::Error;

    fn try_from(wire: MotionTransitionWire) -> Result<Self> {
        let state = Self {
            fps: wire.fps,
            overlap_ms: wire.overlap_ms,
            a: wire.a,
            b: wire.b,
            strength: wire.strength,
            phase_x: wire.phase_x,
            phase_y: wire.phase_y,
        };
        state.validate()?;
        Ok(state)
    }
}

impl MotionTransition {
    /// Validate typed stored evidence and author parameters, without opening
    /// media or requiring a still-current trim/seam. A legal stale review is
    /// deliberately preserved for the UI and ordinary manual fallback.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.fps, 24 | 30 | 60 | 120),
            "Twin Drift supports 24, 30, 60 or 120 project FPS"
        );
        ensure!(
            (MIN_MOTION_TRANSITION_MS..=MAX_MOTION_TRANSITION_MS).contains(&self.overlap_ms),
            "Twin Drift overlap must be 500–1000 ms"
        );
        ensure!(
            (0.0..=1.0).contains(&self.strength)
                && (-MAX_MOTION_TRANSITION_PHASE..=MAX_MOTION_TRANSITION_PHASE)
                    .contains(&self.phase_x)
                && (-MAX_MOTION_TRANSITION_PHASE..=MAX_MOTION_TRANSITION_PHASE)
                    .contains(&self.phase_y),
            "Twin Drift strength must be 0–1 and manual phase within ±0.05 of the canvas"
        );
        self.a
            .validate()
            .context("Invalid outgoing Twin Drift side A")?;
        self.b
            .validate()
            .context("Invalid incoming Twin Drift side B")?;
        ensure!(
            self.a.clip_id != self.b.clip_id
                && self.a.window_ms == self.overlap_ms
                && self.b.window_ms == self.overlap_ms
                && self.a.seek_ms.checked_add(self.overlap_ms) == Some(self.a.out_ms)
                && self.b.seek_ms == self.b.in_ms,
            "Twin Drift needs distinct adjacent clips and exact outgoing/incoming fit windows"
        );
        Ok(())
    }

    /// Pure runtime eligibility. Current programme translation (e.g. an edit
    /// before A) and canvas dimensions do not stale a source measurement.
    /// Output FPS, overlap, trim/adjacency, unavailable handles or disallowed
    /// effects do. The caller separately rechecks the original bytes.
    pub fn matches_timeline(&self, t: &Timeline, after_id: u64) -> bool {
        self.validate().is_ok()
            && self.fps == t.base.fps
            && review_pair(t, after_id).is_ok_and(|pair| {
                self.overlap_ms == pair.overlap_ms
                    && self.a.matches_clip(pair.a)
                    && self.b.matches_clip(pair.b)
            })
    }

    /// Check bounded payload fingerprints at the current original paths.
    /// Run outside UI paint; false means manual fallback, not a decode error.
    pub fn sources_match(&self, pair: &ReviewPair<'_>) -> bool {
        self.a.matches_clip(pair.a)
            && self.b.matches_clip(pair.b)
            && self.overlap_ms == pair.overlap_ms
            && SourceStamp::read(&pair.a.media.path).is_ok_and(|stamp| stamp == self.a.stamp)
            && SourceStamp::read(&pair.b.media.path).is_ok_and(|stamp| stamp == self.b.stamp)
    }
}

#[derive(Debug)]
pub struct ReviewPair<'a> {
    pub a: &'a Clip,
    pub b: &'a Clip,
    pub overlap_ms: u64,
    /// Millisecond representative of the compositor's exact overlap midpoint.
    pub review_ms: u64,
}

fn review_clip(t: &Timeline, clip: &Clip) -> Result<()> {
    ensure!(
        clip.media.path.is_absolute()
            && clip.in_ms < clip.out_ms
            && clip.out_ms <= clip.media.duration_ms
            && clip.out_ms <= MAX_SOURCE_MS,
        "Twin Drift needs an ordinary original local clip with a valid trim"
    );
    ensure!(
        t.primary_retime(clip.id).is_identity() && t.speed_curve(clip.id).is_none(),
        "Twin Drift needs ordinary forward 1× on both V1 clips"
    );
    ensure!(
        clip.blur_frames == 0
            && t.motion_blur(clip.id).is_none()
            && !t
                .temporal_strokes_for(clip.id)
                .iter()
                .any(|stroke| { stroke.active_range(clip.in_ms, clip.out_ms).is_some() }),
        "Twin Drift review does not use V1 Motion Trail, Motion Blur or an active Temporal Brush"
    );
    Ok(())
}

/// Only the validated, published Constant curve on a direct root A/B
/// Crossfade is a supported animated Twin Drift graph. No source probing.
pub fn is_twin_mix_curve(preset: &TransitionPreset) -> bool {
    twin_mix_curve_shape(preset) && preset.validate().is_ok()
}

fn twin_mix_curve_shape(preset: &TransitionPreset) -> bool {
    preset.version == ANIMATED_CONSTANT_PRESET_VERSION
        && preset.outgoing_hold.is_none()
        && preset.animation.as_ref().is_some_and(|animation| {
            animation.field == PublishedField::ConstantValue
                && preset.can_animate_published(animation.node, animation.field)
        })
}

/// The validated ordinary static graphs retain their old eligibility.
/// Weight Combine and a frozen outgoing picture are never Twin Drift.
pub fn supports_twin_drift_graph(preset: &TransitionPreset) -> bool {
    if preset.animation.is_some() {
        return is_twin_mix_curve(preset);
    }
    preset.outgoing_hold.is_none()
        && preset.validate().is_ok()
        && !preset.graph.has_weight_combine()
}

/// Pure structural review for the live typed Graph seam. Source file reads
/// and observed-confidence checks belong to the analysis worker, not here.
/// V1 edit locks are enforced by Apply, not by playback or matching.
pub fn review_pair(t: &Timeline, after_id: u64) -> Result<ReviewPair<'_>> {
    let fps = t.base.fps;
    ensure!(
        matches!(fps, 24 | 30 | 60 | 120),
        "Twin Drift supports 24, 30, 60 or 120 project FPS"
    );
    ensure!(
        t.native_v1.is_none(),
        "Twin Drift needs the legacy V1 timeline clock"
    );
    ensure!(
        (1..=MAX_SOURCE_MS).contains(&t.duration_ms()),
        "Twin Drift needs a programme within the compositor's seven-day bound"
    );
    let clips = &t.base.clips;
    let i = clips
        .iter()
        .position(|clip| clip.id == after_id)
        .context("Twin Drift needs the outgoing clip of an existing Graph seam")?;
    let (a, b) = (
        &clips[i],
        clips
            .get(i + 1)
            .context("Twin Drift needs a following V1 clip")?,
    );
    ensure!(
        a.id > 0 && b.id > 0 && a.id != b.id && t.gap_before(b.id) == 0,
        "Twin Drift needs distinct adjacent original V1 clips with no gap"
    );
    let seam = t
        .transitions
        .iter()
        .find(|seam| seam.after_id == after_id && seam.kind == TransitionKind::Graph)
        .context("Install an ordinary Transition Lab Graph at this seam first")?;
    let preset = t
        .transition_graph(after_id)
        .context("Twin Drift needs the live typed Transition Lab Graph preset")?;
    if !supports_twin_drift_graph(preset) {
        preset
            .validate()
            .context("Twin Drift needs a valid typed Graph")?;
        anyhow::bail!("Twin Drift работает с обычным статическим графом или прямой кривой Mix A/B; Перо, Weight Combine и удержание A не поддерживаются");
    }
    let overlap_ms = seam.duration_ms;
    ensure!(
        (MIN_MOTION_TRANSITION_MS..=MAX_MOTION_TRANSITION_MS).contains(&overlap_ms),
        "Twin Drift needs an existing 500–1000 ms Graph overlap"
    );
    review_clip(t, a)?;
    review_clip(t, b)?;
    let spans = t.video_spans();
    let (left, right) = (spans[i], spans[i + 1]);
    ensure!(
        left.end_ms.checked_sub(right.start_ms) == Some(overlap_ms),
        "Twin Drift fit windows do not match the actual V1 overlap"
    );
    // Neighbor seams may exist but must leave one full V1 frame of
    // unshared handle on both sides of the measured interval. Check both
    // authored millisecond and rounded compositor-frame boundaries.
    let reserved_a = i
        .checked_sub(1)
        .map_or(left.start_ms, |prev| spans[prev].end_ms.max(left.start_ms));
    let reserved_b = spans
        .get(i + 2)
        .map_or(right.end_ms, |next| next.start_ms.min(right.end_ms));
    let quantum = 1000_u64.div_ceil(u64::from(fps));
    // Inspect declared adjacent seams too: video_spans() is safe on partially
    // edited models and may soften an invalid neighbor before computing spans.
    // Do not approve a raw overlap that would need such implicit repair.
    let neighbor_overlap = |id: u64| -> Result<u64> {
        let mut choices = t.transitions.iter().filter(|other| other.after_id == id);
        let duration = choices.next().map_or(0, |other| other.duration_ms);
        ensure!(
            choices.next().is_none(),
            "Twin Drift found duplicate V1 seams"
        );
        Ok(duration)
    };
    ensure!(
        neighbor_overlap(a.id)? == overlap_ms,
        "Twin Drift Graph seam is ambiguous"
    );
    let before_a = i
        .checked_sub(1)
        .map_or(Ok(0), |prev| neighbor_overlap(clips[prev].id))?;
    let after_b = neighbor_overlap(b.id)?;
    let reserve = |clip: &Clip, occupied: u64| {
        clip.duration_ms()
            .checked_sub(overlap_ms + quantum)
            .is_some_and(|free| free >= occupied)
    };
    ensure!(
        reserve(a, before_a) && reserve(b, after_b),
        "Twin Drift fit windows compete with a declared neighboring overlap"
    );
    let frame = |ms: u64| (ms * u64::from(fps) + 500) / 1000;
    ensure!(
        right
            .start_ms
            .checked_sub(reserved_a)
            .is_some_and(|left| left >= quantum)
            && reserved_b
                .checked_sub(left.end_ms)
                .is_some_and(|right| right >= quantum)
            && frame(reserved_a) < frame(right.start_ms)
            && frame(left.end_ms) < frame(reserved_b),
        "Twin Drift needs one clear frame beside each fit window, outside neighboring overlaps"
    );
    let (first_frame, overlap_frames) =
        crate::compose::motion_transition_overlap_frames(t, after_id)
            .context("Twin Drift Graph no longer has a real compositor overlap")?;
    ensure!(
        overlap_frames == frame(left.end_ms) - frame(right.start_ms),
        "Twin Drift fit windows do not match the rounded compositor overlap"
    );
    let midpoint_frame = first_frame + overlap_frames.div_ceil(2);
    let review_ms = (midpoint_frame * 1000 + u64::from(fps) / 2) / u64::from(fps);
    Ok(ReviewPair {
        a,
        b,
        overlap_ms,
        review_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{
        GraphEase, GraphNodeKind, HoldRect, NodeId, OutgoingHold, PublishedCurveKey,
        PublishedParameter, WeightCombineOp,
    };
    use crate::model::Media;
    use crate::retime::Retime;
    use serde_json::{json, Value};
    use std::io::Write;

    fn fixture(root: &Path) -> Result<(Timeline, u64)> {
        let mut t = Timeline::default();
        t.base.fps = 24;
        let media = |name: &str| Media {
            path: root.join(name),
            duration_ms: 3200,
            has_audio: true,
        };
        let a = t.append_video(media("original outgoing #a.mov"))?;
        t.append_video(media("original incoming #b.mov"))?;
        t.trim_video(0, 300, 2400)?;
        t.trim_video(1, 700, 2900)?;
        t.set_transition_graph(a, 750, TransitionPreset::sweep())?;
        Ok((t, a))
    }

    fn measurement(t: &Timeline, id: u64) -> Result<MotionTransition> {
        let pair = review_pair(t, id)?;
        let side = |clip: &Clip, seek_ms, width, height, vx| -> Result<MotionTransitionSide> {
            Ok(MotionTransitionSide {
                clip_id: clip.id,
                in_ms: clip.in_ms,
                out_ms: clip.out_ms,
                seek_ms,
                window_ms: pair.overlap_ms,
                fit_width: width,
                fit_height: height,
                vx,
                vy: -0.01,
                confidence: 0.85,
                residual: 0.002,
                observed: MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: 24_000,
                    first_pts: 400,
                    ticks: (0..9).map(|i| i * 2_000).collect(),
                },
                stamp: SourceStamp::read(&clip.media.path)?,
            })
        };
        Ok(MotionTransition {
            fps: t.base.fps,
            overlap_ms: pair.overlap_ms,
            a: side(pair.a, pair.a.out_ms - pair.overlap_ms, 320, 180, 0.2)?,
            b: side(pair.b, pair.b.in_ms, 101, 180, -0.3)?,
            strength: 0.7,
            phase_x: -0.02,
            phase_y: 0.03,
        })
    }

    fn write_sources(t: &Timeline) -> Result<()> {
        for clip in &t.base.clips {
            fs::write(
                &clip.media.path,
                format!("local original {} bytes", clip.id),
            )?;
        }
        Ok(())
    }

    #[test]
    fn only_a_valid_direct_mix_curve_can_add_animation_to_twin_drift() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, seam) = fixture(dir.path())?;
        let keys = || {
            vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.0,
                },
                PublishedCurveKey {
                    at_permille: 510,
                    value: 0.8,
                },
                PublishedCurveKey {
                    at_permille: 1_000,
                    value: 1.0,
                },
            ]
        };
        let mut mix = TransitionPreset::keyframed_mix();
        for static_graph in [
            TransitionPreset::twin_drift(),
            TransitionPreset::sweep(),
            mix.clone(),
        ] {
            assert!(supports_twin_drift_graph(&static_graph));
            assert!(!is_twin_mix_curve(&static_graph));
        }
        mix.set_published_animation(NodeId(3), PublishedField::ConstantValue, Some(keys()))?;
        assert!(is_twin_mix_curve(&mix));
        assert!(supports_twin_drift_graph(&mix));
        cut.set_transition_graph(seam, 750, mix.clone())?;
        assert_eq!(review_pair(&cut, seam)?.review_ms, 1708);
        assert!(!cut.base.clips[0].media.path.exists()); // pure before analysis

        let mut bad_keys = mix.clone();
        bad_keys.animation.as_mut().unwrap().keys[1].at_permille = 0;
        let mut bad_endpoints = mix.clone();
        bad_endpoints.animation.as_mut().unwrap().keys[0].value = 0.1;
        let mut wrong_envelope = mix.clone();
        wrong_envelope.version = crate::foundation::graph::PARAMETRIC_PRESET_VERSION;
        let mut wrong_port = mix;
        wrong_port.graph.nodes[2].kind = GraphNodeKind::Progress {
            ease: GraphEase::Linear,
        };
        for invalid in [bad_keys, bad_endpoints, wrong_envelope, wrong_port] {
            assert!(!supports_twin_drift_graph(&invalid));
            assert!(!is_twin_mix_curve(&invalid));
            // Deliberately malformed in-memory entry, not editor Apply.
            cut.transition_graphs.insert(seam, invalid);
            assert!(review_pair(&cut, seam).is_err());
        }

        let mut feather = TransitionPreset::sweep();
        feather.publish_parameter(PublishedParameter {
            node: NodeId(5),
            field: PublishedField::RevealFeather,
            label: "Feather".into(),
        })?;
        let feather_keys = keys()
            .into_iter()
            .map(|mut key| {
                key.value /= 4.0;
                key
            })
            .collect();
        feather.set_published_animation(
            NodeId(5),
            PublishedField::RevealFeather,
            Some(feather_keys),
        )?;
        let weight = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let mut hold = TransitionPreset::twin_drift();
        hold.graph.version = 1;
        hold.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 1_000,
                y0: 2_000,
                x1: 7_000,
                y1: 8_000,
            },
        }))?;
        for unsupported in [feather, weight, hold] {
            unsupported.validate()?;
            assert!(!supports_twin_drift_graph(&unsupported));
            assert!(!is_twin_mix_curve(&unsupported));
            cut.transition_graphs.insert(seam, unsupported);
            assert!(review_pair(&cut, seam).is_err());
        }
        Ok(())
    }

    #[test]
    fn local_source_stamp_is_sample_bounded_path_independent_and_rejects_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("original a");
        let copy = dir.path().join("portable directory copy");
        let bytes = (4 * STAMP_STRIP_BYTES) as usize;
        fs::write(&first, vec![19; bytes])?;
        fs::copy(&first, &copy)?;
        let original = SourceStamp::read(&first)?;
        assert_eq!(original, SourceStamp::read(&copy)?);
        let mutate = |path: &Path, offset: u64, value: u8| -> Result<()> {
            let mut f = OpenOptions::new().write(true).open(path)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&[value])?;
            Ok(())
        };
        // It is important not to overclaim detection in the unsampled gap.
        mutate(&copy, 70 * 1024, 99)?;
        assert_eq!(original, SourceStamp::read(&copy)?);
        for offset in [9, 120 * 1024, (bytes - 3) as u64] {
            mutate(&copy, offset, 88)?;
            assert_ne!(original, SourceStamp::read(&copy)?);
            mutate(&copy, offset, 19)?;
        }
        OpenOptions::new()
            .append(true)
            .open(&copy)?
            .write_all(&[19])?;
        assert_ne!(original, SourceStamp::read(&copy)?);

        let tiny = dir.path().join("tiny");
        fs::write(&tiny, b"three")?;
        let before = SourceStamp::read(&tiny)?;
        mutate(&tiny, 2, b'X')?;
        assert_ne!(before, SourceStamp::read(&tiny)?);
        assert!(SourceStamp::read(dir.path()).is_err());
        assert!(SourceStamp::read(Path::new("https://example.invalid/source")).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("symlink");
            std::os::unix::fs::symlink(&first, &link)?;
            assert!(SourceStamp::read(&link).is_err());
            assert!(SourceStamp::read(Path::new("/dev/null")).is_err());
        }
        Ok(())
    }

    #[test]
    fn structurally_current_review_uses_exact_compositor_midpoint_and_separate_source_gate(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, id) = fixture(dir.path())?;
        // The structural result exists with absent files. Fit genuinely
        // needs their metadata and bytes, but the GUI must not read here.
        let pair = review_pair(&t, id)?;
        assert_eq!(
            (
                pair.a.in_ms,
                pair.a.out_ms,
                pair.b.in_ms,
                pair.b.out_ms,
                pair.overlap_ms
            ),
            (300, 2400, 700, 2900, 750)
        );
        // At 24p B.start=1350ms→32, A.end=2100ms→50, midpoint frame 41.
        assert_eq!(pair.review_ms, 1708);
        assert!(SourceStamp::read(&pair.a.media.path).is_err());
        write_sources(&t)?;
        let state = measurement(&t, id)?;
        state.validate()?;
        assert!(state.matches_timeline(&t, id));
        assert!(state.sources_match(&review_pair(&t, id)?));
        assert_eq!(
            serde_json::from_value::<MotionTransition>(serde_json::to_value(&state)?)?,
            state
        );

        // Canvas geometry is evaluated anew, and edit locks don't alter output.
        t.base.width = 1080;
        t.base.height = 1920;
        t.track_locks.v1_edit = true;
        assert!(state.matches_timeline(&t, id));
        let old = t.base.clips[1].media.path.clone();
        let moved = dir.path().join("same bytes imported elsewhere.mov");
        fs::copy(&old, &moved)?;
        t.base.clips[1].media.path = moved.clone();
        assert!(state.matches_timeline(&t, id));
        assert!(state.sources_match(&review_pair(&t, id)?));
        fs::write(&moved, b"different original")?;
        assert!(state.matches_timeline(&t, id));
        assert!(!state.sources_match(&review_pair(&t, id)?));

        let mut stale = t.clone();
        stale.base.fps = 60;
        assert!(!state.matches_timeline(&stale, id));
        stale = t.clone();
        stale.base.clips[0].in_ms += 1;
        assert!(!state.matches_timeline(&stale, id));
        stale = t.clone();
        stale.base.clips.swap(0, 1);
        assert!(!state.matches_timeline(&stale, id));
        stale = t;
        stale.transitions[0].duration_ms = 800;
        assert!(!state.matches_timeline(&stale, id));
        Ok(())
    }

    #[test]
    fn review_rejects_competing_seams_unsupported_effects_or_manual_kind_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (t, id) = fixture(dir.path())?;
        let mut gap = t.clone();
        gap.v1_gaps.insert(t.base.clips[1].id, 1);
        assert!(review_pair(&gap, id).is_err());
        let mut manual = t.clone();
        manual.transitions[0].kind = TransitionKind::Dissolve;
        assert!(review_pair(&manual, id).is_err());
        let mut fast = t.clone();
        fast.primary_retimes
            .insert(id, Retime::Forward { speed: 2.0 });
        assert!(review_pair(&fast, id).is_err());
        let mut trail = t.clone();
        trail.base.clips[0].blur_frames = 2;
        assert!(review_pair(&trail, id).is_err());
        let mut fps = t.clone();
        fps.base.fps = 25;
        assert!(review_pair(&fps, id).is_err());
        let mut native = t.clone();
        native.native_v1 = Some(crate::native_v1::NativeV1 {
            fps: 24,
            clips: vec![],
        });
        assert!(review_pair(&native, id).is_err());

        let mut neighbor = t;
        let b = neighbor.base.clips[1].id;
        neighbor.append_video(Media {
            path: dir.path().join("following 3rd source.mov"),
            duration_ms: 3200,
            has_audio: false,
        })?;
        neighbor.set_transition(b, Some((TransitionKind::Dissolve, 700)))?;
        assert!(review_pair(&neighbor, id).is_ok()); // safe adjoining seam
        neighbor
            .transitions
            .iter_mut()
            .find(|s| s.after_id == b)
            .unwrap()
            .duration_ms = 1900;
        let error = review_pair(&neighbor, id).unwrap_err();
        assert!(format!("{error:#}").contains("compete with a declared neighboring overlap"));
        Ok(())
    }

    #[test]
    fn strict_wire_rejects_forged_fit_evidence_and_manual_values_without_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (t, id) = fixture(dir.path())?;
        write_sources(&t)?;
        let valid = measurement(&t, id)?;
        let wire = serde_json::to_value(&valid)?;
        let replaced = [
            ("/fps", json!(29)),
            ("/a/seek_ms", json!(1649)),
            ("/b/in_ms", json!(701)),
            ("/a/fit_width", json!(63)),
            ("/b/fit_height", json!(179)),
            ("/b/confidence", json!(0.57)),
            ("/b/vx", json!(1.001)),
            ("/a/residual", json!(0.8)),
            ("/a/stamp/bytes", json!(0)),
            ("/a/observed/first_pts", json!(-1)),
            ("/a/observed/first_pts", json!(8000)),
            ("/a/observed/time_base_num", json!(0)),
            ("/a/observed/time_base_den", json!(2147483648u64)),
            ("/a/observed/ticks/2", json!(2000)),
            ("/a/observed/ticks/2", json!(3500)), // 1/24 < spacing but same bucket
            ("/a/observed/ticks/8", json!(17600)), // exact excluded window end
            ("/a/observed/ticks", json!([0, 2000, 4000, 6000])),
            (
                "/b/observed/ticks",
                json!([0, 2000, 4000, 8000, 10000, 12000, 14000, 16000]),
            ),
            ("/strength", json!(1.001)),
            ("/phase_x", json!(-0.06)),
        ];
        for (key, value) in replaced {
            let mut changed = wire.clone();
            *changed.pointer_mut(key).unwrap() = value;
            assert!(
                serde_json::from_value::<MotionTransition>(changed).is_err(),
                "forged field {key} escaped validation"
            );
        }
        let canonical = serde_json::to_string(&valid)?;
        assert!(!canonical.contains("original outgoing") && !canonical.contains("path"));
        let duplicate = canonical.replacen("{", "{\"fps\":24,", 1);
        assert!(serde_json::from_str::<MotionTransition>(&duplicate).is_err());
        for node in ["", "/a", "/b/stamp", "/b/observed"] {
            let mut candidate = wire.clone();
            let object = candidate
                .pointer_mut(node)
                .and_then(Value::as_object_mut)
                .unwrap();
            object.insert("path".into(), json!("/this/does/not/belong"));
            assert!(serde_json::from_value::<MotionTransition>(candidate).is_err());
        }
        let mut nonfinite = valid;
        nonfinite.a.vy = f32::NAN;
        assert!(nonfinite.validate().is_err());
        Ok(())
    }
}
