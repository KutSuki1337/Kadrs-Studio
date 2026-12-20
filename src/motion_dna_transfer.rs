//! Transfer signed motion in target-canvas units without touching the target's
//! original position, animation, geometry, opacity or audio.
use crate::motion_dna::{MotionBinding, MotionProfile, MotionSample};
use std::fmt::Write as _;

pub(crate) fn has_translation(binding: &MotionBinding) -> bool {
    binding.strength > 0.0
        && binding
            .profile
            .similarity
            .as_ref()
            .is_none_or(|fx| fx.translation_enabled)
        && binding
            .profile
            .samples
            .iter()
            .any(|p| p.x != 0.0 || p.y != 0.0)
}

fn usable(binding: &MotionBinding) -> Option<(&MotionProfile, f64)> {
    // Validate at this API edge as well: the shared model owns the 97-point
    // expression budget, strict times and finite numbers, even for direct callers.
    if !has_translation(binding) || binding.validate().is_err() {
        return None;
    }
    Some((&binding.profile, f64::from(binding.strength)))
}

/// Resolve an additive `[dx, dy]` in fractions of the output canvas. Pass
/// target-local progress 0 at the first displayed frame and 1 at the last
/// (use 0 for a single-frame target). Source timestamps determine velocities;
/// both endpoints and the profile shape survive a change of FPS or duration.
/// Values before/after the unit interval hold its endpoints; NaN selects the
/// first. Quality/confidence are descriptive, not position modifiers.
/// Zero strength or invalid bindings return exactly `[0, 0]`.
pub fn sample(binding: &MotionBinding, unit: f64) -> [f64; 2] {
    let Some((profile, strength)) = usable(binding) else {
        return [0.0; 2];
    };
    let points = &profile.samples;
    let last = points.len() - 1;
    let unit = if unit.is_nan() {
        0.0
    } else {
        unit.clamp(0.0, 1.0)
    };
    // The validated source clock has at most 8 * i32::MAX relative
    // ticks, well inside exact f64 integer range. The first observed
    // absolute PTS never participates in interpolation or subtraction.
    let last_tick = profile.curve_tick(last);
    let time = unit * last_tick as f64;
    if time >= last_tick as f64 {
        let last = &points[last];
        return scaled([f64::from(last.x), f64::from(last.y)], strength);
    }
    // Numeric upper bound without a per-frame clock allocation.
    let (mut lo, mut hi) = (0, last);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if profile.curve_tick(mid) as f64 <= time {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let left = &points[lo];
    let right = &points[hi];
    let left_tick = profile.curve_tick(lo);
    let interval = profile.curve_tick(hi) - left_tick;
    let u = (time - left_tick as f64) / interval as f64;
    scaled(
        std::array::from_fn(|axis| {
            let a = value(left, axis);
            a + (value(right, axis) - a) * u
        }),
        strength,
    )
}

fn value(point: &MotionSample, axis: usize) -> f64 {
    f64::from(if axis == 0 { point.x } else { point.y })
}

fn scaled(mut values: [f64; 2], strength: f64) -> [f64; 2] {
    for component in &mut values {
        // Canonicalize signed zero, including exact crossings on the profile.
        *component = if *component == 0.0 {
            0.0
        } else {
            *component * strength
        };
    }
    values
}

fn number(x: f64) -> String {
    if x == 0.0 {
        "0".into()
    } else {
        // Locale-independent round-trip representation, including tiny f32
        // offsets. Avoid precision loss near pixel-rounding thresholds.
        format!("{x:e}")
    }
}

/// FFmpeg counterpart to `sample`, for one x/y axis. `progress_expr` must be
/// a trusted crate-generated AVExpr, not a path, user string or arbitrary filter.
/// No scratch registers, random functions or global state: add this expression
/// after the existing position expression and multiply by the matching canvas
/// dimension. Parentheses are balanced and branch depth is logarithmic.
pub(crate) fn component_expr(binding: &MotionBinding, axis: usize, progress_expr: &str) -> String {
    assert!(axis < 2, "Motion DNA axis must be x or y");
    let Some((profile, strength)) = usable(binding) else {
        return "0".into();
    };
    curve_expr(
        profile,
        |i| value(&profile.samples[i], axis),
        strength,
        progress_expr,
    )
}

/// Convert a trusted, crate-generated integer target-local output ordinal
/// to the observed profile's *relative* ticks at the source's original pace.
/// The exact FFmpeg output rate is the denominator's FPS, not the authored
/// project setting if a caller rendered at another rate. No source path,
/// first PTS or displayed millisecond label enters the expression.
pub(crate) fn source_elapsed_ticks_expr(
    binding: &MotionBinding,
    ordinal_expr: &str,
    fps: u32,
) -> anyhow::Result<String> {
    use anyhow::{ensure, Context};
    ensure!(
        (1..=240).contains(&fps),
        "Invalid Motion DNA output frame rate"
    );
    binding.validate()?;
    let clock = binding
        .profile
        .source_clock()
        .context("Original Motion DNA pace requires measured source PTS")?;
    let last_tick = *clock.ticks.last().expect("validated nonempty source clock");
    let source_den = u64::from(clock.time_base_den);
    let output_den = u64::from(fps) * u64::from(clock.time_base_num);
    let hold_from =
        (u128::from(last_tick) * u128::from(output_den)).div_ceil(u128::from(source_den));
    // The certified range is <=8 s, so the inner limit is <=1920 and
    // the integer product preceding division is well under f64's 2^53
    // exact range. The outer clamp keeps the final authored tick even
    // when the first held output frame extends past the source endpoint.
    Ok(format!(
        "clip(clip(({ordinal_expr}),0,{hold_from})*{source_den}/{output_den},0,{last_tick})"
    ))
}

/// Sample one enabled signed axis at the supplied trusted relative tick
/// expression, using the same interpolation as the normalized path.
pub(crate) fn component_expr_at_source_ticks(
    binding: &MotionBinding,
    axis: usize,
    ticks_expr: &str,
) -> String {
    assert!(axis < 2, "Motion DNA axis must be x or y");
    let Some((profile, strength)) = usable(binding) else {
        return "0".into();
    };
    curve_expr_with_time(
        profile,
        |i| value(&profile.samples[i], axis),
        strength,
        |_| format!("({ticks_expr})"),
    )
}

fn normalized_time_expr(progress_expr: &str, last_tick: u64) -> String {
    format!("(({progress_expr})*{last_tick})")
}

fn curve_expr(
    profile: &MotionProfile,
    value: impl Fn(usize) -> f64,
    strength: f64,
    progress_expr: &str,
) -> String {
    curve_expr_with_time(profile, value, strength, |last_tick| {
        normalized_time_expr(progress_expr, last_tick)
    })
}

fn curve_expr_with_time(
    profile: &MotionProfile,
    value: impl Fn(usize) -> f64,
    strength: f64,
    make_time: impl FnOnce(u64) -> String,
) -> String {
    let first = value(0);
    if (0..profile.samples.len()).all(|i| value(i) == first) {
        return number(first * strength);
    }
    let last = profile.samples.len() - 1;
    let last_tick = profile.curve_tick(last);
    let time = make_time(last_tick);
    let mut expression = format!(
        "(if(gte({time},{last_tick}),{},if(gt({time},0),",
        number(value(last))
    );
    intervals(&mut expression, profile, 0, last, &value, &time);
    // FFmpeg comparisons with NaN are false, therefore the second branch
    // also handles NaN and shares the same behavior as pure Rust sampling.
    write!(
        &mut expression,
        ",{})))*{}",
        number(first),
        number(strength)
    )
    .expect("writing to String cannot fail");
    expression
}

fn intervals(
    out: &mut String,
    profile: &MotionProfile,
    first: usize,
    last: usize,
    value: &impl Fn(usize) -> f64,
    time: &str,
) {
    if last - first == 1 {
        let left = profile.curve_tick(first);
        let right = profile.curve_tick(last);
        let a = value(first);
        let b = value(last);
        if a == b {
            out.push_str(&number(a));
        } else {
            write!(
                out,
                "({}+({})*(({time}-{})/{}))",
                number(a),
                number(b - a),
                left,
                right - left
            )
            .expect("writing to String cannot fail");
        }
        return;
    }
    // Preserve the exact legacy split point and expression, including
    // expansion order for odd/even runs.
    let middle = first + (last - first + 1) / 2;
    write!(out, "if(lt({time},{}),", profile.curve_tick(middle))
        .expect("writing to String cannot fail");
    intervals(out, profile, first, middle, value, time);
    out.push(',');
    intervals(out, profile, middle, last, value, time);
    out.push(')');
}

/// Only nonidentity similarity geometry opts the overlay into the
/// affine pipeline. XY transfer is deliberately a separate channel.
pub(crate) struct SimilarityGeometry<'a> {
    binding: &'a MotionBinding,
    zoom_active: bool,
    roll_active: bool,
    pub(crate) max_scale: f64,
}

