//! Motion DNA foundation: original-pixel global translation for two source frames.
//!
//! Only the bounded comparison grid is retained. The estimator never rescales
//! its input, never interprets a missing estimate as (0, 0), and does not
//! perform dense flow or affect the existing Motion Blur renderer.

use crate::foundation::clock::{FrameIndex, FrameRate, SourcePts};
use anyhow::{ensure, Context, Result};

pub const MAX_MOTION_FRAME_SIDE: u32 = 8_192;
pub const MAX_MOTION_FRAME_PIXELS: u64 = 4_096 * 2_160;
pub const MAX_TRANSLATION_RADIUS: u16 = 64;
pub const MAX_TRANSLATION_SAMPLES: usize = 1_024;
const MIN_TRANSLATION_SAMPLES: usize = 64;
// Variance is in squared luma units. Flat regions or low-amplitude sensor
// noise alone must not produce an apparently confident zero.
const MIN_TEXTURE_VARIANCE: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameExtent {
    width: u32,
    height: u32,
}

impl FrameExtent {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        ensure!(
            (1..=MAX_MOTION_FRAME_SIDE).contains(&width)
                && (1..=MAX_MOTION_FRAME_SIDE).contains(&height)
                && u64::from(width) * u64::from(height) <= MAX_MOTION_FRAME_PIXELS,
            "Motion frame extent must be nonempty and fit the {MAX_MOTION_FRAME_PIXELS}-pixel limit"
        );
        Ok(Self { width, height })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }
}

/// Timing for a consecutive measurement pair. The project interval is
/// half-open; source timestamps remain integer ticks in the original stream's
/// rational time base. Nothing is rounded to milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionInterval {
    start: FrameIndex,
    end: FrameIndex,
    project_rate: FrameRate,
    previous_pts: SourcePts,
    current_pts: SourcePts,
}

impl MotionInterval {
    pub fn new(
        start: FrameIndex,
        end: FrameIndex,
        project_rate: FrameRate,
        previous_pts: SourcePts,
        current_pts: SourcePts,
    ) -> Result<Self> {
        ensure!(
            start.get() < end.get(),
            "Motion needs a nonempty half-open project frame interval"
        );
        ensure!(
            previous_pts.time_base() == current_pts.time_base(),
            "Motion source frames must use the same time base"
        );
        ensure!(
            previous_pts.ticks() < current_pts.ticks(),
            "Motion source timestamps must increase from previous to current"
        );
        Ok(Self {
            start,
            end,
            project_rate,
            previous_pts,
            current_pts,
        })
    }

    pub const fn start_frame(self) -> FrameIndex {
        self.start
    }

    pub const fn end_frame_exclusive(self) -> FrameIndex {
        self.end
    }

    pub const fn project_rate(self) -> FrameRate {
        self.project_rate
    }

    pub const fn previous_pts(self) -> SourcePts {
        self.previous_pts
    }

    pub const fn current_pts(self) -> SourcePts {
        self.current_pts
    }

    pub fn contains_project_frame(self, frame: FrameIndex) -> bool {
        (self.start.get()..self.end.get()).contains(&frame.get())
    }
}

/// An 8-bit luma plane at the source's original resolution. Rows can have
/// padding; bytes after the last visible sample are not required.
#[derive(Debug, Clone, Copy)]
pub struct LumaFrame<'a> {
    extent: FrameExtent,
    stride: usize,
    bytes: &'a [u8],
}

impl<'a> LumaFrame<'a> {
    pub fn new(extent: FrameExtent, stride: usize, bytes: &'a [u8]) -> Result<Self> {
        let width = extent.width as usize;
        let height = extent.height as usize;
        ensure!(
            stride >= width,
            "Luma stride is shorter than its visible row"
        );
        let accessed = stride
            .checked_mul(height - 1)
            .and_then(|offset| offset.checked_add(width))
            .context("Luma row addresses overflow")?;
        ensure!(
            bytes.len() >= accessed,
            "Luma plane has {} bytes; {accessed} are needed for its extent and stride",
            bytes.len()
        );
        Ok(Self {
            extent,
            stride,
            bytes,
        })
    }

    pub const fn extent(self) -> FrameExtent {
        self.extent
    }

    pub const fn stride(self) -> usize {
        self.stride
    }

