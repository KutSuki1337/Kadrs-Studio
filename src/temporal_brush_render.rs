//! Streaming planar-YUV Temporal Brush V1 prepass, with pass-local immutable
//! donor caches. Freeze and Delay retain the normalized current stream;
//! Exact frame modes use a witnessed physical decode at exact clip-local
//! ordinals. Frame Echo uses that one stream and causal unpainted history.

use crate::foundation::temporal_cache::{
    AlgorithmRevision, CacheLimits, ContentRevision, FrameCache, FrameFormat, FrameKey,
    FrameLayout, RenderDomain, SourceFrameIndex, SourceIdentity,
};
use crate::media::wait_bounded_with_cancel;
use crate::temporal_brush::{
    double_speed_distinct_donors, double_speed_donor, frame_echo_blend8, frame_echo_donor,
    frame_echo_mix_at, half_speed_donor, BrushPoint, TemporalMode, TemporalStroke,
    MAX_FRAME_ECHO_DELAY_FRAMES, MAX_TEMPORAL_DOUBLE_SPEED_CLIP_MS,
    MAX_TEMPORAL_FRAME_ECHO_CLIP_MS, MAX_TEMPORAL_HALF_SPEED_CLIP_MS, MAX_TEMPORAL_REVERSE_CLIP_MS,
    MAX_TEMPORAL_STROKES_PER_CLIP,
};
use crate::temporal_follow::TemporalFollow;
use crate::temporal_impact::ResolvedTemporalImpact;
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroU128;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const MAX_SPOOL_BYTES: u64 = 900_000_000;
pub(crate) const MAX_FRAME_PIXELS: u128 = 8_294_400;
pub(crate) const MAX_FULL_PIXEL_FRAMES: u128 = 750_000_000;
pub(crate) const MAX_MASK_PIXEL_FRAMES: u128 = 240_000_000;
pub(crate) const MAX_WORK_BYTES: u128 = 256 * 1024 * 1024;
pub(crate) const MAX_REVERSE_DONOR_BYTES: u128 = 96 * 1024 * 1024;
const MAX_MASK_RASTER_PIXELS: u128 = 64_000_000;
pub(crate) const MAX_CLIP_FRAMES: u64 = 3_600;
pub(crate) const MAX_CLIP_SECONDS: u64 = 120;
const CHILD_LOG_BYTES: usize = 16 * 1024;
const CHECK: Duration = Duration::from_millis(24);
const MAX_STAGE_TIME: Duration = Duration::from_secs(180);
const ANCHOR_TIMEOUT: Duration = Duration::from_secs(90);

pub(crate) struct BrushRenderPlan {
    width: usize,
    height: usize,
    frames: u64,
    fps: u32,
    program_start: u64,
    layout: FrameLayout,
    anchors: Vec<u64>,
    delay_capacity: usize,
    strokes: Vec<Paint>,
    mask_pixel_frames: u128,
}

impl BrushRenderPlan {
    pub(crate) fn frames(&self) -> u64 {
        self.frames
    }
    pub(crate) fn full_pixel_frames(&self) -> u128 {
        self.width as u128 * self.height as u128 * u128::from(self.frames)
    }
    pub(crate) fn mask_pixel_frames(&self) -> u128 {
        self.mask_pixel_frames
    }
    pub(crate) fn anchor_frames(&self) -> &[u64] {
        &self.anchors
    }

    /// Metadata eligibility only: observe the already rasterized ordinary
    /// Freeze plan, without altering its mask, pixels, or donor schedule.
    /// A positive authored stroke can still miss every physical pixel, or
    /// cover only the recipient that is itself the donor.
    pub(crate) fn has_effective_ordinary_freeze(&self) -> bool {
        self.strokes.iter().any(|stroke| {
            let Donor::Freeze(donor) = stroke.donor else {
                return false;
            };
            stroke.follow.is_none()
                && stroke.impact.is_none()
                && stroke.first < stroke.end
                && (stroke.first != donor || stroke.end - stroke.first > 1)
                && stroke.alpha.iter().any(|&alpha| alpha != 0)
        })
    }

    /// Metadata eligibility for the separate first-active Freeze + Follow route.
    /// Observe only the installed schedule and original rasterized alpha. For
    /// at least one translated non-donor recipient, conservatively require the
    /// entire reference rectangle to fit at both painter positions. No pixels
    /// or other plan state change, and an eligible donor may still have the
    /// same pixel values as the recipient.
    pub(crate) fn has_effective_ordinary_freeze_follow(&self) -> bool {
        let [stroke] = self.strokes.as_slice() else {
            return false;
        };
        let (Donor::Freeze(donor), Some(schedule), None) =
            (stroke.donor, &stroke.follow, &stroke.impact)
        else {
            return false;
        };
        if stroke.first >= stroke.end
            || stroke.end > self.frames
            || donor >= self.frames
            || self.anchors.as_slice() != [donor]
            || self.delay_capacity != 0
            || schedule.first != stroke.first
            || schedule.placements.len() as u64 != stroke.end - stroke.first
        {
            return false;
        }
        let rect = stroke.rect;
        if rect.x0 >= rect.x1
            || rect.y0 >= rect.y1
            || rect.x1 > self.width
            || rect.y1 > self.height
            || rect.width().checked_mul(rect.y1 - rect.y0) != Some(stroke.alpha.len())
        {
            return false;
        }
        let axis_fits = |first: usize, end: usize, cap: usize, shift: i32| {
            let shift = shift as isize;
            first.checked_add_signed(shift).is_some()
                && end
                    .checked_add_signed(shift)
                    .is_some_and(|last| last <= cap)
        };
        (stroke.first..stroke.end)
            .zip(&schedule.placements)
            .any(|(recipient, place)| {
                recipient != donor
                    && (place.current != [0; 2] || place.donor != [0; 2])
                    && [place.current, place.donor].into_iter().all(|[x, y]| {
                        axis_fits(rect.x0, rect.x1, self.width, x)
                            && axis_fits(rect.y0, rect.y1, self.height, y)
                    })
            })
            && stroke.alpha.iter().any(|&alpha| alpha != 0)
    }

    fn anchor_kind(&self) -> &'static str {
        for stroke in &self.strokes {
            match stroke.donor {
                Donor::Reverse { .. } => return "Reverse",
                Donor::HalfSpeed { .. } => return "Half-Speed",
                Donor::DoubleSpeed { .. } => return "Double-Speed",
                _ => {}
            }
        }
        "Freeze"
    }
}

/// Bound the complete *immutable* Reverse anchor set on the actual output
/// raster, before the first alpha mask or raw donor frame is allocated.
pub(crate) fn check_reverse_donor_budget(width: u32, height: u32, frame_count: u64) -> Result<()> {
    ensure!(
        width > 0 && height > 0 && (2..=120).contains(&frame_count),
        "Недопустимый размер или число кадров донора реверса кисти"
    );
    let bytes = u128::from(width) * u128::from(height) * 3 * u128::from(frame_count);
    ensure!(
        bytes <= MAX_REVERSE_DONOR_BYTES,
        "Буфер доноров реверса кисти превышает 96 МиБ; сократите окно или уменьшите разрешение"
    );
    Ok(())
}

/// The exact half-speed window owns only its distinct physical donors,
/// not one frame per recipient. At most 60 donors fit a legal 120-fps window.
pub(crate) fn check_half_speed_donor_budget(width: u32, height: u32, count: u64) -> Result<()> {
    ensure!(
        width > 0 && height > 0 && (1..=60).contains(&count),
        "Недопустимый размер или число доноров кисти ½"
    );
    let bytes = u128::from(width) * u128::from(height) * 3 * u128::from(count);
    ensure!(
        bytes <= MAX_REVERSE_DONOR_BYTES,
        "Буфер доноров кисти ½ превышает 96 МиБ; сократите окно или уменьшите разрешение"
    );
    Ok(())
}

/// Bound the exact sparse Double-Speed bank, including the last physical
/// frame held for the rest of the same window. Count distinct donors only.
pub(crate) fn check_double_speed_donor_budget(width: u32, height: u32, count: u64) -> Result<()> {
    ensure!(
        width > 0 && height > 0 && (2..=61).contains(&count),
        "Недопустимый размер или число доноров кисти 2×"
    );
    let bytes = u128::from(width) * u128::from(height) * 3 * u128::from(count);
    ensure!(
        bytes <= MAX_REVERSE_DONOR_BYTES,
        "Буфер доноров кисти 2× превышает 96 МиБ; сократите окно или уменьшите разрешение"
    );
    Ok(())
}