impl<'a> SimilarityGeometry<'a> {
    pub(crate) fn new(binding: &'a MotionBinding, frames: u64) -> Option<Self> {
        if frames <= 1 || binding.strength <= 0.0 || binding.validate().is_err() {
            return None;
        }
        let layer = binding.profile.similarity.as_ref()?;
        let zoom_active = layer.zoom_enabled && layer.samples.iter().any(|p| p.log2_zoom != 0.0);
        let roll_active = layer.roll_enabled && layer.samples.iter().any(|p| p.roll_deg != 0.0);
        if !zoom_active && !roll_active {
            return None;
        }
        // Log-linear segments have no interior extrema. Nonnegative
        // maximum follows the fixed neutral anchor.
        let log_max = if zoom_active {
            layer
                .samples
                .iter()
                .map(|p| f64::from(p.log2_zoom))
                .fold(0.0, f64::max)
        } else {
            0.0
        };
        Some(Self {
            binding,
            zoom_active,
            roll_active,
            max_scale: (log_max * f64::from(binding.strength)).exp2(),
        })
    }

    pub(crate) fn rotates(&self) -> bool {
        self.roll_active
    }

    pub(crate) fn expressions(&self, progress_expr: &str) -> (String, String) {
        self.expressions_with_time(|last_tick| normalized_time_expr(progress_expr, last_tick))
    }