    pub fn luma_at(self, x: u32, y: u32) -> Option<u8> {
        (x < self.extent.width && y < self.extent.height)
            .then(|| self.bytes[y as usize * self.stride + x as usize])
    }
}

/// Positive X is right and positive Y is down. (dx, dy) maps a previous
/// source pixel to its position in the current source, not the inverse warp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceDisplacement {
    dx: f32,
    dy: f32,
    extent: FrameExtent,
}

impl SourceDisplacement {
    pub fn new(extent: FrameExtent, dx: f32, dy: f32) -> Result<Self> {
        ensure!(
            dx.is_finite()
                && dy.is_finite()
                && dx.abs() < extent.width as f32
                && dy.abs() < extent.height as f32,
            "Motion displacement must be finite and inside the original source extent"
        );
        Ok(Self { dx, dy, extent })
    }

    pub const fn dx(self) -> f32 {
        self.dx
    }

    pub const fn dy(self) -> f32 {
        self.dy
    }

    pub const fn extent(self) -> FrameExtent {
        self.extent
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionConfidence(f32);

impl MotionConfidence {
    pub fn new(value: f32) -> Result<Self> {
        ensure!(
            value.is_finite() && (0.0..=1.0).contains(&value),
            "Motion confidence must be finite and in [0, 1]"
        );
        Ok(Self(value))
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslationSearch {
    radius_x: u16,
    radius_y: u16,
}

impl TranslationSearch {
    pub fn new(radius_x: u16, radius_y: u16) -> Result<Self> {
        ensure!(
            radius_x <= MAX_TRANSLATION_RADIUS
                && radius_y <= MAX_TRANSLATION_RADIUS
                && (radius_x > 0 || radius_y > 0),
            "Motion search must be nonempty and at most ±{MAX_TRANSLATION_RADIUS} original pixels on each axis"
        );
        Ok(Self { radius_x, radius_y })
    }

    pub const fn radius_x(self) -> u16 {
        self.radius_x
    }

    pub const fn radius_y(self) -> u16 {
        self.radius_y
    }
}

impl Default for TranslationSearch {
    fn default() -> Self {
        Self {
            radius_x: 16,
            radius_y: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoMeasurement {
    InsufficientOverlap,
    InsufficientTexture,
    AmbiguousMatch,
    PoorMatch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlobalTranslation {
    pub displacement: SourceDisplacement,
    /// Relative fit and separation within this search; not a calibrated probability.
    pub confidence: MotionConfidence,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TranslationEstimate {
    Measured(GlobalTranslation),
    Unmeasurable(NoMeasurement),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionMeasurement {
    pub interval: MotionInterval,
    pub extent: FrameExtent,
    pub estimate: TranslationEstimate,
}

#[derive(Clone, Copy)]
struct Anchor {
    x: usize,
    y: usize,
    value: i32,
}

#[derive(Clone, Copy)]
struct Candidate {
    dx: i32,
    dy: i32,
    cost: u64,
}

/// Estimate one integer translation by comparing a stratified, fixed
/// interior grid against every displacement in the search rectangle. Every
/// candidate uses identical overlap and removes the mean luma difference,
/// so padding, edges, and a uniform brightness change cannot favor a shift.
/// Runtime is bounded by 1,024 anchors times at most 129×129 candidates.
/// Invalid input is an error; insufficient image evidence is an explicit
/// Unmeasurable result. This is not a scene tracker or a local flow field.
pub fn estimate_global_translation(
    previous: LumaFrame<'_>,
    current: LumaFrame<'_>,
    interval: MotionInterval,
    search: TranslationSearch,
) -> Result<MotionMeasurement> {
    let extent = previous.extent;
    ensure!(
        extent == current.extent,
        "Motion frame extents must match at the original resolution"
    );
    let outcome = |estimate| MotionMeasurement {
        interval,
        extent,
        estimate,
    };
    let no_data = |reason| Ok(outcome(TranslationEstimate::Unmeasurable(reason)));
    let rx = usize::from(search.radius_x);
    let ry = usize::from(search.radius_y);
    let width = extent.width as usize;
    let height = extent.height as usize;
    ensure!(
        rx * 2 < width && ry * 2 < height,
        "Motion search window is too large for the shared source interior"
    );

    let sample_width = width - 2 * rx;
    let sample_height = height - 2 * ry;
    let mut columns = sample_width.min(32);
    let rows = sample_height.min(MAX_TRANSLATION_SAMPLES / columns);
    columns = sample_width.min(MAX_TRANSLATION_SAMPLES / rows);
    let count = rows * columns;
    if count < MIN_TRANSLATION_SAMPLES {
        return no_data(NoMeasurement::InsufficientOverlap);
    }

    let mut anchors = Vec::with_capacity(count);
    let mut total = 0_u64;
    let mut squared = 0_u64;
    for row in 0..rows {
        let y = ry + (2 * row + 1) * sample_height / (2 * rows);
        for col in 0..columns {
            let x = rx + (2 * col + 1) * sample_width / (2 * columns);
            let value = previous.bytes[y * previous.stride + x];
            total += u64::from(value);
            squared += u64::from(value) * u64::from(value);
            anchors.push(Anchor {
                x,
                y,
                value: i32::from(value),
            });
        }
    }
    let count = count as u64;
    let texture = count * squared - total * total;
    if texture < MIN_TEXTURE_VARIANCE * count * count {
        return no_data(NoMeasurement::InsufficientTexture);
    }

    let mut best = Candidate {
        dx: 0,
        dy: 0,
        cost: u64::MAX,
    };
    let mut runner_up = u64::MAX;
    let rx = rx as i32;
    let ry = ry as i32;
    for dy in -ry..=ry {
        for dx in -rx..=rx {
            let cost = candidate_cost(&anchors, current, dx, dy);
            if cost < best.cost {
                runner_up = best.cost;
                best = Candidate { dx, dy, cost };
            } else if cost < runner_up {
                runner_up = cost;
            }
        }
    }

    // Reject a poor fit before reporting uniqueness. A competitor must be
    // detectably worse even in the zero-residual case (repeated patterns).
    if best.cost * 100 > texture * 65 {
        return no_data(NoMeasurement::PoorMatch);
    }
    let margin = runner_up - best.cost;
    if margin * 100 < texture {
        return no_data(NoMeasurement::AmbiguousMatch);
    }
    let fit = 1.0 - best.cost as f64 / texture as f64;
    let separation = (4.0 * margin as f64 / texture as f64).min(1.0);
    let confidence = MotionConfidence::new((fit * separation) as f32)?;
    let displacement = SourceDisplacement::new(extent, best.dx as f32, best.dy as f32)?;
    Ok(outcome(TranslationEstimate::Measured(GlobalTranslation {
        displacement,
        confidence,
    })))
}

fn candidate_cost(anchors: &[Anchor], current: LumaFrame<'_>, dx: i32, dy: i32) -> u64 {
    let mut total = 0_i64;
    let mut squared = 0_u64;
    for anchor in anchors {
        let x = (anchor.x as i32 + dx) as usize;
        let y = (anchor.y as i32 + dy) as usize;
        let diff = i32::from(current.bytes[y * current.stride + x]) - anchor.value;
        total += i64::from(diff);
        squared += (diff * diff) as u64;
    }
    anchors.len() as u64 * squared - (total * total) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::clock::TimeBase;

    fn interval() -> MotionInterval {
        let clock = TimeBase::new(1, 90_000).unwrap();
        MotionInterval::new(
            FrameIndex::new(1_730),
            FrameIndex::new(1_732),
            FrameRate::new(30_000, 1_001).unwrap(),
            SourcePts::new(-3_003, clock),
            SourcePts::new(0, clock),
        )
        .unwrap()
    }

    fn pattern(extent: FrameExtent, seed: u32) -> Vec<u8> {
        (0..extent.height())
            .flat_map(|y| {
                (0..extent.width()).map(move |x| {
                    let mut z = seed ^ x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B);
                    z ^= z >> 16;
                    z = z.wrapping_mul(0x7FEB_352D);
                    z ^= z >> 15;
                    z = z.wrapping_mul(0x846C_A68B);
                    z ^= z >> 16;
                    30 + (z % 176) as u8
                })
            })
            .collect()
    }

    fn shifted(
        source: &[u8],
        extent: FrameExtent,
        dx: i32,
        dy: i32,
        stride: usize,
        light: u8,
    ) -> Vec<u8> {
        let (w, h) = (extent.width() as i32, extent.height() as i32);
        let mut pixels = vec![255; stride * (h as usize - 1) + w as usize];
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = (x - dx, y - dy);
                pixels[y as usize * stride + x as usize] =
                    if (0..w).contains(&sx) && (0..h).contains(&sy) {
                        source[(sy * w + sx) as usize] + light
                    } else {
                        8
                    };
            }
        }
        pixels
    }

    fn tight(extent: FrameExtent, pixels: &[u8]) -> LumaFrame<'_> {
        LumaFrame::new(extent, extent.width() as usize, pixels).unwrap()
    }

    fn measured(estimate: TranslationEstimate) -> GlobalTranslation {
        match estimate {
            TranslationEstimate::Measured(found) => found,
            other => panic!("expected translation with evidence, got {other:?}"),
        }
    }

    #[test]
    fn exact_rational_clock_and_half_open_project_interval() {
        let time = interval();
        assert_eq!(time.project_rate().numerator(), 30_000);
        assert_eq!(time.project_rate().denominator(), 1_001);
        assert_eq!(time.start_frame().get(), 1_730);
        assert_eq!(time.end_frame_exclusive().get(), 1_732);
        assert!(time.contains_project_frame(FrameIndex::new(1_730)));
        assert!(time.contains_project_frame(FrameIndex::new(1_731)));
        assert!(!time.contains_project_frame(FrameIndex::new(1_729)));
        assert!(!time.contains_project_frame(FrameIndex::new(1_732)));
        assert_eq!(time.previous_pts().ticks(), -3_003);
        assert_eq!(time.current_pts().ticks(), 0);
        assert_eq!(time.current_pts().time_base().denominator(), 90_000);
        assert!(MotionInterval::new(
            time.start_frame(),
            time.start_frame(),
            time.project_rate(),
            time.previous_pts(),
            time.current_pts(),
        )
        .is_err());
        assert!(MotionInterval::new(
            time.start_frame(),
            time.end_frame_exclusive(),
            time.project_rate(),
            time.current_pts(),
            time.previous_pts(),
        )
        .is_err());
        assert!(MotionInterval::new(
            time.start_frame(),
            time.end_frame_exclusive(),
            time.project_rate(),
            time.previous_pts(),
            SourcePts::new(20, TimeBase::new(1, 1_000).unwrap()),
        )
        .is_err());
    }

    #[test]
    fn measures_forward_original_pixel_shift_with_padded_rows_and_light_bias() {
        let extent = FrameExtent::new(116, 72).unwrap();
        let a = pattern(extent, 124);
        let stride = 127;
        let b = shifted(&a, extent, -7, 5, stride, 17);
        let b = LumaFrame::new(extent, stride, &b).unwrap();
        assert_eq!(b.extent(), extent);
        assert_eq!(b.stride(), stride);
        assert_eq!(b.luma_at(20 - 7, 20 + 5), Some(a[20 * 116 + 20] + 17));
        assert_eq!(b.luma_at(116, 0), None);
        let found = estimate_global_translation(
            tight(extent, &a),
            b,
            interval(),
            TranslationSearch::new(14, 11).unwrap(),
        )
        .unwrap();
        assert_eq!(found.extent, extent);
        assert_eq!(found.interval, interval());
        let translation = measured(found.estimate);
        assert_eq!(
            (translation.displacement.dx(), translation.displacement.dy()),
            (-7.0, 5.0)
        );
        assert_eq!(translation.displacement.extent(), extent);
        assert!(translation.confidence.get() > 0.9);
    }

    #[test]
    fn textured_static_is_measured_zero_but_missing_evidence_is_not() {
        let extent = FrameExtent::new(96, 64).unwrap();
        let bytes = pattern(extent, 32);
        let textured = tight(extent, &bytes);
        let same = estimate_global_translation(
            textured,
            textured,
            interval(),
            TranslationSearch::default(),
        )
        .unwrap();
        let translation = measured(same.estimate);
        assert_eq!(
            (translation.displacement.dx(), translation.displacement.dy()),
            (0.0, 0.0)
        );
        assert!(translation.confidence.get() > 0.9);

        let flat_bytes = vec![180; 96 * 64];
        let flat = tight(extent, &flat_bytes);
        let same =
            estimate_global_translation(flat, flat, interval(), TranslationSearch::default())
                .unwrap();
        assert_eq!(
            same.estimate,
            TranslationEstimate::Unmeasurable(NoMeasurement::InsufficientTexture)
        );

        let stripes: Vec<u8> = (0..64)
            .flat_map(|_| (0..96).map(|x| if x % 4 < 2 { 25 } else { 205 }))
            .collect();
        let stripes = tight(extent, &stripes);
        let ambiguous = estimate_global_translation(
            stripes,
            stripes,
            interval(),
            TranslationSearch::new(5, 0).unwrap(),
        )
        .unwrap();
        assert_eq!(
            ambiguous.estimate,
            TranslationEstimate::Unmeasurable(NoMeasurement::AmbiguousMatch)
        );

        let other_bytes = pattern(extent, 7_186);
        let other = tight(extent, &other_bytes);
        let unrelated =
            estimate_global_translation(textured, other, interval(), TranslationSearch::default())
                .unwrap();
        assert_eq!(
            unrelated.estimate,
            TranslationEstimate::Unmeasurable(NoMeasurement::PoorMatch)
        );
    }

    #[test]
    fn rejects_invalid_bounds_layout_windows_and_nonfinite_values() {
        let extent = FrameExtent::new(16, 16).unwrap();
        let bytes = [30; 16 * 16];
        assert!(FrameExtent::new(0, 4).is_err());
        assert!(FrameExtent::new(8_192, 8_192).is_err());
        assert!(LumaFrame::new(extent, 15, &bytes).is_err());
        assert!(LumaFrame::new(extent, 17, &bytes).is_err());
        assert!(LumaFrame::new(extent, usize::MAX, &bytes).is_err());
        assert!(TranslationSearch::new(MAX_TRANSLATION_RADIUS + 1, 0).is_err());
        assert!(TranslationSearch::new(0, 0).is_err());
        assert!(SourceDisplacement::new(extent, -16.0, 0.0).is_err());
        assert!(SourceDisplacement::new(extent, 0.0, f32::NAN).is_err());
        assert!(SourceDisplacement::new(extent, f32::INFINITY, 0.0).is_err());
        assert!(MotionConfidence::new(f32::NAN).is_err());
        assert!(MotionConfidence::new(f32::INFINITY).is_err());
        assert!(MotionConfidence::new(1.001).is_err());
        assert!(MotionConfidence::new(-0.001).is_err());
        assert_eq!(MotionConfidence::new(0.0).unwrap().get(), 0.0);
        assert_eq!(MotionConfidence::new(1.0).unwrap().get(), 1.0);

        let frame = tight(extent, &bytes);
        let narrower = tight(FrameExtent::new(15, 16).unwrap(), &bytes);
        assert!(estimate_global_translation(
            frame,
            narrower,
            interval(),
            TranslationSearch::new(2, 2).unwrap()
        )
        .is_err());
        assert!(estimate_global_translation(
            frame,
            frame,
            interval(),
            TranslationSearch::new(8, 8).unwrap()
        )
        .is_err());
        let tiny_intersection = estimate_global_translation(
            frame,
            frame,
            interval(),
            TranslationSearch::new(6, 6).unwrap(),
        )
        .unwrap();
        assert_eq!(
            tiny_intersection.estimate,
            TranslationEstimate::Unmeasurable(NoMeasurement::InsufficientOverlap)
        );
    }

    #[test]
    fn full_radius_search_is_bounded_and_includes_exact_boundary_matches() {
        let extent = FrameExtent::new(1_280, 720).unwrap();
        let a = pattern(extent, 42);
        let b = shifted(&a, extent, 64, -64, 1_280, 0);
        let started = std::time::Instant::now();
        let found = estimate_global_translation(
            tight(extent, &a),
            tight(extent, &b),
            interval(),
            TranslationSearch::new(MAX_TRANSLATION_RADIUS, MAX_TRANSLATION_RADIUS).unwrap(),
        )
        .unwrap();
        eprintln!(
            "1280x720, 1,024 anchors / 129x129 integer offsets: {:?}",
            started.elapsed()
        );
        let translation = measured(found.estimate);
        assert_eq!(
            (translation.displacement.dx(), translation.displacement.dy()),
            (64.0, -64.0)
        );
        assert!(translation.confidence.get() > 0.9);
    }
}