/// Bound the exact normalized one-pass work and causal history for Frame Echo.
pub(crate) fn check_frame_echo_budget(
    width: u32,
    height: u32,
    clip_frames: u64,
    delay_frames: u8,
) -> Result<()> {
    let area = u128::from(width) * u128::from(height);
    ensure!(
        (2..=1920).contains(&width)
            && (2..=1080).contains(&height)
            && (1..=MAX_FRAME_ECHO_DELAY_FRAMES).contains(&delay_frames)
            && clip_frames > u64::from(delay_frames),
        "Эхо кадров: холст до 1920×1080 и 1–8 прошлых кадров в обрезке"
    );
    ensure!(
        area * u128::from(clip_frames) <= 200_000_000
            && area * 3 * u128::from(delay_frames) <= MAX_REVERSE_DONOR_BYTES
            && area * 3 * (u128::from(delay_frames) + 3) <= MAX_WORK_BYTES,
        "Эхо кадров превышает бюджет 200 млн пиксель-кадров или памяти; укоротите клип либо уменьшите холст"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum Donor {
    Freeze(u64),
    Delay(u64),
    Reverse {
        first: u64,
        end: u64,
    },
    HalfSpeed {
        first: u64,
        end: u64,
    },
    DoubleSpeed {
        first: u64,
        end: u64,
    },
    FrameEcho {
        first: u64,
        end: u64,
        delay: u8,
        mix: u16,
        mix_end_permille: Option<u16>,
    },
}

impl Donor {
    fn for_stroke(mode: TemporalMode, fps: u32, frames: u64) -> Self {
        match mode {
            TemporalMode::Freeze { anchor_ms } => Self::Freeze(
                ((u128::from(anchor_ms) * u128::from(fps)) / 1_000).min(u128::from(frames - 1))
                    as u64,
            ),
            TemporalMode::Delay { delay_ms } => Self::Delay(frame_ceil(delay_ms, fps).max(1)),
            TemporalMode::ReverseFrames {
                start_frame,
                end_frame,
                ..
            } => Self::Reverse {
                first: start_frame,
                end: end_frame,
            },
            TemporalMode::HalfSpeedFrames {
                start_frame,
                end_frame,
                ..
            } => Self::HalfSpeed {
                first: start_frame,
                end: end_frame,
            },
            TemporalMode::DoubleSpeedFrames {
                start_frame,
                end_frame,
                ..
            } => Self::DoubleSpeed {
                first: start_frame,
                end: end_frame,
            },
            TemporalMode::FrameEcho {
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
                ..
            } => Self::FrameEcho {
                first: start_frame,
                end: end_frame,
                delay: delay_frames,
                mix: mix_permille,
                mix_end_permille,
            },
        }
    }

    fn ordinal(self, n: u64) -> Option<u64> {
        match self {
            Self::Freeze(frame) => Some(frame),
            Self::Delay(distance) => Some(n.saturating_sub(distance)),
            Self::Reverse { first, end } if (first..end).contains(&n) => {
                // Half-open mirror inside the very same physical donor set.
                end.checked_sub(1)?.checked_sub(n.checked_sub(first)?)
            }
            Self::Reverse { .. } => None,
            Self::HalfSpeed { first, end } => half_speed_donor(first, end, n),
            Self::DoubleSpeed { first, end } => double_speed_donor(first, end, n),
            Self::FrameEcho {
                first, end, delay, ..
            } => frame_echo_donor(first, end, n, 0, delay),
        }
    }
}

fn frame_ceil(ms: u64, fps: u32) -> u64 {
    (u128::from(ms) * u128::from(fps))
        .div_ceil(1_000)
        .min(u128::from(u64::MAX)) as u64
}

pub(crate) fn active_frames(stroke: &TemporalStroke, fps: u32, frames: u64) -> (u64, u64) {
    if let TemporalMode::ReverseFrames {
        start_frame,
        end_frame,
        ..
    }
    | TemporalMode::HalfSpeedFrames {
        start_frame,
        end_frame,
        ..
    }
    | TemporalMode::DoubleSpeedFrames {
        start_frame,
        end_frame,
        ..
    }
    | TemporalMode::FrameEcho {
        start_frame,
        end_frame,
        ..
    } = stroke.mode
    {
        // Exact source modes have already been rebased by the model. No
        // rounding or shortening by the normalized frame count is allowed.
        // The plan rejects an inconsistent rate or extent.
        return (start_frame, end_frame);
    }
    (
        frame_ceil(stroke.start_ms, fps).min(frames),
        frame_ceil(stroke.end_ms, fps).min(frames),
    )
}

#[derive(Clone, Copy)]
struct Placement {
    current: [i32; 2],
    donor: [i32; 2],
}

pub(crate) struct FollowSchedule {
    first: u64,
    placements: Vec<Placement>,
}

pub(crate) type FollowSchedules = BTreeMap<u64, FollowSchedule>;

/// Optional per-stroke enhancements, already resolved against the authored
/// sources / pulse state. These own no picture buffers and do not change the
/// donor plan or the half-open stroke windows.
#[derive(Default)]
pub(crate) struct BrushEffects {
    pub program_start: u64,
    pub follows: FollowSchedules,
    pub impacts: BTreeMap<u64, ResolvedTemporalImpact>,
}

/// Calculate the entire tracked path before any processing. One missing
/// current/donor sample drops the enhancement on this whole stroke, not
/// just the individual frame. Source fit dimensions describe square-pixel
/// image content, so normalize to the fitted rectangle (not the letterbox).
pub(crate) fn follow_schedule(
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
    stroke: &TemporalStroke,
    follow: &TemporalFollow,
    cancel: &AtomicBool,
) -> Result<Option<FollowSchedule>> {
    ensure!(
        !stroke.mode.is_reverse(),
        "Реверс кисти несовместим с Follow"
    );
    ensure!(
        !stroke.mode.is_half_speed(),
        "Кисть ½ несовместима с Follow"
    );
    ensure!(
        !stroke.mode.is_double_speed(),
        "Кисть 2× несовместима с Follow"
    );
    if stroke.strength == 0.0
        || follow.strength == 0.0
        || !matches!(fps, 24 | 30 | 60 | 120)
        || frames == 0
        || frames > MAX_CLIP_FRAMES
        || follow.fit_width == 0
        || follow.fit_height == 0
    {
        return Ok(None);
    }
    let (first, end) = active_frames(stroke, fps, frames);
    if first >= end {
        return Ok(None);
    }
    let (sw, sh) = (u64::from(follow.fit_width), u64::from(follow.fit_height));
    let fit = [
        (u64::from(width).min(u64::from(height) * sw / sh) & !1).max(2) as f64,
        (u64::from(height).min(u64::from(width) * sh / sw) & !1).max(2) as f64,
    ];
    let pixel_offset = |ordinal: u64| -> Option<[i32; 2]> {
        let fractions = follow.source_offset_at_frame(fps, ordinal)?;
        let mut point = [0; 2];
        for i in 0..2 {
            let x = (fractions[i] * fit[i]).round();
            if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&x) {
                return None;
            }
            point[i] = x as i32;
        }
        Some(point)
    };
    let selection = Donor::for_stroke(stroke.mode, fps, frames);
    let fixed = match selection {
        Donor::Freeze(frame) => {
            let Some(offset) = pixel_offset(frame) else {
                return Ok(None);
            };
            Some(offset)
        }
        Donor::Delay(_) => None,
        Donor::Reverse { .. } => bail!("Реверс кисти несовместим с Follow"),
        Donor::HalfSpeed { .. } => bail!("Кисть ½ несовместима с Follow"),
        Donor::DoubleSpeed { .. } => bail!("Кисть 2× несовместима с Follow"),
        Donor::FrameEcho { .. } => bail!("Эхо кадров несовместимо с Follow"),
    };
    let mut placements = Vec::new();
    placements
        .try_reserve_exact((end - first) as usize)
        .context("Cannot allocate the bounded Temporal Brush Follow schedule")?;
    let mut moves = false;
    for n in first..end {
        if n % 64 == 0 {
            canceled(cancel)?;
        }
        let Some(current) = pixel_offset(n) else {
            return Ok(None);
        };
        let donor = if let Some(fixed) = fixed {
            fixed
        } else {
            let earlier = selection
                .ordinal(n)
                .context("Missing Temporal Brush Follow donor ordinal")?;
            if earlier == n {
                current
            } else {
                let Some(value) = pixel_offset(earlier) else {
                    return Ok(None);
                };
                value
            }
        };
        moves |= current != [0; 2] || donor != [0; 2];
        placements.push(Placement { current, donor });
    }
    Ok(moves.then_some(FollowSchedule { first, placements }))
}

#[derive(Clone, Copy)]
struct Rect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Rect {
    fn width(self) -> usize {
        self.x1 - self.x0
    }

    fn area(self) -> usize {
        self.width() * (self.y1 - self.y0)
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

#[derive(Clone, Copy)]
struct Segment {
    ax: f64,
    ay: f64,
    dx: f64,
    dy: f64,
    inverse_length2: f64,
    rect: Rect,
}

impl Segment {
    fn new([ax, ay]: [f64; 2], [bx, by]: [f64; 2], r: f64, w: usize, h: usize) -> Self {
        let start = |n: f64, cap: usize| n.floor().clamp(0.0, cap as f64) as usize;
        let end = |n: f64, cap: usize| (n.ceil() + 1.0).clamp(0.0, cap as f64) as usize;
        let dx = bx - ax;
        let dy = by - ay;
        let len2 = dx * dx + dy * dy;
        Self {
            ax,
            ay,
            dx,
            dy,
            inverse_length2: if len2 > 0.0 { 1.0 / len2 } else { 0.0 },
            rect: Rect {
                x0: start(ax.min(bx) - r, w),
                y0: start(ay.min(by) - r, h),
                x1: end(ax.max(bx) + r, w),
                y1: end(ay.max(by) + r, h),
            },
        }
    }

    #[inline]
    fn distance2(self, x: usize, y: usize) -> f64 {
        let x = x as f64 - self.ax;
        let y = y as f64 - self.ay;
        let along = ((x * self.dx + y * self.dy) * self.inverse_length2).clamp(0.0, 1.0);
        let x = x - along * self.dx;
        let y = y - along * self.dy;
        x * x + y * y
    }
}

struct PendingPaint {
    first: u64,
    end: u64,
    donor: Donor,
    radius: f64,
    feather: f64,
    strength: f64,
    rect: Rect,
    segments: Vec<Segment>,
    follow: Option<FollowSchedule>,
    impact: Option<ResolvedTemporalImpact>,
}

struct Paint {
    first: u64,
    end: u64,
    donor: Donor,
    rect: Rect,
    alpha: Vec<u8>,
    follow: Option<FollowSchedule>,
    impact: Option<ResolvedTemporalImpact>,
}

/// Read-only observation of the ordinary Freeze prepass, before final video encoding.
/// Pixel bytes are row-major in the actual normalized canvas; ordinal fields are
/// clip-local, not absolute source frame numbers or timestamps.
pub(crate) struct FreezeCoverage {
    pub alpha: Vec<u8>,
    pub active_local: Option<(u64, u64)>,
    pub donor_local: Option<u64>,
    pub weighted_pixels: u32,
}

pub(crate) fn freeze_frame_coverage(
    plan: Option<&BrushRenderPlan>,
    width: u32,
    height: u32,
    frames: u64,
    local: u64,
    cancel: &AtomicBool,
) -> Result<FreezeCoverage> {
    canceled(cancel)?;
    ensure!(
        (80..=640).contains(&width)
            && (80..=360).contains(&height)
            && width % 2 == 0
            && height % 2 == 0
            && (1..=720).contains(&frames)
            && local < frames,
        "Карта Freeze: недопустимый холст или номер кадра"
    );
    let (width, height) = (width as usize, height as usize);
    let freeze = if let Some(plan) = plan {
        ensure!(
            (plan.width, plan.height, plan.frames) == (width, height, frames)
                && matches!(plan.fps, 24 | 60 | 120)
                && frames <= 6 * u64::from(plan.fps),
            "Карта Freeze: план не совпадает с холстом или кадровым окном"
        );
        let [paint] = plan.strokes.as_slice() else {
            bail!("Карта Freeze требует один запланированный мазок");
        };
        let Donor::Freeze(donor) = paint.donor else {
            bail!("Карта Freeze не поддерживает другой режим донора");
        };
        ensure!(
            paint.follow.is_none()
                && paint.impact.is_none()
                && paint.first < paint.end
                && paint.end <= frames
                && donor < frames
                && plan.anchors.as_slice() == [donor]
                && plan.delay_capacity == 0,
            "Карта Freeze: неподдерживаемый мазок или некорректное окно донора"
        );
        let rect = paint.rect;
        ensure!(
            rect.x0 < rect.x1 && rect.x1 <= width && rect.y0 < rect.y1 && rect.y1 <= height,
            "Карта Freeze: область маски выходит за холст"
        );
        ensure!(
            paint.alpha.len() == rect.area(),
            "Карта Freeze: размер байтов маски не совпадает с её областью"
        );
        Some((paint, donor))
    } else {
        None
    };

    let active = freeze.filter(|(paint, _)| (paint.first..paint.end).contains(&local));
    canceled(cancel)?;
    let mut alpha = Vec::new();
    alpha
        .try_reserve_exact(width * height)
        .context("Cannot allocate the bounded Freeze coverage plane")?;
    let mut weighted_pixels = 0;
    for y in 0..height {
        canceled(cancel)?;
        let row = y * width;
        alpha.resize(row + width, 0);
        if let Some((paint, _)) = active {
            let rect = paint.rect;
            if (rect.y0..rect.y1).contains(&y) {
                let start = (y - rect.y0) * rect.width();
                let next = &paint.alpha[start..start + rect.width()];
                alpha[row + rect.x0..row + rect.x1].copy_from_slice(next);
                weighted_pixels += next.iter().filter(|&&code| code != 0).count() as u32;
            }
        }
    }
    canceled(cancel)?;
    Ok(FreezeCoverage {
        alpha,
        active_local: freeze.map(|(paint, _)| (paint.first, paint.end)),
        donor_local: active
            .filter(|_| weighted_pixels != 0)
            .map(|(_, donor)| donor),
        weighted_pixels,
    })
}

#[cfg(test)]
fn plan(
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
    strokes: &[TemporalStroke],
    cancel: &AtomicBool,
) -> Result<Option<BrushRenderPlan>> {
    plan_with_effects(
        width,
        height,
        fps,
        frames,
        strokes,
        BrushEffects::default(),
        cancel,
    )
}

/// Plan already-rebased clip-local data. Legacy intervals ceil their edges;
/// Freeze floors its anchor and Delay ceils distance, clamped at frame 0.
/// Exact modes use only physical ordinals and reject an incompatible plan, even
/// if its authored strength would be zero. Valid dormant marks do no work.
pub(crate) fn plan_with_effects(
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
    strokes: &[TemporalStroke],
    effects: BrushEffects,
    cancel: &AtomicBool,
) -> Result<Option<BrushRenderPlan>> {
    canceled(cancel)?;
    let BrushEffects {
        program_start,
        mut follows,
        mut impacts,
    } = effects;
    ensure!(
        impacts.len() <= MAX_TEMPORAL_STROKES_PER_CLIP
            && (impacts.is_empty() || program_start.checked_add(frames).is_some()),
        "Invalid Temporal Brush Impact programme window"
    );
    ensure!(
        strokes.len() <= MAX_TEMPORAL_STROKES_PER_CLIP,
        "Too many Temporal Brush strokes in one clip"
    );
    if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_reverse()) {
        ensure!(
            strokes.len() == 1 && follows.is_empty() && impacts.is_empty(),
            "Реверс требует единственный мазок без других мазков, Follow или Impact"
        );
        stroke.validate()?;
        let TemporalMode::ReverseFrames {
            fps: authored,
            start_frame,
            end_frame,
        } = stroke.mode
        else {
            unreachable!("reverse stroke selected above");
        };
        ensure!(
            fps == authored
                && frames <= MAX_TEMPORAL_REVERSE_CLIP_MS * u64::from(fps) / 1_000
                && end_frame <= frames,
            "Реверс кисти не совпадает с частотой или точным кадровым диапазоном клипа"
        );
        if stroke.strength == 0.0 {
            return Ok(None);
        }
        check_reverse_donor_budget(width, height, end_frame - start_frame)?;
    }
    if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_half_speed()) {
        ensure!(
            strokes.len() == 1 && follows.is_empty() && impacts.is_empty(),
            "Кисть ½ требует единственный мазок без других мазков, Follow или Impact"
        );
        stroke.validate()?;
        let TemporalMode::HalfSpeedFrames {
            fps: authored,
            start_frame,
            end_frame,
        } = stroke.mode
        else {
            unreachable!("half-speed stroke selected above");
        };
        ensure!(
            fps == authored
                && frames <= MAX_TEMPORAL_HALF_SPEED_CLIP_MS * u64::from(fps) / 1_000
                && end_frame <= frames,
            "Кисть ½ не совпадает с частотой или точным кадровым диапазоном клипа"
        );
        if stroke.strength == 0.0 {
            return Ok(None);
        }
        ensure!(
            width.max(height) <= 1920
                && width.min(height) <= 1080
                && u64::from(width) * u64::from(height) <= 2_073_600,
            "Кисть ½ поддерживает холст до 1080p в обеих ориентациях"
        );
        check_half_speed_donor_budget(width, height, (end_frame - start_frame).div_ceil(2))?;
    }
    if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_double_speed()) {
        ensure!(
            strokes.len() == 1 && follows.is_empty() && impacts.is_empty(),
            "Кисть 2× требует единственный мазок без других мазков, Follow или Impact"
        );
        stroke.validate()?;
        let TemporalMode::DoubleSpeedFrames {
            fps: authored,
            start_frame,
            end_frame,
        } = stroke.mode
        else {
            unreachable!("double-speed stroke selected above");
        };
        ensure!(
            fps == authored
                && frames <= MAX_TEMPORAL_DOUBLE_SPEED_CLIP_MS * u64::from(fps) / 1_000
                && end_frame <= frames,
            "Кисть 2× не совпадает с частотой или точным кадровым диапазоном клипа"
        );
        if stroke.strength == 0.0 {
            return Ok(None);
        }
        ensure!(
            width.max(height) <= 1920
                && width.min(height) <= 1080
                && u64::from(width) * u64::from(height) <= 2_073_600,
            "Кисть 2× поддерживает холст до 1080p в обеих ориентациях"
        );
        let donors = double_speed_distinct_donors(start_frame, end_frame)
            .context("Invalid Temporal Brush Double-Speed donor count")?;
        check_double_speed_donor_budget(width, height, donors)?;
    }
    if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_frame_echo()) {
        ensure!(
            strokes.len() == 1 && follows.is_empty() && impacts.is_empty(),
            "Эхо кадров требует единственный мазок без других мазков, Follow или Impact"
        );
        stroke.validate()?;
        let TemporalMode::FrameEcho {
            fps: authored,
            start_frame,
            end_frame,
            delay_frames,
            ..
        } = stroke.mode
        else {
            unreachable!("Frame Echo stroke selected above");
        };
        ensure!(
            fps == authored
                && frames <= MAX_TEMPORAL_FRAME_ECHO_CLIP_MS * u64::from(fps) / 1_000
                && end_frame <= frames
                && frame_echo_donor(start_frame, end_frame, end_frame - 1, 0, delay_frames)
                    .is_some(),
            "Эхо кадров не совпадает с точной обрезкой или не имеет видимого предыдущего кадра"
        );
        if stroke.strength == 0.0 {
            return Ok(None);
        }
        check_frame_echo_budget(width, height, frames, delay_frames)?;
    }
    if strokes
        .iter()
        .all(|stroke| stroke.strength == 0.0 || stroke.start_ms >= stroke.end_ms)
    {
        return Ok(None);
    }
    ensure!(
        (1..=240).contains(&fps) && frames != 0,
        "Invalid Temporal Brush CFR clock"
    );
    if strokes.iter().all(|stroke| {
        let (first, end) = active_frames(stroke, fps, frames);
        stroke.strength == 0.0 || first >= end
    }) {
        return Ok(None);
    }
    let layout = FrameLayout::new(width, height, FrameFormat::Yuv444p8Limited)?;
    let area = u128::from(width) * u128::from(height);
    ensure!(
        area <= MAX_FRAME_PIXELS
            && area * u128::from(frames) <= MAX_FULL_PIXEL_FRAMES
            && frames <= MAX_CLIP_FRAMES
            && frames <= MAX_CLIP_SECONDS * u64::from(fps),
        "Temporal Brush clip exceeds the prepass frame/dimension budget; shorten the clip or lower resolution/FPS"
    );

    let mut pending = Vec::new();
    let mut anchors = BTreeSet::new();
    let mut delay_capacity = 0usize;
    let mut raster_visits = 0u128;
    let mut mask_bytes = 0u128;
    let mut follow_bytes = 0u128;
    let mut mask_pixel_frames = 0u128;
    let w = width as usize;
    let h = height as usize;
    for stroke in strokes {
        canceled(cancel)?;
        let (first, end) = active_frames(stroke, fps, frames);
        if first >= end || stroke.strength == 0.0 {
            continue;
        }
        stroke.validate()?;
        let at_pixel = |point: &BrushPoint| {
            [
                f64::from(point.x) * w as f64 - 0.5,
                f64::from(point.y) * h as f64 - 0.5,
            ]
        };
        let radius = f64::from(stroke.radius) * w.min(h) as f64;
        let mut previous = at_pixel(&stroke.points[0]);
        let mut segments = Vec::with_capacity(stroke.points.len().saturating_sub(1).max(1));
        for point in &stroke.points[1..] {
            let at = at_pixel(point);
            segments.push(Segment::new(previous, at, radius, w, h));
            previous = at;
        }
        if segments.is_empty() {
            segments.push(Segment::new(previous, previous, radius, w, h));
        }
        let rect = segments
            .iter()
            .fold(segments[0].rect, |all, segment| all.union(segment.rect));
        raster_visits += segments
            .iter()
            .map(|segment| segment.rect.area() as u128)
            .sum::<u128>();
        mask_bytes += rect.area() as u128;
        mask_pixel_frames += rect.area() as u128 * u128::from(end - first);
        ensure!(
            raster_visits <= MAX_MASK_RASTER_PIXELS && mask_pixel_frames <= MAX_MASK_PIXEL_FRAMES,
            "Temporal Brush exceeds its mask work budget; simplify the painted paths or shorten the painted interval"
        );

        let donor = Donor::for_stroke(stroke.mode, fps, frames);
        match donor {
            Donor::Freeze(frame) => {
                anchors.insert(frame);
            }
            Donor::Delay(distance) => {
                delay_capacity = delay_capacity.max(distance.min(frames - 1) as usize);
            }
            Donor::FrameEcho { delay, .. } => {
                delay_capacity = delay_capacity.max(usize::from(delay));
            }
            Donor::Reverse { first, end } => {
                // The separately decoded immutable cache must include
                // every possible donor, including an odd center frame.
                anchors.extend(first..end);
            }
            Donor::HalfSpeed { first, end } => {
                let last = half_speed_donor(first, end, end - 1)
                    .context("Invalid final Temporal Brush Half-Speed donor ordinal")?;
                // Every integer in this range is reached by exactly two
                // recipients, apart from the last donor of an odd window.
                anchors.extend(first..=last);
            }
            Donor::DoubleSpeed { first, end } => {
                let count = double_speed_distinct_donors(first, end)
                    .context("Invalid Temporal Brush Double-Speed donor count")?;
                // Only the first N/2+1 recipients introduce distinct
                // donors. The rest hold end−1; they require no new reads.
                let active_end = first
                    .checked_add(count)
                    .context("Double-Speed donor count overflow")?;
                let mut previous = None;
                for k in first..active_end {
                    let anchor = double_speed_donor(first, end, k)
                        .context("Invalid Temporal Brush Double-Speed donor ordinal")?;
                    ensure!(
                        (first..end).contains(&anchor)
                            && previous.is_none_or(|old| old < anchor)
                            && anchors.insert(anchor),
                        "Unexpected Temporal Brush Double-Speed donor order"
                    );
                    previous = Some(anchor);
                }
            }
        }
        let follow = follows.remove(&stroke.id).filter(|schedule| {
            schedule.first == first && schedule.placements.len() as u64 == end - first
        });
        if let Some(schedule) = &follow {
            follow_bytes +=
                (schedule.placements.capacity() * std::mem::size_of::<Placement>()) as u128;
        }
        pending.push(PendingPaint {
            first,
            end,
            donor,
            radius,
            rect,
            segments,
            feather: f64::from(stroke.feather),
            strength: f64::from(stroke.strength),
            follow,
            impact: impacts.remove(&stroke.id),
        });
    }

    // Working frames, a transient insert before eviction, masks, and both
    // immutable donor caches all count before the first mask is allocated.
    let budget = (anchors.len() + delay_capacity + 3) as u128 * layout.byte_len() as u128
        + mask_bytes
        + follow_bytes;
    ensure!(
        budget <= MAX_WORK_BYTES,
        "Temporal Brush exceeds the 256 MiB CPU prepass working budget; shorten Delay/Reverse or use lower resolution/FPS"
    );
    let strokes = pending
        .into_iter()
        .map(|stroke| rasterize(stroke, cancel))
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(BrushRenderPlan {
        width: w,
        height: h,
        frames,
        fps,
        program_start,
        layout,
        anchors: anchors.into_iter().collect(),
        delay_capacity,
        strokes,
        mask_pixel_frames,
    }))
}