    /// The same centered affine channels, evaluated at source-relative ticks.
    pub(crate) fn expressions_at_source_ticks(&self, ticks_expr: &str) -> (String, String) {
        self.expressions_with_time(|_| format!("({ticks_expr})"))
    }

    fn expressions_with_time(&self, make_time: impl Fn(u64) -> String) -> (String, String) {
        let binding = self.binding;
        let layer = binding
            .profile
            .similarity
            .as_ref()
            .expect("validated similarity");
        let curve = |axis| {
            curve_expr_with_time(
                &binding.profile,
                |i| {
                    f64::from(if axis == 0 {
                        layer.samples[i].log2_zoom
                    } else {
                        layer.samples[i].roll_deg
                    })
                },
                f64::from(binding.strength),
                &make_time,
            )
        };
        let scale = if self.zoom_active {
            format!("pow(2,({}))", curve(0))
        } else {
            "1".to_owned()
        };
        let angle = if self.roll_active {
            curve(1)
        } else {
            "0".to_owned()
        };
        (scale, angle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};
    use crate::motion_dna::{MotionProfile, MotionQuality, MAX_MOTION_SAMPLES};

    fn point(at_ms: u32, x: f32, y: f32, quality: MotionQuality) -> MotionSample {
        let confidence = match quality {
            MotionQuality::Anchor | MotionQuality::Measured => 1.0,
            MotionQuality::Unreliable | MotionQuality::Cut => 0.0,
        };
        MotionSample {
            at_ms,
            x,
            y,
            confidence,
            quality,
        }
    }

    fn binding(strength: f32) -> MotionBinding {
        MotionBinding {
            profile: MotionProfile {
                // Approximate 12 FPS tracking; the third measurement holds
                // the accrued offset because its matching window was dropped.
                samples: vec![
                    point(0, 0.0, 0.0, MotionQuality::Anchor),
                    point(83, 0.25, -0.125, MotionQuality::Measured),
                    point(167, 0.25, -0.125, MotionQuality::Unreliable),
                    point(250, -0.125, 0.375, MotionQuality::Measured),
                ],
                similarity: None,
            },
            strength,
        }
    }

    #[test]
    fn signed_axes_clamp_endpoints_and_follow_nonuniform_source_time() {
        let binding = binding(2.0);
        for unit in [-1.0, f64::NEG_INFINITY, f64::NAN, 0.0] {
            assert_eq!(sample(&binding, unit), [0.0, 0.0]);
        }
        for unit in [1.0, 1.25, f64::INFINITY] {
            assert_eq!(sample(&binding, unit), [-0.25, 0.75]);
        }
        assert_eq!(sample(&binding, 41.5 / 250.0), [0.25, -0.125]);
        assert_eq!(sample(&binding, 0.5), [0.5, -0.25]);
        let [x, y] = sample(&binding, (167.0 + 41.5) / 250.0);
        assert!((x - 0.125).abs() < 1e-12 && (y - 0.25).abs() < 1e-12);
    }

    #[test]
    fn quality_does_not_change_interpolation_or_additive_target_curves() {
        let original = binding(1.0);
        let mut edited = binding(1.0);
        edited.profile.samples[2] = point(167, 0.25, -0.125, MotionQuality::Cut);
        for at in [0.0, 0.23, 0.42, 0.91, 1.0] {
            assert_eq!(sample(&original, at), sample(&edited, at));
        }
        assert_eq!(
            component_expr(&original, 0, "t"),
            component_expr(&edited, 0, "t")
        );
        // A caller can add the signed transfer to its already interpolated
        // position. The transfer never rebases or modifies that input curve.
        let original_x = [0.2, 0.45, 0.6];
        let original_y = [0.1, 0.5, 0.6];
        let transferred: Vec<_> = (0..3)
            .map(|i| {
                let [dx, dy] = sample(&original, i as f64 / 2.0);
                [original_x[i] + dx, original_y[i] + dy]
            })
            .collect();
        assert_eq!(transferred, [[0.2, 0.1], [0.7, 0.375], [0.475, 0.975]]);
        assert_eq!(original_x, [0.2, 0.45, 0.6]);
        assert_eq!(original_y, [0.1, 0.5, 0.6]);
    }

    #[test]
    fn zero_strength_nan_and_invalid_input_are_neutral() {
        for strength in [0.0, -0.0, -0.1, 2.01, f32::NAN, f32::INFINITY] {
            let binding = binding(strength);
            assert_eq!(sample(&binding, 0.6).map(f64::to_bits), [0; 2]);
            assert_eq!(
                component_expr(&binding, 0, "bad time should not appear"),
                "0"
            );
            assert_eq!(component_expr(&binding, 1, "t"), "0");
        }
        let mut invalid = binding(1.0);
        invalid.profile.samples[2].at_ms = 83;
        assert_eq!(sample(&invalid, 0.6), [0.0; 2]);
        assert_eq!(component_expr(&invalid, 0, "t"), "0");
        let mut stationary = binding(1.0);
        for p in &mut stationary.profile.samples {
            p.x = -0.0;
            p.y = 0.0;
        }
        assert_eq!(sample(&stationary, 0.6).map(f64::to_bits), [0; 2]);
        assert_eq!(component_expr(&stationary, 0, "t"), "0");
        assert_eq!(component_expr(&stationary, 1, "t"), "0");
    }

    fn graph_output(binding: &MotionBinding, progress: &str, frames: usize) -> Option<Vec<u8>> {
        let tools = MediaTools::discover().ok()?;
        let x = component_expr(binding, 0, progress);
        let y = component_expr(binding, 1, progress);
        let graph = format!(
            "color=black:s=4x2:r=29,format=yuv444p,geq=lum='128+80*({x})':cb='128+80*({y})':cr='128'"
        );
        let output = command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &graph,
                "-frames:v",
                &frames.to_string(),
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .expect("FFmpeg test process starts");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), frames * 24);
        Some(output.stdout)
    }

    #[test]
    fn real_ffmpeg_matches_signed_axes_control_values_at_a_different_fps() {
        let binding = binding(1.375);
        // The middle 29 frames form one target clip at 29 FPS, including
        // both ends. Two guard frames on each side test clamping too.
        let Some(pixels) = graph_output(&binding, "(round(T*29)-2)/28", 33) else {
            return;
        };
        for (frame, planes) in pixels.chunks_exact(24).enumerate() {
            let [x, y] = sample(&binding, (frame as f64 - 2.0) / 28.0);
            for (i, expected) in [(0, x), (8, y)] {
                let expected = 128.0 + 80.0 * expected;
                assert!(
                    (f64::from(planes[i]) - expected).abs() <= 1.01,
                    "frame {frame}, plane {i}: expected {expected}, got {}",
                    planes[i]
                );
            }
        }
        let invalid_clock = graph_output(&binding, "0/0", 1).unwrap();
        assert_eq!(invalid_clock[0], 128);
        assert_eq!(invalid_clock[8], 128);
    }

    #[test]
    fn expression_budget_is_balanced_and_parseable_at_97_points() {
        let mut binding = binding(1.0);
        binding.profile.samples = (0..MAX_MOTION_SAMPLES)
            .map(|i| {
                let offset = if i == 0 {
                    0.0
                } else {
                    (i % 3) as f32 * 0.125 - 0.125
                };
                point(
                    i as u32 * 83,
                    offset,
                    -offset,
                    if i == 0 {
                        MotionQuality::Anchor
                    } else {
                        MotionQuality::Measured
                    },
                )
            })
            .collect();
        let expr = component_expr(&binding, 0, "(round(T*29)-2)/28");
        let mut depth = 0;
        let mut max_depth = 0;
        for byte in expr.bytes() {
            if byte == b'(' {
                depth += 1;
            }
            if byte == b')' {
                depth -= 1;
            }
            assert!(depth >= 0);
            max_depth = max_depth.max(depth);
        }
        assert_eq!(depth, 0);
        assert!(max_depth <= 20, "depth {max_depth}");
        assert!(expr.len() < 16_384, "length {}", expr.len());
        if let Some(pixels) = graph_output(&binding, "0.99", 1) {
            let [x, y] = sample(&binding, 0.99);
            assert!((f64::from(pixels[0]) - (128.0 + 80.0 * x)).abs() <= 1.01);
            assert!((f64::from(pixels[8]) - (128.0 + 80.0 * y)).abs() <= 1.01);
        }
        binding
            .profile
            .samples
            .push(point(8_000, 0.25, 0.125, MotionQuality::Measured));
        assert_eq!(sample(&binding, 0.99), [0.0; 2]);
        assert_eq!(component_expr(&binding, 0, "t"), "0");
    }

    #[test]
    fn observed_noninteger_ms_clock_drives_zoom_and_roll_expressions() {
        use crate::motion_dna::{MotionSimilarity, MotionSourceClock, SimilaritySample};
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
        let mut binding = binding(1.0);
        let ticks = [0, 7477, 15101, 22617];
        let log = [0.0_f32, -0.375, 0.625, 0.25];
        let roll = [0.0_f32, -22.0, 52.0, 8.0];
        for (i, sample) in binding.profile.samples.iter_mut().enumerate() {
            sample.at_ms = ((ticks[i] + 45) / 90) as u32;
            sample.x = 0.0;
            sample.y = 0.0;
        }
        binding.profile.similarity = Some(MotionSimilarity {
            samples: log
                .into_iter()
                .zip(roll)
                .map(|(log2_zoom, roll_deg)| SimilaritySample {
                    log2_zoom,
                    roll_deg,
                })
                .collect(),
            translation_enabled: false,
            zoom_enabled: true,
            roll_enabled: true,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 90_000,
                first_pts: 509,
                ticks: ticks.to_vec(),
            }),
        });
        let (scale, rotation) = SimilarityGeometry::new(&binding, 13)
            .unwrap()
            .expressions("N/12");
        let source = format!(
            "color=black:s=4x2:r=30,format=yuv444p16le,geq=lum='6500+8000*({scale})':cb='32768+256*({rotation})':cr='32768'"
        );
        let output = command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-nostdin",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &source,
                "-frames:v",
                "13",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p16le",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), 13 * 48);
        let mut distinguishing_frames = 0;
        for (n, raw) in output.stdout.chunks_exact(48).enumerate() {
            let parse = |start| {
                f64::from(u16::from_le_bytes(
                    raw[start..start + 2].try_into().unwrap(),
                ))
            };
            let sample = |clock: [u64; 4], values: [f32; 4]| -> f64 {
                let t = clock[3] * n as u64;
                let i = (1..=3).find(|&i| clock[i] * 12 >= t).unwrap();
                let (a, b) = (clock[i - 1] * 12, clock[i] * 12);
                (f64::from(values[i - 1]) * (b - t) as f64 + f64::from(values[i]) * (t - a) as f64)
                    / (b - a) as f64
            };
            let exact = [
                6500.0 + 8000.0 * sample(ticks, log).exp2(),
                32768.0 + 256.0 * sample(ticks, roll),
            ];
            let ms = ticks.map(|tick| (tick + 45) / 90);
            let approximate = [
                6500.0 + 8000.0 * sample(ms, log).exp2(),
                32768.0 + 256.0 * sample(ms, roll),
            ];
            for (i, (&target, &index)) in exact.iter().zip(&[0, 16]).enumerate() {
                assert!(
                    (parse(index) - target).abs() <= 1.01,
                    "frame {n} channel {i}, got {} expected {target}",
                    parse(index)
                );
            }
            distinguishing_frames +=
                usize::from((0..2).any(|i| (exact[i] - approximate[i]).abs() > 3.0));
        }
        assert!(distinguishing_frames >= 6);
    }
    // Real times are irregular and neither the output tick nor the observed
    // knot times admit conversion to exact whole milliseconds.
    const PACE_TB_DEN: u64 = 119_999;
    const PACE_TICKS: [u64; 12] = [
        0, 10010, 21980, 31820, 45325, 56021, 67387, 79600, 90535, 102400, 111350, 120120,
    ];
    // XY, log scale, clockwise degrees. Signed motion and abrupt slope
    // changes distinguish the physical and normalized clocks in all axes.
    const PACE_POSE: [[f32; 4]; 12] = [
        [0.0, 0.0, 0.0, 0.0],
        [0.64, -0.23, -0.125, 17.0],
        [-0.75, 0.64, 0.375, -34.0],
        [0.87, -0.42, 0.225, 28.0],
        [-0.28, 0.33, -0.275, -27.0],
        [0.53, -0.64, 0.45, 37.0],
        [-0.53, 0.21, -0.23, -15.0],
        [0.42, -0.28, 0.53, 43.0],
        [-0.14, 0.34, 0.24, -23.0],
        [0.61, -0.53, -0.15, 32.0],
        [-0.49, 0.64, -0.37, -43.0],
        [0.8, -0.33, 0.37, 39.0],
    ];
    const PACE_STRENGTH: f32 = 1.125;

    fn paced_binding() -> MotionBinding {
        use crate::motion_dna::{MotionSimilarity, MotionSourceClock, SimilaritySample};
        MotionBinding {
            profile: MotionProfile {
                samples: PACE_TICKS
                    .into_iter()
                    .zip(PACE_POSE)
                    .enumerate()
                    .map(|(i, (tick, [x, y, ..]))| {
                        point(
                            ((tick * 1000 + PACE_TB_DEN / 2) / PACE_TB_DEN) as u32,
                            x,
                            y,
                            if i == 0 {
                                MotionQuality::Anchor
                            } else {
                                MotionQuality::Measured
                            },
                        )
                    })
                    .collect(),
                similarity: Some(MotionSimilarity {
                    samples: PACE_POSE
                        .into_iter()
                        .map(|[_, _, log2_zoom, roll_deg]| SimilaritySample {
                            log2_zoom,
                            roll_deg,
                        })
                        .collect(),
                    translation_enabled: true,
                    zoom_enabled: true,
                    roll_enabled: true,
                    source_clock: Some(MotionSourceClock {
                        time_base_num: 1,
                        time_base_den: PACE_TB_DEN as u32,
                        first_pts: 149,
                        ticks: PACE_TICKS.to_vec(),
                    }),
                }),
            },
            strength: PACE_STRENGTH,
        }
    }

    fn oracle_pose(tick_num: u64, tick_den: u64, ticks: [u64; 12]) -> [f64; 4] {
        let sample = tick_num.min(ticks[11] * tick_den);
        let right = (1..=11).find(|&i| ticks[i] * tick_den >= sample).unwrap();
        let a = ticks[right - 1] * tick_den;
        let b = ticks[right] * tick_den;
        let pose = std::array::from_fn::<_, 4, _>(|axis| {
            let at_a = f64::from(PACE_POSE[right - 1][axis]) * (b - sample) as f64;
            let at_b = f64::from(PACE_POSE[right][axis]) * (sample - a) as f64;
            (at_a + at_b) / (b - a) as f64 * f64::from(PACE_STRENGTH)
        });
        [
            32768.0 + 10000.0 * pose[0],
            32768.0 + 10000.0 * pose[1],
            6000.0 + 14000.0 * pose[2].exp2(),
            32768.0 + 400.0 * pose[3],
        ]
    }

    fn measured_pace_codes(
        tools: &MediaTools,
        binding: &MotionBinding,
        fps: u32,
        frames: usize,
        ordinal: &str,
    ) -> Vec<[u16; 4]> {
        let ticks = source_elapsed_ticks_expr(binding, ordinal, fps).unwrap();
        let x = component_expr_at_source_ticks(binding, 0, &ticks);
        let y = component_expr_at_source_ticks(binding, 1, &ticks);
        let (zoom, roll) = SimilarityGeometry::new(binding, 2)
            .unwrap()
            .expressions_at_source_ticks(&ticks);
        // FFmpeg is the actual AVExpr engine used by composition. Two
        // spatial quadrants put signed X/Y in different luma cells.
        let graph = format!(
            "color=black:s=4x2:r={fps},format=yuv444p16le,geq=\
             lum='if(lt(X,2),32768+10000*({x}),32768+10000*({y}))':\
             cb='6000+14000*({zoom})':cr='32768+400*({roll})'"
        );
        let output = command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &graph,
                "-frames:v",
                &frames.to_string(),
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p16le",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .expect("FFmpeg test process starts");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), frames * 48);
        output
            .stdout
            .chunks_exact(48)
            .map(|p| [0, 4, 16, 32].map(|i| u16::from_le_bytes([p[i], p[i + 1]])))
            .collect()
    }

    #[test]
    fn actual_avexpr_original_pace_shares_prefix_and_holds_true_terminal_pose() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
        let binding = paced_binding();
        binding.validate().unwrap();
        let display = PACE_TICKS.map(|tick| (tick * 1000 + PACE_TB_DEN / 2) / PACE_TB_DEN);
        for (fps, first_held) in [(24, 25), (60, 61), (120, 121)] {
            let short = fps as usize / 2;
            let long = fps as usize * 2;
            let long_codes = measured_pace_codes(&tools, &binding, fps, long + 2, "N-2");
            let short_codes = measured_pace_codes(&tools, &binding, fps, short, "N");
            assert_eq!(short_codes, long_codes[2..2 + short]);
            assert_eq!(long_codes[..2], [[32768, 32768, 20000, 32768]; 2]);
            let mut distinguishing = 0;
            for k in 0..long {
                let elapsed = k as u64 * PACE_TB_DEN;
                let wanted = oracle_pose(elapsed, u64::from(fps), PACE_TICKS);
                for (i, code) in long_codes[k + 2].into_iter().enumerate() {
                    assert!(
                        (f64::from(code) - wanted[i]).abs() <= 1.01,
                        "fps {fps}, local {k}, channel {i}: got {code} expected {}",
                        wanted[i],
                    );
                }
                let rounded = oracle_pose(k as u64 * 1000, u64::from(fps), display);
                distinguishing +=
                    usize::from(wanted.iter().zip(rounded).any(|(a, b)| (a - b).abs() > 2.0));
            }
            assert!(distinguishing >= 8, "{fps}fps: {distinguishing}");
            let terminal = long_codes[first_held + 2];
            assert_ne!(long_codes[first_held + 1], terminal);
            assert!(long_codes[first_held + 2..]
                .iter()
                .all(|&row| row == terminal));
            assert_ne!(short_codes.last().copied(), Some(terminal));

            let quarter = fps as usize / 4;
            let tail = PACE_TICKS[11];
            // Reproduce the incumbent fit for each authored length without
            // consulting the shared renderer's progress/clock code.
            for length in [short, long] {
                let fit = oracle_pose(quarter as u64 * tail, (length - 1) as u64, PACE_TICKS);
                assert!(short_codes[quarter]
                    .into_iter()
                    .zip(fit)
                    .all(|(code, fit)| (f64::from(code) - fit).abs() > 10.0));
            }
        }
        let invalid = measured_pace_codes(&tools, &binding, 24, 1, "0/0");
        assert_eq!(invalid[0], [32768, 32768, 20000, 32768]);
    }

    #[test]
    fn source_clock_validation_flags_and_exact_legacy_expression() {
        let paced = paced_binding();
        let affine = SimilarityGeometry::new(&paced, 2).unwrap();
        let ticks = source_elapsed_ticks_expr(&paced, "on-1", 120).unwrap();
        assert_eq!(ticks, "clip(clip((on-1),0,121)*119999/120,0,120120)");
        let mut shifted_pts = paced.clone();
        fn clock_mut(b: &mut MotionBinding) -> &mut crate::motion_dna::MotionSourceClock {
            b.profile
                .similarity
                .as_mut()
                .unwrap()
                .source_clock
                .as_mut()
                .unwrap()
        }
        clock_mut(&mut shifted_pts).first_pts = 1298;
        assert_eq!(
            source_elapsed_ticks_expr(&shifted_pts, "on-1", 120).unwrap(),
            ticks
        );
        // A non-unit time base changes the integer ratio exactly.
        let clock = clock_mut(&mut shifted_pts);
        clock.time_base_num = 2;
        clock.time_base_den *= 2;
        assert_eq!(
            source_elapsed_ticks_expr(&shifted_pts, "on-1", 120).unwrap(),
            "clip(clip((on-1),0,121)*239998/240,0,120120)"
        );
        assert!(source_elapsed_ticks_expr(&paced, "N", 0).is_err());
        assert!(source_elapsed_ticks_expr(&paced, "N", 241).is_err());
        assert!(source_elapsed_ticks_expr(&paced, "N", 240).is_ok());
        let mut bad_display = paced.clone();
        bad_display.profile.samples[2].at_ms += 1;
        assert!(source_elapsed_ticks_expr(&bad_display, "N", 24).is_err());
        let mut no_v3 = paced.clone();
        no_v3.profile.similarity.as_mut().unwrap().source_clock = None;
        assert!(source_elapsed_ticks_expr(&no_v3, "N", 24)
            .unwrap_err()
            .to_string()
            .contains("source PTS"));
        let mut no_measurement = paced.clone();
        for row in &mut no_measurement.profile.samples[1..] {
            row.quality = MotionQuality::Unreliable;
            row.confidence = 0.0;
        }
        assert!(source_elapsed_ticks_expr(&no_measurement, "N", 24).is_err());

        let mut rotation_only = paced.clone();
        let similarity = rotation_only.profile.similarity.as_mut().unwrap();
        similarity.translation_enabled = false;
        similarity.zoom_enabled = false;
        assert_eq!(
            component_expr_at_source_ticks(&rotation_only, 0, &ticks),
            "0"
        );
        let (zoom, roll) = SimilarityGeometry::new(&rotation_only, 2)
            .unwrap()
            .expressions_at_source_ticks(&ticks);
        assert_eq!(zoom, "1");
        assert_eq!(roll, affine.expressions_at_source_ticks(&ticks).1);
        assert!(SimilarityGeometry::new(&paced, 1).is_none());
        let mut no_strength = paced;
        no_strength.strength = 0.0;
        assert_eq!(component_expr_at_source_ticks(&no_strength, 0, &ticks), "0");
        assert!(SimilarityGeometry::new(&no_strength, 9).is_none());

        let old = MotionBinding {
            profile: MotionProfile {
                samples: vec![
                    point(0, 0.0, 0.0, MotionQuality::Anchor),
                    point(250, 0.25, -0.125, MotionQuality::Measured),
                ],
                similarity: None,
            },
            strength: 1.0,
        };
        assert_eq!(
            component_expr(&old, 0, "P"),
            "(if(gte(((P)*250),250),2.5e-1,if(gt(((P)*250),0),(0+(2.5e-1)*((((P)*250)-0)/250)),0)))*1e0"
        );
        assert!(source_elapsed_ticks_expr(&old, "N", 24).is_err());
    }
}