fn zeros(bytes: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(bytes)
        .context("Cannot allocate the bounded Temporal Brush frame or mask")?;
    data.resize(bytes, 0);
    Ok(data)
}

fn rasterize(stroke: PendingPaint, cancel: &AtomicBool) -> Result<Paint> {
    let mut alpha = zeros(stroke.rect.area())?;
    let r2 = stroke.radius * stroke.radius;
    let inner = stroke.radius * (1.0 - stroke.feather);
    let inner2 = inner * inner;
    let span = stroke.radius - inner;
    let max = stroke.strength * 255.0;
    for segment in stroke.segments {
        for y in segment.rect.y0..segment.rect.y1 {
            canceled(cancel)?;
            let row = (y - stroke.rect.y0) * stroke.rect.width();
            for x in segment.rect.x0..segment.rect.x1 {
                let d2 = segment.distance2(x, y);
                if d2 > r2 {
                    continue;
                }
                let blend = if d2 <= inner2 || span == 0.0 {
                    1.0
                } else {
                    let t = ((stroke.radius - d2.sqrt()) / span).clamp(0.0, 1.0);
                    t * t * (3.0 - 2.0 * t)
                };
                let idx = row + x - stroke.rect.x0;
                alpha[idx] = alpha[idx].max((max * blend).round() as u8);
            }
        }
    }
    Ok(Paint {
        first: stroke.first,
        end: stroke.end,
        donor: stroke.donor,
        rect: stroke.rect,
        alpha,
        follow: stroke.follow,
        impact: stroke.impact,
    })
}

struct Kernel<'a> {
    plan: &'a BrushRenderPlan,
    anchors: Option<FrameCache>,
    history: Option<FrameCache>,
    clip: SourceIdentity,
}

fn private_cache(capacity: usize, bytes: usize) -> Result<Option<FrameCache>> {
    if capacity == 0 {
        return Ok(None);
    }
    Ok(Some(FrameCache::new(CacheLimits::new(
        capacity
            .checked_mul(bytes)
            .context("Temporal cache size overflow")?,
        capacity,
    )?)))
}

impl<'a> Kernel<'a> {
    fn new(
        plan: &'a BrushRenderPlan,
        clip_id: u64,
        mut anchors: Vec<(u64, Box<[u8]>)>,
    ) -> Result<Self> {
        anchors.sort_unstable_by_key(|(index, _)| *index);
        ensure!(
            anchors
                .iter()
                .map(|(index, _)| *index)
                .eq(plan.anchor_frames().iter().copied()),
            "Expected all exact normalized Temporal Brush {} donor frames",
            plan.anchor_kind()
        );
        let mut kernel = Self {
            plan,
            anchors: private_cache(plan.anchors.len(), plan.layout.byte_len())?,
            history: private_cache(plan.delay_capacity, plan.layout.byte_len())?,
            clip: SourceIdentity::new(NonZeroU128::new(u128::from(clip_id).max(1)).unwrap()),
        };
        for (index, frame) in anchors {
            let key = kernel.key(index, 1);
            kernel
                .anchors
                .as_mut()
                .expect("nonempty anchor plan")
                .insert(key, frame)?;
        }
        Ok(kernel)
    }

    fn key(&self, index: u64, bank: u64) -> FrameKey {
        // Source buffers are immutable within this private prepass and never
        // escape it. A new job creates new caches, even for the same clip ID.
        FrameKey {
            source: self.clip,
            content_revision: ContentRevision::new(1),
            source_frame: SourceFrameIndex::new(index),
            layout: self.plan.layout,
            algorithm: AlgorithmRevision::new(0x5442, 1, bank),
            domain: RenderDomain::Full,
        }
    }

    fn frame(
        &mut self,
        n: u64,
        original: &[u8],
        output: &mut [u8],
        abort: &AtomicBool,
    ) -> Result<()> {
        canceled(abort)?;
        output.copy_from_slice(original);
        for stroke in &self.plan.strokes {
            if n < stroke.first || n >= stroke.end {
                continue;
            }
            let gain = stroke.impact.map_or(1.0, |impact| {
                impact.gain_at_program_frame(self.plan.program_start + n, self.plan.fps)
            });
            if gain <= 0.0 {
                // This frame still advances the immutable original history.
                // Painting zero never affects a later causal donor.
                continue;
            }
            let donor = match stroke.donor {
                Donor::Freeze(frame) => self
                    .anchors
                    .as_ref()
                    .and_then(|cache| cache.peek(&self.key(frame, 1)))
                    .context("Missing Temporal Brush Freeze donor")?,
                Donor::Reverse { .. } => {
                    let frame = stroke
                        .donor
                        .ordinal(n)
                        .context("Invalid Temporal Brush Reverse donor ordinal")?;
                    self.anchors
                        .as_ref()
                        .and_then(|cache| cache.peek(&self.key(frame, 1)))
                        .context("Missing immutable Temporal Brush Reverse donor")?
                }
                Donor::HalfSpeed { .. } => {
                    let frame = stroke
                        .donor
                        .ordinal(n)
                        .context("Invalid Temporal Brush Half-Speed donor ordinal")?;
                    self.anchors
                        .as_ref()
                        .and_then(|cache| cache.peek(&self.key(frame, 1)))
                        .context("Missing immutable Temporal Brush Half-Speed donor")?
                }
                Donor::DoubleSpeed { .. } => {
                    let frame = stroke
                        .donor
                        .ordinal(n)
                        .context("Invalid Temporal Brush Double-Speed donor ordinal")?;
                    self.anchors
                        .as_ref()
                        .and_then(|cache| cache.peek(&self.key(frame, 1)))
                        .context("Missing immutable Temporal Brush Double-Speed donor")?
                }
                Donor::FrameEcho {
                    first,
                    end,
                    mix,
                    mix_end_permille,
                    ..
                } => {
                    let Some(frame) = stroke.donor.ordinal(n) else {
                        // The past frame lies before the trim. Keep this
                        // recipient original; it still feeds future history.
                        continue;
                    };
                    // The exact decoder rebases n and both authored endpoints
                    // by the same trim origin. A missing donor above does not
                    // move the ramp start. A zero mix only skips painting;
                    // original history still advances once below.
                    let mix = frame_echo_mix_at(first, end, n, mix, mix_end_permille)
                        .context("Invalid normalized Temporal Brush Frame Echo mix")?;
                    if mix == 0 {
                        continue;
                    }
                    let prior = self
                        .history
                        .as_ref()
                        .and_then(|cache| cache.peek(&self.key(frame, 2)))
                        .context("Missing original Temporal Brush Frame Echo donor")?;
                    paint_echo(
                        stroke,
                        self.plan.width,
                        self.plan.height,
                        prior,
                        output,
                        mix,
                        abort,
                    )?;
                    continue;
                }
                Donor::Delay(distance) => {
                    let frame = n.saturating_sub(distance);
                    if frame == n {
                        original
                    } else {
                        // peek deliberately avoids LRU age touches, so this
                        // cache evicts in strict ascending source order.
                        self.history
                            .as_ref()
                            .and_then(|cache| cache.peek(&self.key(frame, 2)))
                            .context("Missing causal Temporal Brush Delay donor")?
                    }
                }
            };
            let moved = stroke
                .follow
                .as_ref()
                .map(|schedule| schedule.placements[(n - schedule.first) as usize])
                .filter(|p| p.current != [0; 2] || p.donor != [0; 2]);
            let extent = [self.plan.width, self.plan.height];
            // Preserve the original integer painter (including full gain and
            // unbound strokes). Only modulated ROI samples do extra math.
            if gain == 1.0 {
                paint_stroke::<false>(stroke, extent, moved, donor, output, gain, abort)?;
            } else {
                paint_stroke::<true>(stroke, extent, moved, donor, output, gain, abort)?;
            }
        }

        let key = self.key(n, 2);
        if let Some(history) = &mut self.history {
            // Cache unpainted source only, after reading the oldest live
            // donor for this frame; painted output cannot feed back.
            history.insert_copy(key, original)?;
        }
        Ok(())
    }
}

#[inline]
fn paint_stroke<const MODULATED: bool>(
    stroke: &Paint,
    [width, height]: [usize; 2],
    placement: Option<Placement>,
    donor: &[u8],
    output: &mut [u8],
    gain: f64,
    abort: &AtomicBool,
) -> Result<()> {
    if let Some(placement) = placement {
        paint_follow::<MODULATED>(stroke, width, height, placement, donor, output, gain, abort)
    } else {
        paint::<MODULATED>(stroke, width, height, donor, output, gain, abort)
    }
}

#[inline]
fn effective_alpha<const MODULATED: bool>(legacy_alpha: u8, gain: f64) -> u32 {
    if MODULATED && legacy_alpha != 0 {
        (f64::from(legacy_alpha) * gain).round() as u32
    } else {
        u32::from(legacy_alpha)
    }
}

fn paint<const MODULATED: bool>(
    stroke: &Paint,
    width: usize,
    height: usize,
    donor: &[u8],
    output: &mut [u8],
    gain: f64,
    abort: &AtomicBool,
) -> Result<()> {
    let area = width * height;
    for y in stroke.rect.y0..stroke.rect.y1 {
        canceled(abort)?;
        let start = y * width + stroke.rect.x0;
        let alpha_row = (y - stroke.rect.y0) * stroke.rect.width();
        let coverage = &stroke.alpha[alpha_row..alpha_row + stroke.rect.width()];
        for (x, &alpha) in coverage.iter().enumerate() {
            let a = effective_alpha::<MODULATED>(alpha, gain);
            if a == 0 {
                continue;
            }
            let xy = start + x;
            for channel in 0..3 {
                let at = channel * area + xy;
                output[at] = ((u32::from(output[at]) * (255 - a) + u32::from(donor[at]) * a + 127)
                    / 255) as u8;
            }
        }
    }
    Ok(())
}

/// These are the same fitted YUV444 centers and old strength/feather
/// coverage bytes. The exact combined mix is rounded once per code value.
fn paint_echo(
    stroke: &Paint,
    width: usize,
    height: usize,
    donor: &[u8],
    output: &mut [u8],
    mix: u16,
    abort: &AtomicBool,
) -> Result<()> {
    let area = width * height;
    let span = stroke.rect.width();
    for y in stroke.rect.y0..stroke.rect.y1 {
        canceled(abort)?;
        let dst = y * width + stroke.rect.x0;
        let row = (y - stroke.rect.y0) * span;
        for (x, &alpha) in stroke.alpha[row..row + span].iter().enumerate() {
            if alpha == 0 {
                continue;
            }
            for plane in 0..3 {
                let at = plane * area + dst + x;
                output[at] = frame_echo_blend8(output[at], donor[at], alpha, mix);
            }
        }
    }
    Ok(())
}

/// Both shifted windows intersect in reference-mask coordinates:
/// destination is ref + now; sample is destination − (now − earlier).
/// Clipping both the destination and the immutable donor avoids wrapped
/// edges, extrapolation and any extra translated alpha/frame allocation.
fn paint_follow<const MODULATED: bool>(
    stroke: &Paint,
    width: usize,
    height: usize,
    place: Placement,
    donor: &[u8],
    output: &mut [u8],
    gain: f64,
    abort: &AtomicBool,
) -> Result<()> {
    let extent = |begin: usize, end: usize, cap: usize, axis: usize| {
        let (now, earlier) = (i64::from(place.current[axis]), i64::from(place.donor[axis]));
        let first = (begin as i64).max(-now).max(-earlier);
        let last = (end as i64).min(cap as i64 - now).min(cap as i64 - earlier);
        (first < last).then_some((first as usize, last as usize))
    };
    let Some((x0, x1)) = extent(stroke.rect.x0, stroke.rect.x1, width, 0) else {
        return Ok(());
    };
    let Some((y0, y1)) = extent(stroke.rect.y0, stroke.rect.y1, height, 1) else {
        return Ok(());
    };
    let column = |dx: i32| (x0 as i64 + i64::from(dx)) as usize;
    let (dx, sx) = (column(place.current[0]), column(place.donor[0]));
    let span = x1 - x0;
    let area = width * height;
    for y in y0..y1 {
        canceled(abort)?;
        let row = |dy: i32| (y as i64 + i64::from(dy)) as usize * width;
        let (dst, src) = (row(place.current[1]) + dx, row(place.donor[1]) + sx);
        let mask = (y - stroke.rect.y0) * stroke.rect.width() + x0 - stroke.rect.x0;
        for (x, &alpha) in stroke.alpha[mask..mask + span].iter().enumerate() {
            let a = effective_alpha::<MODULATED>(alpha, gain);
            if a == 0 {
                continue;
            }
            for plane in 0..3 {
                let plane = plane * area + x;
                output[plane + dst] = ((u32::from(output[plane + dst]) * (255 - a)
                    + u32::from(donor[plane + src]) * a
                    + 127)
                    / 255) as u8;
            }
        }
    }
    Ok(())
}

pub(crate) struct BrushJob<'a> {
    pub clip_id: u64,
    pub spool: &'a Path,
    pub spool_limit: u64,
}

struct ChildGuard(Child);

impl ChildGuard {
    fn start(command: &mut Command, stdin: Stdio, label: &'static str) -> Result<Self> {
        command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(Self)
            .with_context(|| format!("Cannot start Temporal Brush {label}"))
    }

    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

struct Spool<'a> {
    path: &'a Path,
    keep: bool,
}

impl<'a> Spool<'a> {
    fn reserve(path: &'a Path) -> Result<Self> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| {
                format!(
                    "Cannot reserve Temporal Brush intermediate {}",
                    path.display()
                )
            })?;
        Ok(Self { path, keep: false })
    }

    fn size(&self, cap: u64) -> Result<u64> {
        let info = fs::metadata(self.path).context("Cannot inspect Temporal Brush intermediate")?;
        ensure!(
            info.is_file() && info.len() <= cap,
            "Temporal Brush intermediate exceeded its remaining disk budget"
        );
        Ok(info.len())
    }
}

impl Drop for Spool<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Read exactly the preselected anchor rows in increasing plan order.
/// The caller supplies physical Source ordinals for exact frame modes (no
/// CFR generation/tail padding) or the existing normalized Freeze input.
pub(crate) fn capture_anchors(
    decoder: &mut Command,
    plan: &BrushRenderPlan,
    cancel: &AtomicBool,
) -> Result<Vec<(u64, Box<[u8]>)>> {
    canceled(cancel)?;
    if plan.anchors.is_empty() {
        return Ok(Vec::new());
    }
    thread::scope(|scope| {
        let mut child = ChildGuard::start(decoder, Stdio::null(), "anchor decoder")?;
        let mut raw = child
            .0
            .stdout
            .take()
            .context("Missing Temporal Brush anchor frame pipe")?;
        let err = child
            .0
            .stderr
            .take()
            .context("Missing Temporal Brush anchor diagnostic pipe")?;
        let reader = thread::Builder::new()
            .name("kadrs-brush-anchor-reader".into())
            .spawn_scoped(scope, move || {
                let mut frames = Vec::with_capacity(plan.anchors.len());
                for &index in &plan.anchors {
                    canceled(cancel)?;
                    let mut frame = zeros(plan.layout.byte_len())?;
                    raw.read_exact(&mut frame).with_context(|| {
                        format!(
                            "Incomplete Temporal Brush {} donor frame",
                            plan.anchor_kind()
                        )
                    })?;
                    frames.push((index, frame.into_boxed_slice()));
                }
                exact_eof(&mut raw, "Temporal Brush anchor decoder")?;
                Ok::<_, anyhow::Error>(frames)
            })
            .context("Cannot start Temporal Brush anchor reader")?;
        let log = thread::Builder::new()
            .name("kadrs-brush-anchor-log".into())
            .spawn_scoped(scope, move || read_log(err))
            .context("Cannot start Temporal Brush anchor log")?;
        let status = wait_bounded_with_cancel(
            &mut child.0,
            "Temporal Brush anchor decoder",
            ANCHOR_TIMEOUT,
            Some(cancel),
        );
        let result = reader
            .join()
            .map_err(|_| anyhow::anyhow!("Temporal Brush anchor reader panicked"))?;
        let log = log
            .join()
            .map_err(|_| anyhow::anyhow!("Temporal Brush anchor log reader panicked"))??;
        succeed(status?, "anchor decoder", &log)?;
        result
    })
}

struct AbortOnDrop<'a>(&'a AtomicBool);

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Decodes/paints/encodes one normalized clip. FFV1 accepts planar yuv444p on
/// stdin, writes to the reserved path, and must report frames via
/// -progress pipe:1. Only a strictly verified complete spool can escape.
pub(crate) fn render(
    decoder: &mut Command,
    encoder: &mut Command,
    plan: &BrushRenderPlan,
    anchors: Vec<(u64, Box<[u8]>)>,
    job: BrushJob<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    canceled(cancel)?;
    let cap = job.spool_limit.min(MAX_SPOOL_BYTES);
    ensure!(
        cap != 0,
        "Temporal Brush intermediates exceed the remaining disk budget"
    );
    let mut kernel = Kernel::new(plan, job.clip_id, anchors)?;
    let mut spool = Spool::reserve(job.spool)?;
    let abort = AtomicBool::new(false);
    let completed = AtomicU64::new(0);
    let abort_ref = &abort;
    let completed_ref = &completed;

    let size = thread::scope(|scope| {
        let _abort_on_drop = AbortOnDrop(abort_ref);
        // Keep guards inside the scope so they close pipes before automatic
        // child-thread joins, including on setup error and caller unwind.
        let mut decoder = ChildGuard::start(decoder, Stdio::null(), "decoder")?;
        let mut encoder = ChildGuard::start(encoder, Stdio::piped(), "FFV1 encoder")?;
        let mut raw = decoder
            .0
            .stdout
            .take()
            .context("Missing Temporal Brush frame pipe")?;
        let mut output = encoder
            .0
            .stdin
            .take()
            .context("Missing Temporal Brush encoder pipe")?;
        let dec_err = decoder
            .0
            .stderr
            .take()
            .context("Missing Temporal Brush decoder diagnostics")?;
        let enc_err = encoder
            .0
            .stderr
            .take()
            .context("Missing Temporal Brush encoder diagnostics")?;
        let enc_progress = encoder
            .0
            .stdout
            .take()
            .context("Missing Temporal Brush encoder progress")?;
        let d_log = thread::Builder::new()
            .name("kadrs-brush-decode-log".into())
            .spawn_scoped(scope, move || read_log(dec_err))
            .context("Cannot start Temporal Brush decoder log")?;
        let e_log = thread::Builder::new()
            .name("kadrs-brush-encode-log".into())
            .spawn_scoped(scope, move || read_log(enc_err))
            .context("Cannot start Temporal Brush encoder log")?;
        let frame_count = thread::Builder::new()
            .name("kadrs-brush-encoder-frames".into())
            .spawn_scoped(scope, move || count_progress(enc_progress))
            .context("Cannot start Temporal Brush progress reader")?;

        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let pump = thread::Builder::new()
            .name("kadrs-brush-pump".into())
            .spawn_scoped(scope, move || {
                let result = (|| {
                    let mut frame = zeros(plan.layout.byte_len())?;
                    let mut painted = zeros(plan.layout.byte_len())?;
                    for n in 0..plan.frames {
                        canceled(abort_ref)?;
                        raw.read_exact(&mut frame).with_context(|| {
                            format!("Missing or incomplete Temporal Brush input frame {n}")
                        })?;
                        kernel.frame(n, &frame, &mut painted, abort_ref)?;
                        output
                            .write_all(&painted)
                            .context("Cannot write Temporal Brush frame to the lossless encoder")?;
                        completed_ref.store(n + 1, Ordering::Relaxed);
                    }
                    exact_eof(&mut raw, "Temporal Brush decoder")?;
                    output
                        .flush()
                        .context("Cannot finish Temporal Brush encoder input")?;
                    Ok::<_, anyhow::Error>(())
                })();
                drop(output);
                let _ = done_tx.send(result);
            })
            .context("Cannot start Temporal Brush frame pump")?;

        let observe = (|| -> Result<u64> {
            let deadline = Instant::now() + MAX_STAGE_TIME;
            let mut last = 0;
            let mut done = false;
            loop {
                canceled(cancel)?;
                ensure!(
                    Instant::now() < deadline,
                    "Temporal Brush prepass timed out"
                );
                let size = spool.size(cap)?;
                let sent = completed.load(Ordering::Relaxed);
                if sent > last {
                    last = sent;
                    progress(sent);
                }
                let dec = decoder
                    .0
                    .try_wait()
                    .context("Cannot inspect Temporal Brush decoder")?;
                let enc = encoder
                    .0
                    .try_wait()
                    .context("Cannot inspect Temporal Brush encoder")?;
                if let Some(status) = dec {
                    ensure!(
                        status.success(),
                        "Temporal Brush decoder exited with {status}"
                    );
                }
                if let Some(status) = enc {
                    ensure!(
                        status.success(),
                        "Temporal Brush FFV1 encoder exited with {status}"
                    );
                }
                if done && dec.is_some() && enc.is_some() {
                    return Ok(size);
                }
                if done {
                    thread::sleep(CHECK);
                } else {
                    match done_rx.recv_timeout(CHECK) {
                        Ok(result) => {
                            result?;
                            done = true;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            bail!("Temporal Brush frame pump stopped unexpectedly")
                        }
                    }
                }
            }
        })();

        if observe.is_err() {
            abort.store(true, Ordering::Relaxed);
            decoder.stop();
            encoder.stop();
        }
        let joined = pump.join();
        let d_log = d_log
            .join()
            .map_err(|_| anyhow::anyhow!("Temporal Brush decoder log reader panicked"))??;
        let e_log = e_log
            .join()
            .map_err(|_| anyhow::anyhow!("Temporal Brush encoder log reader panicked"))??;
        let written = frame_count
            .join()
            .map_err(|_| anyhow::anyhow!("Temporal Brush progress reader panicked"))??;
        let size = observe.with_context(|| {
            format!(
                "Temporal Brush prepass did not complete (decoder: {}; encoder: {})",
                log_text(&d_log),
                log_text(&e_log)
            )
        })?;
        joined.map_err(|_| anyhow::anyhow!("Temporal Brush frame pump panicked"))?;
        ensure!(
            written == plan.frames,
            "Temporal Brush encoder reported {written} of {} frames",
            plan.frames
        );
        ensure!(size != 0, "Temporal Brush encoder produced no intermediate");
        Ok::<_, anyhow::Error>(size)
    })?;
    canceled(cancel)?;
    spool.keep = true;
    Ok(size)
}

fn canceled(flag: &AtomicBool) -> Result<()> {
    ensure!(!flag.load(Ordering::Relaxed), "Temporal Brush canceled");
    Ok(())
}

fn succeed(status: ExitStatus, stage: &str, log: &[u8]) -> Result<()> {
    ensure!(
        status.success(),
        "Temporal Brush {stage} exited with {status}: {}",
        log_text(log)
    );
    Ok(())
}

fn log_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn interruptible_read(pipe: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            got => return got,
        }
    }
}

fn exact_eof(pipe: &mut impl Read, label: &str) -> Result<()> {
    let mut extra = [0];
    ensure!(
        interruptible_read(pipe, &mut extra)? == 0,
        "{label} supplied extra raw frame bytes"
    );
    Ok(())
}

fn read_log(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(CHILD_LOG_BYTES);
    let mut buffer = [0; 1024];
    loop {
        let count = interruptible_read(&mut pipe, &mut buffer)?;
        if count == 0 {
            return Ok(bytes);
        }
        let keep = count.min(CHILD_LOG_BYTES - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
    }
}

fn count_progress(mut pipe: impl Read) -> io::Result<u64> {
    let mut buffer = [0; 1024];
    let mut line = Vec::with_capacity(96);
    let mut last = 0;
    loop {
        let count = interruptible_read(&mut pipe, &mut buffer)?;
        if count == 0 {
            return Ok(last);
        }
        for &byte in &buffer[..count] {
            if byte == b'\n' || byte == b'\r' {
                if let Some(value) = line.strip_prefix(b"frame=") {
                    if let Ok(value) = std::str::from_utf8(value) {
                        if let Ok(frame) = value.trim().parse::<u64>() {
                            last = last.max(frame);
                        }
                    }
                }
                line.clear();
            } else if line.len() < 96 {
                line.push(byte);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn point(x: usize, y: usize, width: u32, height: u32) -> BrushPoint {
        BrushPoint {
            x: (x as f32 + 0.5) / width as f32,
            y: (y as f32 + 0.5) / height as f32,
        }
    }

    fn stroke(
        id: u64,
        start_ms: u64,
        end_ms: u64,
        mode: TemporalMode,
        at: BrushPoint,
    ) -> TemporalStroke {
        TemporalStroke {
            id,
            start_ms,
            end_ms,
            mode,
            points: vec![at],
            radius: 0.16,
            feather: 0.40,
            strength: 1.0,
        }
    }

    fn sample(frame: &[u8], width: usize, height: usize, x: usize, y: usize) -> [u8; 3] {
        let area = width * height;
        let p = y * width + x;
        [frame[p], frame[p + area], frame[p + 2 * area]]
    }

    fn flat(value: u8, width: usize, height: usize) -> Vec<u8> {
        let mut frame = vec![0; width * height * 3];
        let count = width * height;
        for (c, data) in frame.chunks_exact_mut(count).enumerate() {
            data.fill(value + c as u8 * 12);
        }
        frame
    }

    const MAP_W: u32 = 160;
    const MAP_H: u32 = 128;

    fn coverage_mark(anchor_ms: u64) -> TemporalStroke {
        // An L with exact source-f32 coordinates maps to pixel centres at
        // (39.5, 64), (79.5, 64), (79.5, 96); radius is exactly 16 pixels.
        TemporalStroke {
            id: 1,
            start_ms: 501,
            end_ms: 1000,
            mode: TemporalMode::Freeze { anchor_ms },
            points: vec![
                BrushPoint {
                    x: 0.25,
                    y: 129.0 / 256.0,
                },
                BrushPoint {
                    x: 0.5,
                    y: 129.0 / 256.0,
                },
                BrushPoint {
                    x: 0.5,
                    y: 193.0 / 256.0,
                },
            ],
            radius: 0.125,
            feather: 0.5,
            strength: 0.75,
        }
    }

    fn assert_coverage_empty(map: &FreezeCoverage, active: Option<(u64, u64)>) {
        assert_eq!(map.alpha.len(), (MAP_W * MAP_H) as usize);
        assert!(map.alpha.iter().all(|&value| value == 0));
        assert_eq!(map.active_local, active);
        assert_eq!(map.donor_local, None);
        assert_eq!(map.weighted_pixels, 0);
    }

    #[test]
    fn freeze_coverage_reports_actual_half_open_plan_and_floored_donor() {
        let stop = AtomicBool::new(false);
        for (fps, bounds, donor) in [(24, (7, 18), 5), (60, (16, 45), 13), (120, (31, 90), 27)] {
            let local = coverage_mark(477).trimmed_local(250, 1250).unwrap();
            let found = plan(MAP_W, MAP_H, fps, u64::from(fps), &[local], &stop)
                .unwrap()
                .unwrap();
            let freeze =
                |n| freeze_frame_coverage(Some(&found), MAP_W, MAP_H, u64::from(fps), n, &stop);
            for n in [0, bounds.0 - 1, bounds.1, u64::from(fps) - 1] {
                assert_coverage_empty(&freeze(n).unwrap(), Some(bounds));
            }
            for n in [bounds.0, bounds.1 - 1] {
                let map = freeze(n).unwrap();
                assert_eq!(map.active_local, Some(bounds));
                assert_eq!(map.donor_local, Some(donor));
                assert_eq!(map.alpha[64 * MAP_W as usize + 60], 191);
                assert!(map.weighted_pixels > 0);
            }
            assert!(freeze(u64::from(fps)).is_err());

            let clamped = coverage_mark(1550).trimmed_local(250, 1250).unwrap();
            let clamped = plan(MAP_W, MAP_H, fps, u64::from(fps), &[clamped], &stop)
                .unwrap()
                .unwrap();
            let map = freeze_frame_coverage(
                Some(&clamped),
                MAP_W,
                MAP_H,
                u64::from(fps),
                bounds.0,
                &stop,
            )
            .unwrap();
            assert_eq!(map.donor_local, Some(u64::from(fps) - 1));
        }
    }

    #[test]
    fn freeze_coverage_exact_full_feather_mask_and_same_prepass_codes() {
        let stop = AtomicBool::new(false);
        let local = coverage_mark(477).trimmed_local(250, 1250).unwrap();
        let found = plan(MAP_W, MAP_H, 24, 24, &[local], &stop)
            .unwrap()
            .unwrap();
        let map = freeze_frame_coverage(Some(&found), MAP_W, MAP_H, 24, 7, &stop).unwrap();
        let (w, h) = (MAP_W as usize, MAP_H as usize);
        assert_eq!(map.alpha.len(), w * h);
        let at = |x, y| map.alpha[y * w + x];
        assert_eq!(
            [at(60, 64), at(60, 72), at(60, 76), at(60, 80), at(60, 81)],
            [191, 191, 96, 0, 0]
        );

        // Closed-form distances to two perpendicular segments, independent
        // of production geometry/bounds/max rasterizer and Paint storage.
        let mut weighted = 0u32;
        for y in 0..h {
            for x in 0..w {
                let (xf, yf) = (x as f64, y as f64);
                let d_h = (xf - xf.clamp(39.5, 79.5)).hypot(yf - 64.0);
                let d_v = (xf - 79.5).hypot(yf - yf.clamp(64.0, 96.0));
                let t = ((d_h.min(d_v) - 8.0) / 8.0).clamp(0.0, 1.0);
                let expected = (191.25 * (1.0 - t * t * (3.0 - 2.0 * t))).round() as u8;
                assert_eq!(at(x, y), expected, "alpha at ({x},{y})");
                weighted += u32::from(expected != 0);
            }
        }
        assert_eq!(map.weighted_pixels, weighted);
        let anchor = flat(164, w, h);
        let current = flat(32, w, h);
        let mut kernel =
            Kernel::new(&found, 42, vec![(5, anchor.clone().into_boxed_slice())]).unwrap();
        let mut out = vec![0; found.layout.byte_len()];
        kernel.frame(7, &current, &mut out, &stop).unwrap();
        for p in 0..w * h {
            for lane in 0..3 {
                let i = p + lane * w * h;
                let weight = u32::from(map.alpha[p]);
                let c = u32::from(current[i]);
                let d = u32::from(anchor[i]);
                assert_eq!(
                    u32::from(out[i]),
                    (c * (255 - weight) + d * weight + 127) / 255
                );
            }
        }
    }

    #[test]
    fn freeze_coverage_hard_canvas_edge_and_self_donor() {
        let stop = AtomicBool::new(false);
        let mut authored = coverage_mark(560);
        authored.points = vec![BrushPoint { x: 0.0, y: 0.0 }];
        authored.feather = 0.0;
        let found = plan(
            MAP_W,
            MAP_H,
            24,
            24,
            &[authored.trimmed_local(250, 1250).unwrap()],
            &stop,
        )
        .unwrap()
        .unwrap();
        let map = freeze_frame_coverage(Some(&found), MAP_W, MAP_H, 24, 7, &stop).unwrap();
        assert_eq!(map.donor_local, Some(7));
        assert_eq!(map.alpha[15 * MAP_W as usize], 191);
        assert_eq!(map.alpha[16 * MAP_W as usize], 0);
        assert_eq!(map.alpha[MAP_W as usize - 1], 0);
        let mut hard = coverage_mark(560);
        hard.feather = 0.0;
        let hard = plan(
            MAP_W,
            MAP_H,
            24,
            24,
            &[hard.trimmed_local(250, 1250).unwrap()],
            &stop,
        )
        .unwrap()
        .unwrap();
        let hard = freeze_frame_coverage(Some(&hard), MAP_W, MAP_H, 24, 7, &stop).unwrap();
        assert_eq!(hard.alpha[80 * MAP_W as usize + 60], 191);
        assert_eq!(hard.alpha[81 * MAP_W as usize + 60], 0);
    }

    #[test]
    fn freeze_coverage_distinguishes_dormant_quantized_and_invalid() {
        let stop = AtomicBool::new(false);
        let mut mark = coverage_mark(400);
        mark.strength = 0.0;
        assert!(mark.trimmed_local(250, 1250).is_none());
        assert!(coverage_mark(400).trimmed_local(0, 250).is_none());
        let none = freeze_frame_coverage(None, MAP_W, MAP_H, 24, 7, &stop).unwrap();
        assert_coverage_empty(&none, None);

        mark.strength = 0.0001;
        let found = plan(
            MAP_W,
            MAP_H,
            24,
            24,
            &[mark.trimmed_local(250, 1250).unwrap()],
            &stop,
        )
        .unwrap()
        .unwrap();
        let blank = freeze_frame_coverage(Some(&found), MAP_W, MAP_H, 24, 7, &stop).unwrap();
        assert_coverage_empty(&blank, Some((7, 18)));
        for (w, h, frames, n) in [
            (0, MAP_H, 24, 0),
            (641, MAP_H, 24, 0),
            (80, 361, 24, 0),
            (91, MAP_H, 24, 0),
            (MAP_W, MAP_H, 0, 0),
            (MAP_W, MAP_H, 24, 24),
            (MAP_W, MAP_H, 721, 0),
            (u32::MAX, u32::MAX, u64::MAX, u64::MAX),
        ] {
            assert!(freeze_frame_coverage(None, w, h, frames, n, &stop).is_err());
        }
        let max = freeze_frame_coverage(None, 640, 360, 720, 719, &stop).unwrap();
        assert_eq!(max.alpha.len(), 230_400);
        stop.store(true, Ordering::Relaxed);
        assert!(freeze_frame_coverage(None, MAP_W, MAP_H, 24, 7, &stop).is_err());
        assert!(freeze_frame_coverage(Some(&found), MAP_W, MAP_H, 24, 7, &stop).is_err());
    }

    #[test]
    fn freeze_coverage_rejects_nonfreezes_combined_and_corrupt_plans_even_inactive() {
        use crate::impact::ImpactPulse;
        use crate::temporal_impact::TemporalImpactBinding;

        let stop = AtomicBool::new(false);
        let base = coverage_mark(477).trimmed_local(250, 1250).unwrap();
        let one = || {
            plan(MAP_W, MAP_H, 24, 24, std::slice::from_ref(&base), &stop)
                .unwrap()
                .unwrap()
        };
        let rejects = |value: &BrushRenderPlan| {
            assert!(freeze_frame_coverage(Some(value), MAP_W, MAP_H, 24, 0, &stop).is_err());
        };
        let correct = one();
        assert!(freeze_frame_coverage(Some(&correct), MAP_W - 2, MAP_H, 24, 0, &stop).is_err());
        assert!(freeze_frame_coverage(Some(&correct), MAP_W, MAP_H, 25, 0, &stop).is_err());

        let mut delay = base.clone();
        delay.mode = TemporalMode::Delay { delay_ms: 40 };
        let planned_delay = plan(MAP_W, MAP_H, 24, 24, &[delay.clone()], &stop)
            .unwrap()
            .unwrap();
        rejects(&planned_delay);
        delay.id = 2;
        let multi = plan(MAP_W, MAP_H, 24, 24, &[base.clone(), delay], &stop)
            .unwrap()
            .unwrap();
        rejects(&multi);
        let mut modified = one();
        modified.strokes[0].follow = Some(FollowSchedule {
            first: 7,
            placements: vec![
                Placement {
                    current: [0, 0],
                    donor: [0, 0]
                };
                11
            ],
        });
        rejects(&modified);
        let mut modified = one();
        modified.strokes[0].impact = Some(
            ResolvedTemporalImpact::new(
                ImpactPulse {
                    id: 1,
                    peak_sample: 15_000,
                    attack_samples: 4_000,
                    hold_samples: 0,
                    decay_samples: 4_000,
                    intensity: 1.0,
                    flash: 0.2,
                    duck: 0.2,
                },
                TemporalImpactBinding {
                    pulse_id: 1,
                    amount_permille: 500,
                },
                48_000,
            )
            .unwrap(),
        );
        rejects(&modified);
        for corrupt in [
            (|p: &mut BrushRenderPlan| p.strokes[0].rect.x0 = usize::MAX)
                as fn(&mut BrushRenderPlan),
            |p| p.strokes[0].rect.y1 = usize::MAX,
            |p| {
                p.strokes[0].alpha.pop();
            },
            |p| p.strokes[0].end = p.frames + 1,
            |p| p.strokes[0].donor = Donor::Freeze(p.frames),
            |p| p.anchors.clear(),
        ] {
            let mut modified = one();
            corrupt(&mut modified);
            rejects(&modified);
        }
    }

    #[test]
    fn metadata_observes_only_a_rasterized_freeze_with_a_distinct_recipient() {
        let stop = AtomicBool::new(false);
        let valid = stroke(
            1, 0, 80, TemporalMode::Freeze { anchor_ms: 0 }, point(8, 8, 32, 18),
        );
        let mut corner = valid.clone();
        corner.points[0] = BrushPoint { x: 0.0, y: 0.0 };
        corner.radius = crate::temporal_brush::MIN_TEMPORAL_RADIUS;
        let mut only_self = valid.clone();
        only_self.end_ms = 30;
        let mut delay = valid.clone();
        delay.mode = TemporalMode::Delay { delay_ms: 40 };
        let mut quantized_away = valid.clone();
        quantized_away.strength = 0.0001;
        for (reference, expected) in [
            (valid, true),
            (corner, false),
            (only_self, false),
            (delay, false),
            (quantized_away, false),
        ] {
            let realized = plan(32, 18, 24, 6, &[reference], &stop).unwrap().unwrap();
            assert_eq!(realized.has_effective_ordinary_freeze(), expected);
        }
    }

    #[test]
    fn freeze_follow_metadata_requires_non_donor_translation_supported_on_both_sides() -> Result<()>
    {
        let stop = AtomicBool::new(false);
        let mark = stroke(
            1,
            0,
            100,
            TemporalMode::Freeze { anchor_ms: 0 },
            point(8, 8, 32, 18),
        );
        let place = |current, donor| Placement { current, donor };
        let unmoved = place([0, 0], [0, 0]);
        let moved = place([2, -1], [-2, 1]);
        let build = |reference: &TemporalStroke, placements| {
            plan_with_effects(
                32,
                18,
                24,
                6,
                std::slice::from_ref(reference),
                BrushEffects {
                    follows: BTreeMap::from([(
                        1,
                        FollowSchedule {
                            first: 0,
                            placements,
                        },
                    )]),
                    ..Default::default()
                },
                &stop,
            )
        };

        // One valid recipient suffices; the self frame and the last
        // recipient need not independently qualify.
        let offscreen = place([32, 0], [0, 0]);
        let positive =
            build(&mark, vec![unmoved, moved, offscreen])?.context("missing Freeze Follow plan")?;
        assert!(positive.has_effective_ordinary_freeze_follow());
        assert!(!positive.has_effective_ordinary_freeze());
        for shift in [
            place([1, 0], [0, 0]),
            place([0, 0], [-1, 0]),
            place([0, 1], [0, 1]),
        ] {
            assert!(build(&mark, vec![unmoved, shift, unmoved])?
                .unwrap()
                .has_effective_ordinary_freeze_follow());
        }
        for (case, on_self, on_recipient) in [
            ("zero schedule", unmoved, unmoved),
            ("only the donor translates", moved, unmoved),
            ("recipient X outside", unmoved, offscreen),
            ("donor X outside", unmoved, place([0, 0], [i32::MIN, 0])),
            ("recipient Y outside", unmoved, place([0, -18], [0, 0])),
            ("donor Y outside", unmoved, place([0, 0], [0, 18])),
            (
                "incomplete donor footprint",
                unmoved,
                place([2, -1], [-6, 0]),
            ),
        ] {
            let realized = build(&mark, vec![on_self, on_recipient, on_recipient])?.unwrap();
            assert!(!realized.has_effective_ordinary_freeze_follow(), "{case}");
        }

        // Exercise the same positive production painter: opaque donor
        // center comes from (6,9), not the destination coordinate (10,7).
        let mut donor = flat(200, 32, 18);
        for (plane, code) in [170, 182, 194].into_iter().enumerate() {
            donor[plane * 32 * 18 + 9 * 32 + 6] = code;
        }
        let original = flat(30, 32, 18);
        let mut output = vec![0; original.len()];
        let mut kernel = Kernel::new(&positive, 1, vec![(0, donor.into_boxed_slice())])?;
        kernel.frame(1, &original, &mut output, &stop)?;
        assert_eq!(sample(&output, 32, 18, 10, 7), [170, 182, 194]);
        assert_eq!(sample(&output, 32, 18, 0, 0), [30, 42, 54]);
        Ok(())
    }

    #[test]
    fn freeze_follow_metadata_refuses_loss_of_raster_plan_or_ordinary_exclusivity() -> Result<()> {
        use crate::impact::{ImpactPreset, ImpactPulse};
        use crate::temporal_impact::TemporalImpactBinding;

        let stop = AtomicBool::new(false);
        let mark = stroke(
            1,
            0,
            100,
            TemporalMode::Freeze { anchor_ms: 0 },
            point(8, 8, 32, 18),
        );
        let supported = Placement {
            current: [1, 1],
            donor: [0, 0],
        };
        let follow = |first, count| BrushEffects {
            follows: BTreeMap::from([(
                1,
                FollowSchedule {
                    first,
                    placements: vec![supported; count],
                },
            )]),
            ..Default::default()
        };
        let build = |strokes: &[TemporalStroke], effects| {
            plan_with_effects(32, 18, 24, 6, strokes, effects, &stop)
        };
        let one = std::slice::from_ref(&mark);
        for fallback in [BrushEffects::default(), follow(1, 3), follow(0, 2)] {
            let rendered = build(one, fallback)?.unwrap();
            assert!(rendered.has_effective_ordinary_freeze());
            assert!(!rendered.has_effective_ordinary_freeze_follow());
        }

        let mut zero_alpha = mark.clone();
        zero_alpha.strength = 0.0001;
        assert!(!build(&[zero_alpha], follow(0, 3))?
            .unwrap()
            .has_effective_ordinary_freeze_follow());
        let mut only_self = mark.clone();
        only_self.end_ms = 30;
        assert!(!build(&[only_self], follow(0, 1))?
            .unwrap()
            .has_effective_ordinary_freeze_follow());
        let mut delay = mark.clone();
        delay.mode = TemporalMode::Delay { delay_ms: 1 };
        assert!(!build(&[delay], follow(0, 3))?
            .unwrap()
            .has_effective_ordinary_freeze_follow());

        let mut another = mark.clone();
        another.id = 2;
        assert!(!build(&[mark.clone(), another], follow(0, 3))?
            .unwrap()
            .has_effective_ordinary_freeze_follow());
        let pulse = ImpactPulse::from_preset(8, 4000, ImpactPreset::default())?;
        let impact = ResolvedTemporalImpact::new(
            pulse,
            TemporalImpactBinding {
                pulse_id: 8,
                amount_permille: 500,
            },
            48_000,
        )?;
        let mut modulated = follow(0, 3);
        modulated.impacts.insert(1, impact);
        assert!(!build(one, modulated)?
            .unwrap()
            .has_effective_ordinary_freeze_follow());
        Ok(())
    }

    #[test]
    fn frame_echo_ramp_paints_the_authored_half_open_window_from_original_history() {
        use crate::temporal_brush::frame_echo_frame_shadow_with_ramp;

        const W: usize = 32;
        const H: usize = 18;
        const TRIM_IN: u64 = 250;
        const TRIM_OUT: u64 = 750;
        let cases: [(&str, u64, u8, Option<u16>, &[u16]); 5] = [
            (
                "missing donor does not rebase ramp",
                1,
                3,
                Some(1000),
                &[0, 250, 500, 750, 1000],
            ),
            (
                "zero with donor still supplies original history",
                2,
                1,
                Some(1000),
                &[0, 250, 500, 750, 1000],
            ),
            (
                "decreasing to no paint at the final authored frame",
                2,
                1,
                Some(0),
                &[733, 489, 244, 0],
            ),
            ("half-up at midpoint", 2, 1, Some(400), &[101, 251, 400]),
            ("legacy constant", 1, 3, None, &[736, 736, 736, 736, 736]),
        ];
        let stop = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            let trim_in_frame = TRIM_IN * u64::from(fps) / 1000;
            let count = (TRIM_OUT - TRIM_IN) * u64::from(fps) / 1000;
            // Distinct fixture samples per nearby physical frame and per plane.
            let sample_value = |n: u64, plane: usize| 30 + 20 * (n % 8) as u8 + 12 * plane as u8;
            for (name, first, delay, end_mix, expected_mixes) in cases {
                let end = first + expected_mixes.len() as u64;
                let source_in = trim_in_frame + first;
                let source_out = trim_in_frame + end;
                let start_mix = expected_mixes[0];
                let (start_ms, end_ms) = frame_echo_frame_shadow_with_ramp(
                    fps, source_in, source_out, delay, start_mix, end_mix,
                )
                .unwrap();
                let authored = stroke(
                    1,
                    start_ms,
                    end_ms,
                    TemporalMode::FrameEcho {
                        fps,
                        start_frame: source_in,
                        end_frame: source_out,
                        delay_frames: delay,
                        mix_permille: start_mix,
                        mix_end_permille: end_mix,
                    },
                    point(9, 8, W as u32, H as u32),
                );
                let local = authored.trimmed_local(TRIM_IN, TRIM_OUT).unwrap();
                let plan = plan(W as u32, H as u32, fps, count, &[local], &stop)
                    .unwrap()
                    .unwrap();
                assert!(plan.anchor_frames().is_empty());
                assert_eq!(plan.delay_capacity, usize::from(delay));
                let paint = &plan.strokes[0];
                let alpha = |x, y| {
                    if (paint.rect.x0..paint.rect.x1).contains(&x)
                        && (paint.rect.y0..paint.rect.y1).contains(&y)
                    {
                        paint.alpha[(y - paint.rect.y0) * paint.rect.width() + x - paint.rect.x0]
                    } else {
                        0
                    }
                };
                assert_eq!(alpha(9, 8), 255);
                assert!((1..255).contains(&alpha(11, 8)));
                assert_eq!(alpha(20, 8), 0);
                let mut kernel = Kernel::new(&plan, 42, Vec::new()).unwrap();
                let mut output = vec![0; plan.layout.byte_len()];
                for n in 0..count {
                    let input = flat(sample_value(n, 0), W, H);
                    kernel.frame(n, &input, &mut output, &stop).unwrap();
                    let reference = if (first..end).contains(&n) {
                        n.checked_sub(u64::from(delay))
                            .map(|before| (before, expected_mixes[(n - first) as usize]))
                    } else {
                        None
                    };
                    if reference.is_none_or(|(_, mix)| mix == 0) {
                        assert_eq!(output, input, "{name} at {fps} fps, frame {n}");
                        continue;
                    }
                    let (before, mix) = reference.unwrap();
                    for y in 0..H {
                        for x in 0..W {
                            let expected: [u8; 3] = std::array::from_fn(|plane| {
                                let weight = u64::from(alpha(x, y)) * u64::from(mix);
                                let now = u64::from(sample_value(n, plane));
                                // The reference is the unpainted fixture, never prior output.
                                let donor = u64::from(sample_value(before, plane));
                                ((now * (255_000 - weight) + donor * weight + 127_500) / 255_000)
                                    as u8
                            });
                            assert_eq!(
                                sample(&output, W, H, x, y),
                                expected,
                                "{name} at {fps} fps, frame {n}, pixel {x},{y}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn causal_delay_uses_unpainted_history_and_freeze_respects_half_open_bounds() {
        let width = 32;
        let height = 18;
        let pos = point(8, 8, width, height);
        let freeze = stroke(
            1,
            150,
            300,
            TemporalMode::Freeze { anchor_ms: 55 },
            pos.clone(),
        );
        let delay = stroke(2, 300, 600, TemporalMode::Delay { delay_ms: 175 }, pos);
        let stop = AtomicBool::new(false);
        let plan = plan(width, height, 10, 7, &[freeze, delay], &stop)
            .unwrap()
            .unwrap();
        assert_eq!(plan.anchor_frames(), [0]);
        let mut kernel =
            Kernel::new(&plan, 42, vec![(0, flat(20, 32, 18).into_boxed_slice())]).unwrap();
        let mut out = vec![0; plan.layout.byte_len()];
        let first = [20, 30, 20, 30, 40, 50, 80];
        for n in 0..7 {
            let frame = flat(20 + 10 * n, 32, 18);
            kernel.frame(u64::from(n), &frame, &mut out, &stop).unwrap();
            let wanted = first[n as usize];
            assert_eq!(
                sample(&out, 32, 18, 8, 8),
                [wanted, wanted + 12, wanted + 24]
            );
            assert_eq!(sample(&out, 32, 18, 30, 14), sample(&frame, 32, 18, 30, 14));
        }
    }

    #[test]
    fn impact_scales_quantized_alpha_on_actual_program_clock_with_original_delay_donors() {
        use crate::impact::ImpactPulse;
        use crate::temporal_impact::TemporalImpactBinding;

        let (w, h) = (32, 18);
        let pos = (10, 8);
        let stop = AtomicBool::new(false);
        let start = 11;
        for fps in [24, 30, 60, 120] {
            let period = 48_000 / fps;
            let binding = TemporalImpactBinding {
                pulse_id: 8,
                amount_permille: 500,
            };
            let pulse = ImpactPulse {
                id: 8,
                peak_sample: (start + 2) * u64::from(period),
                attack_samples: 2 * period,
                hold_samples: 0,
                decay_samples: 2 * period,
                intensity: 1.0,
                flash: 0.31,
                duck: 0.71,
            };
            let modulation = ResolvedTemporalImpact::new(pulse, binding, 48_000).unwrap();
            let mut mark = stroke(
                1,
                1,
                3_000 / u64::from(fps) + 1,
                TemporalMode::Delay { delay_ms: 1 },
                point(pos.0, pos.1, w as u32, h as u32),
            );
            mark.strength = 0.3; // legacy alpha77 at center
            for tracked in [false, true] {
                let mut effects = BrushEffects {
                    program_start: start,
                    impacts: BTreeMap::from([(1, modulation)]),
                    ..Default::default()
                };
                let (dst, src) = if tracked {
                    effects.follows.insert(
                        1,
                        FollowSchedule {
                            first: 1,
                            placements: vec![
                                Placement {
                                    current: [2, 1],
                                    donor: [4, -1],
                                };
                                3
                            ],
                        },
                    );
                    ((pos.0 + 2, pos.1 + 1), (pos.0 + 4, pos.1 - 1))
                } else {
                    (pos, pos)
                };
                let plan =
                    plan_with_effects(w as u32, h as u32, fps, 5, &[mark.clone()], effects, &stop)
                        .unwrap()
                        .unwrap();
                assert!(plan.anchor_frames().is_empty());
                let mut kernel = Kernel::new(&plan, 42, Vec::new()).unwrap();
                let frames = [20, 220, 20, 220, 20].map(|v| {
                    let mut pixels = flat(v, w, h);
                    if tracked {
                        // A nonuniform donor identifies independently
                        // compensated sampling, not a shifted mask only.
                        for plane in 0..3 {
                            pixels[plane * w * h + src.1 * w + src.0] -= 9;
                        }
                    }
                    pixels
                });
                let mut out = vec![0; plan.layout.byte_len()];
                for (n, &alpha) in [0, 19, 39, 19, 0].iter().enumerate() {
                    kernel.frame(n as u64, &frames[n], &mut out, &stop).unwrap();
                    let yuv = sample(&frames[n], w, h, dst.0, dst.1);
                    let past = sample(&frames[n.saturating_sub(1)], w, h, src.0, src.1);
                    let expected = std::array::from_fn(|i| {
                        ((u32::from(yuv[i]) * (255 - alpha) + u32::from(past[i]) * alpha + 127)
                            / 255) as u8
                    });
                    assert_eq!(
                        sample(&out, w, h, dst.0, dst.1),
                        expected,
                        "{fps} {tracked} {n}"
                    );
                    assert_eq!(sample(&out, w, h, 25, 14), sample(&frames[n], w, h, 25, 14));
                    if alpha == 0 {
                        assert_eq!(out, frames[n]);
                    }
                }
            }
        }
    }

    #[test]
    fn impact_window_overflow_is_rejected_before_allocation_and_full_gain_is_exact() {
        use crate::impact::{ImpactPreset, ImpactPulse};
        use crate::temporal_impact::TemporalImpactBinding;
        let impact = ResolvedTemporalImpact::new(
            ImpactPulse::from_preset(8, 0, ImpactPreset::default()).unwrap(),
            TemporalImpactBinding {
                pulse_id: 8,
                amount_permille: 1000,
            },
            48_000,
        )
        .unwrap();
        let mark = stroke(
            1,
            1,
            100,
            TemporalMode::Freeze { anchor_ms: 0 },
            point(10, 8, 32, 18),
        );
        let err = plan_with_effects(
            32,
            18,
            120,
            5,
            &[mark],
            BrushEffects {
                program_start: u64::MAX,
                impacts: BTreeMap::from([(1, impact)]),
                ..Default::default()
            },
            &AtomicBool::new(false),
        );
        assert!(err.err().unwrap().to_string().contains("programme window"));
        for alpha in 0..=255 {
            assert_eq!(effective_alpha::<false>(alpha, 1.0), u32::from(alpha));
            assert_eq!(effective_alpha::<true>(alpha, 1.0), u32::from(alpha));
            assert_eq!(effective_alpha::<true>(alpha, 0.0), 0);
        }
    }

    #[test]
    fn feather_is_smooth_polyline_falloff_and_budgets_are_preflight() {
        let stop = AtomicBool::new(false);
        let width = 32;
        let height = 24;
        let mut s = stroke(
            1,
            0,
            100,
            TemporalMode::Freeze { anchor_ms: 0 },
            point(8, 8, width, height),
        );
        s.points.push(point(20, 8, width, height));
        s.feather = 0.75;
        s.radius = 0.25;
        s.strength = 0.5;
        let layout = plan(width, height, 10, 1, &[s], &stop).unwrap().unwrap();
        let mesh = &layout.strokes[0];
        let alpha = |x, y| mesh.alpha[(y - mesh.rect.y0) * mesh.rect.width() + x - mesh.rect.x0];
        // Radius=6, inner=1.5px, so an alpha half at y=8 and monotone
        // stepped fade toward the zero exactly at the outer edge.
        assert!((127..=128).contains(&alpha(14, 8)));
        assert!(alpha(14, 10) > alpha(14, 11) && alpha(14, 11) > alpha(14, 13));
        assert_eq!(alpha(14, 14), 0);
        let oversized = stroke(
            1,
            0,
            1000,
            TemporalMode::Delay { delay_ms: 1000 },
            BrushPoint { x: 0.5, y: 0.5 },
        );
        assert!(plan(2560, 1440, 120, 120, &[oversized.clone()], &stop)
            .err()
            .expect("working budget must fail")
            .to_string()
            .contains("working budget"));
        assert!(plan(32, 18, 10, 2, &[oversized], &AtomicBool::new(true)).is_err());
    }

    fn decoder(tools: &MediaTools, select: Option<u64>, realtime: bool) -> Command {
        let mut process = command(tools.ffmpeg());
        process.args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
        ]);
        if realtime {
            process.arg("-re");
        }
        process.args([
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=32x18:r=10:d=0.8,format=yuv444p,geq=lum='30+N*20':cb='100+N':cr='150+N'",
        ]);
        if let Some(frame) = select {
            process.args(["-vf", &format!("select=eq(n\\,{frame})"), "-frames:v", "1"]);
        }
        process.args([
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        process
    }

    fn encoder(tools: &MediaTools, path: &Path) -> Command {
        encoder_at(tools, path, "10")
    }

    fn encoder_at(tools: &MediaTools, path: &Path, fps: &str) -> Command {
        sized_encoder_at(tools, path, fps, "32x18")
    }

    fn sized_encoder_at(tools: &MediaTools, path: &Path, fps: &str, size: &str) -> Command {
        let mut process = command(tools.ffmpeg());
        process
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pixel_format",
                "yuv444p",
                "-video_size",
                size,
                "-framerate",
                fps,
                "-i",
                "pipe:0",
                "-an",
                "-c:v",
                "ffv1",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-progress",
                "pipe:1",
                "-f",
                "matroska",
            ])
            .arg(path);
        process
    }

    #[test]
    fn real_ffv1_prepass_uses_predecoded_freeze_and_bounded_delay_in_exact_planes() {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for Temporal Brush tests");
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("brush.mkv");
        let stop = AtomicBool::new(false);
        let freeze = stroke(
            1,
            200,
            600,
            TemporalMode::Freeze { anchor_ms: 100 },
            point(8, 8, 32, 18),
        );
        let delay = stroke(
            2,
            0,
            800,
            TemporalMode::Delay { delay_ms: 200 },
            point(22, 8, 32, 18),
        );
        let plan = plan(32, 18, 10, 8, &[freeze, delay], &stop)
            .unwrap()
            .unwrap();
        let anchors = capture_anchors(&mut decoder(&tools, Some(1), false), &plan, &stop).unwrap();
        assert_eq!(sample(&anchors[0].1, 32, 18, 0, 0), [50, 101, 151]);
        let mut report = Vec::new();
        let written = render(
            &mut decoder(&tools, None, false),
            &mut encoder(&tools, &spool),
            &plan,
            anchors,
            BrushJob {
                clip_id: 7,
                spool: &spool,
                spool_limit: 64_000,
            },
            &stop,
            |done| report.push(done),
        )
        .unwrap();
        assert_eq!(written, fs::metadata(&spool).unwrap().len());
        assert_eq!(report.last(), Some(&8));
        assert!(report.windows(2).all(|pair| pair[0] < pair[1]));
        let decoded = command(tools.ffmpeg())
            .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
            .arg(&spool)
            .args([
                "-fps_mode",
                "passthrough",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "decode: {}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let frame_size = 32 * 18 * 3;
        assert_eq!(decoded.stdout.len(), frame_size * 8);
        let value = |n: u8| [30 + n * 20, 100 + n, 150 + n];
        for (n, frame) in decoded.stdout.chunks_exact(frame_size).enumerate() {
            let n = n as u8;
            assert_eq!(
                sample(frame, 32, 18, 8, 8),
                value(if (2..6).contains(&n) { 1 } else { n })
            );
            assert_eq!(sample(frame, 32, 18, 22, 8), value(n.saturating_sub(2)));
            assert_eq!(sample(frame, 32, 18, 31, 16), value(n));
        }
    }

    #[test]
    fn canceled_live_prepass_removes_only_its_reserved_partial_file() {
        let tools = MediaTools::discover().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("canceled.mkv");
        let sentinel = dir.path().join("leave intact");
        fs::write(&sentinel, b"sentinel").unwrap();
        let stop = AtomicBool::new(false);
        let delay = stroke(
            2,
            0,
            800,
            TemporalMode::Delay { delay_ms: 200 },
            point(22, 8, 32, 18),
        );
        let plan = plan(32, 18, 10, 8, &[delay], &stop).unwrap().unwrap();
        let timed = Instant::now();
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::Relaxed);
            });
            render(
                &mut decoder(&tools, None, true),
                &mut encoder(&tools, &spool),
                &plan,
                Vec::new(),
                BrushJob {
                    clip_id: 7,
                    spool: &spool,
                    spool_limit: 64_000,
                },
                &stop,
                |_| {},
            )
        });
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("canceled"), "{error:#}");
        assert!(timed.elapsed() < Duration::from_secs(3));
        assert!(!spool.exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"sentinel");
    }
    fn reverse_mark(fps: u32, first: u64, end: u64) -> TemporalStroke {
        let (start_ms, end_ms) =
            crate::temporal_brush::reverse_frame_shadow(fps, first, end).unwrap();
        stroke(
            1,
            start_ms,
            end_ms,
            TemporalMode::ReverseFrames {
                fps,
                start_frame: first,
                end_frame: end,
            },
            point(8, 8, 32, 18),
        )
    }

    #[test]
    fn reverse_plan_ignores_rounded_ms_and_mirrors_the_separate_immutable_bank() {
        let stop = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            let mark = reverse_mark(fps, 2, 7);
            assert_ne!(frame_ceil(mark.end_ms, fps), 7, "non-grid shadow fixture");
            assert_eq!(active_frames(&mark, fps, 8), (2, 7));
            let plan = plan(32, 18, fps, 8, &[mark], &stop).unwrap().unwrap();
            assert_eq!(plan.anchor_frames(), &[2, 3, 4, 5, 6]);
            assert_eq!(plan.delay_capacity, 0);

            let anchors = || {
                (2..7)
                    .map(|n| (n, flat(20 + n as u8 * 10, 32, 18).into_boxed_slice()))
                    .collect::<Vec<_>>()
            };
            let mut wrong = anchors();
            wrong[0].0 = 1;
            assert!(Kernel::new(&plan, 42, wrong).is_err());
            let mut short = anchors();
            short[2].1 = Box::new([0]);
            assert!(Kernel::new(&plan, 42, short).is_err());
            let mut kernel = Kernel::new(&plan, 42, anchors()).unwrap();
            let mut painted = vec![0; plan.layout.byte_len()];

            // Distinct bytes simulate the ordinary current decode vs the
            // physical donor input. Reverse must not read any prior painted
            // output or reuse ordinary current even for the central ordinal.
            for n in 0..8 {
                let original = flat(130 + n as u8 * 5, 32, 18);
                kernel.frame(n, &original, &mut painted, &stop).unwrap();
                if (2..7).contains(&n) {
                    let value = 20 + (8 - n) as u8 * 10;
                    assert_eq!(
                        sample(&painted, 32, 18, 8, 8),
                        [value, value + 12, value + 24]
                    );
                    assert_eq!(
                        sample(&painted, 32, 18, 30, 14),
                        sample(&original, 32, 18, 30, 14)
                    );
                } else {
                    assert_eq!(painted, original);
                }
            }
            assert!(kernel.history.is_none());
        }
        let donor = Donor::Reverse { first: 2, end: 7 };
        assert_eq!(donor.ordinal(2), Some(6));
        assert_eq!(donor.ordinal(4), Some(4));
        assert_eq!(donor.ordinal(6), Some(2));
        assert_eq!(donor.ordinal(1), None);
        assert_eq!(donor.ordinal(7), None);
        assert_eq!(donor.ordinal(u64::MAX), None);
    }

    #[test]
    fn reverse_preflight_fails_closed_and_zero_strength_never_allocates_donors() {
        use crate::impact::{ImpactPreset, ImpactPulse};
        use crate::temporal_impact::TemporalImpactBinding;

        let stop = AtomicBool::new(false);
        assert!(check_reverse_donor_budget(2048, 1024, 16).is_ok()); // exactly 96 MiB
        assert!(check_reverse_donor_budget(2048, 1024, 17).is_err());
        assert!(check_reverse_donor_budget(u32::MAX, u32::MAX, 120).is_err());
        assert!(check_reverse_donor_budget(32, 18, 1).is_err());

        let long = reverse_mark(120, 2, 19);
        let refusal = plan(1920, 1080, 120, 20, std::slice::from_ref(&long), &stop)
            .err()
            .expect("17 raw 1080p donor frames overflow 96 MiB");
        assert!(refusal.to_string().contains("96 МиБ"));
        let mut zero = long;
        zero.strength = 0.0;
        assert!(plan(1920, 1080, 120, 20, &[zero], &stop).unwrap().is_none());

        let mark = reverse_mark(120, 2, 7);
        assert!(plan(32, 18, 60, 8, std::slice::from_ref(&mark), &stop).is_err());
        assert!(plan(32, 18, 120, 6, std::slice::from_ref(&mark), &stop).is_err());
        assert!(plan(32, 18, 120, 1_441, std::slice::from_ref(&mark), &stop).is_err());
        let mut malformed = mark.clone();
        malformed.mode = TemporalMode::ReverseFrames {
            fps: 120,
            start_frame: u64::MAX - 1,
            end_frame: u64::MAX,
        };
        assert!(plan(32, 18, 120, 8, &[malformed], &stop).is_err());

        let mut dormant_delay = stroke(
            2,
            0,
            8,
            TemporalMode::Delay { delay_ms: 1 },
            point(8, 8, 32, 18),
        );
        dormant_delay.strength = 0.0;
        assert!(plan(32, 18, 120, 8, &[mark.clone(), dormant_delay], &stop).is_err());

        let unsupported_follow = BrushEffects {
            follows: BTreeMap::from([(
                mark.id,
                FollowSchedule {
                    first: 2,
                    placements: Vec::new(),
                },
            )]),
            ..Default::default()
        };
        assert!(plan_with_effects(
            32,
            18,
            120,
            8,
            std::slice::from_ref(&mark),
            unsupported_follow,
            &stop,
        )
        .is_err());
        let binding = TemporalImpactBinding {
            pulse_id: 31,
            amount_permille: 600,
        };
        let pulse = ImpactPulse::from_preset(31, 48_000, ImpactPreset::default()).unwrap();
        let impact = ResolvedTemporalImpact::new(pulse, binding, 96_000).unwrap();
        let unsupported_impact = BrushEffects {
            impacts: BTreeMap::from([(mark.id, impact)]),
            ..Default::default()
        };
        assert!(plan_with_effects(
            32,
            18,
            120,
            8,
            std::slice::from_ref(&mark),
            unsupported_impact,
            &stop,
        )
        .is_err());
        assert!(plan(32, 18, 120, 8, &[mark], &AtomicBool::new(true)).is_err());
    }

    fn reverse_decoder(tools: &MediaTools, select: Option<&str>, count: &str) -> Command {
        let mut ff = command(tools.ffmpeg());
        ff.args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=32x18:r=24:d=1,format=yuv444p,geq=lum='30+N*20':cb='100+N':cr='150+N'",
        ]);
        if let Some(select) = select {
            ff.args(["-vf", select]);
        }
        ff.args([
            "-frames:v",
            count,
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        ff
    }

    #[test]
    fn reverse_real_lossless_pipe_keeps_exact_current_exterior_and_blends_all_planes() {
        let tools = MediaTools::discover().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("reverse.mkv");
        let stop = AtomicBool::new(false);
        let mut mark = reverse_mark(24, 2, 7);
        mark.radius = 2.0 / 9.0; // 4px on the shorter side
        mark.feather = 0.5;
        mark.strength = 0.5;
        let plan = plan(32, 18, 24, 8, &[mark], &stop).unwrap().unwrap();
        // Ensure separate anchor reads fail on both missing and extra raw
        // frames; the accepted stream is exactly n=2..6 from zero.
        assert!(capture_anchors(
            &mut reverse_decoder(&tools, Some("select='between(n,2,5)'"), "8"),
            &plan,
            &stop
        )
        .is_err());
        assert!(capture_anchors(
            &mut reverse_decoder(&tools, Some("select='between(n,2,7)'"), "8"),
            &plan,
            &stop
        )
        .is_err());
        let anchors = capture_anchors(
            &mut reverse_decoder(&tools, Some("select='between(n,2,6)'"), "5"),
            &plan,
            &stop,
        )
        .unwrap();
        let values = |n: u8| [30 + n * 20, 100 + n, 150 + n];
        for (index, bytes) in &anchors {
            assert_eq!(sample(bytes, 32, 18, 8, 8), values(*index as u8));
        }

        let mut progress = Vec::new();
        let bytes = render(
            &mut reverse_decoder(&tools, None, "8"),
            &mut encoder_at(&tools, &spool, "24"),
            &plan,
            anchors,
            BrushJob {
                clip_id: 11,
                spool: &spool,
                spool_limit: 64_000,
            },
            &stop,
            |count| progress.push(count),
        )
        .unwrap();
        assert_eq!(bytes, fs::metadata(&spool).unwrap().len());
        assert_eq!(progress.last(), Some(&8));
        let decode = command(tools.ffmpeg())
            .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
            .arg(&spool)
            .args([
                "-pix_fmt",
                "yuv444p",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            decode.status.success(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
        let size = plan.layout.byte_len();
        assert_eq!(decode.stdout.len(), 8 * size);
        let blend = |dst: [u8; 3], src: [u8; 3], alpha: u32| -> [u8; 3] {
            std::array::from_fn(|p| {
                ((u32::from(dst[p]) * (255 - alpha) + u32::from(src[p]) * alpha + 127) / 255) as u8
            })
        };
        for (n, frame) in decode.stdout.chunks_exact(size).enumerate() {
            let n = n as u8;
            let cur = values(n);
            let donor = values(if (2..7).contains(&n) { 8 - n } else { n });
            // Center alpha 128; midpoint of the smoothstep band yields alpha 64;
            // edge, far exterior and whole out-of-window frames are same.
            assert_eq!(sample(frame, 32, 18, 8, 8), blend(cur, donor, 128), "{n}");
            assert_eq!(sample(frame, 32, 18, 11, 8), blend(cur, donor, 64), "{n}");
            assert_eq!(sample(frame, 32, 18, 12, 8), cur, "{n}");
            assert_eq!(sample(frame, 32, 18, 31, 16), cur, "{n}");
            if !(2..7).contains(&n) || n == 4 {
                for plane in 0..3 {
                    assert!(frame[plane * 576..(plane + 1) * 576]
                        .iter()
                        .all(|&p| p == cur[plane]));
                }
            }
        }
    }

    fn half_mark(fps: u32, first: u64, end: u64, height: u32) -> TemporalStroke {
        let (start_ms, end_ms) =
            crate::temporal_brush::half_speed_frame_shadow(fps, first, end).unwrap();
        stroke(
            42,
            start_ms,
            end_ms,
            TemporalMode::HalfSpeedFrames {
                fps,
                start_frame: first,
                end_frame: end,
            },
            point(8, 8, 32, height),
        )
    }

    #[test]
    fn half_speed_even_odd_and_two_recipients_use_only_distinct_physical_anchors() {
        let go = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            for (end, expected, donors) in [
                (4, &[2, 2][..], &[2][..]),
                (6, &[2, 2, 3, 3][..], &[2, 3][..]),
                (7, &[2, 2, 3, 3, 4][..], &[2, 3, 4][..]),
            ] {
                let mark = half_mark(fps, 2, end, 16);
                assert_eq!(active_frames(&mark, fps, 8), (2, end));
                let plan = plan_with_effects(
                    32,
                    16,
                    fps,
                    8,
                    &[mark],
                    BrushEffects {
                        program_start: 53,
                        ..Default::default()
                    },
                    &go,
                )
                .unwrap()
                .unwrap();
                assert_eq!(plan.anchor_frames(), donors);
                assert_eq!(plan.delay_capacity, 0);
                let anchors = || {
                    donors
                        .iter()
                        .map(|&n| (n, flat(20 + n as u8 * 10, 32, 16).into_boxed_slice()))
                        .collect::<Vec<_>>()
                };
                let mut duplicate = anchors();
                duplicate.push(duplicate[0].clone());
                assert!(Kernel::new(&plan, 4, duplicate).is_err());
                let mut misplaced = anchors();
                misplaced[0].0 = 1;
                assert!(Kernel::new(&plan, 4, misplaced).is_err());
                let mut k = Kernel::new(&plan, 4, anchors()).unwrap();
                let mut output = vec![0; plan.layout.byte_len()];
                for n in 0..8 {
                    let current = flat(140 + n as u8 * 4, 32, 16);
                    k.frame(n, &current, &mut output, &go).unwrap();
                    if (2..end).contains(&n) {
                        let expect = 20 + expected[(n - 2) as usize] as u8 * 10;
                        assert_eq!(
                            sample(&output, 32, 16, 8, 8),
                            [expect, expect + 12, expect + 24]
                        );
                        assert_eq!(
                            sample(&output, 32, 16, 30, 14),
                            sample(&current, 32, 16, 30, 14)
                        );
                    } else {
                        assert_eq!(output, current);
                    }
                }
                assert!(k.history.is_none());
            }
        }
    }

    #[test]
    fn half_speed_distinct_bank_limit_checks_effects_dormant_and_cancellation() {
        use crate::impact::{ImpactPreset, ImpactPulse};
        use crate::temporal_impact::TemporalImpactBinding;

        let go = AtomicBool::new(false);
        assert!(check_half_speed_donor_budget(32, 16, 1).is_ok());
        assert!(check_half_speed_donor_budget(32, 16, 60).is_ok());
        assert!(check_half_speed_donor_budget(32, 16, 0).is_err());
        assert!(check_half_speed_donor_budget(32, 16, 61).is_err());
        assert!(check_half_speed_donor_budget(u32::MAX, u32::MAX, 1).is_err());
        assert!(check_half_speed_donor_budget(2048, 1024, 16).is_ok());
        assert!(check_half_speed_donor_budget(2048, 1024, 17).is_err());
        assert!(check_reverse_donor_budget(32, 16, 1).is_err());

        let good = half_mark(120, 2, 34, 16);
        let active = plan(1920, 1080, 120, 40, &[good], &go).unwrap().unwrap();
        assert_eq!(active.anchor_frames(), (2..18).collect::<Vec<_>>());
        let portrait = plan(1080, 1920, 120, 8, &[half_mark(120, 2, 7, 16)], &go)
            .unwrap()
            .unwrap();
        assert_eq!(portrait.anchor_frames(), &[2, 3, 4]);
        let too_many = half_mark(120, 2, 35, 16);
        let err = plan(1920, 1080, 120, 40, std::slice::from_ref(&too_many), &go)
            .err()
            .expect("17 donors cannot be allocated at Full HD");
        assert!(err.to_string().contains("96 МиБ"));
        let mut dormant = too_many;
        dormant.strength = 0.0;
        assert!(plan(1920, 1080, 120, 40, &[dormant], &go)
            .unwrap()
            .is_none());
        let mark = half_mark(120, 2, 7, 16);
        for (w, h, fps, frames) in [
            (32, 16, 120, 6),
            (32, 16, 60, 8),
            (32, 16, 120, 1441),
            (1922, 1080, 120, 8),
        ] {
            assert!(plan(w, h, fps, frames, std::slice::from_ref(&mark), &go).is_err());
        }
        assert!(plan(
            32,
            16,
            120,
            8,
            &[mark.clone(), reverse_mark(120, 2, 7)],
            &go
        )
        .is_err());
        let follow = BrushEffects {
            follows: BTreeMap::from([(
                mark.id,
                FollowSchedule {
                    first: 2,
                    placements: Vec::new(),
                },
            )]),
            ..Default::default()
        };
        assert!(
            plan_with_effects(32, 16, 120, 8, std::slice::from_ref(&mark), follow, &go).is_err()
        );
        let pulse = ImpactPulse::from_preset(31, 48000, ImpactPreset::default()).unwrap();
        let binding = TemporalImpactBinding {
            pulse_id: 31,
            amount_permille: 600,
        };
        let impact = ResolvedTemporalImpact::new(pulse, binding, 96000).unwrap();
        assert!(plan_with_effects(
            32,
            16,
            120,
            8,
            std::slice::from_ref(&mark),
            BrushEffects {
                impacts: BTreeMap::from([(mark.id, impact)]),
                ..Default::default()
            },
            &go
        )
        .is_err());
        assert!(plan(32, 16, 120, 8, &[mark], &AtomicBool::new(true)).is_err());
    }

    fn half_decoder(tools: &MediaTools, fps: u32, selected: &str, frames: &str) -> Command {
        let mut ff = command(tools.ffmpeg());
        let pattern=format!("nullsrc=s=32x16:r={fps}:d=1,format=yuv444p,geq=lum='40+8*N+mod(X,4)':cb='50+7*N+mod(Y,4)':cr='55+6*N+mod(X+Y,4)'");
        ff.args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &pattern,
        ])
        .args([
            "-vf",
            selected,
            "-frames:v",
            frames,
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        ff
    }

    #[test]
    fn half_speed_real_ffv1_exterior_feather_and_half_open_source_ordinals() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let go = AtomicBool::new(false);
        // A nonzero physical Source trim starts at 5, and the kernel sees
        // absolute 5..12 as local 0..7. These are independent expected
        // interior ordinal arrays, not calls into the production mapper.
        for (fps, end, anchor_select, anchor_count, expected) in [
            (24, 4, "select='eq(n,7)'", "1", [5, 6, 7, 7, 9, 10, 11, 12]),
            (
                120,
                7,
                "select='between(n,7,9)'",
                "3",
                [5, 6, 7, 7, 8, 8, 9, 12],
            ),
        ] {
            let mut mark = half_mark(fps, 2, end, 16);
            mark.radius = 0.25; // exactly 4 pixels on this short side
            mark.feather = 0.5;
            let plan = plan(32, 16, fps, 8, &[mark], &go).unwrap().unwrap();
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, "select='between(n,7,10)'", "4"),
                &plan,
                &go
            )
            .is_err());
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, "select='between(n,7,6)'", "4"),
                &plan,
                &go
            )
            .is_err());
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, anchor_select, anchor_count),
                &plan,
                &AtomicBool::new(true)
            )
            .is_err());
            let anchors = capture_anchors(
                &mut half_decoder(&tools, fps, anchor_select, anchor_count),
                &plan,
                &go,
            )
            .unwrap();
            let pixel = |n: usize, x: usize, y: usize| {
                [
                    (40 + 8 * n + x % 4) as u8,
                    (50 + 7 * n + y % 4) as u8,
                    (55 + 6 * n + (x + y) % 4) as u8,
                ]
            };
            for (index, raw) in &anchors {
                assert_eq!(sample(raw, 32, 16, 8, 8), pixel(*index as usize + 5, 8, 8));
            }
            let spool = root.path().join(format!("half-{fps}.mkv"));
            render(
                &mut half_decoder(&tools, fps, "select='between(n,5,12)'", "8"),
                &mut sized_encoder_at(&tools, &spool, &fps.to_string(), "32x16"),
                &plan,
                anchors,
                BrushJob {
                    clip_id: 42,
                    spool: &spool,
                    spool_limit: 64_000,
                },
                &go,
                |_| {},
            )
            .unwrap();
            let decoded = command(tools.ffmpeg())
                .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
                .arg(&spool)
                .args([
                    "-fps_mode",
                    "passthrough",
                    "-pix_fmt",
                    "yuv444p",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                decoded.status.success(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            let size = plan.layout.byte_len();
            assert_eq!(decoded.stdout.len(), 8 * size);
            for (n, frame) in decoded.stdout.chunks_exact(size).enumerate() {
                assert_eq!(sample(frame, 32, 16, 8, 8), pixel(expected[n], 8, 8));
                let edge = |current: [u8; 3], donor: [u8; 3]| {
                    std::array::from_fn(|p| {
                        ((u32::from(current[p]) * 127 + u32::from(donor[p]) * 128 + 127) / 255)
                            as u8
                    })
                };
                assert_eq!(
                    sample(frame, 32, 16, 11, 8),
                    edge(pixel(n + 5, 11, 8), pixel(expected[n], 11, 8))
                );
                for y in 0_usize..16 {
                    for x in 0_usize..32 {
                        if !(2..end).contains(&(n as u64))
                            || x.abs_diff(8).pow(2) + y.abs_diff(8).pow(2) >= 16
                        {
                            assert_eq!(
                                sample(frame, 32, 16, x, y),
                                pixel(n + 5, x, y),
                                "frame {n}, position {x}/{y}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn double_mark(fps: u32, first: u64, end: u64) -> TemporalStroke {
        let (start_ms, end_ms) =
            crate::temporal_brush::double_speed_frame_shadow(fps, first, end).unwrap();
        stroke(
            79,
            start_ms,
            end_ms,
            TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame: first,
                end_frame: end,
            },
            point(8, 8, 32, 16),
        )
    }

    #[test]
    fn double_speed_sparse_bank_exhaustive_and_kernel_right_hold() {
        let go = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            for n in 3..=u64::from(fps) {
                let (first, end) = (2, 2 + n);
                let mark = double_mark(fps, first, end);
                assert_eq!(active_frames(&mark, fps, end + 1), (first, end));
                let plan = plan_with_effects(
                    32,
                    16,
                    fps,
                    end + 1,
                    &[mark],
                    BrushEffects {
                        program_start: 137,
                        ..Default::default()
                    },
                    &go,
                )
                .unwrap()
                .unwrap();
                let expected: Vec<u64> = (0..n).map(|rel| first + (rel * 2).min(n - 1)).collect();
                let mut bank = expected.clone();
                bank.dedup();
                assert_eq!(bank.len() as u64, n / 2 + 1);
                assert_eq!(bank.last().copied(), Some(end - 1));
                assert_eq!(plan.anchor_frames(), bank.as_slice());
                assert!(!bank.contains(&end));
                assert_eq!(plan.delay_capacity, 0);
                if n > 6 {
                    continue;
                }
                let anchors = || {
                    bank.iter()
                        .map(|&pos| (pos, flat(20 + 10 * pos as u8, 32, 16).into_boxed_slice()))
                        .collect::<Vec<_>>()
                };
                let mut bad = anchors();
                bad[0].0 = end;
                assert!(Kernel::new(&plan, 11, bad).is_err());
                let mut kernel = Kernel::new(&plan, 11, anchors()).unwrap();
                let mut output = vec![0; plan.layout.byte_len()];
                for k in 0..=end {
                    let current = flat(140 + k as u8 * 4, 32, 16);
                    kernel.frame(k, &current, &mut output, &go).unwrap();
                    if (first..end).contains(&k) {
                        let d = 20 + 10 * expected[(k - first) as usize] as u8;
                        assert_eq!(sample(&output, 32, 16, 8, 8), [d, d + 12, d + 24]);
                        assert_eq!(
                            sample(&output, 32, 16, 30, 14),
                            sample(&current, 32, 16, 30, 14)
                        );
                    } else {
                        assert_eq!(output, current);
                    }
                }
                assert!(kernel.history.is_none());
            }
        }
    }

    #[test]
    fn double_speed_96_mib_count_geometry_and_scope_fail_before_donors() {
        use crate::impact::{ImpactPreset, ImpactPulse};
        use crate::temporal_impact::TemporalImpactBinding;
        let go = AtomicBool::new(false);
        assert!(check_double_speed_donor_budget(32, 16, 2).is_ok());
        assert!(check_double_speed_donor_budget(32, 16, 61).is_ok());
        for invalid in [0, 1, 62, u64::MAX] {
            assert!(check_double_speed_donor_budget(32, 16, invalid).is_err());
        }
        assert!(check_double_speed_donor_budget(u32::MAX, u32::MAX, 2).is_err());
        assert!(check_double_speed_donor_budget(2048, 1024, 16).is_ok());
        assert!(check_double_speed_donor_budget(2048, 1024, 17).is_err());
        for n in [30, 31] {
            let mark = double_mark(120, 2, 2 + n);
            assert_eq!(
                plan(1920, 1080, 120, 40, &[mark], &go)
                    .unwrap()
                    .unwrap()
                    .anchor_frames()
                    .len(),
                16
            );
        }
        let too_many = double_mark(120, 2, 34);
        let err = plan(1920, 1080, 120, 40, std::slice::from_ref(&too_many), &go)
            .err()
            .unwrap();
        assert!(err.to_string().contains("96 МиБ"));
        let mut dormant = too_many;
        dormant.strength = 0.0;
        assert!(plan(1920, 1080, 120, 40, &[dormant], &go)
            .unwrap()
            .is_none());

        let mark = double_mark(120, 2, 7);
        assert!(plan(1080, 1920, 120, 8, std::slice::from_ref(&mark), &go)
            .unwrap()
            .is_some());
        assert!(crate::temporal_brush::double_speed_frame_shadow(24, 2, 4).is_err());
        for (w, h, fps, frames) in [
            (32, 16, 120, 6),
            (32, 16, 60, 8),
            (32, 16, 120, 1441),
            (1922, 1080, 120, 8),
        ] {
            assert!(plan(w, h, fps, frames, std::slice::from_ref(&mark), &go).is_err());
        }
        assert!(plan(
            32,
            16,
            120,
            8,
            &[mark.clone(), half_mark(120, 2, 7, 16)],
            &go
        )
        .is_err());
        assert!(plan(
            32,
            16,
            120,
            8,
            &[mark.clone(), reverse_mark(120, 2, 7)],
            &go
        )
        .is_err());
        let follow = BrushEffects {
            follows: BTreeMap::from([(
                mark.id,
                FollowSchedule {
                    first: 2,
                    placements: Vec::new(),
                },
            )]),
            ..Default::default()
        };
        assert!(
            plan_with_effects(32, 16, 120, 8, std::slice::from_ref(&mark), follow, &go).is_err()
        );
        let pulse = ImpactPulse::from_preset(31, 48000, ImpactPreset::default()).unwrap();
        let binding = TemporalImpactBinding {
            pulse_id: 31,
            amount_permille: 600,
        };
        let impact = ResolvedTemporalImpact::new(pulse, binding, 96000).unwrap();
        assert!(plan_with_effects(
            32,
            16,
            120,
            8,
            std::slice::from_ref(&mark),
            BrushEffects {
                impacts: BTreeMap::from([(mark.id, impact)]),
                ..Default::default()
            },
            &go
        )
        .is_err());
        assert!(plan(32, 16, 120, 8, &[mark], &AtomicBool::new(true)).is_err());
    }

    #[test]
    fn double_speed_real_ffv1_sparse_actual_source_end_exterior_and_feather() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let go = AtomicBool::new(false);
        // In all cases, physical source frames 5..12 become local 0..7.
        // Select the known sparse physical frames explicitly, independently
        // of Donor::ordinal, and predict each decoded interior code by hand.
        for (fps, first, end, select, source_taps, expected) in [
            (
                24,
                2,
                5,
                "eq(n,7)+eq(n,9)",
                &[7, 9][..],
                [5, 6, 7, 9, 9, 10, 11, 12],
            ),
            (
                60,
                1,
                7,
                "eq(n,6)+eq(n,8)+eq(n,10)+eq(n,11)",
                &[6, 8, 10, 11][..],
                [5, 6, 8, 10, 11, 11, 11, 12],
            ),
            (
                120,
                3,
                8,
                "eq(n,8)+eq(n,10)+eq(n,12)",
                &[8, 10, 12][..],
                [5, 6, 7, 8, 10, 12, 12, 12],
            ),
        ] {
            let mut mark = double_mark(fps, first, end);
            mark.radius = 0.25;
            mark.feather = 0.5;
            let plan = plan(32, 16, fps, 8, &[mark], &go).unwrap().unwrap();
            let clean = format!("select='{select}'");
            let extra = format!("select='{select}+eq(n,{})'", end + 5);
            let count = source_taps.len();
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, &extra, &(count + 1).to_string()),
                &plan,
                &go
            )
            .is_err());
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, &clean, &(count - 1).to_string()),
                &plan,
                &go
            )
            .is_err());
            assert!(capture_anchors(
                &mut half_decoder(&tools, fps, &clean, &count.to_string()),
                &plan,
                &AtomicBool::new(true)
            )
            .is_err());
            let anchors = capture_anchors(
                &mut half_decoder(&tools, fps, &clean, &count.to_string()),
                &plan,
                &go,
            )
            .unwrap();
            let pixel = |n: usize, x: usize, y: usize| {
                [
                    (40 + 8 * n + x % 4) as u8,
                    (50 + 7 * n + y % 4) as u8,
                    (55 + 6 * n + (x + y) % 4) as u8,
                ]
            };
            assert_eq!(anchors.len(), count);
            for ((local, bytes), &absolute) in anchors.iter().zip(source_taps) {
                assert_eq!(*local, absolute as u64 - 5);
                assert_eq!(sample(bytes, 32, 16, 8, 8), pixel(absolute, 8, 8));
            }
            let spool = root.path().join(format!("double-{fps}.mkv"));
            render(
                &mut half_decoder(&tools, fps, "select='between(n,5,12)'", "8"),
                &mut sized_encoder_at(&tools, &spool, &fps.to_string(), "32x16"),
                &plan,
                anchors,
                BrushJob {
                    clip_id: 79,
                    spool: &spool,
                    spool_limit: 64_000,
                },
                &go,
                |_| {},
            )
            .unwrap();
            let got = command(tools.ffmpeg())
                .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
                .arg(&spool)
                .args([
                    "-fps_mode",
                    "passthrough",
                    "-pix_fmt",
                    "yuv444p",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                got.status.success(),
                "{}",
                String::from_utf8_lossy(&got.stderr)
            );
            let size = plan.layout.byte_len();
            assert_eq!(got.stdout.len(), size * 8);
            for (k, frame) in got.stdout.chunks_exact(size).enumerate() {
                assert_eq!(
                    sample(frame, 32, 16, 8, 8),
                    pixel(expected[k], 8, 8),
                    "{fps} fps frame {k}"
                );
                let blend = |a: [u8; 3], b: [u8; 3]| {
                    std::array::from_fn(|p| {
                        ((u32::from(a[p]) * 127 + u32::from(b[p]) * 128 + 127) / 255) as u8
                    })
                };
                assert_eq!(
                    sample(frame, 32, 16, 11, 8),
                    blend(pixel(k + 5, 11, 8), pixel(expected[k], 11, 8))
                );
                for y in 0_usize..16 {
                    for x in 0_usize..32 {
                        if !(first..end).contains(&(k as u64))
                            || x.abs_diff(8).pow(2) + y.abs_diff(8).pow(2) >= 16
                        {
                            assert_eq!(
                                sample(frame, 32, 16, x, y),
                                pixel(k + 5, x, y),
                                "{fps} fps physical frame {}, {x}/{y}",
                                k + 5
                            );
                        }
                    }
                }
            }
        }
    }
}
